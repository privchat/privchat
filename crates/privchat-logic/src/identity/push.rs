//! Durable push preferences and device registrations. Never restore a live
//! connection from a journal entry or use its timestamp for ordering.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{Postgres, Transaction};
pub const PUSH_PREFERENCE_KEY: &str = "notifications.push";
use chrono::NaiveDateTime;

#[derive(Serialize, Deserialize, PartialEq, sqlx::FromRow)]
pub struct Device {
    id: i64,
    platform: String,
    vendor: String,
    push_token: Option<String>,
    apns_armed: Option<bool>,
    created_at: NaiveDateTime,
    updated_at: NaiveDateTime,
    locale: Option<String>,
    push_sound: bool,
    push_revision: i64,
}
type Stamp = (i64, i64);
impl Device {
    fn stamp(&self) -> Stamp {
        (self.id, self.push_revision)
    }
    async fn load(
        tx: &mut Transaction<'_, Postgres>,
        user: i64,
        key: &str,
    ) -> Result<Option<Self>> {
        Ok(sqlx::query_as("SELECT id,platform,vendor,push_token,apns_armed,created_at,updated_at,locale,push_sound,push_revision
 FROM privchat_user_devices WHERE user_id=$1 AND device_id=$2 FOR UPDATE")
 .bind(user).bind(key).fetch_optional(&mut **tx).await?)
    }
}
#[derive(Serialize, Deserialize)]
pub enum Push {
    Preference {
        user: i64,
        value: Value,
        version: i64,
        updated: i64,
    },
    Device {
        user: i64,
        key: String,
        previous: Option<Stamp>,
        next: Option<Device>,
    },
}
impl Push {
    pub fn user(&self) -> i64 {
        match self {
            Self::Device { user, .. } | Self::Preference { user, .. } => *user,
        }
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(self.user() > 0, "invalid push owner");
        match self {
            Self::Preference {
                version,
                value,
                updated,
                ..
            } => ensure!(
                *version > 0 && *updated > 0 && value.is_object(),
                "invalid push preference"
            ),
            Self::Device {
                key,
                previous,
                next,
                ..
            } => {
                ensure!(
                    !key.is_empty()
                        && key.chars().count() <= 128
                        && previous.is_none_or(|(id, v)| id > 0 && v > 0),
                    "invalid device key"
                );
                match (previous, next) {
                    (Some(_), None) => (),
                    (None, Some(d)) if d.id > 0 && d.push_revision == 1 => (),
                    (Some((id, v)), Some(d))
                        if d.id == *id && v.checked_add(1) == Some(d.push_revision) =>
                    {
                        ()
                    }
                    _ => anyhow::bail!("invalid device revision"),
                }
            }
        }
        Ok(())
    }
    pub async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        match self {
            Self::Preference {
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
            Self::Device {
                user,
                key,
                previous,
                next,
            } => {
                let mut current = Device::load(tx, *user, key).await?;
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
                    sqlx::query(
                        "DELETE FROM privchat_user_devices WHERE user_id=$1 AND device_id=$2",
                    )
                    .bind(user)
                    .bind(key)
                    .execute(&mut **tx)
                    .await?;
                }
            }
        }
        Ok(())
    }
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
            let previous = Device::load(tx, user, key).await?.map(|d| d.stamp());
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
            let next = Device::load(tx, user, &key).await?;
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
