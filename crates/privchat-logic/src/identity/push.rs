//! Durable push preferences and device registrations. Never restore a live
//! connection from a journal entry or use its timestamp for ordering.
use anyhow::{ensure, Result};
use privchat_internal::session_record::push::Stamp;
pub use privchat_internal::session_record::push::{Device, Push};
use serde_json::Value;
use sqlx::{Postgres, Transaction};
pub mod context;
pub mod preference;
pub const PUSH_PREFERENCE_KEY: &str = "notifications.push";

fn push_row(row: sqlx::postgres::PgRow) -> sqlx::Result<Device> {
    use sqlx::Row as _;
    Ok(Device {
        id: row.try_get("id")?,
        platform: row.try_get("platform")?,
        vendor: row.try_get("vendor")?,
        push_token: row.try_get("push_token")?,
        apns_armed: row.try_get("apns_armed")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        locale: row.try_get("locale")?,
        push_sound: row.try_get("push_sound")?,
        push_revision: row.try_get("push_revision")?,
    })
}

async fn load(tx: &mut Transaction<'_, Postgres>, user: i64, key: &str) -> Result<Option<Device>> {
    Ok(sqlx::query("SELECT id,platform,vendor,push_token,apns_armed,created_at,updated_at,locale,push_sound,push_revision
FROM privchat_user_devices WHERE user_id=$1 AND device_id=$2 FOR UPDATE")
.bind(user).bind(key).try_map(push_row).fetch_optional(&mut **tx).await?)
}
pub async fn persist(command: &Push, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    match command {
        Push::Preference {
            user,
            value,
            version,
            updated,
        } => {
            let old:Option<(i64,Value,i64)>=sqlx::query_as("SELECT version,value_json,updated_at FROM privchat_user_settings WHERE user_id=$1 AND setting_key=$2 FOR UPDATE").bind(user).bind(PUSH_PREFERENCE_KEY).fetch_optional(&mut **tx).await?;
            if let Some((v, json, at)) = &old {
                if v == version {
                    ensure!(
                        json == value && at == updated,
                        "conflicting push preference"
                    );
                    return Ok(());
                }
            }
            ensure!(old.map_or(0, |r| r.0) == version - 1, "push preference gap");
            sqlx::query("INSERT INTO privchat_user_settings(user_id,setting_key,value_json,version,updated_at)
VALUES($1,$2,$3,$4,$5) ON CONFLICT(user_id,setting_key) DO UPDATE SET value_json=$3,version=$4,updated_at=$5")
.bind(user).bind(PUSH_PREFERENCE_KEY).bind(value).bind(version).bind(updated).execute(&mut **tx).await?;
        }
        Push::Device {
            user,
            key,
            previous,
            next,
        } => {
            let mut current = load(tx, *user, key).await?;
            // A later socket-state change may already have touched updated_at.
            if let (Some(old), Some(target)) = (&mut current, next) {
                if old.stamp() == target.stamp() {
                    old.updated_at = target.updated_at;
                    ensure!(old == target, "conflicting device registration");
                    return Ok(());
                }
            }
            if current.is_none() && next.is_none() {
                return Ok(());
            }
            ensure!(
                current.as_ref().map(Device::stamp) == *previous,
                "device generation mismatch"
            );
            if let Some(d) = next {
                let changed=sqlx::query("INSERT INTO privchat_user_devices AS p(user_id,device_id,id,platform,vendor,push_token,apns_armed,created_at,updated_at,locale,push_sound,push_revision)
VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)
ON CONFLICT(user_id,device_id) DO UPDATE SET platform=$4,vendor=$5,push_token=$6,apns_armed=$7,updated_at=$9,locale=$10,push_sound=$11,push_revision=$12
WHERE p.id=$3 AND p.push_revision=$12-1")
.bind(user).bind(key).bind(d.id).bind(&d.platform).bind(&d.vendor).bind(&d.push_token).bind(d.apns_armed)
.bind(d.created_at).bind(d.updated_at).bind(&d.locale).bind(d.push_sound).bind(d.push_revision).execute(&mut **tx).await?;
                ensure!(changed.rows_affected() == 1, "push configuration conflict");
            } else {
                sqlx::query("DELETE FROM privchat_user_devices WHERE user_id=$1 AND device_id=$2")
                    .bind(user)
                    .bind(key)
                    .execute(&mut **tx)
                    .await?;
            }
        }
    }
    Ok(())
}

pub struct Pending {
    user: i64,
    device: Option<(String, Option<Stamp>)>,
}
impl Pending {
    pub async fn begin(
        tx: &mut Transaction<'_, Postgres>,
        user: i64,
        key: Option<&str>,
    ) -> Result<Self> {
        let device = if let Some(key) = key {
            let previous = load(tx, user, key).await?.map(|d| d.stamp());
            Some((key.to_owned(), previous))
        } else {
            None
        };
        sqlx::query("SAVEPOINT push_write")
            .execute(&mut **tx)
            .await?;
        Ok(Self { user, device })
    }
    pub async fn prepare(self, tx: &mut Transaction<'_, Postgres>) -> Result<Option<Push>> {
        let user = self.user;
        let command = if let Some((key, previous)) = self.device {
            let next = load(tx, user, &key).await?;
            if next.as_ref().map(Device::stamp) == previous {
                return Ok(None);
            }
            Push::Device {
                user,
                key,
                previous,
                next,
            }
        } else {
            let (value,version,updated)=sqlx::query_as("SELECT value_json,version,updated_at FROM privchat_user_settings WHERE user_id=$1 AND setting_key=$2")
 .bind(user).bind(PUSH_PREFERENCE_KEY).fetch_one(&mut **tx).await?;
            Push::Preference {
                user,
                value,
                version,
                updated,
            }
        };

        sqlx::query("ROLLBACK TO SAVEPOINT push_write")
            .execute(&mut **tx)
            .await?;
        Ok(Some(command))
    }
}
