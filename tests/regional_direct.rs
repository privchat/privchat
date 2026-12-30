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
    let channel = i64::try_from(left.id)?;
    let service = privchat::service::ChannelService::new_with_repository(Arc::new(repo));
    let state = "SELECT user_id,sync_version,updated_at,unread_count,is_pinned,is_muted,is_hidden
                 FROM privchat_user_channels WHERE channel_id=$1 ORDER BY user_id";
    type Row = (i64, i64, i64, i32, bool, bool, bool);
    for pool in [&source, &restore] {
        sqlx::query("DELETE FROM privchat_user_channels WHERE channel_id=$1 AND user_id=42")
            .bind(channel)
            .execute(pool)
            .await?;
    }
    sqlx::query("UPDATE privchat_user_channels SET unread_count=8,is_pinned=true,is_muted=true,is_hidden=true
                 WHERE channel_id=$1 AND user_id=41")
        .bind(channel).execute(&source).await?;
    let before: Row = sqlx::query_as(state)
        .bind(channel)
        .fetch_one(&source)
        .await?;
    let (first, reverse) = tokio::join!(
        service.get_or_create_direct_channel(41, 42, None, None),
        service.get_or_create_direct_channel(42, 41, None, None),
    );
    assert_eq!(first?, (left.id, false));
    assert_eq!(reverse?, (left.id, false));
    let log = recorder.log.lock().unwrap().clone();
    assert_eq!(log.len(), 2);
    let image: regional::Image = serde_json::from_slice(&log[1])?;
    assert!(matches!(image, regional::Image::RepairDirect(_)));
    assert_eq!(image.position(), None);
    let created: regional::Image = serde_json::from_slice(&log[0])?;
    assert_eq!(image.partition()?, created.partition()?);
    let current: Vec<Row> = sqlx::query_as(state)
        .bind(channel)
        .fetch_all(&source)
        .await?;
    assert_eq!(current.len(), 2);
    assert_eq!(current[0], before);
    assert_eq!(current[1].0, 42);
    assert!(current[1].1 > 0 && current[1].2 > 0);
    for _ in 0..2 {
        recording::project(&restore, &log[1]).await?;
        let rows: Vec<Row> = sqlx::query_as(state)
            .bind(channel)
            .fetch_all(&restore)
            .await?;
        assert_eq!(rows[1], current[1]);
    }
    let sequence = "SELECT last_value FROM privchat_channel_entity_sync_version_seq";
    let last: i64 = sqlx::query_scalar(sequence).fetch_one(&source).await?;
    assert_eq!(
        service
            .get_or_create_direct_channel(42, 41, None, None)
            .await?,
        (left.id, false)
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(sequence)
            .fetch_one(&source)
            .await?,
        last
    );
    assert_eq!(recorder.log.lock().unwrap().len(), 2);
    // Reject the projection after planning. A failed write must not poison the local view.
    sqlx::query("ALTER TABLE privchat_user_channels ADD CONSTRAINT reject_pin CHECK (user_id<>42 OR NOT is_pinned)")
        .execute(&source).await?;
    assert!(service.pin_channel(42, left.id, true).await.is_err());
    assert!(!service.is_channel_pinned(42, left.id).await);
    sqlx::query("ALTER TABLE privchat_user_channels DROP CONSTRAINT reject_pin")
        .execute(&source)
        .await?;
    assert!(service.pin_channel(43, left.id, true).await.is_err());
    assert!(!service.is_channel_pinned(43, left.id).await);
    service.pin_channel(42, left.id, true).await?;
    service.pin_channel(42, left.id, true).await?;
    service.mute_channel(42, left.id, true).await?;
    service.hide_channel(42, left.id, true).await?;
    service.pin_channel(42, left.id, false).await?;
    let events = recorder.log.lock().unwrap().clone();
    assert_eq!(events.len(), 6);
    let expected: Vec<Row> = sqlx::query_as(state)
        .bind(channel)
        .fetch_all(&source)
        .await?;
    assert_eq!(expected[0], before);
    let row = expected[1];
    assert_eq!((row.3, row.4, row.5, row.6), (0, false, true, true));
    for event in &events[2..] {
        let change: regional::Image = serde_json::from_slice(event)?;
        assert!(matches!(change, regional::Image::Preference(_)));
        assert_eq!(change.position(), None);
        assert_eq!(change.partition()?, created.partition()?);
        for _ in 0..2 {
            recording::project(&restore, event).await?;
        }
    }
    let replayed: Vec<Row> = sqlx::query_as(state)
        .bind(channel)
        .fetch_all(&restore)
        .await?;
    assert_eq!(replayed[1], row);
    let cold = privchat::service::ChannelService::new_with_repository(Arc::new(restored));
    let list = cold.get_user_channels_enhanced(42).await;
    assert!(!list.channels.iter().any(|c| c.channel.id == left.id));
    let sync = cold
        .sync_entities_page_for_channels(42, None, None, 1)
        .await?;
    assert!(!sync.has_more && sync.items.len() == 1);
    let payload = sync.items[0].payload.as_ref().unwrap();
    assert_eq!(payload["mute"], 1);
    assert_eq!(payload["top"], 0);
    assert_eq!(sync.next_version, row.1 as u64);
    assert!(cold
        .sync_entities_page_for_channels(42, Some(sync.next_version), None, 1)
        .await?
        .items
        .is_empty());
    // Background retries on a warm coordinator must not undo an explicit hide.
    assert!(service.is_channel_hidden(42, left.id).await);
    let before_retry = recorder.log.lock().unwrap().len();
    let retry = service
        .get_or_create_direct_channel(42, 41, None, None)
        .await?;
    assert_eq!(retry, (left.id, false));
    assert!(service.is_channel_hidden(42, left.id).await);
    assert_eq!(recorder.log.lock().unwrap().len(), before_retry);
    service.hide_channel(42, left.id, false).await?;
    let show = recorder.log.lock().unwrap().last().unwrap().clone();
    recording::project(&restore, &show).await?;
    let list = cold.get_user_channels_enhanced(42).await;
    let item = list
        .channels
        .iter()
        .find(|c| c.channel.id == left.id)
        .unwrap();
    assert!(item.is_muted && !item.is_pinned);
    assert!(recording::project(&restore, &events[2]).await.is_err());
    // Standalone uses the same field mapping with a PostgreSQL-assigned version.
    privchat_logic::channel::preference::standalone(&source, channel, 41, 5).await?;
    let standalone: Row = sqlx::query_as(state)
        .bind(channel)
        .fetch_one(&source)
        .await?;
    assert!(standalone.1 > before.1);
    assert_eq!(
        (standalone.3, standalone.4, standalone.5, standalone.6),
        (8, true, false, true)
    );
    // A different pair must never receive the old channel's views on replay.
    sqlx::query(
        "UPDATE privchat_channels SET channel_type=0,direct_user2_id=41 WHERE channel_id=$1",
    )
    .bind(channel)
    .execute(&restore)
    .await?;
    assert!(recording::project(&restore, &log[1]).await.is_err());
    Ok(())
}
