//! All accounts share one logical partition so release and reuse of a unique
//! username, phone, email or QR key replay in their original order.
use anyhow::Context;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::Map;
use serde_json::Value;
use sqlx::{Postgres, Transaction};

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
    pub fn validate(&self) -> Result<()> {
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
    pub async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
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

pub struct Pending(Option<Row>);
impl Pending {
    pub async fn begin(tx: &mut Transaction<'_, Postgres>, user: Option<i64>) -> Result<Self> {
        let original = match user {
            Some(id) => load(tx, id).await?,
            None => None,
        };
        sqlx::query("SAVEPOINT account_write")
            .execute(&mut **tx)
            .await?;
        Ok(Self(original))
    }
    pub async fn prepare(
        self,
        tx: &mut Transaction<'_, Postgres>,
        user: i64,
    ) -> Result<Option<Account>> {
        let Some(mut fields) = load(tx, user).await? else {
            ensure!(self.0.is_none(), "physical user deletion unsupported");

            return Ok(None);
        };
        let previous = self.0.as_ref().map(version).transpose()?;
        if let Some(row) = self.0 {
            fields.retain(|k, v| row.get(k) != Some(v));
        }
        if fields.is_empty() {
            return Ok(None);
        }

        sqlx::query("ROLLBACK TO SAVEPOINT account_write")
            .execute(&mut **tx)
            .await?;
        Ok(Some(Account {
            user,
            previous,
            fields,
        }))
    }
}

#[cfg(feature = "directory-link")]
impl Account {
    /// Construct only the three columns owned by a privacy patch.
    pub(crate) fn privacy_change(
        user: i64,
        previous: i64,
        next: i64,
        at: i64,
        settings: Value,
    ) -> Result<Self> {
        ensure!(at > 0 && settings.is_object(), "invalid privacy delta");
        let change = Self {
            user,
            previous: Some(previous),
            fields: Map::from_iter([
                ("privacy_settings".into(), settings),
                ("sync_version".into(), next.into()),
                ("updated_at".into(), at.into()),
            ]),
        };
        change.validate()?;
        Ok(change)
    }
}
