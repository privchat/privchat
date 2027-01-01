//! Durable device identity and session fences. Activity timestamps and client IP
//! are observations, never inputs to replay or reasons to reject a projection.

pub mod command;
use anyhow::{ensure, Result};
pub use privchat_internal::session_record::device::DeviceChange;
use privchat_internal::session_record::device::Row;
use sqlx::{Postgres, Transaction};
use std::collections::BTreeMap;
use uuid::Uuid;

fn device_row(row: sqlx::postgres::PgRow) -> sqlx::Result<Row> {
    use sqlx::Row as _;
    Ok(Row {
        device_id: row.try_get("device_id")?,
        device_type: row.try_get("device_type")?,
        device_name: row.try_get("device_name")?,
        device_model: row.try_get("device_model")?,
        os_version: row.try_get("os_version")?,
        app_version: row.try_get("app_version")?,
        created_at: row.try_get("created_at")?,
        session_version: row.try_get("session_version")?,
        session_state: row.try_get("session_state")?,
        kicked_at: row.try_get("kicked_at")?,
        kicked_by_device_id: row.try_get("kicked_by_device_id")?,
        kicked_reason: row.try_get("kicked_reason")?,
    })
}

type Rows = BTreeMap<Uuid, Row>;
async fn read(tx: &mut Transaction<'_, Postgres>, user: i64) -> Result<Rows> {
    let rows=sqlx::query("SELECT device_id,device_type,device_name,device_model,
        os_version,app_version,created_at,session_version,session_state,kicked_at,kicked_by_device_id,kicked_reason
        FROM privchat_devices WHERE user_id=$1 ORDER BY device_id FOR UPDATE")
        .bind(user).try_map(device_row).fetch_all(&mut **tx).await?;
    Ok(rows.into_iter().map(|r| (r.device_id, r)).collect())
}

pub async fn persist(command: &DeviceChange, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    let rows = read(tx, command.user).await?;
    for (prior, row) in &command.changes {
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
            .bind(command.user).bind(row.device_id).bind(&row.device_type).bind(&row.device_name).bind(&row.device_model)
            .bind(&row.os_version).bind(&row.app_version).bind(row.created_at).bind(row.session_version).bind(row.session_state)
            .bind(row.kicked_at).bind(row.kicked_by_device_id).bind(&row.kicked_reason).execute(&mut **tx).await?;
    }
    Ok(())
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
pub async fn session(pool: &sqlx::PgPool, user: i64, device: Uuid) -> Result<Option<(i64, i16)>> {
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

#[test]
fn archived_states_match_session_states() {
    for state in i16::MIN..=i16::MAX {
        assert_eq!(
            privchat_internal::session_record::device::valid_state(state),
            super::session_state::SessionState::try_from(state).is_ok()
        );
    }
}
