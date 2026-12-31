//! Recovery when the PG projector outruns the optional applied-index marker.
use super::{
    tests::{pump, voters_at, TestQueue},
    *,
};
use serde_json::json;
use sqlx::PgPool;

fn submit(nodes: &mut [Node], wire: &mut TestQueue, leader: usize, pts: i64) -> Result<u64> {
    let before = nodes[leader].raw.store().applied;
    let id = 1000 + pts;
    let data = serde_json::to_vec(&regional::Image::V1(Box::new(privchat_internal::timeline::Event {
        commit: json!({"id":id,"channel_id":9,"channel_type":0,"pts":pts,"sender_id":41,
            "created_at":1,"server_timestamp":1,"message_type":"text","content":{"content":"test"},
            "server_msg_id":id,"local_message_id":pts,"canonical_event":"x"}),
        message: Some(
            json!({"message_id":id,"channel_id":9,"pts":pts,"sender_id":41,
            "message_type":1,"content":"test","created_at":1,"updated_at":1,"local_message_id":pts}),
        ),
        registry: Some(
            json!({"server_msg_id":id,"channel_id":9,"channel_type":0,"pts":pts,
            "sender_id":41,"device_id":"test","local_message_id":pts,"decision":"accepted","created_at":1}),
        ),
        outbox: json!({"event_id":id,"channel_id":9,"channel_type":0,"pts":pts,"sender_id":41,
            "status":0,"event_kind":1,"membership_version":0,"created_at":1}),
        recipients: vec![42],
        dedup: None,
        files: vec![],
        revoke: None,
        rename: None,
    })))?;
    let permit = pressure::Admission::new(2).reserve(1, data.len())?;
    let (tx, mut rx) = oneshot::channel();
    let path = nodes[leader].config.path();
    nodes[leader].calls(vec![Call::Write(data, vec![], tx, permit)], &path, before)?;
    pump(nodes, wire, false)?;
    let index = rx.try_recv()??;
    assert_eq!(index, before + 1);
    assert!(nodes.iter().all(|n| n.raw.store().applied == index));
    Ok(index)
}

async fn bind(
    pair: [&Node; 2],
    url: &str,
) -> Result<(PgPool, privchat_msg::bootstrap::Workers, Vec<watch::Receiver<u64>>)> {
    let mut receivers = Vec::new();
    let term = pair[0].raw.raft.term;
    let projects = pair
        .iter()
        .map(|node| {
            let (tx, rx) = watch::channel(0);
            receivers.push(rx);
            (
                node.config.clone(),
                term,
                node.applied.subscribe(),
                tx,
                node.raw.store().floor(),
                Default::default(),
            )
        })
        .collect();
    let app = privchat::infra::Database::new(url).await?;
    let (db, workers) = projection::start(projects, app.projection_source()).await?;
    Ok((db.into(), workers, receivers))
}

async fn caught_up(pos: &mut [watch::Receiver<u64>], pair: [&Node; 2]) -> Result<()> {
    for (rx, node) in pos.iter_mut().zip(pair) {
        let applied = node.raw.store().applied;
        timeout(Duration::from_secs(6), rx.wait_for(|n| *n == applied)).await??;
    }
    Ok(())
}

async fn cursors(db: &PgPool) -> Result<Vec<(i64, i64, i64)>> {
    Ok(sqlx::query_as(
        "SELECT term,persisted,persisted_term FROM privchat_raft_cursor ORDER BY slot",
    )
    .fetch_all(db)
    .await?)
}

async fn verify(db: &PgPool, count: i64) -> Result<()> {
    let rows: Vec<(i64,i64)> = sqlx::query_as(
        "SELECT m.message_id,m.pts FROM privchat_messages m
         JOIN privchat_commit_log c ON c.server_msg_id=m.message_id AND c.pts=m.pts
         JOIN privchat_client_msg_registry r ON r.server_msg_id=m.message_id AND r.pts=m.pts AND r.local_message_id=m.pts
         JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id AND o.pts=m.pts
         JOIN privchat_message_dispatch_recipient d ON d.event_id=c.id AND d.user_id=42
         WHERE m.channel_id=9 ORDER BY m.pts").fetch_all(db).await?;
    assert_eq!(rows, (1..=count).map(|p| (1000 + p, p)).collect::<Vec<_>>());
    let state: (i64, i64) = sqlx::query_as(
        "SELECT current_pts,unread_count::bigint
        FROM privchat_channel_pts JOIN privchat_user_channels USING(channel_id)
        WHERE channel_id=9 AND user_id=42",
    )
    .fetch_one(db)
    .await?;
    assert_eq!(state, (count, count));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a fresh migrated database from scripts/raft-marker-recovery.sh"]
async fn postgres_ahead_of_all_three_apply_markers() -> Result<()> {
    let url = std::env::var("PRIVCHAT_TEST_FRESH_RAFT_URL")?;
    let setup = PgPool::connect(&url).await?;
    let fresh: bool = sqlx::query_scalar(
        "SELECT current_database()='privchat_raft_marker_test'
        AND to_regclass('public.privchat_raft_cursor') IS NULL
        AND NOT EXISTS (SELECT FROM privchat_commit_log)",
    )
    .fetch_one(&setup)
    .await?;
    ensure!(fresh, "requires a fresh disposable database");
    sqlx::raw_sql("INSERT INTO privchat_users(user_id,username,qr_key) VALUES
        (41,'marker_sender','marker_sender'), (42,'marker_peer','marker_peer');
        INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id,direct_user2_id,sync_version)
        VALUES(9,0,41,42,1)").execute(&setup).await?;
    setup.close().await;
    let root = tempfile::tempdir()?;
    assert_eq!(channel_partition(9) % 2, 1);
    let (mut primary, mut control) = voters_at(root.path(), 0, 2)?;
    let (mut nodes, mut wire) = voters_at(root.path(), 1, 2)?;
    primary[0].raw.campaign()?;
    pump(&mut primary, &mut control, false)?;
    let term = primary[0].raw.raft.term;
    nodes[0].raw.campaign()?;
    pump(&mut nodes, &mut wire, false)?;
    nodes[0].bind_owner((term, 1))?;
    pump(&mut nodes, &mut wire, false)?;
    let (db, workers, mut pos) = bind([&primary[0], &nodes[0]], &url).await?;
    // Drive Ready but never schedule the idle marker timer.
    let index = submit(&mut nodes, &mut wire, 0, 1)?;
    caught_up(&mut pos, [&primary[0], &nodes[0]]).await?;
    verify(&db, 1).await?;
    let saved = cursors(&db).await?;
    assert_eq!(saved[1].1, index as i64);
    drop(workers);
    drop((primary, control, nodes, wire));
    let (mut primary, mut control) = voters_at(root.path(), 0, 2)?;
    let (mut nodes, mut wire) = voters_at(root.path(), 1, 2)?;
    for n in &nodes {
        assert_eq!(n.raw.store().last_index()?, index);
        assert_eq!(n.raw.store().applied, index - 1);
        assert_eq!(n.raw.store().hard.commit, index - 1);
    }
    let err = bind([&primary[1], &nodes[1]], &url)
        .await
        .err()
        .context("accepted stale term")?;
    assert!(
        format!("{err:#}").contains(&format!(
            "stale PostgreSQL projector term at group=0 stored={term} requested={term}"
        )),
        "{err:#}"
    );
    assert_eq!(cursors(&db).await?, saved);
    primary[1].raw.campaign()?;
    pump(&mut primary, &mut control, false)?;
    let next = primary[1].raw.raft.term;
    assert_eq!(next, term + 1);
    let cluster = std::mem::replace(&mut nodes[1].config.cluster, "different-cluster".into());
    let err = bind([&primary[1], &nodes[1]], &url)
        .await
        .err()
        .context("accepted different cluster")?;
    assert!(
        format!("{err:#}").contains("mixed projection voter identities"),
        "{err:#}"
    );
    assert!(!format!("{err:#}").contains("different-cluster"));
    // A consistent but foreign voter set must also fail against durable identity.
    primary[1].config.cluster = nodes[1].config.cluster.clone();
    let err = bind([&primary[1], &nodes[1]], &url)
        .await
        .err()
        .context("accepted foreign voter set")?;
    primary[1].config.cluster = cluster.clone();
    assert!(
        format!("{err:#}").contains("PostgreSQL cursor identity mismatch at group=0"),
        "{err:#}"
    );
    assert!(!format!("{err:#}").contains("different-cluster"));
    nodes[1].config.cluster = cluster;
    assert_eq!(cursors(&db).await?, saved);
    // Slot 1 could advance, but slot 2 is behind PG. The whole binding
    // transaction must roll back, or retry in this term would be fenced.
    let err = bind([&primary[1], &nodes[1]], &url)
        .await
        .err()
        .context("accepted stale apply")?;
    assert!(
        format!("{err:#}").contains(&format!(
            "PostgreSQL cursor ahead of local application at group=1 persisted={index} applied={}",
            index - 1
        )),
        "{err:#}"
    );
    assert_eq!(cursors(&db).await?, saved);
    nodes[1].raw.campaign()?;
    pump(&mut nodes, &mut wire, false)?;
    nodes[1].bind_owner((next, 2))?;
    pump(&mut nodes, &mut wire, false)?;
    assert_eq!(nodes[1].raw.store().owner, (next, 2));
    // A corrupt floor is detected after both slots have passed their log
    // checks. Neither new writer term may escape the failed transaction.
    let restored: i64 =
        sqlx::query_scalar("SELECT member_version FROM public.privchat_raft_retired WHERE slot=2")
            .fetch_one(&db)
            .await?;
    sqlx::query(
        "ALTER TABLE public.privchat_raft_retired DROP CONSTRAINT privchat_raft_retired_nonnegative",
    )
    .execute(&db)
    .await?;
    sqlx::query("UPDATE public.privchat_raft_retired SET member_version=-1 WHERE slot=2")
        .execute(&db)
        .await?;
    let err = bind([&primary[1], &nodes[1]], &url)
        .await
        .err()
        .context("accepted corrupt group 1 retired floor")?;
    assert!(format!("{err:#}").contains("invalid retired sequence floors"));
    assert_eq!(cursors(&db).await?, saved);
    verify(&db, 1).await?;
    sqlx::query("UPDATE public.privchat_raft_retired SET member_version=$1 WHERE slot=2")
        .bind(restored)
        .execute(&db)
        .await?;
    db.close().await;
    let (db, workers, mut pos) = bind([&primary[1], &nodes[1]], &url).await?;
    caught_up(&mut pos, [&primary[1], &nodes[1]]).await?;
    verify(&db, 1).await?;
    let invalid =
        sqlx::query("UPDATE public.privchat_raft_retired SET member_version=-1 WHERE slot=2")
            .execute(&db)
            .await
            .unwrap_err();
    assert_eq!(
        invalid.as_database_error().and_then(|e| e.constraint()),
        Some("privchat_raft_retired_nonnegative")
    );
    let end = submit(&mut nodes, &mut wire, 1, 2)?;
    caught_up(&mut pos, [&primary[1], &nodes[1]]).await?;
    verify(&db, 2).await?;
    let final_rows = cursors(&db).await?;
    assert_eq!(final_rows[0].0, next as i64);
    assert_eq!(
        final_rows[1],
        (saved[1].0 + 1, end as i64, nodes[1].raw.raft.term as i64)
    );
    drop(workers);
    db.close().await;
    Ok(())
}
