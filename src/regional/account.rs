//! All accounts share one logical partition so release and reuse of a unique
//! username, phone, email or QR key replay in their original order.
use super::*;
use serde_json::Map;
use sqlx::PgPool;

const FIELDS: [&str; 15] = [
    "username",
    "phone",
    "email",
    "password_hash",
    "display_name",
    "avatar_url",
    "user_type",
    "status",
    "privacy_settings",
    "created_at",
    "updated_at",
    "last_active_at",
    "sync_version",
    "business_system_id",
    "qr_key",
];
type Row = Map<String, Value>;

// No Debug: creates and password changes can contain a credential verifier.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    user: i64,
    previous: Option<i64>,
    fields: Row,
}

async fn load(tx: &mut Transaction<'_, Postgres>, user: i64) -> Result<Option<Row>> {
    let row: Option<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(u) - 'user_id' FROM privchat_users u WHERE user_id=$1 FOR UPDATE",
    )
    .bind(user)
    .fetch_optional(&mut **tx)
    .await?;
    row.map(|r| match r {
        Value::Object(fields) => Ok(fields),
        _ => anyhow::bail!("invalid user row"),
    })
    .transpose()
}
fn version(row: &Row) -> Result<i64> {
    row.get("sync_version")
        .and_then(Value::as_i64)
        .filter(|v| *v > 0)
        .context("invalid account version")
}
impl Account {
    pub(super) fn validate(&self) -> Result<()> {
        let next = version(&self.fields)?;
        ensure!(
            self.user > 0 && self.fields.keys().all(|k| FIELDS.contains(&k.as_str())),
            "invalid account fields"
        );
        if let Some(old) = self.previous {
            ensure!(
                old > 0 && next > old && !self.fields.contains_key("created_at"),
                "invalid account update"
            );
        } else {
            ensure!(
                self.fields.len() == FIELDS.len(),
                "incomplete account creation"
            );
        }
        Ok(())
    }
    pub(super) async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        let current = load(tx, self.user).await?;
        let prior = current.as_ref().map(version).transpose()?;
        if prior == Some(version(&self.fields)?) {
            ensure!(
                self.fields
                    .iter()
                    .all(|(k, v)| current.as_ref().and_then(|r| r.get(k)) == Some(v)),
                "account replay conflict"
            );
            return Ok(());
        }
        ensure!(prior == self.previous, "account version mismatch");
        let mut target = current.unwrap_or_default();
        target.extend(self.fields.clone());
        // Explicit columns keep replay independent of column order. Only the delta
        // goes to Raft. The remaining values come from the locked predecessor.
        let values = Value::Object(target);
        let result = if prior.is_some() {
            sqlx::query("UPDATE privchat_users SET (username,phone,email,password_hash,display_name,avatar_url,user_type,status,privacy_settings,updated_at,last_active_at,sync_version,business_system_id,qr_key)=
 (SELECT username,phone,email,password_hash,display_name,avatar_url,user_type,status,privacy_settings,updated_at,last_active_at,sync_version,business_system_id,qr_key
 FROM jsonb_populate_record(NULL::privchat_users,$2::jsonb)) WHERE user_id=$1")
 .bind(self.user).bind(&values).execute(&mut **tx).await?
        } else {
            sqlx::query("INSERT INTO privchat_users(user_id,username,phone,email,password_hash,display_name,avatar_url,user_type,status,privacy_settings,created_at,updated_at,last_active_at,sync_version,business_system_id,qr_key)
 SELECT $1,username,phone,email,password_hash,display_name,avatar_url,user_type,status,privacy_settings,created_at,updated_at,last_active_at,sync_version,business_system_id,qr_key
 FROM jsonb_populate_record(NULL::privchat_users,$2::jsonb)")
 .bind(self.user).bind(&values).execute(&mut **tx).await?
        };
        ensure!(
            result.rows_affected() == 1
                && load(tx, self.user).await?.as_ref() == values.as_object(),
            "account projection mismatch"
        );
        Ok(())
    }
}

pub(crate) struct Write {
    pub(crate) tx: Transaction<'static, Postgres>,
    original: Option<Row>,
    _guard: Option<tokio::sync::RwLockWriteGuard<'static, ()>>,
}
impl Write {
    pub(crate) async fn begin(pool: &PgPool, user: Option<i64>) -> Result<Self> {
        let guard = order().await?;
        let mut tx = pool.begin().await?;
        let mut original = None;
        if guard.is_some() {
            if let Some(id) = user {
                original = load(&mut tx, id).await?;
            }
            sqlx::query("SAVEPOINT account_write")
                .execute(&mut *tx)
                .await?;
        }
        Ok(Self {
            tx,
            original,
            _guard: guard,
        })
    }
    pub(crate) async fn commit(mut self, user: i64) -> Result<()> {
        if self._guard.is_none() {
            self.tx.commit().await?;
            return Ok(());
        }
        let Some(mut fields) = load(&mut self.tx, user).await? else {
            ensure!(
                self.original.is_none(),
                "physical user deletion unsupported"
            );
            self.tx.rollback().await?;
            return Ok(());
        };
        let previous = self.original.as_ref().map(version).transpose()?;
        if let Some(row) = self.original {
            fields.retain(|k, v| row.get(k) != Some(v));
        }
        if fields.is_empty() {
            self.tx.rollback().await?;
            return Ok(());
        }
        let image = Image::Account(Box::new(Account {
            user,
            previous,
            fields,
        }));
        sqlx::query("ROLLBACK TO SAVEPOINT account_write")
            .execute(&mut *self.tx)
            .await?;
        image.persist(&mut self.tx).await?;
        self.tx.rollback().await?;
        image.submit_projected().await
    }
}
pub(crate) fn db_error(error: anyhow::Error) -> crate::error::DatabaseError {
    crate::error::DatabaseError::Database(format!("account write failed: {error}"))
}
