//! Exercise session recovery independently of live credentials.
mod common;
#[path = "common/recording_authority.rs"]
mod recording;
use anyhow::Result;
#[path = "common/regional_device.rs"]
mod devices;
use devices::{fixture, sample, USER};
use privchat::{auth::DeviceManagerDb, regional};
use recording::{project, Recorder};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};

async fn rows(pool: &PgPool) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT (to_jsonb(d)-'updated_at'-'last_active_at'-'last_ip')::text
        FROM privchat_devices d ORDER BY device_id",
    )
    .fetch_all(pool)
    .await?)
}
#[tokio::test]
async fn replay_revocation_relogin_and_bulk_fences() -> Result<()> {
    let (_a, source) = fixture("device_source").await?;
    let (_b, restore) = fixture("device_restore").await?;
    let recorder = Arc::new(Recorder {
        pool: source.clone(),
        log: Mutex::new(vec![]),
    });
    regional::install(recorder.clone())?;
    let repo = DeviceManagerDb::new(privchat_logic::identity::sessions::Sessions::embedded(Arc::new(source.clone())));
    let mut a = sample();
    let b = sample();
    assert_eq!(repo.register_or_update_device(&a).await?, (true, 1));
    assert_eq!(repo.register_or_update_device(&b).await?, (true, 1));
    assert_eq!(
        repo.kick_other_devices(USER, &a.device_id, "test")
            .await?
            .len(),
        1
    );
    repo.reactivate_device(USER, &b.device_id).await?;
    assert_eq!(
        repo.increment_session_version(USER, &b.device_id, "logout")
            .await?,
        3
    );
    repo.kick_device(USER, &a.device_id, Some(&b.device_id), "test")
        .await?;
    a.device_info.device_name = "second".into();
    assert_eq!(repo.register_or_update_device(&a).await?, (false, 3));
    repo.logout_session(USER, &a.device_id, 1).await?;
    assert!(repo.logout_session(USER, &a.device_id, 4).await.is_err());
    assert_eq!(repo.bump_user_sessions(USER).await?, 2);
    assert_eq!(repo.revoke_all_devices(USER, "test").await?, 2);
    assert_eq!(repo.revoke_all_devices(USER, "repeat").await?, 0);
    let log = recorder.log.lock().unwrap().clone();
    assert_eq!(log.len(), 9);
    assert!(project(&restore, &log[8]).await.is_err());
    for (index, data) in log.iter().enumerate() {
        if index == 8 {
            // Diverge only the second row. Replay must not leave the first
            // device revoked when it fails on the second dependency.
            let sql="UPDATE privchat_devices SET session_version=$1 WHERE device_id=(SELECT device_id FROM privchat_devices ORDER BY device_id DESC LIMIT 1)";
            sqlx::query(sql).bind(15_i64).execute(&restore).await?;
            let prior = rows(&restore).await?;
            assert!(project(&restore, data).await.is_err());
            assert_eq!(rows(&restore).await?, prior);
            sqlx::query(sql).bind(4_i64).execute(&restore).await?;
        }
        let raw = std::str::from_utf8(data)?;
        assert!(!raw.contains(&a.ip_address) && !raw.contains(&a.token_jti));
        project(&restore, data).await?;
        project(&restore, data).await?;
    }
    let expected = rows(&source).await?;
    assert_eq!(rows(&restore).await?, expected);
    assert!(project(&restore, &log[6]).await.is_err());
    assert_eq!(rows(&restore).await?, expected);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM privchat_devices
        WHERE session_version=5 AND session_state=3 AND last_ip IS NULL"
        )
        .fetch_one(&restore)
        .await?,
        2
    );
    assert_eq!(repo.register_or_update_device(&a).await?, (false, 6));
    repo.logout_session(USER, &a.device_id, 6).await?;
    repo.logout_session(USER, &a.device_id, 6).await?;
    let log = recorder.log.lock().unwrap().clone();
    assert_eq!(log.len(), 11);
    for data in &log[9..] {
        project(&restore, data).await?;
    }
    assert_eq!(rows(&restore).await?, rows(&source).await?);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT session_version FROM privchat_devices WHERE kicked_reason='user_logout'"
        )
        .fetch_one(&restore)
        .await?,
        7
    );
    Ok(())
}
