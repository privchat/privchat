//! Exercise the embedded Msg → Logic transaction boundary on a disposable database.
mod common;
use privchat::regional::{route_projection as routes, FenceLost, ProjectionCursor};
use sqlx::Connection;
use std::time::Duration;

#[tokio::test]
async fn partition_handoff_and_cursor_have_one_commit_point() -> anyhow::Result<()> {
    let Some(db) = common::ScratchDatabase::create("handoff").await else {
        return Ok(());
    };
    let mut conn = db.connect().await;
    sqlx::raw_sql(
        "CREATE TABLE privchat_raft_cursor(slot smallint PRIMARY KEY,
        identity text NOT NULL, term bigint NOT NULL, persisted bigint NOT NULL,
        persisted_term bigint NOT NULL);
        INSERT INTO privchat_raft_cursor VALUES(1,'a',7,0,0)",
    )
    .execute(&mut conn)
    .await?;
    let mut tx = conn.begin().await?;
    routes::init(&mut tx, 2).await?;
    tx.commit().await?;

    let timeout = Duration::from_secs(5);
    for commit in [false, true] {
        let mut tx = conn.begin().await?;
        let cursor = ProjectionCursor::lock(&mut tx, "a".into(), 1, 7, timeout).await?;
        assert_eq!(cursor.position(), (0, 0));
        routes::check_owner(&mut tx, 2, 0, 0).await?;
        routes::handoff(&mut tx, 2, 0, 1, 0, 1).await?;
        cursor.advance(&mut tx, 1, 7).await?;
        if commit {
            tx.commit().await?
        } else {
            tx.rollback().await?
        }
    }

    let mut tx = conn.begin().await?;
    let stale = ProjectionCursor::lock(&mut tx, "a".into(), 1, 6, timeout).await;
    assert!(matches!(stale, Err(e) if e.is::<FenceLost>()));
    let cursor = ProjectionCursor::lock(&mut tx, "a".into(), 1, 7, timeout).await?;
    assert_eq!(cursor.position(), (1, 7));
    routes::check_owner(&mut tx, 2, 1, 1).await?;
    assert!(routes::check_owner(&mut tx, 2, 0, 0).await.is_err());
    assert!(routes::handoff(&mut tx, 2, 0, 1, 0, 1).await.is_err());
    tx.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn startup_fences_every_group_or_none() -> anyhow::Result<()> {
    use privchat::regional::ProjectionStartup;
    let Some(db) = common::ScratchDatabase::create("startup").await else {
        return Ok(());
    };
    let url = db.url();
    let empty = |pos| async move {
        assert_eq!(pos, 0);
        Ok((0, ()))
    };
    let start = ProjectionStartup::begin(&url, 2, async { Ok(()) }).await?;
    let (start, _, _) = start.bind(0, "a".into(), 7, 0, empty).await?;
    let (start, _, _) = start.bind(1, "b".into(), 7, 0, empty).await?;
    let pool = start.commit().await?;
    sqlx::query("UPDATE public.privchat_raft_cursor SET persisted=1,persisted_term=6 WHERE slot=2")
        .execute(&pool)
        .await?;
    for fault in ["partial", "mixed", "wal", "valid"] {
        let start =
            ProjectionStartup::begin(&url, 2, async { anyhow::bail!("unexpected bootstrap") })
                .await?;
        let (start, _, _) = start.bind(0, "a".into(), 8, 0, empty).await?;
        if fault == "partial" {
            assert!(start.commit().await.is_err());
        } else {
            let term = if fault == "mixed" { 9 } else { 8 };
            let bound = start
                .bind(1, "b".into(), term, 1, |pos| async move {
                    assert_eq!(pos, 1);
                    Ok((if fault == "wal" { 5 } else { 6 }, ()))
                })
                .await;
            if fault == "valid" {
                bound?.0.commit().await?.close().await;
            } else {
                assert!(bound.is_err());
            }
        }
        let terms: Vec<i64> =
            sqlx::query_scalar("SELECT term FROM public.privchat_raft_cursor ORDER BY slot")
                .fetch_all(&pool)
                .await?;
        assert_eq!(
            terms,
            if fault == "valid" {
                vec![8, 8]
            } else {
                vec![7, 7]
            }
        );
    }
    pool.close().await;
    Ok(())
}

#[test]
fn frozen_timeline_images_keep_their_wal_shape() -> anyhow::Result<()> {
    use privchat::regional::Image;
    // Keep the fixtures independent of the Rust structs so field renames are visible.
    for raw in [
        r#"{"ReadCursor":{"channel":9,"reader":42,"previous":1,"pts":2,"head":3,"unread":1,"version":7,"ts":100}}"#,
        r#"{"Delivered":{"server_message_id":77,"channel_id":9,"sender_id":41,"recipient_user_id":42,"ack_session_id":18446744073709551615,"delivered_at":100}}"#,
        r#"{"V1":{"commit":{"canonical_event":"abc","channel_id":9,"created_at":100,"id":7,"pts":2,"sender_id":41,"server_msg_id":77},"message":{"channel_id":9,"message_id":77,"pts":2,"sender_id":41},"registry":null,"dedup":null,"outbox":{"channel_id":9,"event_id":7,"event_kind":1,"pts":2,"sender_id":41},"recipients":[42],"files":[],"revoke":null,"rename":null}}"#,
    ] {
        let image: Image = serde_json::from_str(raw)?;
        image.validate()?;
        assert_eq!(serde_json::to_string(&image)?, raw);
        if let Image::V1(mut event) = image {
            assert_eq!(event.position(), Some((9, 2)));
            event.outbox["pts"] = 3.into();
            assert!(event.validate().is_err());
        }
    }
    Ok(())
}

#[tokio::test]
async fn prepared_prefix_rechecks_the_locked_cursor() -> anyhow::Result<()> {
    use privchat_internal::ports::RouteWrite;
    use privchat_logic::{batch::ProjectionStore, image::Image, prefix::PreparedPrefix};

    let Some(db) = common::ScratchDatabase::create("prefix").await else {
        return Ok(());
    };
    let pool = sqlx::PgPool::connect(&db.url()).await?;
    sqlx::raw_sql(
        "CREATE TABLE privchat_raft_cursor(slot smallint PRIMARY KEY,
        identity text NOT NULL, term bigint NOT NULL, persisted bigint NOT NULL,
        persisted_term bigint NOT NULL);
        INSERT INTO privchat_raft_cursor VALUES(1,'a',7,4,2)",
    )
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    routes::init(&mut tx, 2).await?;
    tx.commit().await?;
    let store = ProjectionStore::from(pool.clone());
    let apply = |term, prefix| store.apply_prefix("a".into(), 2, 0, term, Duration::from_secs(5), prefix);
    let handoff = |previous| PreparedPrefix {
        previous,
        last_term: 3,
        entries: vec![(RouteWrite::Move { partition: 2, epoch: 0, to: 1 }, Image::Rejected)],
    };
    assert_eq!(apply(7, None).await?, (4, 2));
    for (term, from) in [(6, (4, 2)), (7, (4, 1)), (7, (3, 2))] {
        assert!(matches!(apply(term, Some(handoff(from))).await, Err(e) if e.is::<FenceLost>()));
    }
    let denied = || Image::SendDenied { channel: 1, sender: 2, membership_version: 0 };
    let wrong = denied().partition()? ^ 2;
    for route in [RouteWrite::None, RouteWrite::Check { partition: wrong, epoch: 0 }] {
        let prefix = PreparedPrefix {
            previous: (4, 2),
            last_term: 3,
            entries: vec![(route, denied())],
        };
        let error = apply(7, Some(prefix)).await.unwrap_err();
        assert!(error.to_string().contains("projection route"));
    }
    // The second move fails after the first has changed the directory.
    let mut invalid = handoff((4, 2));
    invalid.entries.extend(handoff((4, 2)).entries);
    assert!(apply(7, Some(invalid)).await.is_err());
    assert_eq!(apply(7, None).await?, (4, 2));
    // Success here proves the first move rolled back too.
    assert_eq!(apply(7, Some(handoff((4, 2)))).await?, (5, 3));
    assert!(matches!(apply(7, Some(handoff((4, 2)))).await, Err(e) if e.is::<FenceLost>()));
    assert_eq!(apply(7, None).await?, (5, 3));

    // Two distinct group-zero partitions plus a repeated image. A conflicting
    // epoch must survive deduplication, even if a matching check comes last.
    let check = |channel, epoch| {
        let image = Image::SendDenied { channel, sender: 2, membership_version: 0 };
        let partition = image.partition().unwrap();
        (RouteWrite::Check { partition, epoch }, image)
    };
    let mut owned = std::collections::BTreeMap::new();
    for channel in 1..4096 {
        let partition = check(channel, 0).1.partition()?;
        if partition % 2 == 0 && partition != 2 {
            owned.insert(partition, channel);
            if owned.len() == 2 { break; }
        }
    }
    let mut keys = owned.into_iter();
    let (partition, a) = keys.next().unwrap();
    let (_, b) = keys.next().unwrap();
    let batch = |entries| PreparedPrefix { previous: (5, 3), last_term: 3, entries };
    let stale = batch(vec![check(b, 0), check(a, 1), check(a, 0)]);
    assert!(apply(7, Some(stale)).await.unwrap_err().to_string().contains("stale partition"));
    let move_a = || (RouteWrite::Move { partition, epoch: 0, to: 1 }, Image::Rejected);
    let crossed = batch(vec![check(a, 0), move_a(), check(a, 0)]);
    assert!(apply(7, Some(crossed)).await.unwrap_err().to_string().contains("stale partition"));
    assert_eq!(apply(7, None).await?, (5, 3));
    let valid = batch(vec![check(b, 0), check(a, 0), check(b, 0)]);
    assert_eq!(apply(7, Some(valid)).await?, (8, 3));
    let moved = PreparedPrefix {
        previous: (8, 3), last_term: 3, entries: vec![check(a, 0), move_a()],
    };
    assert_eq!(apply(7, Some(moved)).await?, (10, 3));
    let wrong_owner = PreparedPrefix {
        previous: (10, 3), last_term: 3, entries: vec![check(a, 1), check(b, 0)],
    };
    assert!(apply(7, Some(wrong_owner)).await.unwrap_err().to_string().contains("stale partition"));
    assert_eq!(apply(7, None).await?, (10, 3));
    pool.close().await;
    Ok(())
}
