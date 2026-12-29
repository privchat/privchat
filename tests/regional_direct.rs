//! A reverse-direction retry must reuse the committed channel, even after replay.
mod common;
#[path = "common/recording_authority.rs"]
mod recording;

use anyhow::Result;
use privchat::{
    regional,
    repository::{ChannelRepository, PgChannelRepository},
};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};

async fn fixture(name: &str) -> Result<(common::ScratchDatabase, PgPool)> {
    let db = common::ScratchDatabase::create(name).await.unwrap();
    privchat::migrate::apply_pending(&mut db.connect().await, |_| {}).await?;
    let pool = PgPool::connect(&db.url()).await?;
    sqlx::query("INSERT INTO privchat_users(user_id,username,qr_key) VALUES(41,'one','one'),(42,'two','two')")
        .execute(&pool).await?;
    Ok((db, pool))
}

#[tokio::test]
async fn opposite_senders_share_one_replayable_channel() -> Result<()> {
    let (_src, source) = fixture("direct_src").await?;
    let (_dst, restore) = fixture("direct_dst").await?;
    let recorder = Arc::new(recording::Recorder {
        pool: source.clone(),
        log: Mutex::new(vec![]),
    });
    regional::install(recorder.clone())?;
    let repo = PgChannelRepository::new(Arc::new(source.clone()));
    let (left, right) = tokio::join!(
        repo.create_or_get_direct_channel(41, 42, None, None),
        repo.create_or_get_direct_channel(42, 41, None, None)
    );
    let ((left, a), (right, b)) = (left?, right?);
    assert_eq!(left.id, right.id);
    assert_ne!(a, b);
    let log = recorder.log.lock().unwrap().clone();
    assert_eq!(log.len(), 1);
    recording::project(&restore, &log[0]).await?;
    let restored = PgChannelRepository::new(Arc::new(restore.clone()));
    let (retry, created) = restored
        .create_or_get_direct_channel(42, 41, None, None)
        .await?;
    assert!(!created);
    assert_eq!(retry.id, left.id);
    assert_eq!(recorder.log.lock().unwrap().len(), 1);
    for pool in [&source, &restore] {
        let rows: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM privchat_channels),
          (SELECT count(*) FROM privchat_channel_participants WHERE channel_id=$1),
          (SELECT count(*) FROM privchat_user_channels WHERE channel_id=$1)",
        )
        .bind(i64::try_from(left.id)?)
        .fetch_one(pool)
        .await?;
        assert_eq!(rows, (1, 2, 2));
    }
    Ok(())
}
