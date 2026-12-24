mod common;
#[path = "common/recording_authority.rs"]
mod recording;
use anyhow::Result;
use privchat::{regional, repository::user_device_repo::UserDeviceRepository};
use recording::{project, Recorder};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};

async fn fixture(name: &str) -> Result<(common::ScratchDatabase, PgPool)> {
    let db = common::ScratchDatabase::create(name).await.unwrap();
    privchat::migrate::apply_pending(&mut db.connect().await, |_| {}).await?;
    let pool = PgPool::connect(&db.url()).await?;
    sqlx::query(
        "INSERT INTO privchat_users(user_id,username,qr_key) VALUES(70123,'notify','notify')",
    )
    .execute(&pool)
    .await?;
    Ok((db, pool))
}
async fn state(pool: &PgPool) -> Result<String> {
    Ok(sqlx::query_scalar(
        "SELECT (to_jsonb(d)-'connected')::text FROM privchat_user_devices d WHERE user_id=70123",
    )
    .fetch_one(pool)
    .await?)
}
#[tokio::test]
async fn push_replay_preserves_device_generation_and_does_not_reconnect() -> Result<()> {
    let (_src, source) = fixture("push_src").await?;
    let (_dst, restore) = fixture("push_dst").await?;
    let recorder = Arc::new(Recorder {
        pool: source.clone(),
        log: Mutex::new(vec![]),
    });
    regional::install(recorder.clone())?;
    let repo = UserDeviceRepository::new(source.clone());
    let (one, two) = tokio::join!(
        repo.merge_push_preference(70123, Some(false), None),
        repo.merge_push_preference(70123, None, Some(true))
    );
    one?;
    two?;
    repo.register_or_update_device(70123, "phone", "ios", "apns", "fixture-a")
        .await?;
    repo.update_device_connected(70123, "phone", true).await?;
    repo.update_device_push_state(
        70123,
        "phone",
        true,
        Some("fixture-b"),
        Some("apns"),
        Some("zh"),
        Some(false),
    )
    .await?;
    repo.invalidate_push_token(70123, "phone", "fixture-a")
        .await?;
    let log = recorder.log.lock().unwrap().clone();
    assert_eq!(log.len(), 4);
    assert!(project(&restore, &log[1]).await.is_err());
    assert!(project(&restore, &log[3]).await.is_err());
    for bytes in log {
        project(&restore, &bytes).await?;
        project(&restore, &bytes).await?;
    }
    let settings = UserDeviceRepository::new(restore.clone())
        .get_push_preference(70123)
        .await?;
    assert!(settings.global_mute && !settings.show_preview);
    assert!(state(&source).await? == state(&restore).await?);
    assert!(sqlx::query_scalar::<_,bool>("SELECT push_token='fixture-b' AND NOT connected AND NOT push_sound AND apns_armed FROM privchat_user_devices WHERE user_id=70123").fetch_one(&restore).await?);
    repo.invalidate_push_token(70123, "phone", "fixture-b")
        .await?;
    repo.unregister_device(70123, "phone").await?;
    repo.register_or_update_device(70123, "phone", "ios", "apns", "fixture-c")
        .await?;
    let log = recorder.log.lock().unwrap().clone();
    assert_eq!(log.len(), 7);
    for bytes in &log[4..] {
        project(&restore, bytes).await?;
        project(&restore, bytes).await?;
    }
    assert!(project(&restore, &log[5]).await.is_err());
    assert!(state(&source).await? == state(&restore).await?);
    Ok(())
}
