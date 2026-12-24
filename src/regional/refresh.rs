//! Ordered refresh metadata only. The signed token never enters this module.
use super::*;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
pub(crate) enum Mutation {
    Issue {
        jti: String,
        device: String,
        hash: String,
        session: i64,
        expires: i64,
    },
    Used {
        jti: String,
    },
    Revoke {
        jti: Option<String>,
        device: Option<String>,
        reason: String,
    },
}
#[derive(Serialize, Deserialize)]
pub struct Refresh {
    user: i64,
    at: i64,
    prior: Option<Uuid>,
    id: Uuid,
    affected: u64,
    change: Mutation,
}
impl Refresh {
    pub fn user(&self) -> i64 {
        self.user
    }
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.user > 0
                && self.at > 0
                && self.affected > 0
                && self.prior != Some(self.id)
                && !self.id.is_nil(),
            "invalid refresh operation"
        );
        match &self.change {
            Mutation::Issue {
                jti,
                device,
                hash,
                session,
                expires,
            } => ensure!(
                !jti.is_empty()
                    && self.affected == 1
                    && *session > 0
                    && *expires > self.at
                    && crate::auth::parse_device_id(device).is_ok()
                    && hash.len() == 64
                    && hash
                        .bytes()
                        .all(|x| x.is_ascii_digit() || (b'a'..=b'f').contains(&x)),
                "invalid refresh issue"
            ),
            Mutation::Used { jti } => {
                ensure!(!jti.is_empty() && self.affected == 1, "invalid refresh use")
            }
            Mutation::Revoke { jti, device, .. } => ensure!(
                jti.is_none() || (device.is_none() && self.affected == 1),
                "invalid refresh selector"
            ),
        }
        Ok(())
    }
    async fn head(tx: &mut Transaction<'_, Postgres>, user: i64) -> Result<Option<Uuid>> {
        Ok(sqlx::query_scalar(
            "SELECT operation_id FROM privchat_refresh_heads WHERE user_id=$1 FOR UPDATE",
        )
        .bind(user)
        .fetch_optional(&mut **tx)
        .await?)
    }
    pub(super) async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        let current = Self::head(tx, self.user).await?;
        if current == Some(self.id) {
            return Ok(());
        }
        ensure!(current == self.prior, "refresh predecessor mismatch");
        let changed=match &self.change {
            Mutation::Issue{jti,device,hash,session,expires}=>{
                sqlx::query("INSERT INTO privchat_refresh_tokens
                    (jti,user_id,device_id,token_hash,session_version,expires_at,created_at)
                    SELECT $1,$2,$3,$4,$5,$6,$7 FROM privchat_devices
                    WHERE user_id=$2 AND device_id=$8 AND session_version=$5 AND session_state=0")
                    .bind(jti).bind(self.user).bind(device).bind(hash).bind(session).bind(expires)
                    .bind(self.at).bind(crate::auth::parse_device_id(device)?).execute(&mut **tx).await?
            }
            Mutation::Used{jti}=>{
                sqlx::query("UPDATE privchat_refresh_tokens r SET last_used_at=GREATEST(r.last_used_at,$3)
                    FROM privchat_devices d WHERE r.user_id=$1 AND r.jti=$2 AND r.revoked_at IS NULL
                    AND r.expires_at>$3 AND d.user_id=r.user_id AND d.device_id::text=r.device_id
                    AND d.session_version=r.session_version AND d.session_state=0")
                    .bind(self.user).bind(jti).bind(self.at).execute(&mut **tx).await?
            }
            Mutation::Revoke{jti,device,reason}=>{
                sqlx::query("UPDATE privchat_refresh_tokens SET revoked_at=$2,revoke_reason=$3 WHERE user_id=$1
                    AND revoked_at IS NULL AND ($4::text IS NULL OR jti=$4) AND ($5::text IS NULL OR device_id=$5)")
                    .bind(self.user).bind(self.at).bind(reason).bind(jti).bind(device).execute(&mut **tx).await?
            }
        };
        ensure!(
            changed.rows_affected() == self.affected,
            "refresh dependency or affected count mismatch"
        );
        if let Some(prior) = self.prior {
            let result=sqlx::query("UPDATE privchat_refresh_heads SET operation_id=$2 WHERE user_id=$1 AND operation_id=$3")
                .bind(self.user).bind(self.id).bind(prior).execute(&mut **tx).await?;
            ensure!(result.rows_affected() == 1, "refresh head changed");
        } else {
            sqlx::query("INSERT INTO privchat_refresh_heads(user_id,operation_id) VALUES($1,$2)")
                .bind(self.user)
                .bind(self.id)
                .execute(&mut **tx)
                .await?;
        }
        Ok(())
    }
}

pub(crate) enum Target<'a> {
    User(i64, Option<&'a str>),
    Id(&'a str),
    Hash(&'a str),
}
async fn submit(
    mut tx: Transaction<'_, Postgres>,
    user: i64,
    at: i64,
    affected: u64,
    change: Mutation,
) -> Result<()> {
    let prior = Refresh::head(&mut tx, user).await?;
    let image = Image::Refresh(Box::new(Refresh {
        user,
        at,
        prior,
        id: Uuid::new_v4(),
        affected,
        change,
    }));
    image.persist(&mut tx).await?;
    tx.rollback().await?;
    image.submit_projected().await
}
pub(crate) async fn issue(pool: &PgPool, user: i64, at: i64, change: Mutation) -> Result<()> {
    let _guard = order().await?;
    submit(pool.begin().await?, user, at, 1, change).await
}
pub(crate) async fn touch(pool: &PgPool, jti: &str, at: i64) -> Result<()> {
    let _guard = order().await?;
    let mut tx = pool.begin().await?;
    let user: i64 = sqlx::query_scalar("SELECT user_id FROM privchat_refresh_tokens WHERE jti=$1")
        .bind(jti)
        .fetch_one(&mut *tx)
        .await?;
    submit(tx, user, at, 1, Mutation::Used { jti: jti.into() }).await
}
pub(crate) async fn revoke(
    pool: &PgPool,
    target: Target<'_>,
    reason: &str,
    at: i64,
) -> Result<u64> {
    let _guard = order().await?;
    let mut tx = pool.begin().await?;
    let (user, jti, device, count) = match target {
        Target::User(user, device) => {
            let n:i64=sqlx::query_scalar("SELECT count(*) FROM privchat_refresh_tokens WHERE user_id=$1 AND revoked_at IS NULL
                AND ($2::text IS NULL OR device_id=$2)").bind(user).bind(device).fetch_one(&mut *tx).await?;
            if n == 0 {
                return Ok(0);
            }
            (user, None, device.map(str::to_owned), n as u64)
        }
        Target::Id(_) | Target::Hash(_) => {
            let (id, hash) = match target {
                Target::Id(id) => (Some(id), None),
                Target::Hash(hash) => (None, Some(hash)),
                _ => unreachable!(),
            };
            let row: Option<(i64, String)> = sqlx::query_as(
                "SELECT user_id,jti FROM privchat_refresh_tokens
                WHERE revoked_at IS NULL AND (jti=$1 OR token_hash=$2)",
            )
            .bind(id)
            .bind(hash)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((user, id)) = row else { return Ok(0) };
            (user, Some(id), None, 1)
        }
    };
    submit(
        tx,
        user,
        at,
        count,
        Mutation::Revoke {
            jti,
            device,
            reason: reason.into(),
        },
    )
    .await?;
    Ok(count)
}
