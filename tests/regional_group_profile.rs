mod common;
#[path = "common/recording_authority.rs"]
mod recording;
use anyhow::Result;
use privchat::{regional, rpc::group::group::update::update_profile};
use privchat_protocol::rpc::group::group::{GroupProfilePatch, GroupUpdateRequest};
use recording::{project, Recorder};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};

async fn fixture(name: &str) -> Result<(common::ScratchDatabase, PgPool)> {
    let db = common::ScratchDatabase::create(name).await.unwrap();
    privchat::migrate::apply_pending(&mut db.connect().await, |_| {}).await?;
    let pool = PgPool::connect(&db.url()).await?;
    for statement in [
 "INSERT INTO privchat_users(user_id,username,qr_key,user_type) VALUES(1,'system','sys',1),(71001,'one','one',0),(71002,'two','two',0)",
 "INSERT INTO privchat_groups(group_id,name,owner_id,qr_key) VALUES(77001,'Old',71001,'original')",
 "INSERT INTO privchat_channels(channel_id,channel_type,group_id) VALUES(77001,1,77001)",
 "INSERT INTO privchat_group_members(group_id,user_id,role,joined_at,updated_at) VALUES(77001,71001,0,100,100),(77001,71002,2,100,100)"
 ] {sqlx::query(statement).execute(&pool).await?;}
    Ok((db, pool))
}
fn patch(name: Option<&str>) -> GroupUpdateRequest {
    GroupUpdateRequest {
        group_id: 77001,
        profile: GroupProfilePatch {
            name: name.map(str::to_owned),
            description: Some("Description".into()),
        },
    }
}
async fn snapshot(pool: &PgPool) -> Result<(String, String, i64, i64, i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT name,description,updated_at,sync_version,
 (SELECT count(*) FROM privchat_commit_log WHERE channel_id=77001),
 (SELECT count(*) FROM privchat_message_dispatch_outbox WHERE channel_id=77001)
 FROM privchat_groups WHERE group_id=77001",
    )
    .fetch_one(pool)
    .await?)
}
#[tokio::test]
async fn profile_and_rename_replay_atomically() -> Result<()> {
    let (_src, source) = fixture("profile_src").await?;
    let (_dst, restore) = fixture("profile_dst").await?;
    let recorder = Arc::new(Recorder {
        pool: source.clone(),
        log: Mutex::new(vec![]),
    });
    regional::install(recorder.clone())?;
    assert!(update_profile(&source, 71002, patch(None)).await.is_err());
    assert!(update_profile(&source, 71001, patch(None)).await.unwrap().1);
    assert!(!update_profile(&source, 71001, patch(None)).await.unwrap().1);
    let description = snapshot(&source).await?;
    assert_eq!((description.4, description.5), (0, 0));
    assert!(
        update_profile(&source, 71001, patch(Some("New")))
            .await
            .unwrap()
            .1
    );
    let log = recorder.log.lock().unwrap().clone();
    assert_eq!(log.len(), 2);
    assert!(project(&restore, &log[1]).await.is_err());
    project(&restore, &log[0]).await?;
    assert_eq!(snapshot(&restore).await?, description);
    sqlx::query(
        "ALTER TABLE privchat_message_dispatch_outbox ADD CONSTRAINT reject_notice CHECK(false)",
    )
    .execute(&restore)
    .await?;
    assert!(project(&restore, &log[1]).await.is_err());
    assert_eq!(snapshot(&restore).await?, description);
    sqlx::query("ALTER TABLE privchat_message_dispatch_outbox DROP CONSTRAINT reject_notice")
        .execute(&restore)
        .await?;
    project(&restore, &log[1]).await?;
    let final_state = snapshot(&restore).await?;
    assert_eq!(final_state, snapshot(&source).await?);
    assert_eq!((final_state.4, final_state.5), (1, 1));
    sqlx::query(
        "INSERT INTO privchat_channel_participants(channel_id,user_id) VALUES(77001,71001)",
    )
    .execute(&restore)
    .await?;
    let reads = privchat_logic::channel::entities::Reads {
        pool: &restore,
        remote: None,
    };
    let ids = || async {
        let (page, _) = reads.users(71001, 0, None, 20).await.unwrap();
        page.into_iter()
            .filter_map(|r| r.profile.map(|p| p.user_id))
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(ids().await, [71001, 71002].into());
    sqlx::query("UPDATE privchat_group_members SET left_at=120 WHERE user_id=71002")
        .execute(&restore)
        .await?;
    assert_eq!(ids().await, [71001].into());
    sqlx::query("INSERT INTO privchat_friendships(user_id,friend_id,status) VALUES(71001,71002,1)")
        .execute(&restore)
        .await?;
    assert_eq!(ids().await, [71001, 71002].into());
    sqlx::query("UPDATE privchat_friendships SET status=2 WHERE user_id=71001")
        .execute(&restore)
        .await?;
    assert_eq!(ids().await, [71001].into());
    Ok(())
}
