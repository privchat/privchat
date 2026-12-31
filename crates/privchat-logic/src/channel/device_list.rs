//! Authenticated owner device observations. Presence stays local to Msg.
use super::entities::Reads;
use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use sqlx::PgPool;

#[derive(PartialEq, sqlx::FromRow, serde::Serialize, serde::Deserialize)]
pub struct DeviceRow {
    pub device_id: uuid::Uuid,
    pub device_type: String,
    pub device_name: Option<String>,
    pub device_model: Option<String>,
    pub os_version: Option<String>,
    pub app_id: String,
    pub app_version: Option<String>,
    pub session_version: i64,
    pub session_state: i16,
    pub last_active_at: Option<i64>,
    pub last_ip: Option<String>,
    pub created_at: i64,
}

async fn load(pool: &PgPool, user: i64) -> Result<Vec<DeviceRow>> {
    ensure!(user > 0, "invalid device owner");
    // Baseline stores app_id on login events, not the device. A device UUID
    // can be shared across accounts. Never infer the app from another user.
    Ok(sqlx::query_as::<_, DeviceRow>(
        "SELECT /* owner device list */ d.device_id,d.device_type,d.device_name,
          d.device_model,d.os_version,COALESCE((
            SELECT l.app_id FROM privchat_login_logs l
            WHERE l.user_id=d.user_id AND l.device_id=d.device_id AND l.status IN (0,1)
            ORDER BY l.token_first_used_at DESC,l.log_id DESC LIMIT 1
          ),'') AS app_id,d.app_version,d.session_version,d.session_state,
          d.last_active_at,d.last_ip,d.created_at
         FROM privchat_devices d WHERE d.user_id=$1
         ORDER BY d.last_active_at DESC NULLS LAST,d.created_at DESC,d.device_id",
    )
    .bind(user)
    .fetch_all(pool)
    .await?)
}

#[cfg(feature = "directory-link")]
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(1024 * 1024)
        .reject_trailing_bytes()
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, user: i64) -> Result<Vec<u8>> {
    Ok(codec().serialize(&(user, load(pool, user).await?))?)
}

#[cfg(feature = "directory-link")]
fn decode(user: i64, data: &[u8]) -> Result<Vec<DeviceRow>> {
    ensure!(data.len() <= 1024 * 1024, "oversized device list");
    let (owner, rows): (i64, Vec<DeviceRow>) = codec().deserialize(data)?;
    ensure!(owner == user, "device owner mismatch");
    Ok(rows)
}

impl Reads<'_> {
    pub async fn device_list(&self, user: i64) -> Result<Vec<DeviceRow>> {
        ensure!(user > 0, "invalid device owner");
        #[cfg(feature = "directory-link")]
        if let Some(remote) = &self.remote {
            return decode(user, &remote.device_list(user).await?);
        }
        load(self.pool, user).await
    }
}

#[cfg(all(test, feature = "directory-link"))]
#[test]
fn device_list_checks_owner_and_frame() -> Result<()> {
    let mut data = codec().serialize(&(9_i64, Vec::<DeviceRow>::new()))?;
    assert!(decode(9, &data)?.is_empty());
    assert!(decode(8, &data).is_err());
    assert!(decode(9, &data[..data.len() - 1]).is_err());
    data.push(0);
    assert!(decode(9, &data).is_err());
    Ok(())
}
