//! User cards, standalone key rotation and predecessor-bound regional planning.
use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};

#[derive(Serialize, Deserialize)]
pub enum Request {
    Get(u64),
    Resolve(u64, String),
    Rotate(u64, String),
    Plan(u64, String),
}
#[derive(Serialize, Deserialize)]
pub enum Reply {
    Missing,
    Conflict,
    Key(String),
    Card(u64, String, Option<String>, Option<String>, i16),
    Rotated(String),
    Planned(String, i64, i64, i64),
}
pub fn valid_key(k: &str) -> bool {
    k.len() == 16 && k.bytes().all(|b| b.is_ascii_alphanumeric())
}
impl Request {
    fn write(&self) -> bool {
        matches!(self, Self::Rotate(..))
    }
    fn validate(&self) -> Result<()> {
        let id = match self {
            Self::Get(id) => id,
            Self::Resolve(id, k) | Self::Rotate(id, k) | Self::Plan(id, k) => {
                ensure!(valid_key(k), "invalid user QR");
                id
            }
        };
        ensure!(*id > 0 && *id <= i64::MAX as u64, "invalid QR user");
        Ok(())
    }
    async fn read(&self, pool: &PgPool) -> Result<Reply> {
        Ok(match self {
            Self::Get(u) => {
                sqlx::query_scalar("SELECT qr_key FROM privchat_users WHERE user_id=$1")
                    .bind(*u as i64)
                    .fetch_optional(pool)
                    .await?
                    .map_or(Reply::Missing, Reply::Key)
            }
            Self::Resolve(actor, k) => {
                let row: Option<(i64, String, Option<String>, Option<String>, i16)> = sqlx::query_as(
                    "SELECT user_id,username,display_name,avatar_url,user_type FROM privchat_users WHERE qr_key=$1")
                    .bind(k).fetch_optional(pool).await?;
                match row {
                    Some((id, name, display, avatar, kind))
                        if id > 0
                            && (id as u64 == *actor
                                || kind != crate::identity::USER_TYPE_PERSONAL_ASSISTANT) =>
                    {
                        Reply::Card(id as u64, name, display, avatar, kind)
                    }
                    _ => Reply::Missing,
                }
            }
            Self::Plan(u, k) => {
                let row: Option<(String, i64, i64, i64, bool)> = sqlx::query_as(
                    "SELECT qr_key,sync_version,nextval('public.privchat_user_entity_sync_version_seq'),public.now_millis(),
                            EXISTS(SELECT 1 FROM privchat_users WHERE qr_key=$2) FROM privchat_users WHERE user_id=$1")
                    .bind(*u as i64).bind(k).fetch_optional(pool).await?;
                match row {
                    None => Reply::Missing,
                    Some((_, _, _, _, true)) => Reply::Conflict,
                    Some((old, prev, next, at, false)) => Reply::Planned(old, prev, next, at),
                }
            }
            Self::Rotate(..) => anyhow::bail!("rotation on read method"),
        })
    }
    async fn apply(&self, tx: &mut Transaction<'_, Postgres>) -> Result<Reply> {
        let Self::Rotate(u, k) = self else {
            anyhow::bail!("invalid QR write")
        };
        let Some(old): Option<String> =
            sqlx::query_scalar("SELECT qr_key FROM privchat_users WHERE user_id=$1 FOR UPDATE")
                .bind(*u as i64)
                .fetch_optional(&mut **tx)
                .await?
        else {
            return Ok(Reply::Missing);
        };
        if old == *k {
            return Ok(Reply::Conflict);
        }
        use sqlx::Acquire;
        let mut save = tx.begin().await?;
        match sqlx::query(
            "UPDATE privchat_users SET qr_key=$1,updated_at=public.now_millis() WHERE user_id=$2",
        )
        .bind(k)
        .bind(*u as i64)
        .execute(&mut *save)
        .await
        {
            Ok(r) => {
                ensure!(r.rows_affected() == 1, "missing QR user");
                save.commit().await?;
                Ok(Reply::Rotated(old))
            }
            Err(sqlx::Error::Database(e))
                if e.is_unique_violation()
                    && e.constraint() == Some("ux_privchat_users_qr_key") =>
            {
                save.rollback().await?;
                Ok(Reply::Conflict)
            }
            Err(e) => Err(e.into()),
        }
    }
}
#[cfg(feature = "directory-link")]
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(16384)
        .reject_trailing_bytes()
}
#[cfg(feature = "directory-link")]
fn response(q: &Request, reply: Reply) -> Result<Vec<u8>> {
    // Bind the response without echoing the card key on resolution.
    use sha2::{Digest, Sha256};
    let binding: [u8; 32] = Sha256::digest(codec().serialize(q)?).into();
    Ok(codec().serialize(&(q.write(), binding, reply))?)
}
#[cfg(feature = "directory-link")]
pub(crate) async fn read_reply(pool: &PgPool, data: &[u8], planner: bool) -> Result<Vec<u8>> {
    let q: Request = codec().deserialize(data)?;
    q.validate()?;
    ensure!(
        planner || !matches!(q, Request::Plan(..)),
        "planner disabled"
    );
    response(&q, q.read(pool).await?)
}
#[cfg(feature = "directory-link")]
pub(crate) async fn write_reply(
    tx: &mut Transaction<'_, Postgres>,
    data: &[u8],
) -> Result<Vec<u8>> {
    let q: Request = codec().deserialize(data)?;
    q.validate()?;
    response(&q, q.apply(tx).await?)
}
impl super::entities::Reads<'_> {
    pub async fn user_qr(&self, q: Request) -> Result<Reply> {
        q.validate()?;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            use sha2::{Digest, Sha256};
            let request = codec().serialize(&q)?;
            let bytes = remote.user_qr(&request, q.write()).await?;
            let (write, binding, reply): (bool, [u8; 32], Reply) = codec().deserialize(&bytes)?;
            ensure!(
                write == q.write() && binding == <[u8; 32]>::from(Sha256::digest(request)),
                "QR reply mismatch"
            );
            return Ok(reply);
        }
        if !q.write() {
            return q.read(self.pool()?).await;
        }
        let mut tx = self.pool()?.begin().await?;
        let reply = q.apply(&mut tx).await?;
        tx.commit().await?;
        Ok(reply)
    }
}
