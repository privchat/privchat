//! Durable device identity and session fences. Activity timestamps and client IP
//! are observations, never inputs to replay or reasons to reject a projection.

pub mod command;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Serialize, Deserialize, PartialEq, sqlx::FromRow)]
struct Row {
    device_id: Uuid,
    device_type: String,
    device_name: Option<String>,
    device_model: Option<String>,
    os_version: Option<String>,
    app_version: Option<String>,
    created_at: i64,
    session_version: i64,
    session_state: i16,
    kicked_at: Option<i64>,
    kicked_by_device_id: Option<Uuid>,
    kicked_reason: Option<String>,
}

type Rows = BTreeMap<Uuid, Row>;
async fn read(tx: &mut Transaction<'_, Postgres>, user: i64) -> Result<Rows> {
    let rows=sqlx::query_as::<_,Row>("SELECT device_id,device_type,device_name,device_model,
        os_version,app_version,created_at,session_version,session_state,kicked_at,kicked_by_device_id,kicked_reason
        FROM privchat_devices WHERE user_id=$1 ORDER BY device_id FOR UPDATE")
        .bind(user).fetch_all(&mut **tx).await?;
    Ok(rows.into_iter().map(|r| (r.device_id, r)).collect())
}

#[derive(Serialize, Deserialize)]
pub struct DeviceChange {
    user: i64,
    changes: Vec<(Option<(i64, i16)>, Row)>,
}
impl DeviceChange {
    pub fn user(&self) -> i64 {
        self.user
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.user > 0 && !self.changes.is_empty(),
            "missing device change"
        );
        let mut last = None;
        for (prior, row) in &self.changes {
            ensure!(
                last.is_none_or(|id| id < row.device_id),
                "unordered device change"
            );
            last = Some(row.device_id);
            ensure!(
                super::session_state::SessionState::try_from(row.session_state).is_ok(),
                "invalid device state"
            );
            match prior {
                None => ensure!(
                    row.session_version == 1 && row.session_state == 0,
                    "invalid initial session"
                ),
                Some((v, state)) => ensure!(
                    *v > 0
                        && super::session_state::SessionState::try_from(*state).is_ok()
                        && (v.checked_add(1) == Some(row.session_version)
                            || (*v == row.session_version && row.session_state == 0)),
                    "invalid device version transition"
                ),
            }
        }
        Ok(())
    }
    pub async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        let rows = read(tx, self.user).await?;
        for (prior, row) in &self.changes {
            let current = rows.get(&row.device_id);
            if current == Some(row) {
                continue;
            }
            ensure!(
                current.map(|r| (r.session_version, r.session_state)) == *prior,
                "device session dependency mismatch"
            );
            sqlx::query("INSERT INTO privchat_devices(user_id,device_id,device_type,device_name,device_model,
                os_version,app_version,created_at,session_version,session_state,kicked_at,kicked_by_device_id,kicked_reason)
                VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
                ON CONFLICT(user_id,device_id) DO UPDATE SET
                    device_type=excluded.device_type,device_name=excluded.device_name,device_model=excluded.device_model,os_version=excluded.os_version,
                    app_version=excluded.app_version,session_version=excluded.session_version,session_state=excluded.session_state,
                    kicked_at=excluded.kicked_at,kicked_by_device_id=excluded.kicked_by_device_id,kicked_reason=excluded.kicked_reason")
                .bind(self.user).bind(row.device_id).bind(&row.device_type).bind(&row.device_name).bind(&row.device_model)
                .bind(&row.os_version).bind(&row.app_version).bind(row.created_at).bind(row.session_version).bind(row.session_state)
                .bind(row.kicked_at).bind(row.kicked_by_device_id).bind(&row.kicked_reason).execute(&mut **tx).await?;
        }
        Ok(())
    }
}

pub struct Pending {
    user: i64,
    before: Rows,
}
impl Pending {
    pub async fn begin(tx: &mut Transaction<'_, Postgres>, user: i64) -> Result<Self> {
        Ok(Self {
            user,
            before: read(tx, user).await?,
        })
    }
    pub async fn prepare(
        mut self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> Result<Option<DeviceChange>> {
        let after = read(tx, self.user).await?;
        let mut changes = Vec::new();
        for (id, row) in after {
            let prev = self.before.remove(&id);
            if prev.as_ref() != Some(&row) {
                changes.push((prev.map(|r| (r.session_version, r.session_state)), row));
            }
        }

        ensure!(self.before.is_empty(), "unexpected device deletion");
        Ok((!changes.is_empty()).then_some(DeviceChange {
            user: self.user,
            changes,
        }))
    }
}

/// Read only the device session fence. Missing is distinct from an
/// unavailable database or an invalid version.
pub async fn session(
    pool: &sqlx::PgPool,
    user: i64,
    device: Uuid,
) -> Result<Option<(i64, i16)>> {
    ensure!(user > 0 && !device.is_nil(), "invalid device identity");
    let row: Option<(i64, i16)> = sqlx::query_as(
        "SELECT /* device session fence */ session_version,session_state
         FROM privchat_devices WHERE user_id=$1 AND device_id=$2",
    )
    .bind(user)
    .bind(device)
    .fetch_optional(pool)
    .await?;
    ensure!(row.is_none_or(|(v, _)| v > 0), "invalid session version");
    Ok(row)
}
