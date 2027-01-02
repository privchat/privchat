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

pub(crate) async fn load(pool: &PgPool, user: i64) -> Result<Vec<DeviceRow>> {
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
        if let Some(remote) = self.remote() {
            return remote_list(remote, user).await;
        }
        load(self.pool()?, user).await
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

#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum AdminQuery {
    Page(u32, u32),
    Detail([u8; 16]),
}

#[derive(sqlx::FromRow, serde::Serialize, serde::Deserialize)]
pub struct AdminDevice {
    pub device_id: uuid::Uuid,
    pub device_type: String,
    pub device_name: Option<String>,
    pub device_model: Option<String>,
    pub app_version: Option<String>,
    pub last_active_at: Option<i64>,
    pub last_ip: Option<String>,
    pub created_at: i64,
}

type AdminResult = (Vec<AdminDevice>, u32);

impl AdminQuery {
    fn window(self) -> Result<(i64, i64)> {
        match self {
            Self::Page(page, size) => {
                ensure!(page > 0 && (1..=100).contains(&size), "invalid device page");
                Ok((i64::from(page - 1) * i64::from(size), i64::from(size)))
            }
            Self::Detail(id) => {
                ensure!(id != [0; 16], "invalid device id");
                Ok((0, 1))
            }
        }
    }

    pub(crate) async fn load(self, pool: &PgPool) -> Result<AdminResult> {
        let (offset, limit) = self.window()?;
        if let Self::Detail(id) = self {
            let row = sqlx::query_as::<_, AdminDevice>(
                "SELECT /* admin device detail */ device_id,device_type,device_name,device_model,
                 app_version,last_active_at,last_ip,created_at FROM privchat_devices
                 WHERE device_id=$1 ORDER BY last_active_at DESC NULLS LAST,created_at DESC,user_id LIMIT 1",
            )
            .bind(uuid::Uuid::from_bytes(id))
            .fetch_optional(pool)
            .await?;
            let total = u32::from(row.is_some());
            return Ok((row.into_iter().collect(), total));
        }

        let mut tx = pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let count: i64 = sqlx::query_scalar(
            "SELECT /* admin device count */ count(user_id) FROM privchat_devices",
        )
        .fetch_one(&mut *tx)
        .await?;
        let rows = sqlx::query_as::<_, AdminDevice>(
            "SELECT /* admin device page */ device_id,device_type,device_name,device_model,
             app_version,last_active_at,last_ip,created_at FROM privchat_devices
             ORDER BY last_active_at DESC NULLS LAST,created_at DESC,user_id,device_id LIMIT $1 OFFSET $2",
        )
        .bind(limit).bind(offset).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok((rows, count.try_into()?))
    }
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve_admin(pool: &PgPool, request: &[u8]) -> Result<Vec<u8>> {
    let query: AdminQuery = codec().deserialize(request)?;
    Ok(codec().serialize(&(query, query.load(pool).await?))?)
}

#[cfg(feature = "directory-link")]
fn decode_admin(query: AdminQuery, data: &[u8]) -> Result<AdminResult> {
    let (offset, limit) = query.window()?;
    let (echo, (rows, total)): (AdminQuery, AdminResult) = codec().deserialize(data)?;
    ensure!(
        query == echo && rows.len() as i64 == (i64::from(total) - offset).clamp(0, limit),
        "inconsistent device page"
    );
    if let AdminQuery::Detail(id) = query {
        ensure!(
            total <= 1 && rows.iter().all(|row| row.device_id.as_bytes() == &id),
            "unexpected device detail"
        );
    }
    Ok((rows, total))
}

impl Reads<'_> {
    pub async fn admin_devices(&self, query: AdminQuery) -> Result<AdminResult> {
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            return remote_admin(remote, query).await;
        }
        query.load(self.pool()?).await
    }
}

#[cfg(all(test, feature = "directory-link"))]
#[test]
fn admin_device_frames() -> Result<()> {
    let page = AdminQuery::Page(u32::MAX, 100);
    assert_eq!(page.window()?, (429496729400, 100));
    assert_eq!(codec().serialize(&page)?.len(), 12);
    let detail = AdminQuery::Detail([1; 16]);
    assert_eq!(codec().serialize(&detail)?.len(), 20);
    for bad in [
        AdminQuery::Page(0, 1),
        AdminQuery::Page(1, 101),
        AdminQuery::Page(1, 0),
        AdminQuery::Detail([0; 16]),
    ] {
        assert!(bad.window().is_err());
    }
    let mut reply = codec().serialize(&(page, (Vec::<AdminDevice>::new(), 5u32)))?;
    assert_eq!(decode_admin(page, &reply)?.1, 5);
    assert!(decode_admin(AdminQuery::Page(1, 100), &reply).is_err());
    for end in 0..reply.len() {
        assert!(decode_admin(page, &reply[..end]).is_err());
    }
    reply.push(0);
    assert!(decode_admin(page, &reply).is_err());
    let missing = codec().serialize(&(detail, (Vec::<AdminDevice>::new(), 1u32)))?;
    assert!(decode_admin(detail, &missing).is_err());
    Ok(())
}

#[cfg(feature = "directory-link")]
pub(crate) async fn remote_list(remote: &privchat_internal::directory_link::moderation::Remote<'_>, user: i64) -> Result<Vec<DeviceRow>> {
    ensure!(user > 0, "invalid device owner");
    decode(user, &remote.device_list(user).await?)
}

#[cfg(feature = "directory-link")]
pub(crate) async fn remote_admin(remote: &privchat_internal::directory_link::moderation::Remote<'_>, query: AdminQuery) -> Result<AdminResult> {
    query.window()?;
    let data = remote.admin_devices(&codec().serialize(&query)?).await?;
    decode_admin(query, &data)
}
