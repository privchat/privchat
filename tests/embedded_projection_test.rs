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
