//! Exercise replay into a separately migrated store without exposing account contents.
mod common;
#[path = "common/recording_authority.rs"]
mod recording;
use anyhow::Result;
use privchat::{model::user::User, regional, repository::UserRepository};
use recording::{project, Recorder};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};

async fn fixture(name: &str) -> Result<(common::ScratchDatabase, PgPool)> {
    let db = common::ScratchDatabase::create(name).await.unwrap();
    privchat::migrate::apply_pending(&mut db.connect().await, |_| {}).await?;
    let pool = PgPool::connect(&db.url()).await?;
    Ok((db, pool))
}
async fn rows(pool: &PgPool) -> Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT to_jsonb(u)::text FROM privchat_users u ORDER BY user_id")
            .fetch_all(pool)
            .await?,
    )
}
#[tokio::test]
async fn ordered_creation_update_reuse_and_disable() -> Result<()> {
    let (_src, source) = fixture("account_source").await?;
    let (_dst, restore) = fixture("account_restore").await?;
    let recorder = Arc::new(Recorder {
        pool: source.clone(),
        log: Mutex::new(vec![]),
    });
    regional::install(recorder.clone())?;
    let repo = UserRepository::new(Arc::new(source.clone()));
    let mut user = User::new(0, "account_alpha".into());
    user.password_hash = Some("fixture-verifier".into());
    let first = repo.create(&user).await?;
    assert!(repo.create(&user).await.is_err());
    repo.patch_account(first.id, privchat::service::UpdateUserAdminParams {
        username: Some("account_beta".into()),
        display_name: Some("Updated".into()),
        ..Default::default()
    }).await?;
    let other = repo.create(&user).await?;
    assert_ne!(first.id, other.id);
    repo.update_last_login(first.id, 123).await?;
    repo.delete(other.id).await?;
    let mut fixed = User::new(12345, "account_fixed".into());
    fixed.email = Some("fixed@example.invalid".into());
    repo.create_with_id(&fixed).await?;
    let mut duplicate = User::new(12345, "ACCOUNT_BETA".into());
    assert!(matches!(
        repo.create_with_id(&duplicate).await,
        Err(privchat::error::DatabaseError::DuplicateEntry(reason))
            if reason == "User with id 12345 already exists"
    ));
    duplicate.id += 1;
    duplicate.email = Some("FIXED@example.invalid".into());
    duplicate.username = Some("ACCOUNT_FIXED".into());
    assert!(matches!(
        repo.create_with_id(&duplicate).await,
        Err(privchat::error::DatabaseError::DuplicateEntry(reason))
            if reason == "Username already exists"
    ));
    duplicate.username = None;
    assert!(matches!(
        repo.create(&duplicate).await,
        Err(privchat::error::DatabaseError::DuplicateEntry(reason))
            if reason == "Email already exists"
    ));
    let log = recorder.log.lock().unwrap().clone();
    assert_eq!(log.len(), 6);
    for i in [1, 3, 4] {
        let entry: serde_json::Value = serde_json::from_slice(&log[i])?;
        assert!(entry["Account"]["fields"].get("password_hash").is_none());
    }
    assert!(project(&restore, &log[1]).await.is_err());
    for entry in &log {
        project(&restore, entry).await?;
        project(&restore, entry).await?;
    }
    assert!(project(&restore, &log[1]).await.is_err());
    assert!(rows(&source).await? == rows(&restore).await?);
    assert_eq!(
        sqlx::query_scalar::<_, i16>("SELECT status FROM privchat_users WHERE user_id=$1")
            .bind(other.id as i64)
            .fetch_one(&restore)
            .await?,
        2
    );
    for table in [
        "privchat_raft_cursor",
        "privchat_raft_routes",
        "privchat_raft_retired",
    ] {
        sqlx::query(&format!("CREATE TABLE {table}(slot int)"))
            .execute(&restore)
            .await?;
        assert!(privchat_logic::privacy_backfill::backfill_from_entries(
            &restore,
            vec![],
            false
        )
        .await
        .is_err());
        privchat_logic::privacy_backfill::backfill_from_entries(&restore, vec![], true).await?;
        sqlx::query(&format!("DROP TABLE {table}"))
            .execute(&restore)
            .await?;
    }
    Ok(())
}
