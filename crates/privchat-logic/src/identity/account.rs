//! All accounts share one logical partition so release and reuse of a unique
//! username, phone, email or QR key replay in their original order.
pub mod admin;
pub mod read;
pub mod profile;
pub mod credential;
use anyhow::{ensure, Result};
use privchat_internal::identity_record::{self as record, version, Row};
use serde::{Deserialize, Serialize};
#[cfg(feature = "directory-link")]
use serde_json::Map;
use serde_json::Value;
use sqlx::{Postgres, Transaction};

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
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub struct Account(record::Account);

impl std::ops::Deref for Account {
    type Target = record::Account;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Account {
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
        Ok(Some(Account(record::Account {
            user,
            previous,
            fields,
        })))
    }
}

#[cfg(feature = "directory-link")]
impl Account {
    /// Construct only the three columns owned by a QR rotation.
    pub fn qr_change(user: i64, previous: i64, next: i64, at: i64, key: String) -> Result<Self> {
        ensure!(
            at > 0 && previous > 0 && next > previous && crate::channel::user_qr::valid_key(&key),
            "invalid QR delta"
        );
        let change = Self(record::Account {
            user,
            previous: Some(previous),
            fields: Map::from_iter([
                ("qr_key".into(), key.into()),
                ("sync_version".into(), next.into()),
                ("updated_at".into(), at.into()),
            ]),
        });
        change.validate()?;
        Ok(change)
    }

    /// Construct only the three columns owned by a privacy patch.
    pub(crate) fn privacy_change(
        user: i64,
        previous: i64,
        next: i64,
        at: i64,
        settings: Value,
    ) -> Result<Self> {
        ensure!(at > 0 && settings.is_object(), "invalid privacy delta");
        let change = Self(record::Account {
            user,
            previous: Some(previous),
            fields: Map::from_iter([
                ("privacy_settings".into(), settings),
                ("sync_version".into(), next.into()),
                ("updated_at".into(), at.into()),
            ]),
        });
        change.validate()?;
        Ok(change)
    }
}
