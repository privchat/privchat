//! Separate process because installing the test authority is irreversible.
//! The Raft transport is exercised by gate_msg_e2e, here we compare two PG projections.
mod common;
use anyhow::Result;
use privchat::{regional, service::assistant_direct};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};

#[path = "common/recording_authority.rs"]
mod recording;
use recording::{project, Recorder};
async fn fixture(name: &str) -> Result<(common::ScratchDatabase, PgPool)> {
    let db = common::ScratchDatabase::create(name).await.unwrap();
    privchat::migrate::apply_pending(&mut db.connect().await, |_| {}).await?;
    let pool = PgPool::connect(&db.url()).await?;
    for (user, kind) in [(71001i64, 0i16), (71002, 3), (71003, 0), (71004, 3)] {
        sqlx::query("INSERT INTO privchat_users(user_id,user_type,status,username,qr_key) VALUES($1,$2,0,$3,$4)").bind(user).bind(kind).bind(format!("regional_{user}")).bind(format!("qr_{user}")).execute(&pool).await?;
    }
    for sql in [
 "INSERT INTO privchat_blacklist(user_id,blocked_user_id,created_at) VALUES(71001,71002,100),(71002,71001,101)",
 "INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id,direct_user2_id,created_at,updated_at) VALUES(980,0,71001,71004,100,100)",
 "INSERT INTO privchat_user_channels(user_id,channel_id,is_hidden,updated_at) VALUES(71001,980,true,100)"
 ]{sqlx::query(sql).execute(&pool).await?;}
    Ok((db, pool))
}
async fn rows(pool: &PgPool) -> Result<Vec<String>> {
    let mut all = vec![];
    for table in [
        "privchat_channels",
        "privchat_user_channels",
        "privchat_friendships",
        "privchat_blacklist",
    ] {
        let query = format!("SELECT to_jsonb(t)::text FROM {table} t ORDER BY 1");
        all.extend(
            sqlx::query_scalar::<_, String>(&query)
                .fetch_all(pool)
                .await?,
        );
    }
    Ok(all)
}
#[tokio::test]
async fn replay_assistant_creation_and_legacy_repair() -> Result<()> {
    let (_source, source) = fixture("source").await?;
    let (_restore, restore) = fixture("restore").await?;
    let recorder = Arc::new(Recorder {
        pool: source.clone(),
        log: Mutex::new(vec![]),
    });
    regional::install(recorder.clone())?;
    let (a, b) = tokio::join!(
        assistant_direct::ensure(&source, 71001, 71002),
        assistant_direct::ensure(&source, 71001, 71002)
    );
    let (a, b) = (a?, b?);
    assert_eq!(a.0, b.0);
    assert_ne!(a.1, b.1);
    assert!(assistant_direct::ensure(&source, 71003, 71002)
        .await
        .is_err());
    assert_eq!(
        assistant_direct::ensure(&source, 71001, 71004).await?,
        (980, false)
    );
    let logs = recorder.log.lock().unwrap().clone();
    assert_eq!(logs.len(), 2);
    for entry in logs {
        project(&restore, &entry).await?;
        project(&restore, &entry).await?;
    }
    assert_eq!(rows(&source).await?, rows(&restore).await?);
    assert_eq!(rows(&restore).await?.len(), 10);
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT is_hidden FROM privchat_user_channels WHERE user_id=71001 AND channel_id=980"
        )
        .fetch_one(&restore)
        .await?
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM privchat_blacklist")
            .fetch_one(&restore)
            .await?,
        0
    );
    assert_eq!(
        assistant_direct::owner_channel(&restore, 71001, 71002).await?,
        Some(a.0)
    );
    let mut tx = restore.begin().await?;
    assert!(
        assistant_direct::guard_relationship_removal(&mut tx, 71001, 71002)
            .await
            .is_err()
    );
    tx.rollback().await?;
    Ok(())
}
