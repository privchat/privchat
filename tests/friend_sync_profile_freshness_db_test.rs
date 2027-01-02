//! A friend-sync page must read profiles from the database, not from the profile cache.
//!
//! Production regression, 2026-09-09: a user bound an invite code, the server created
//! the friendship and cached the peer profile while the nickname was still unset; the
//! user set a nickname seconds later. `update_user_admin` wrote the database row and the
//! trigger bumped `sync_version`, but nothing invalidated the cache — so friend sync kept
//! serving `nickname: ""` and every client, including a fresh install, rendered the DM
//! title as the raw username. ENTITY_INVALIDATION_SYNC_SPEC §2.1 makes pull the
//! authority; an authoritative read that can serve a stale cache entry can never
//! converge, no matter how often the client retries.
//!
//! This test poisons the cache on purpose and asserts the sync page ignores it. That is
//! also what makes the classic read-refill race harmless *for synchronisation*: a
//! concurrent reader can still refill the cache with a value it read before the write
//! committed, but nothing on the sync path consults that cache.
//!
//! Requires PRIVCHAT_TEST_DATABASE_URL (or DATABASE_URL); skipped otherwise.

use std::sync::Arc;

use privchat::infra::{CacheManager, CachedUserProfile};
use privchat::repository::UserRepository;
use privchat::service::FriendService;
use sqlx::postgres::PgPoolOptions;

async fn open_test_pool() -> Option<sqlx::PgPool> {
    let url = std::env::var("PRIVCHAT_TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .ok()?;
    PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .ok()
}

async fn ensure_user(pool: &sqlx::PgPool, user_id: i64, username: &str, display_name: &str) {
    let qr_key = privchat::rpc::qr::generate_qr_key();
    sqlx::query(
        r#"
        INSERT INTO privchat_users (user_id, username, display_name, qr_key)
        VALUES ($1, $2, $3, $4)
        ON CONFLICT (user_id) DO UPDATE
        SET username = EXCLUDED.username,
            display_name = EXCLUDED.display_name
        "#,
    )
    .bind(user_id)
    .bind(username)
    .bind(display_name)
    .bind(&qr_key)
    .execute(pool)
    .await
    .expect("ensure user");
}

async fn ensure_friendship(pool: &sqlx::PgPool, a: i64, b: i64) {
    for (x, y) in [(a, b), (b, a)] {
        sqlx::query(
            r#"
            INSERT INTO privchat_friendships (user_id, friend_id, status)
            VALUES ($1, $2, 1)
            ON CONFLICT (user_id, friend_id) DO UPDATE SET status = 1
            "#,
        )
        .bind(x)
        .bind(y)
        .execute(pool)
        .await
        .expect("ensure friendship");
    }
}

async fn cleanup(pool: &sqlx::PgPool, ids: &[i64]) {
    for id in ids {
        let _ = sqlx::query("DELETE FROM privchat_friendships WHERE user_id = $1 OR friend_id = $1")
            .bind(id)
            .execute(pool)
            .await;
        let _ = sqlx::query("DELETE FROM privchat_users WHERE user_id = $1")
            .bind(id)
            .execute(pool)
            .await;
    }
}

#[tokio::test]
async fn friend_sync_serves_the_database_profile_even_when_the_cache_is_stale() {
    let Some(pool) = open_test_pool().await else {
        eprintln!("skipping: no PRIVCHAT_TEST_DATABASE_URL/DATABASE_URL");
        return;
    };

    let viewer: i64 = 990_101;
    let peer: i64 = 990_102;
    cleanup(&pool, &[viewer, peer]).await;
    ensure_user(&pool, viewer, "freshviewer", "Viewer").await;
    // The peer's authoritative name is the nickname they just set.
    ensure_user(&pool, peer, "freshpeer", "RealNickname").await;
    ensure_friendship(&pool, viewer, peer).await;

    let pool_arc = Arc::new(pool.clone());
    let user_repository = Arc::new(UserRepository::new(pool_arc.clone()));
    let cache_manager = Arc::new(
        CacheManager::new(Default::default())
            .await
            .expect("cache manager"),
    );

    // Poison the cache with what it looked like before the nickname existed — exactly the
    // shape that broke production.
    cache_manager
        .set_user_profile(
            peer as u64,
            CachedUserProfile {
                user_id: peer.to_string(),
                username: "freshpeer".to_string(),
                nickname: String::new(),
                avatar_url: None,
                user_type: 0,
                phone: None,
                email: None,
            },
        )
        .await
        .expect("poison cache");

    let friend_service = FriendService::new(pool_arc.clone());
    let page = friend_service
        .sync_entities_page(viewer as u64, Some(0), None, 50, &user_repository, &cache_manager)
        .await
        .expect("sync page");

    let item = page
        .items
        .iter()
        .find(|item| item.entity_id == peer.to_string())
        .expect("peer present in friend sync page");
    let payload = item.payload.as_ref().expect("payload");
    let embedded = payload.get("user").expect("embedded user");

    assert_eq!(
        embedded.get("nickname").and_then(|v| v.as_str()),
        Some("RealNickname"),
        "friend sync must read the profile from the database, not the stale cache",
    );

    // The embedded profile also has to carry the *user's own* version, so a client can
    // order it against the `user` entity stream instead of against the friendship's.
    let embedded_version = embedded
        .get("version")
        .and_then(|v| v.as_i64())
        .expect("embedded user carries its own sync_version");
    let user_sync_version: i64 =
        sqlx::query_scalar("SELECT sync_version FROM privchat_users WHERE user_id = $1")
            .bind(peer)
            .fetch_one(&pool)
            .await
            .expect("read user sync_version");
    assert_eq!(
        embedded_version, user_sync_version,
        "embedded profile version must be the user's, not the friendship's",
    );

    cleanup(&pool, &[viewer, peer]).await;
}

/// A channel invalidation can be lost — the recipient may be offline, the push may be
/// dropped, the process may die between commit and dispatch. §6.3 makes reconnect and
/// foreground resume run entity sync with no hint at all, so an unheard-of channel has
/// to be discoverable by that pull alone.
///
/// This is the property the earlier verification could not show: the client reports PTS
/// only for channels it already knows, so watching that traffic can never prove it can
/// find a new one. Here the channel is created with no invalidation published, and the
/// unscoped channel sync must still return it.
#[tokio::test]
async fn an_unannounced_channel_is_still_found_by_an_unscoped_sync() {
    let Some(pool) = open_test_pool().await else {
        eprintln!("skipping: no PRIVCHAT_TEST_DATABASE_URL/DATABASE_URL");
        return;
    };

    let viewer: i64 = 990_201;
    let peer: i64 = 990_202;
    cleanup(&pool, &[viewer, peer]).await;
    ensure_user(&pool, viewer, "silentviewer", "SilentViewer").await;
    ensure_user(&pool, peer, "silentpeer", "SilentPeer").await;

    let pool_arc = std::sync::Arc::new(pool.clone());
    let channel_repository = std::sync::Arc::new(
        privchat::repository::PgChannelRepository::new(pool_arc.clone()),
    );
    let channel_service =
        privchat::service::ChannelService::new_with_repository(channel_repository);

    // No transport is wired, so nothing is published — exactly the dropped-hint case.
    let (channel_id, created) = channel_service
        .get_or_create_direct_channel(viewer as u64, peer as u64, None, None)
        .await
        .expect("create direct channel");
    assert!(created, "expected a fresh channel for this pair");

    let page = channel_service
        .sync_entities_page_for_channels(viewer as u64, Some(0), None, 200)
        .await
        .expect("channel sync page");

    assert!(
        page.items
            .iter()
            .any(|item| item.entity_id == channel_id.to_string()),
        "an unscoped channel sync must surface a channel the client never heard about",
    );

    let _ = sqlx::query("DELETE FROM privchat_channels WHERE channel_id = $1")
        .bind(channel_id as i64)
        .execute(&pool)
        .await;
    cleanup(&pool, &[viewer, peer]).await;
}

/// A personal assistant has no account to show (ACCOUNT_IDENTITY_SPEC §6.5): its generated
/// `_pa_…` username is an internal handle, and the owner's profile page printed it as
/// "Account: _pa_e26a…". Friend sync is the one path that still carried it. It must arrive
/// as an empty string — not omitted — so a client that cached the handle clears it.
#[tokio::test]
async fn friend_sync_does_not_reveal_a_personal_assistant_username() {
    let Some(pool) = open_test_pool().await else {
        eprintln!("skipping: no PRIVCHAT_TEST_DATABASE_URL/DATABASE_URL");
        return;
    };

    let owner: i64 = 990_111;
    let assistant: i64 = 990_112;
    cleanup(&pool, &[owner, assistant]).await;
    ensure_user(&pool, owner, "assistantowner", "Owner").await;
    ensure_user(&pool, assistant, "_pa_testhandle", "Assistant").await;
    sqlx::query("UPDATE privchat_users SET user_type = $2 WHERE user_id = $1")
        .bind(assistant)
        .bind(privchat::rpc::helpers::USER_TYPE_PERSONAL_ASSISTANT)
        .execute(&pool)
        .await
        .expect("mark personal assistant");
    ensure_friendship(&pool, owner, assistant).await;

    let pool_arc = Arc::new(pool.clone());
    let user_repository = Arc::new(UserRepository::new(pool_arc.clone()));
    let cache_manager = Arc::new(CacheManager::new(Default::default()).await.expect("cache manager"));
    let page = FriendService::new(pool_arc.clone())
        .sync_entities_page(owner as u64, Some(0), None, 50, &user_repository, &cache_manager)
        .await
        .expect("sync page");

    let embedded = page
        .items
        .iter()
        .find(|item| item.entity_id == assistant.to_string())
        .and_then(|item| item.payload.as_ref())
        .and_then(|payload| payload.get("user"))
        .expect("assistant present in the owner's friend sync");
    assert_eq!(embedded.get("username").and_then(|v| v.as_str()), Some(""));
    assert_eq!(embedded.get("nickname").and_then(|v| v.as_str()), Some("Assistant"));

    cleanup(&pool, &[owner, assistant]).await;
}

#[tokio::test]
async fn friend_pages_keep_direction_alias_and_tombstones() {
    let Some(pool) = open_test_pool().await else {
        eprintln!("skipping: no PRIVCHAT_TEST_DATABASE_URL/DATABASE_URL");
        return;
    };
    let (viewer, peer) = (990_181, 990_182);
    cleanup(&pool, &[viewer, peer]).await;
    ensure_user(&pool, viewer, "pageviewer", "Viewer").await;
    ensure_user(&pool, peer, "pagepeer", "Peer").await;
    ensure_friendship(&pool, viewer, peer).await;
    sqlx::query("UPDATE privchat_friendships SET alias='private' WHERE user_id=$1 AND friend_id=$2")
        .bind(peer)
        .bind(viewer)
        .execute(&pool)
        .await
        .unwrap();
    let reads = privchat_logic::channel::entities::Reads { pool: &pool, remote: None };
    let (first, more) = reads.friends(viewer as u64, 0, 1).await.unwrap();
    assert!(more && first[0].outgoing);
    let (last, more) = reads.friends(viewer as u64, first[0].sync_version as u64, 1).await.unwrap();
    assert!(!more && !last[0].outgoing);
    assert!(last[0].alias.is_none());
    assert_eq!(last[0].nickname.as_deref(), Some("Peer"));
    sqlx::query("UPDATE privchat_friendships SET status=2 WHERE user_id=$1 AND friend_id=$2")
        .bind(viewer)
        .bind(peer)
        .execute(&pool)
        .await
        .unwrap();
    let (deleted, more) = reads.friends(viewer as u64, last[0].sync_version as u64, 1).await.unwrap();
    assert!(!more && deleted[0].status == 2);
    assert!(deleted[0].profile_version.is_none() && deleted[0].nickname.is_none());
    cleanup(&pool, &[viewer, peer]).await;
}

#[tokio::test]
async fn application_serializes_with_reverse_block_and_rechecks_after_wait() {
    let Some(pool) = open_test_pool().await else {
        eprintln!("skipping: no PRIVCHAT_TEST_DATABASE_URL/DATABASE_URL");
        return;
    };
    let (lo, hi) = (990_185_i64, 990_186_i64);
    cleanup(&pool,&[lo,hi]).await;
    ensure_user(&pool,lo,"blocklo","Lo").await;
    ensure_user(&pool,hi,"blockhi","Hi").await;
    let service = FriendService::new(Arc::new(pool.clone()));
    for (viewer, target) in [(hi,lo),(lo,hi)] {
        let mut tx = pool.begin().await.unwrap();
        privchat_logic::relationship::lock_pair(&mut tx,[lo,hi]).await.unwrap();
        sqlx::query("INSERT INTO privchat_blacklist(user_id,blocked_user_id,created_at)
                     VALUES($1,$2,10)").bind(lo).bind(hi).execute(&mut *tx).await.unwrap();
        let request=service.send_friend_request(viewer as u64,target as u64,None);
        tokio::pin!(request);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(100),&mut request).await.is_err());
        tx.commit().await.unwrap();
        assert!(matches!(request.await,Err(privchat::error::ServerError::Forbidden(_))));
        let count:i64=sqlx::query_scalar("SELECT count(*) FROM privchat_friendships WHERE user_id=$1 AND friend_id=$2")
            .bind(viewer).bind(target).fetch_one(&pool).await.unwrap();
        assert_eq!(count,0);
        sqlx::query("DELETE FROM privchat_blacklist WHERE user_id=$1 AND blocked_user_id=$2")
            .bind(lo).bind(hi).execute(&pool).await.unwrap();
    }
    service.send_friend_request(hi as u64,lo as u64,None).await.unwrap();
    cleanup(&pool,&[lo,hi]).await;
}

#[tokio::test]
async fn relationship_plans_roll_back_then_replay_once() -> anyhow::Result<()> {
    use privchat_logic::relationship::{
        command::{execute, Action::*, Command, Outcome},
        load_state, persist,
    };
    let Some(pool) = open_test_pool().await else {
        anyhow::ensure!(std::env::var_os("PRIVCHAT_TEST_DATABASE_URL").is_none(), "test database unavailable");
        return Ok(());
    };
    let (a, b) = (990191, 990192);
    let pair = [a, b];
    cleanup(&pool, &pair).await;
    ensure_user(&pool, a, "relplan_a", "Plan A").await;
    ensure_user(&pool, b, "relplan_b", "Plan B").await;
    let apply = Apply {
        message: Some("hello".into()),
        source: Some("search".into()),
        source_id: None,
    };
    for (actor, peer, action) in [
        (a, b, apply.clone()),
        (a, b, Recall),
        (a, b, apply.clone()),
        (b, a, Reject),
        (a, b, apply.clone()),
        (b, a, Accept),
        (a, b, Alias(Some("peer".into()))),
        (b, a, Remove),
        (b, a, Block(Some("test".into()))),
        (b, a, Unblock),
        (a, b, AdminBefriend),
        (b, a, Remove),
    ] {
        let q = Command::new(actor as u64, peer as u64, action.clone())?;
        let mut tx = pool.begin().await?;
        let before = load_state(&mut tx, pair).await?;
        tx.rollback().await?;
        let (_, image) = execute(&pool, &q, true).await?;
        let image = image.expect("expected a transition");
        let mut tx = pool.begin().await?;
        assert_eq!(load_state(&mut tx, pair).await?, before);
        persist(&image, &mut tx).await?;
        let after = load_state(&mut tx, pair).await?;
        assert_ne!(after, before);
        tx.commit().await?;
        let mut tx = pool.begin().await?;
        persist(&image, &mut tx).await?;
        assert_eq!(load_state(&mut tx, pair).await?, after);
        tx.commit().await?;
        use privchat_logic::relationship::policy::load;
        let forward = load(&pool, actor, peer, None).await?;
        let reverse = load(&pool, peer, actor, None).await?;
        assert_eq!(forward.friends, reverse.friends);
        assert_eq!(forward.removed, reverse.removed);
        assert_eq!(forward.incoming, reverse.outgoing);
        assert_eq!(forward.outgoing, reverse.incoming);
        use privchat_logic::relationship::read::{load as list, Read, Rows};
        let Rows::Friends(ids) = list(&pool, actor, Read::Friends).await? else { unreachable!() };
        assert_eq!(ids.contains(&peer), forward.friends);
        let Rows::Friendship(row) = list(&pool, actor, Read::Friendship(peer)).await? else { unreachable!() };
        assert_eq!(row.is_some_and(|r| r.2 == 1), forward.friends);
        let Rows::Requests(sent) = list(&pool, actor, Read::Sent).await? else { unreachable!() };
        let Rows::Requests(pending) = list(&pool, peer, Read::Pending).await? else { unreachable!() };
        assert_eq!(sent, pending);
        assert_eq!(!sent.is_empty(), reverse.pending_in);
        let Rows::Blocks(entries) = list(&pool, actor, Read::Blocks).await? else { unreachable!() };
        let Rows::Blocks(entry) = list(&pool, actor, Read::Block(peer)).await? else { unreachable!() };
        let Rows::Count(count) = list(&pool, actor, Read::Count).await? else { unreachable!() };
        assert_eq!(entries, entry);
        assert_eq!(entries.len(), count as usize);
        assert_eq!(!entries.is_empty(), forward.outgoing);
        match action {
            Apply { .. } => assert!(!forward.pending_in && reverse.pending_in),
            Reject | Recall => assert!(!forward.pending_in && !reverse.pending_in),
            Accept | Alias(_) | AdminBefriend => assert!(forward.friends && !forward.removed),
            Remove => assert!(!forward.friends && forward.removed),
            Block(_) => assert!(forward.outgoing && !forward.incoming && forward.removed),
            Unblock => assert!(!forward.outgoing && !forward.incoming && forward.removed),
            ProvisionAssistant => unreachable!("assistant provisioning uses a dedicated system account"),
        }
    }
    let q = Command::new(a as u64, b as u64, apply)?;
    assert!(matches!(execute(&pool, &q, false).await?, (Outcome::Applied(_), None)));
    cleanup(&pool, &pair).await;
    Ok(())
}
