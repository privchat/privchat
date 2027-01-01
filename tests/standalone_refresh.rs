//! Exercise standalone Logic without installing a process-wide Raft authority.
mod common;
#[path = "common/regional_device.rs"]
mod devices;

use anyhow::Result;
use devices::{fixture, sample, USER};
use privchat::{auth::DeviceManagerDb, repository::RefreshTokenRepository};
use privchat_logic::identity::sessions::Sessions;
use std::sync::Arc;

#[tokio::test]
async fn concurrent_usage_and_revocation_keep_the_device_fence() -> Result<()> {
    let (_db, pool) = fixture("standalone_refresh").await?;
    let sessions = Sessions::embedded(Arc::new(pool));
    let devices = DeviceManagerDb::new(sessions.clone());
    let tokens = RefreshTokenRepository::new(sessions);
    let device = sample();
    let id = &device.device_id;
    assert!(tokens
        .insert("missing", USER, id, "a", 1, 900, 100)
        .await
        .is_err());
    devices.register_or_update_device(&device).await?;
    tokens.insert("first", USER, id, "b", 1, 900, 100).await?;
    tokens.insert("second", USER, id, "c", 1, 900, 100).await?;
    let (a, b) = tokio::join!(
        tokens.touch_last_used("first", 200),
        tokens.touch_last_used("first", 150)
    );
    a?;
    b?;
    assert_eq!(
        tokens.find_by_jti("first").await?.unwrap().last_used_at,
        Some(200)
    );
    let (a, b) = tokio::join!(
        tokens.revoke_by_jti("first", "a", 310),
        tokens.revoke_by_jti("first", "b", 320)
    );
    assert_eq!(a? + b?, 1);
    assert!(tokens.touch_last_used("first", 330).await.is_err());
    assert!(tokens.touch_last_used("second", 900).await.is_err());
    devices.logout_session(USER, id, 1).await?;
    assert!(tokens.touch_last_used("second", 350).await.is_err());
    assert!(tokens
        .insert("stale", USER, id, "d", 1, 900, 400)
        .await
        .is_err());
    assert_eq!(
        tokens
            .revoke_by_user_device(USER, id, "device", 410)
            .await?,
        1
    );
    assert_eq!(tokens.revoke_by_user(USER, "all", 420).await?, 0);
    Ok(())
}
