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
    use privchat_logic::relationship::policy::load;
    let blocked = load(&source, 71001, 71002, Some(980)).await?;
    assert!(blocked.assistant && blocked.incoming && blocked.outgoing);
    let plain = load(&source, 71001, 71003, Some(980)).await?;
    assert!(!plain.assistant && !plain.authorized);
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
    for db in [&source, &restore] {
        let peers: Vec<i64> = sqlx::query_scalar(
            "SELECT user_id FROM privchat_channel_participants WHERE channel_id=$1 AND left_at IS NULL ORDER BY user_id",
        ).bind(a.0 as i64).fetch_all(db).await?;
        assert_eq!(peers, [71001, 71002]);
    }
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
    use privchat_logic::identity::system_sender::{EventTarget, Reads};
    let events = Reads { pool: &restore, remote: None };
    assert_eq!(events.event_target(a.0, 71001).await?, Some(EventTarget::Assistant(71002)));
    for sender in [71002, 71003] {
        assert_eq!(events.event_target(a.0, sender).await?, None);
    }
    assert_eq!(events.event_target(a.0 + 1, 71001).await?, None);
    let channel = a.0 as i64;
    for (sender, peer) in [(71001, 71002), (71002, 71001)] {
        let bound = load(&restore, sender, peer, Some(channel)).await?;
        assert!(bound.assistant && bound.authorized && !bound.incoming && !bound.outgoing);
        let wrong = load(&restore, sender, peer, Some(channel + 1)).await?;
        assert!(wrong.assistant && !wrong.authorized && wrong.friends);
    }
    let mut tx = restore.begin().await?;
    assert!(
        assistant_direct::guard_relationship_removal(&mut tx, 71001, 71002)
            .await
            .is_err()
    );
    tx.rollback().await?;
    let reads = privchat_logic::channel::entities::Reads {
        pool: &restore,
        remote: None,
    };
    let detail = privchat_internal::moderation::AccountDetailQuery {
        viewer: 71001, target: 71002, origin: -1, mode: 0,
    };
    let access = reads.detail_access(detail).await?.unwrap();
    assert!(access.friend && access.owner_assistant);
    let profile = reads.authorized_detail(detail, access, true).await?.unwrap();
    assert!(profile.username.is_empty() && profile.phone.is_none() && profile.email.is_none());
    for invalid in [
        privchat_internal::moderation::AccountDetailQuery { viewer: 71003, ..detail },
        privchat_internal::moderation::AccountDetailQuery { origin: 0, ..detail },
    ] {
        assert!(reads.detail_access(invalid).await?.is_none());
    }
    let (owner, more) = reads.users(71001, 0, Some(71002), 2).await?;
    assert!(!more && owner.len() == 2);
    let visible = owner
        .iter()
        .filter_map(|r| r.profile.as_ref())
        .collect::<Vec<_>>();
    assert!(visible
        .iter()
        .any(|r| r.user_id == 71001 && r.username.is_some()));
    assert!(visible
        .iter()
        .any(|r| r.user_id == 71002 && r.username.is_none()));
    let (other, more) = reads.users(71003, 0, Some(71002), 1).await?;
    assert!(more && other.len() == 1 && other[0].profile.is_none());
    let (next, more) = reads
        .users(71003, other[0].sync_version as u64, Some(71002), 1)
        .await?;
    assert!(!more && next.len() == 1 && next[0].profile.as_ref().unwrap().user_id == 71003);
    sqlx::query("UPDATE privchat_users SET status=1 WHERE user_id=71002")
        .execute(&restore)
        .await?;
    assert_eq!(events.event_target(a.0, 71001).await?, None);
    let denied = load(&restore, 71001, 71002, Some(channel)).await?;
    assert!(denied.assistant && !denied.authorized);
    assert!(reads.authorized_detail(detail, access, true).await?.is_none());
    let (disabled, _) = reads.users(71001, 0, Some(71002), 2).await?;
    assert_eq!(disabled.iter().filter(|r| r.profile.is_none()).count(), 1);

    // The same profile must not carry the owner's contact fields to a peer.
    sqlx::query("UPDATE privchat_users SET user_type=2,phone='5550123',email='bot@example.invalid' WHERE user_id=71003")
        .execute(&restore).await?;
    sqlx::query("INSERT INTO privchat_bot_follow(user_id,bot_user_id,channel_id,status,followed_at) VALUES(71001,71003,980,1,1)")
        .execute(&restore).await?;
    let bot = privchat_internal::moderation::AccountDetailQuery { target: 71003, origin: 0, ..detail };
    let own = privchat_internal::moderation::AccountDetailQuery { viewer: 71003, ..bot };
    let mine = reads.authorized_detail(own, reads.detail_access(own).await?.unwrap(), true).await?.unwrap();
    assert_eq!(mine.phone.as_deref(), Some("5550123"));
    assert_eq!(mine.email.as_deref(), Some("bot@example.invalid"));
    let peer = reads.detail_access(bot).await?.unwrap();
    let masked = reads.authorized_detail(bot, peer, false).await?.unwrap();
    assert!(masked.followed && masked.username.is_empty());
    assert!(masked.phone.is_none() && masked.email.is_none());
    assert_eq!(masked.sync_version, mine.sync_version);
    sqlx::query("INSERT INTO privchat_friendships(user_id,friend_id,status) VALUES(71001,71003,1)")
        .execute(&restore).await?;
    assert!(reads.authorized_detail(bot, peer, true).await.is_err());

    use privchat_logic::privacy::SearchType;
    assert!(reads.search(71001, "regional_71002").await?.is_none());
    assert!(reads.search(71001, "71002").await?.is_none());
    let name = reads.search(71001, "REGIONAL_71003").await?.unwrap();
    assert_eq!(name.hit_by, Some(SearchType::Username));
    assert!(name.friend && name.followed && name.can_send);
    let id = reads.search(71001, "71003").await?.unwrap();
    assert!(id.hit_by.is_none() && !id.username.is_empty());
    sqlx::query("DELETE FROM privchat_friendships WHERE user_id=71001 AND friend_id=71003")
        .execute(&restore).await?;
    for (term, by) in [("71003", None), ("5550123", Some(SearchType::Phone)), ("BOT@EXAMPLE.INVALID", Some(SearchType::Email))] {
        let hit = reads.search(71001,term).await?.unwrap();
        assert_eq!(hit.hit_by,by);
        assert!(hit.username.is_empty() && hit.followed && !hit.friend);
    }
    privchat_logic::privacy::set_username_searchable(&restore,false).await?;
    assert!(reads.search(71001, "regional_71003").await?.is_none());
    assert!(reads.search(71001, "71003").await?.is_some());
    sqlx::query("INSERT INTO privchat_blacklist(user_id,blocked_user_id,created_at) VALUES(71003,71001,42)")
        .execute(&restore).await?;
    assert!(!reads.search(71001,"71003").await?.unwrap().can_send);
    assert!(reads.authorized_detail(bot,peer,false).await.is_err());
    let blocked = reads.detail_access(bot).await?.unwrap();
    assert!(blocked.blocked && !reads.authorized_detail(bot,blocked,false).await?.unwrap().can_send);
    sqlx::query("DELETE FROM privchat_blacklist WHERE user_id=71003 AND blocked_user_id=71001")
        .execute(&restore).await?;
    sqlx::query("UPDATE privchat_users SET privacy_settings=jsonb_build_object('allow_search_by_phone',false,'allow_receive_message_from_non_friend',false) WHERE user_id=71003")
        .execute(&restore).await?;
    assert!(reads.search(71001,"5550123").await?.is_none());
    assert!(!reads.search(71001,"71003").await?.unwrap().can_send);
    assert!(!reads.authorized_detail(bot,peer,false).await?.unwrap().can_send);
    sqlx::query("UPDATE privchat_users SET privacy_settings=jsonb_build_object('allow_search_by_phone','broken') WHERE user_id=71003")
        .execute(&restore).await?;
    assert!(reads.search(71001,"5550123").await.is_err());
    assert!(reads.authorized_detail(bot,peer,false).await.is_err());

    sqlx::query("UPDATE privchat_users SET user_type=1,status=0 WHERE user_id=71002")
        .execute(&restore).await?;
    assert_eq!(events.event_target(a.0, 71001).await?, Some(EventTarget::System(71002)));
    sqlx::query("UPDATE privchat_users SET user_type=1 WHERE user_id=71001")
        .execute(&restore).await?;
    assert_eq!(events.event_target(a.0, 71001).await?, None);

    Ok(())
}
