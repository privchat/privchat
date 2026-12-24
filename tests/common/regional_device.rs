use super::common;
use anyhow::Result;
use privchat::auth::{
    generate_device_id,
    models::{Device, DeviceInfo, DeviceType},
    SessionState,
};
use sqlx::PgPool;
pub const USER: u64 = 8834001;
pub async fn fixture(name: &str) -> Result<(common::ScratchDatabase, PgPool)> {
    let db = common::ScratchDatabase::create(name).await.unwrap();
    privchat::migrate::apply_pending(&mut db.connect().await, |_| {}).await?;
    let pool = PgPool::connect(&db.url()).await?;
    sqlx::query("INSERT INTO privchat_users(user_id,username,qr_key) VALUES($1,'session_fixture','fixture')")
        .bind(USER as i64).execute(&pool).await?;
    Ok((db, pool))
}
pub fn sample() -> Device {
    Device {
        device_id: generate_device_id(),
        user_id: USER,
        business_system_id: "test".into(),
        device_info: DeviceInfo {
            app_id: "test".into(),
            device_name: "first".into(),
            device_model: "fixture".into(),
            os_version: "1".into(),
            app_version: "2".into(),
        },
        device_type: DeviceType::Linux,
        token_jti: "not-journaled".into(),
        session_version: 1,
        session_state: SessionState::Active,
        kicked_at: None,
        kicked_reason: None,
        last_active_at: chrono::Utc::now(),
        created_at: chrono::Utc::now(),
        ip_address: "192.0.2.4".into(),
    }
}
