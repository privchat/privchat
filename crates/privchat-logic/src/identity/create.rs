//! Shared account creation, with a rollback-only regional plan.
use super::account::{Account, Pending};
use anyhow::{ensure, Result};
use bincode::Options;
use rand::{distributions::Alphanumeric, Rng};
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};
const MAX: u64 = 128 * 1024;
fn codec(limit: u64) -> impl Options {
    bincode::DefaultOptions::new()
        .with_big_endian()
        .with_fixint_encoding()
        .with_limit(limit)
        .reject_trailing_bytes()
}
#[derive(Serialize, Deserialize)]
enum Reply {
    Duplicate(String),
    Created(i64, Option<Vec<u8>>),
}
pub enum Outcome {
    Duplicate(String),
    Created(i64, Option<Account>),
}

#[derive(Serialize, Deserialize)]
pub struct NewAccount {
    pub id: Option<i64>,
    pub username: Option<String>,
    pub password_hash: Option<String>,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub user_type: i16,
    pub status: i16,
    pub privacy: String,
    pub created: i64,
    pub updated: i64,
    pub active: Option<i64>,
    pub business: Option<String>,
}

impl NewAccount {
    /// Preserve the legacy diagnostic order in one snapshot. Unique constraints
    /// still arbitrate concurrent insertions after this read.
    async fn conflict(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> Result<Option<String>, sqlx::Error> {
        let (id, name, email): (bool, bool, bool) = sqlx::query_as(
            "SELECT EXISTS(SELECT FROM privchat_users WHERE user_id=$1),
             EXISTS(SELECT FROM privchat_users WHERE lower(username)=lower($2)),
             EXISTS(SELECT FROM privchat_users WHERE lower(email)=lower($3))",
        )
        .bind(self.id)
        .bind(&self.username)
        .bind(&self.email)
        .fetch_one(&mut **tx)
        .await?;
        Ok(if let Some(value) = self.id.filter(|_| id) {
            Some(format!("User with id {value} already exists"))
        } else if name {
            Some("Username already exists".into())
        } else if email {
            Some("Email already exists".into())
        } else {
            None
        })
    }

    async fn insert(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        qr: &str,
    ) -> Result<i64, sqlx::Error> {
        const PREFIX: &str = "INSERT INTO privchat_users (
            username,password_hash,phone,email,display_name,avatar_url,user_type,status,
            privacy_settings,created_at,updated_at,last_active_at,business_system_id,qr_key,user_id
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,";
        let suffix = if self.id.is_some() {
            "$15) RETURNING user_id"
        } else {
            "DEFAULT) RETURNING user_id"
        };
        let sql = [PREFIX, suffix].concat();
        let mut query = sqlx::query_scalar(&sql)
            .bind(&self.username)
            .bind(&self.password_hash)
            .bind(&self.phone)
            .bind(&self.email)
            .bind(&self.display_name)
            .bind(&self.avatar_url)
            .bind(self.user_type)
            .bind(self.status)
            .bind(sqlx::types::Json(
                serde_json::from_str::<serde_json::Value>(&self.privacy)
                    .map_err(|e| sqlx::Error::Encode(e.into()))?,
            ))
            .bind(self.created)
            .bind(self.updated)
            .bind(self.active)
            .bind(&self.business)
            .bind(qr);
        if let Some(id) = self.id {
            query = query.bind(id);
        }
        query.fetch_one(&mut **tx).await
    }
}

impl NewAccount {
    async fn execute(&self, tx: &mut Transaction<'_, Postgres>, plan: bool) -> Result<Reply> {
        ensure!(self.id.is_none_or(|id| id > 0), "invalid requested id");
        lock_names(tx, self.username.as_deref(), self.email.as_deref()).await?;
        if let Some(reason) = self.conflict(tx).await? {
            return Ok(Reply::Duplicate(reason));
        }
        for _ in 0..5 {
            let pending = Pending::begin(tx, None).await?;
            let key: String = rand::thread_rng()
                .sample_iter(Alphanumeric)
                .take(16)
                .map(char::from)
                .collect();
            match self.insert(tx, &key).await {
                Ok(id) => {
                    ensure!(id > 0, "invalid created id");
                    let delta = if plan {
                        let change = pending
                            .prepare(tx, id)
                            .await?
                            .ok_or_else(|| anyhow::anyhow!("missing creation"))?;
                        change.validate()?;
                        change.persist(tx).await?;
                        Some(serde_json::to_vec(&change)?)
                    } else {
                        None
                    };
                    return Ok(Reply::Created(id, delta));
                }
                Err(e) => {
                    let Some(db) = e.as_database_error().filter(|db| db.is_unique_violation())
                    else {
                        return Err(e.into());
                    };
                    sqlx::query("ROLLBACK TO SAVEPOINT account_write")
                        .execute(&mut **tx)
                        .await?;
                    let key = db.constraint().unwrap_or("unknown_unique");
                    if key != "ux_privchat_users_qr_key" {
                        return Ok(Reply::Duplicate(key.into()));
                    }
                }
            }
        }
        anyhow::bail!("account QR generation exhausted")
    }
    fn verify(&self, r: Reply, plan: bool) -> Result<Outcome> {
        let (id, raw) = match r {
            Reply::Duplicate(s) => return Ok(Outcome::Duplicate(s)),
            Reply::Created(id, raw) => (id, raw),
        };
        ensure!(
            id > 0 && self.id.is_none_or(|i| i == id) && plan == raw.is_some(),
            "account response mismatch"
        );
        let Some(raw) = raw else {
            return Ok(Outcome::Created(id, None));
        };
        let change: Account = serde_json::from_slice(&raw)?;
        change.validate()?;
        let f = &change.fields;
        let privacy: serde_json::Value = serde_json::from_str(&self.privacy)?;
        let expected = serde_json::json!({
        "username":self.username,"password_hash":self.password_hash,"phone":self.phone,"email":self.email,
        "display_name":self.display_name,"avatar_url":self.avatar_url,"user_type":self.user_type,"status":self.status,
        "privacy_settings":privacy,"created_at":self.created,"updated_at":self.updated,"last_active_at":self.active,
        "business_system_id":self.business
        });
        ensure!(
            change.user == id
                && change.previous.is_none()
                && expected
                    .as_object()
                    .unwrap()
                    .iter()
                    .all(|(k, v)| f.get(k) == Some(v))
                && f["qr_key"]
                    .as_str()
                    .is_some_and(crate::channel::user_qr::valid_key),
            "invalid creation plan"
        );
        Ok(Outcome::Created(id, Some(change)))
    }
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(
    tx: &mut Transaction<'_, Postgres>,
    data: &[u8],
    plan: bool,
) -> Result<Vec<u8>> {
    ensure!(
        (17..=MAX as usize).contains(&data.len()),
        "invalid creation length"
    );
    let req: NewAccount = codec(MAX - 16).deserialize(&data[16..])?;
    let result = req.execute(tx, plan).await?;
    let mut reply = data[..16].to_vec();
    reply.push(plan as u8);
    reply.extend(codec(MAX * 2 - 17).serialize(&result)?);
    Ok(reply)
}

impl crate::channel::entities::Reads<'_> {
    pub async fn create_account(&self, q: NewAccount, plan: bool) -> Result<Outcome> {
        ensure!(
            codec(MAX - 16).serialized_size(&q)? <= MAX - 16,
            "account too large"
        );
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            let mut data = uuid::Uuid::new_v4().as_bytes().to_vec();
            data.extend(codec(MAX - 16).serialize(&q)?);
            let reply = remote.create_account(&data, plan).await?;
            return q.verify(codec(MAX * 2 - 17).deserialize(&reply[17..])?, plan);
        }
        let mut tx = self.pool()?.begin().await?;
        let outcome = q.verify(q.execute(&mut tx, plan).await?, plan)?;
        if plan {
            tx.rollback().await?
        } else {
            tx.commit().await?
        }
        Ok(outcome)
    }
}

pub(super) async fn lock_names(
    tx: &mut Transaction<'_, Postgres>,
    username: Option<&str>,
    email: Option<&str>,
) -> Result<()> {
    // The baseline unique constraints are case-sensitive. Serialize equal folded keys.
    sqlx::query("SELECT pg_advisory_xact_lock(k) FROM
 (SELECT DISTINCT hashtextextended(lower(v), 1537201) AS k FROM unnest(ARRAY[$1::text,$2::text]) v WHERE v IS NOT NULL ORDER BY k) keys")
 .bind(username).bind(email).execute(&mut **tx).await?;
    Ok(())
}
