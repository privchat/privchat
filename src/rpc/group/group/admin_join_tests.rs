use super::{cleanup, seed, timeline_counts};
use crate::regional::{
    membership::{Change, Membership},
    Image,
};
use crate::repository::PgMessageRepository;
use crate::service::admin_service::group_join;
use std::sync::Arc;

async fn setup(group: i64) -> (sqlx::PgPool, PgMessageRepository) {
    let pool = seed(group).await;
    sqlx::query("DELETE FROM privchat_group_members WHERE group_id=$1 AND user_id=$2")
        .bind(group)
        .bind(group + 3)
        .execute(&pool)
        .await
        .unwrap();
    let repo = PgMessageRepository::new(Arc::new(pool.clone()));
    (pool, repo)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL with trigger privileges"]
async fn admin_join_outbox_failure_and_concurrent_retries() {
    let group = 9_948_100;
    let (pool, repo) = setup(group).await;
    let send = || group_join::commit(&repo, None, group as u64, (group + 3) as u64, "New member");
    sqlx::raw_sql(
        "CREATE FUNCTION join_test_fail() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'join outbox blocked'; END $$;
        CREATE TRIGGER join_test BEFORE INSERT ON privchat_message_dispatch_outbox
        FOR EACH ROW WHEN (NEW.channel_id=9948100) EXECUTE FUNCTION join_test_fail()",
    )
    .execute(&pool)
    .await
    .unwrap();
    let error = send().await.unwrap_err();
    sqlx::raw_sql("DROP TRIGGER join_test ON privchat_message_dispatch_outbox; DROP FUNCTION join_test_fail()")
        .execute(&pool).await.unwrap();
    assert!(
        format!("{error:#}").contains("join outbox blocked"),
        "{error:#}"
    );
    assert_eq!(timeline_counts(&pool, group).await, (0, 0, 0, 0));
    let before: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM privchat_group_members WHERE group_id=$1),
        (SELECT count(*) FROM privchat_channel_pts WHERE channel_id=$1)",
    )
    .bind(group)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(before, (2, 0));
    let (a, b) = tokio::join!(send(), send());
    let ids: Vec<_> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
    assert_eq!(ids.len(), 1);
    assert_eq!(timeline_counts(&pool, group).await, (1, 1, 1, 3));
    let row: (i64, i64, i64) = sqlx::query_as(
        "SELECT c.server_msg_id,c.pts,r.user_id FROM privchat_commit_log c
      JOIN privchat_message_dispatch_recipient r ON c.id=r.event_id
      WHERE c.channel_id=$1 AND r.user_id=$2",
    )
    .bind(group)
    .bind(group + 3)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row, (ids[0] as i64, 1, group + 3));
    cleanup(&pool, group).await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn admin_join_wal_round_trip_and_invalid_notice() {
    let group = 9_948_200;
    let (pool, repo) = setup(group).await;
    let mut tx = pool.begin().await.unwrap();
    let m = Membership::plan(
        &mut tx,
        group,
        group + 3,
        Change::Join {
            role: 2,
            inviter: None,
        },
    )
    .await
    .unwrap()
    .unwrap();
    let (image, id) = group_join::stage(&repo, &mut tx, m, (group + 3) as u64, "Original")
        .await
        .unwrap();
    let bytes = serde_json::to_vec(&image).unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(timeline_counts(&pool, group).await, (0, 0, 0, 0));
    for bad in 0..4 {
        let mut image: Image = serde_json::from_slice(&bytes).unwrap();
        let Image::GroupJoinNotice(j) = &mut image else {
            panic!()
        };
        match bad {
            0 => j.notice.recipients.retain(|id| *id != group + 3),
            1 => j.notice.commit["channel_id"] = serde_json::json!(group + 1),
            2 => j.notice.commit["canonical_event"] = serde_json::json!("invalid"),
            _ => j.notice.recipients.push(group + 4),
        }
        let mut tx = pool.begin().await.unwrap();
        assert!(image.persist(&mut tx).await.is_err());
        tx.rollback().await.unwrap();
    }
    let replay: Image = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(replay.position(), Some((group, 1)));
    assert_eq!(replay.partition().unwrap(), image.partition().unwrap());
    let mut tx = pool.begin().await.unwrap();
    replay.persist(&mut tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(timeline_counts(&pool, group).await, (1, 1, 1, 3));
    let actual: i64 = sqlx::query_scalar(
        "SELECT message_id FROM privchat_messages WHERE channel_id=$1 AND pts=1",
    )
    .bind(group)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(actual, id as i64);
    cleanup(&pool, group).await;
}
