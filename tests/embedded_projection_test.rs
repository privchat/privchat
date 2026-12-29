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
