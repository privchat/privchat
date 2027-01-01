mod common;
#[path = "common/recording_authority.rs"]
mod recording;
use anyhow::Result;
#[path = "common/regional_device.rs"]
mod devices;
use devices::{fixture, sample, USER};
use privchat::repository::{hash_refresh_token, RefreshTokenRepository};
use privchat::{auth::DeviceManagerDb, regional};
use recording::{project, Recorder};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};
async fn snapshot(pool: &PgPool) -> Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT to_jsonb(t)::text FROM privchat_refresh_tokens t ORDER BY jti")
            .fetch_all(pool)
            .await?,
    )
}
async fn issue(repo: &RefreshTokenRepository, id: &str, device: &str) -> Result<()> {
    repo.insert(
        id,
        USER,
        device,
        &format!("synthetic-value-{id}"),
        1,
        900,
        100,
    )
    .await
}
#[tokio::test]
async fn refresh_metadata_survives_replay_without_plaintext() -> Result<()> {
    let (_a, src) = fixture("refresh_src").await?;
    let (_b, dst) = fixture("refresh_dst").await?;
    let recorder = Arc::new(Recorder {
        pool: src.clone(),
        log: Mutex::new(vec![]),
    });
    regional::install(recorder.clone())?;
    let sessions = privchat_logic::identity::sessions::Sessions::embedded(Arc::new(src.clone()));
    let devices = DeviceManagerDb::new(sessions.clone());
    let a = sample();
    let b = sample();
    let repo = RefreshTokenRepository::new(sessions);
    assert!(issue(&repo, "a", &a.device_id).await.is_err());
    devices.register_or_update_device(&a).await?;
    devices.register_or_update_device(&b).await?;
    issue(&repo, "a", &a.device_id).await?;
    repo.touch_last_used("a", 200).await?;
    repo.touch_last_used("a", 150).await?;
    assert_eq!(
        repo.find_by_jti("a").await?.unwrap().last_used_at,
        Some(200)
    );
    assert!(repo.touch_last_used("a", 900).await.is_err());
    assert_eq!(repo.revoke_by_jti("a", "test", 300).await?, 1);
    assert_eq!(repo.revoke_by_jti("a", "test", 301).await?, 0);
    assert!(repo.touch_last_used("a", 302).await.is_err());
    issue(&repo, "b", &b.device_id).await?;
    assert_eq!(
        repo.revoke_by_token_hash(&hash_refresh_token("synthetic-value-b"), "test", 305)
            .await?,
        1
    );
    for id in ["c", "d"] {
        issue(&repo, id, &a.device_id).await?;
    }
    issue(&repo, "e", &b.device_id).await?;
    assert_eq!(
        repo.revoke_by_user_device(USER, &a.device_id, "device", 310)
            .await?,
        2
    );
    assert!(!repo.find_by_jti("e").await?.unwrap().is_revoked());
    assert_eq!(repo.revoke_by_user(USER, "all", 320).await?, 1);
    assert_eq!(repo.revoke_by_user(USER, "repeat", 321).await?, 0);
    let bulk = recorder.log.lock().unwrap().len() - 1;
    issue(&repo, "later", &b.device_id).await?;
    devices.logout_session(USER, &b.device_id, 1).await?;
    assert!(repo.touch_last_used("later", 330).await.is_err());
    assert!(issue(&repo, "stale", &b.device_id).await.is_err());
    let journal = recorder.log.lock().unwrap().clone();
    assert!(project(&dst, &journal[2]).await.is_err());
    for entry in &journal[..2] {
        project(&dst, entry).await?;
    }
    assert!(project(&dst, &journal[3]).await.is_err());
    for entry in &journal[2..] {
        assert!(!std::str::from_utf8(entry)?.contains("synthetic-value-"));
        project(&dst, entry).await?;
        project(&dst, entry).await?;
    }
    assert!(project(&dst, &journal[bulk]).await.is_err());
    assert!(project(&dst, &journal[2]).await.is_err());
    assert_eq!(snapshot(&src).await?, snapshot(&dst).await?);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM privchat_refresh_tokens WHERE revoked_at IS NOT NULL"
        )
        .fetch_one(&dst)
        .await?,
        5
    );
    Ok(())
}
