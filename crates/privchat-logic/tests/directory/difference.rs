use anyhow::Result;
use privchat_logic::{channel::entities::Reads, difference::Read};
use privchat_protocol::rpc::sync::GetDifferenceRequest;
use sqlx::PgPool;

pub(super) fn request(channel_id: u64) -> GetDifferenceRequest {
    GetDifferenceRequest {
        channel_id,
        channel_type: 2,
        last_pts: 0,
        limit: Some(100),
    }
}

pub(super) async fn exercise(
    pool: &PgPool,
    remote: &Reads<'_>,
    local: &Reads<'_>,
    viewer: u64,
    channel: i64,
) -> Result<()> {
    let mut req = request(channel as u64);
    let Read::Page(empty) = remote.difference(viewer, &req, None).await? else {
        panic!("missing empty page")
    };
    assert_eq!(empty.current_pts, 0);
    assert!(!empty.has_more && empty.commits.is_empty());
    assert!(matches!(
        remote.difference(i64::MAX as u64, &req, None).await?,
        Read::Missing
    ));
    sqlx::query(
        "INSERT INTO privchat_channel_pts(channel_id,current_pts) VALUES($1,3)
        ON CONFLICT(channel_id) DO UPDATE SET current_pts=3",
    )
    .bind(channel)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO privchat_commit_log(pts,server_msg_id,channel_id,channel_type,
        message_type,content,server_timestamp,sender_id,canonical_event)
        SELECT n,n,$1,2,'text','{}',100,$2,decode('deadbeef','hex') FROM generate_series(1,3) n",
    )
    .bind(channel)
    .bind(viewer as i64)
    .execute(pool)
    .await?;
    let event: serde_json::Value = sqlx::query_scalar(
        "SELECT to_jsonb(c) FROM privchat_commit_log c WHERE channel_id=$1 AND pts=2",
    )
    .bind(channel)
    .fetch_one(pool)
    .await?;
    let wal = vec![event.clone()];
    for reads in [remote, local] {
        let Read::Page(page) = reads.difference(viewer, &req, Some((2, &wal))).await? else {
            panic!("missing page")
        };
        assert_eq!(page.current_pts, 2);
        assert_eq!(
            page.commits.iter().map(|c| c.pts).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(
            page.commits[1].canonical_event.as_deref(),
            Some(&[0xde, 0xad, 0xbe, 0xef][..])
        );
        assert!(!page.has_more);
    }
    req.limit = Some(1);
    let Read::Page(page) = remote.difference(viewer, &req, None).await? else {
        panic!("missing page")
    };
    assert!(page.has_more && page.current_pts == 3 && page.commits.len() == 1);
    req.last_pts = 1;
    let mut bad = event;
    bad["content"] = serde_json::json!({"different":true});
    assert!(remote
        .difference(viewer, &req, Some((2, &[bad])))
        .await
        .is_err());
    sqlx::query("DELETE FROM privchat_commit_log WHERE channel_id=$1 AND pts=2")
        .bind(channel)
        .execute(pool)
        .await?;
    assert!(remote.difference(viewer, &req, None).await.is_err());
    let Read::Page(page) = remote.difference(viewer, &req, Some((2, &wal))).await? else {
        panic!("missing tail")
    };
    assert_eq!(page.commits[0].pts, 2);
    let mut large = wal[0].clone();
    large["content"] = serde_json::json!({"text":"x".repeat(1100000)});
    let Read::Page(page) = remote.difference(viewer, &req, Some((2, &[large]))).await? else {
        panic!("large tail refused")
    };
    assert_eq!(
        page.commits[0].content["text"].as_str().unwrap().len(),
        1100000
    );
    sqlx::query("DELETE FROM privchat_commit_log WHERE channel_id=$1")
        .bind(channel)
        .execute(pool)
        .await?;
    assert!(matches!(
        remote.difference(viewer, &req, None).await?,
        Read::Resync
    ));
    sqlx::query("UPDATE privchat_channel_pts SET current_pts=0 WHERE channel_id=$1")
        .bind(channel)
        .execute(pool)
        .await?;
    Ok(())
}
