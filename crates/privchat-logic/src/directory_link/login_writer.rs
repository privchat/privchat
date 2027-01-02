//! Committed standalone writes. Regional planning must remain rollback-only.
use crate::{
    directory::{Directory, Principal},
    identity::login::planning,
    remote_projection::bootstrap::{audit_marker, check_writer},
    single_instance_guard::{SingleInstanceGuard, WRITER_DRAIN},
    startup::HAS_RAFT_METADATA,
};
use anyhow::{ensure, Result};
use privchat_internal::directory::{Role, Token};
use sqlx::PgPool;
use uuid::Uuid;

pub async fn mark_login_writer(
    guard: &SingleInstanceGuard,
    cluster: &str,
    node: &str,
    boot: Uuid,
) -> Result<()> {
    guard.mark_writer(audit_marker(cluster, node, boot)).await
}

pub async fn mark_standalone_writer(
    guard: &SingleInstanceGuard,
    cluster: &str,
    node: &str,
    boot: Uuid,
) -> Result<()> {
    mark_login_writer(guard, cluster, node, boot).await?;
    if !crate::privacy::rpc::privacy_writes_frozen() {
        guard
            .mark_writer(crate::remote_projection::bootstrap::privacy_marker(
                cluster, node, boot,
            ))
            .await?;
    }
    Ok(())
}

pub(super) async fn commit(
    pool: &PgPool,
    d: &Directory,
    who: &Principal,
    token: Token,
    data: &[u8],
) -> Result<Vec<u8>> {
    commit_command(pool, d, who, token, Command::Login(data)).await
}

pub(super) enum Command<'a> {
    ApprovalWrite(&'a [u8]),
    PushDevice(&'a [u8], u8),
    PushPreference(&'a [u8]),
    Administer(&'a [u8]),
    CreateAccount(&'a [u8]),
    OwnProfile(&'a [u8]),
    BotFollow(&'a [u8]),
    Reaction(&'a [u8]),
    Privacy(i64, u8, u8),
    PlatformSearch(bool),
    Revoke(&'a [u8]),
    CommitGroup(&'a [u8]),
    StandaloneMember(&'a [u8]),
    Room(&'a [u8], u8),
    Pin(&'a [u8], bool),
    GroupProfile(&'a [u8]),
    UserQr(&'a [u8]),
    GroupQr(&'a [u8]),
    GroupWrite(&'a [u8]),
    Presence(crate::presence::link::Request, bool),
    WriterReady(bool),
    AdvanceRead([i64; 4]),
    ExpireClientKeys(bool),
    Sweep(bool, Option<i64>),
    RecordDelivery(privchat_internal::timeline::DeliveryCheck, Option<u64>),
    StandaloneNotices(&'a [u8]),
    DispatchComplete(bool, &'a [u8]),
    DispatchMaintenance(bool, u8, u16),
    DispatchClaim(bool, i64, u8, Uuid),
    DispatchRecovery(bool, &'a [u8]),
    MessageCommit(&'a [u8]),
    GroupJoin([i64; 3]),
    CallEffect(&'a [u8], bool, &'a crate::call_store::config::CallConfig),
    CallRtc(&'a [u8], bool, &'a crate::call_store::config::CallConfig),
    CallPeer(&'a [u8], bool, &'a crate::call_store::config::CallConfig),
    CallMutation(&'a [u8], bool, &'a crate::call_store::config::CallConfig),
    CallInvite(&'a [u8], bool, &'a crate::call_store::config::CallConfig),
    CallRead(bool, i64, Option<i64>),
    CallBinding(&'a [u8], bool),
    CallDelivery(&'a dyn crate::call_push::CallPushProvider, bool, u8),
    Refresh(&'a [u8]),
    Device(&'a [u8]),
    Relationship(&'a [u8]),
    Login(&'a [u8]),
    Preference(i64, i64, u8),
    OpenDirect(i64, i64, Option<&'a str>, Option<&'a str>),
}

#[derive(Clone, Copy)]
struct MessageLocks {
    fence: i32,
    body: i32,
}

impl MessageLocks {
    async fn begin(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<Self> {
        // Read the session limit before installing the short fence. PostgreSQL
        // reports lock_timeout in milliseconds, including zero for unlimited.
        let (body, fence, _): (i32, i32, String) = sqlx::query_as(
            "WITH limits AS MATERIALIZED (
                 SELECT LEAST(NULLIF((EXTRACT(EPOCH FROM current_setting('lock_timeout')::interval)
                        * 1000)::bigint,0),1000)::int AS body
             )
             SELECT body, LEAST(body,200), set_config('lock_timeout',LEAST(body,200)::text,true)
             FROM limits",
        )
        .fetch_one(&mut **tx)
        .await?;
        Ok(Self { body, fence })
    }

    async fn switch(self, tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, body: bool) -> Result<()> {
        if self.body != self.fence {
            sqlx::query("SELECT set_config('lock_timeout',$1::int::text,true)")
                .bind(if body { self.body } else { self.fence })
                .execute(&mut **tx)
                .await?;
        }
        Ok(())
    }
}

pub(super) async fn commit_command(
    pool: &PgPool,
    d: &Directory,
    who: &Principal,
    token: Token,
    command: Command<'_>,
) -> Result<Vec<u8>> {
    ensure!(who.role == Role::Msg, "wrong standalone writer role");
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    let message_locks = if matches!(&command, Command::MessageCommit(_)) {
        Some(MessageLocks::begin(&mut tx).await?)
    } else {
        sqlx::query("SET LOCAL lock_timeout = '200ms'")
            .execute(&mut *tx)
            .await?;
        None
    };
    // A replacement guard waits for this transaction before starting any
    // business services, including the first regional bootstrap.
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(WRITER_DRAIN)
        .execute(&mut *tx)
        .await?;
    // Push tokens are delivery state, never Raft log payloads. Authorize the
    // active coordinator and prevent projector rebinding until commit.
    let regional = matches!(&command, Command::PushDevice(_, 145) | Command::Room(_, 114) | Command::Pin(_, true) | Command::WriterReady(true) | Command::DispatchRecovery(true, _) | Command::DispatchClaim(true, ..) | Command::DispatchMaintenance(true, ..) | Command::DispatchComplete(true, _) | Command::Presence(_, true) | Command::CallEffect(_,true,_) | Command::CallRtc(_,true,_) | Command::CallPeer(_,true,_) | Command::CallMutation(_,true,_) | Command::CallInvite(_, true, _) | Command::CallRead(true, ..) | Command::ExpireClientKeys(true) | Command::Sweep(true, _) | Command::CallBinding(_, true) | Command::CallDelivery(_, true, _));
    let marker = if regional {
        let term: i64 = sqlx::query_scalar(
            "SELECT p.term FROM public.privchat_raft_projector p
             JOIN public.privchat_raft_cursor c USING(slot,term)
             WHERE p.slot=1 AND p.cluster=$1 AND p.node=$2 AND p.boot=$3 AND p.recovered_term=p.term FOR SHARE OF p",
        )
        .bind(d.cluster()).bind(&who.node).bind(token.boot).fetch_one(&mut *tx).await?;
        ensure!(term > 0, "invalid call writer term");
        crate::remote_projection::bootstrap::marker(d.cluster(), &who.node, token.boot, term)
    } else {
        ensure!(
            !sqlx::query_scalar::<_, bool>(HAS_RAFT_METADATA)
                .fetch_one(&mut *tx)
                .await?,
            "standalone writes disabled on Raft database"
        );
        audit_marker(d.cluster(), &who.node, token.boot)
    };
    check_writer(&mut tx, marker).await?;
    let mut invalid = None;
    let reply = match command {
        Command::PushDevice(data, kind) => crate::identity::push::registration::apply(&mut tx, data, kind).await?,
        Command::PushPreference(data) => crate::identity::push::preference::apply(&mut tx, data, 138).await?,
        Command::Administer(data) => crate::identity::account::admin::serve(&mut tx, data, false).await?,
        Command::CreateAccount(data) => crate::identity::create::serve(&mut tx, data, false).await?,
        Command::OwnProfile(data) => crate::identity::account::profile::serve(&mut tx, data, false).await?,
        Command::BotFollow(data) => crate::channel::bot::serve(&mut tx, data, false).await?,
        Command::Reaction(data) => crate::message_commit::reaction::serve(&mut tx, data, 122).await?,
        Command::Privacy(user,mask,values) => crate::privacy::plan::commit(&mut tx,user,mask,values).await?,
        Command::PlatformSearch(enabled) => {
            crate::privacy::persist_search(&mut tx, enabled, chrono::Utc::now().timestamp_millis()).await?;
            vec![1 + u8::from(enabled), u8::from(enabled)]
        }
        Command::Revoke(data) => crate::message_commit::revoke::serve(&mut tx, data, false).await?,
        Command::CommitGroup(data) => crate::channel::GroupIntent::write_reply(&mut tx, data).await?,
        Command::StandaloneMember(data) => crate::membership::admin::serve(&mut tx, data).await?,
        Command::Room(data, method) => crate::channel::room::serve(&mut tx, data, method).await?,
        Command::Pin(data, regional) => crate::channel::pin::serve(&mut tx, data, regional).await?,
        Command::ApprovalWrite(data) => crate::approval::write::write_reply(&mut tx, data).await?,
        Command::GroupProfile(data) => crate::channel::profile::write_reply(&mut tx, data).await?,
        Command::UserQr(data) => crate::channel::user_qr::write_reply(&mut tx, data).await?,
        Command::GroupQr(data) => crate::channel::qr::write_reply(&mut tx, data).await?,
        Command::GroupWrite(data) => crate::channel::policy::write_in(&mut tx, data).await?,
        Command::Presence(request, _) => request.write(&mut tx).await?,
        // No business mutation. Both marker checks and the final lease
        // check must succeed before the reply can leave this transaction.
        Command::WriterReady(regional) => vec![1, if regional { 95 } else { 94 }],
        Command::AdvanceRead(ids) => crate::read_cursor::access::serve(&mut tx, ids).await?,
        Command::ExpireClientKeys(regional) => {
            let count = crate::message_retention::batch(&mut tx).await?;
            let mut reply = vec![1, if regional {72} else {71}];
            reply.extend(count.to_be_bytes());
            reply
        }
        Command::GroupJoin(ids) => {
            let Some(reply) = crate::membership::join_notice::commit_reply(&mut tx, ids).await? else {
                // Discard even the provisional zero PTS row on a duplicate.
                tx.rollback().await?;
                return Ok(vec![1, 0]);
            };
            reply
        }
        Command::RecordDelivery(q, channel) => crate::delivery::serve_standalone(&mut tx, q, channel).await?,
        Command::DispatchRecovery(regional, data) =>
            crate::dispatch::recovery::serve(&mut tx, regional, data).await?,
        Command::DispatchClaim(regional, event, limit, id) =>
            crate::dispatch::claim::serve(&mut tx, token.lease, regional, event, limit, id).await?,
        Command::DispatchMaintenance(regional, op, limit) => crate::dispatch::wire::maintain_in(&mut tx, regional, op, limit).await?,
        Command::DispatchComplete(regional, data) => crate::dispatch::wire::serve(&mut tx, regional, data).await?,
        Command::StandaloneNotices(data) => crate::notices::serve_standalone(&mut tx, token.lease, data).await?,
        Command::MessageCommit(data) => {
            let limits = message_locks.ok_or_else(|| anyhow::anyhow!("missing lock limits"))?;
            limits.switch(&mut tx, true).await?;
            let (success, reply) = crate::message_commit::wire::serve(&mut tx, data).await?;
            if !success {
                tx.rollback().await?;
                return Ok(reply);
            }
            limits.switch(&mut tx, false).await?;
            reply
        }
        Command::CallEffect(data, mode, config) => {
            crate::call_store::effects::serve(&mut tx, data, mode, config, token.boot).await?
        }
        Command::CallRtc(data, mode, config) => {
            crate::call_store::rtc::serve(&mut tx, data, mode, config).await?
        }
        Command::CallPeer(data, mode, config) => {
            crate::call_store::peer::serve(&mut tx, data, mode, config).await?
        }
        Command::CallMutation(data, mode, config) => {
            crate::call_store::mutation::serve(&mut tx, data, mode, config).await?
        }
        Command::CallInvite(data, mode, config) => {
            crate::call_store::invite::serve(&mut tx, data, mode, config).await?
        }
        Command::CallRead(mode, actor, call) => {
            crate::call_store::reads::serve(&mut tx, mode, actor, call).await?
        }
        Command::Sweep(_, call) => {
            let changed = if let Some(id) = call {
                crate::call_store::sweep_one(&mut tx, id).await?
            } else {
                crate::call_store::sweep_peer(&mut tx).await?;
                false
            };
            vec![u8::from(changed)]
        }
        Command::CallDelivery(provider, mode, attempts) => {
            let (worked, token) = crate::call_push::dispatch_in(&mut tx, provider, attempts.into()).await?;
            invalid = token;
            vec![1, mode as u8, attempts, worked as u8]
        }
        Command::CallBinding(data, mode) => crate::call_push::serve(&mut tx, data, mode).await?,
        Command::Refresh(data) => crate::identity::refresh::store::standalone(&mut tx, data).await?,
        Command::Device(data) => crate::identity::device::command::standalone(&mut tx, data).await?,
        Command::Relationship(data) => crate::relationship::command::standalone(&mut tx, data).await?,
        Command::Login(data) => planning::write(&mut tx, data).await?,
        Command::OpenDirect(left, right, source, source_id) => {
            let (row, created) =
                crate::channel::DirectRow::open_in(&mut tx, left, right, source, source_id).await?;
            let mut reply = row.reply()?;
            reply[0] = if created { 2 } else { 1 };
            reply
        }
        Command::Preference(channel, user, op) => {
            crate::channel::preference::write_standalone(&mut tx, channel, user, op).await?;
            let mut reply = Vec::with_capacity(17);
            reply.extend(channel.to_be_bytes());
            reply.extend(user.to_be_bytes());
            reply.push(op);
            reply
        }
    };
    // Lock the current lease only after the possibly contended business write.
    // Recheck expiration after waiting for an in-flight directory update.
    let live: bool = sqlx::query_scalar(
        "SELECT expires_at > clock_timestamp() FROM (
           SELECT s.expires_at FROM public.privchat_service_directory d
           JOIN public.privchat_service_slots s USING(cluster)
           JOIN public.privchat_service_registrations r USING(cluster,role,node,generation)
           WHERE d.cluster=$1 AND d.epoch=$2 AND s.role=$3 AND s.node=$4
             AND s.generation=$5 AND s.lease_id=$6 AND r.boot_id=$7
             AND s.endpoint=$8 AND s.capabilities=$9 AND (s.ready & 1)=1
             AND NOT s.draining AND NOT s.retired
           FOR SHARE OF d,s
         ) AS current_grant",
    )
    .bind(d.cluster())
    .bind(token.epoch)
    .bind(who.role as i16)
    .bind(&who.node)
    .bind(token.generation)
    .bind(token.lease)
    .bind(token.boot)
    .bind(who.address.to_string())
    .bind(who.capabilities)
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or(false);
    ensure!(live, "expired business writer");
    check_writer(&mut tx, marker).await?;
    tx.commit().await?;
    if let Some(token) = invalid {
        token.remove(pool).await?;
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::login::{planning::Request, CreateLoginLogRequest};
    use std::time::Duration;

    #[tokio::test]
    #[ignore = "requires PRIVCHAT_TEST_DIRECTORY_URL for a disposable database"]
    async fn message_lock_phases() -> Result<()> {
        use sqlx::Connection;
        let url = std::env::var("PRIVCHAT_TEST_DIRECTORY_URL")?;
        let mut conn = sqlx::PgConnection::connect(&url).await?;
        for (session, fence, body) in [(0, 200, 1000), (125, 125, 125), (350, 200, 350), (5000, 200, 1000)] {
            sqlx::query("SELECT set_config('lock_timeout',$1::int::text,false)")
                .bind(session)
                .execute(&mut conn)
                .await?;
            let mut tx = conn.begin().await?;
            let limits = MessageLocks::begin(&mut tx).await?;
            let query = "SELECT setting::int FROM pg_settings WHERE name='lock_timeout'";
            for (phase, expected) in [(None, fence), (Some(true), body), (Some(false), fence)] {
                if let Some(body) = phase {
                    limits.switch(&mut tx, body).await?;
                }
                assert_eq!(sqlx::query_scalar::<_, i32>(query).fetch_one(&mut *tx).await?, expected);
            }
            if session == 0 {
                tx.commit().await?;
            } else {
                tx.rollback().await?;
            }
            assert_eq!(sqlx::query_scalar::<_, i32>(query).fetch_one(&mut conn).await?, session);
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PRIVCHAT_TEST_DIRECTORY_URL pointing at an empty disposable database"]
    async fn standalone_writer_fences() -> Result<()> {
        let url = std::env::var("PRIVCHAT_TEST_DIRECTORY_URL")?;
        let pool = PgPool::connect(&url).await?;
        let mut conn = pool.acquire().await?;
        crate::migrate::apply_pending(&mut conn, |_| {}).await?;
        drop(conn);
        let d = Directory::open(pool.clone(), "audit".into()).await?;
        let who = Principal {
            role: Role::Msg,
            node: "first".into(),
            address: "127.0.0.1:9111".parse()?,
            capabilities: 3,
        };
        let boot = Uuid::new_v4();
        let grant = d
            .register(&who, d.version().await?.epoch, boot, Uuid::new_v4(), None)
            .await?
            .token;
        d.renew(&who, grant, 1, 1).await?;
        let user = 45678910_i64;
        let device = Uuid::new_v4();
        sqlx::query("INSERT INTO privchat_users(user_id,username,display_name,qr_key) VALUES ($1,'audit','audit','audit01234567890')")
            .bind(user).execute(&pool).await?;
        sqlx::query(
            "INSERT INTO privchat_devices(device_id,user_id,device_type) VALUES($1,$2,'test')",
        )
        .bind(device)
        .bind(user)
        .execute(&pool)
        .await?;
        let request = || {
            Request::Create(Box::new(CreateLoginLogRequest {
                user_id: user,
                device_id: device,
                token_jti: Uuid::new_v4().to_string(),
                token_created_at: 11,
                device_type: "desktop".into(),
                device_name: None,
                device_model: None,
                os_version: None,
                app_id: "test".into(),
                app_version: None,
                ip_address: "::1".into(),
                user_agent: None,
                login_method: "test".into(),
                auth_source: None,
                status: 0,
                risk_score: 0,
                is_new_device: false,
                is_new_location: false,
                risk_factors: None,
                metadata: None,
            }))
        };
        let Request::Create(login) = request() else {
            unreachable!()
        };
        let req = Request::QueueLogin(login);
        assert!(req.execute(&pool).await.is_err());
        let Request::Create(login) = request() else {
            unreachable!()
        };
        let req = Request::QueueLogin(login);
        let data = req.encode()?;
        for sql in [
            "INSERT INTO privchat_users(user_id,username,qr_key) VALUES(45678911,'peer','auditpeer')",
            "INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id,direct_user2_id) VALUES(234,0,45678910,45678911)",
            "INSERT INTO privchat_channel_participants(channel_id,user_id) VALUES(234,45678910)",
        ] {sqlx::query(sql).execute(&pool).await?;}
        use crate::channel::policy::{Mutation, Patch};
        sqlx::query("INSERT INTO privchat_groups(group_id,name,owner_id,qr_key) VALUES (235,'settings',$1,'group235')")
            .bind(user).execute(&pool).await?;
        sqlx::query("INSERT INTO privchat_group_members(group_id,user_id,role) VALUES(235,$1,0),(235,45678911,1)")
            .bind(user).execute(&pool).await?;
        let encode = |actor:i64, change:Mutation| bincode::DefaultOptions::new()
            .with_fixint_encoding().with_big_endian().serialize(&(1u8,235i64,actor,change));
        let patch = || Mutation::Settings {patch:Patch::default(), description:Some("owner".into()),
            announcement:Some("news".into()), max_members:Some(9)};
        let owner_data = encode(user, patch())?;
        let admin_data = encode(45678911, patch())?;
        let mute_data = encode(45678911, Mutation::Mute(true))?;
        let settings = || commit_command(&pool, &d, &who, grant, Command::GroupWrite(&owner_data));
        assert!(settings().await.is_err());
        let set_pin =
            |op| commit_command(&pool, &d, &who, grant, Command::Preference(234, user, op));
        let state = || {
            sqlx::query_as::<_,(bool,i64)>("SELECT is_pinned,sync_version FROM privchat_user_channels WHERE channel_id=234 AND user_id=45678910").fetch_one(&pool)
        };
        let open = || {
            commit_command(
                &pool,
                &d,
                &who,
                grant,
                Command::OpenDirect(user, user + 2, Some("search"), Some("id")),
            )
        };
        sqlx::query("INSERT INTO privchat_users(user_id,username,qr_key) VALUES(45678912,'other','otherqr')")
            .execute(&pool).await?;
        use bincode::Options;
        use privchat_protocol::rpc::call::{CallPushPlatform, CallPushRegisterRequest};
        let push_id = Uuid::new_v4();
        sqlx::query("INSERT INTO privchat_devices(device_id,user_id,device_type) VALUES($1,$2,'android')")
            .bind(push_id).bind(user).execute(&pool).await?;
        let push_data = bincode::DefaultOptions::new().with_fixint_encoding().with_big_endian()
            .serialize(&(Uuid::new_v4(), crate::call_push::Binding {
                actor: user, device: push_id, version: 1,
                registration: Some(CallPushRegisterRequest {
                    platform: CallPushPlatform::Fcm, token: Uuid::new_v4().to_string(),
                }),
            }))?;
        let bind = || commit_command(&pool, &d, &who, grant, Command::CallBinding(&push_data, false));
        assert!(bind().await.is_err());
        let fixture = crate::call_push::provider::CallHttpPushProvider::loopback_fixture("http://127.0.0.1:1")?;
        let deliver = || commit_command(&pool, &d, &who, grant, Command::CallDelivery(&fixture, false, 3));
        assert!(deliver().await.is_err());
        let guard = SingleInstanceGuard::acquire(&url).await?;
        assert!(open().await.is_err());
        assert!(commit(&pool, &d, &who, grant, &data).await.is_err());
        assert!(set_pin(4).await.is_err());
        mark_login_writer(&guard, d.cluster(), &who.node, boot).await?;
        commit_command(&pool, &d, &who, grant, Command::GroupWrite(&admin_data)).await?;
        assert!(sqlx::query_scalar::<_,bool>("SELECT description IS NULL FROM privchat_groups WHERE group_id=235")
            .fetch_one(&pool).await?);
        settings().await?;
        commit_command(&pool, &d, &who, grant, Command::GroupWrite(&mute_data)).await?;
        assert!(sqlx::query_scalar::<_,bool>("SELECT description='owner' AND max_members=9 AND settings->>'announcement'='news' AND all_muted FROM privchat_groups WHERE group_id=235")
            .fetch_one(&pool).await?);
        assert_eq!(deliver().await?, [1, 0, 3, 0]);
        bind().await?;
        let count:i64 = sqlx::query_scalar("SELECT count(*) FROM privchat_call_push_devices WHERE user_id=$1 AND device_id=$2")
            .bind(user).bind(push_id).fetch_one(&pool).await?;
        assert_eq!(count, 1);
        for table in ["cursor", "routes", "retired", "projector"] {
            sqlx::query(&format!("CREATE TABLE privchat_raft_{table}(slot int)"))
                .execute(&pool)
                .await?;
            assert!(commit(&pool, &d, &who, grant, &data).await.is_err());
            assert!(set_pin(4).await.is_err());
            assert!(open().await.is_err());
            assert!(bind().await.is_err());
            assert!(settings().await.is_err());
            assert!(deliver().await.is_err());
            sqlx::query(&format!("DROP TABLE privchat_raft_{table}"))
                .execute(&pool)
                .await?;
        }
        sqlx::query("ALTER TABLE privchat_user_channels ADD CONSTRAINT fail_second CHECK(user_id<>45678912)")
            .execute(&pool).await?;
        assert!(open().await.is_err());
        let counts = || {
            sqlx::query_as::<_, (i64, i64, i64)>(
                "SELECT
            (SELECT count(*) FROM privchat_channels WHERE direct_user2_id=45678912),
            (SELECT count(*) FROM privchat_channel_participants WHERE user_id=45678912),
            (SELECT count(*) FROM privchat_user_channels WHERE user_id IN (45678910,45678912))",
            )
            .fetch_one(&pool)
        };
        assert_eq!(counts().await?, (0, 0, 0));
        sqlx::query("ALTER TABLE privchat_user_channels DROP CONSTRAINT fail_second")
            .execute(&pool)
            .await?;
        let (a, b) = tokio::try_join!(open(), open())?;
        assert!(matches!((a[0], b[0]), (1, 2) | (2, 1)));
        assert_eq!(a[1..], b[1..]);
        assert_eq!(counts().await?, (1, 1, 2));
        sqlx::query("UPDATE privchat_user_channels SET is_pinned=true,unread_count=9 WHERE user_id=45678910").execute(&pool).await?;
        sqlx::query("DELETE FROM privchat_user_channels WHERE user_id=45678912")
            .execute(&pool)
            .await?;
        let repaired = open().await?;
        assert_eq!(repaired[0], 1);
        assert_eq!(repaired[1..], a[1..]);
        assert_eq!(counts().await?, (1, 1, 2));
        assert!(sqlx::query_scalar::<_,bool>("SELECT is_pinned AND unread_count=9 FROM privchat_user_channels WHERE user_id=45678910").fetch_one(&pool).await?);
        assert!(state().await.is_err());
        assert_eq!(set_pin(4).await?.len(), 17);
        let pinned = state().await?;
        assert!(pinned.0);
        set_pin(4).await?;
        assert_eq!(state().await?, pinned);
        assert!(commit_command(
            &pool,
            &d,
            &who,
            grant,
            Command::Preference(234, user + 1, 4)
        )
        .await
        .is_err());
        let first = commit(&pool, &d, &who, grant, &data).await?;
        let planning::Reply::Login { row, created: true } = req.decode_reply(&first)? else {
            anyhow::bail!("missing first login")
        };
        let retry = commit(&pool, &d, &who, grant, &data).await?;
        assert!(matches!(
            req.decode_reply(&retry)?,
            planning::Reply::Login { created: false, .. }
        ));
        let claim = Request::ClaimNotices;
        let bytes = claim.encode()?;
        for expected in [1, 0] {
            let reply = commit(&pool, &d, &who, grant, &bytes).await?;
            let planning::Reply::Notices(rows) = claim.decode_reply(&reply)? else {
                anyhow::bail!("missing login notice batch")
            };
            assert_eq!(rows.len(), expected);
            if expected == 1 {
                assert_eq!(rows[0].log_id, row.log_id);
                assert_eq!(rows[0].user_id, user);
            }
        }
        let note = Request::Notify {
            id: row.log_id,
            method: "push".into(),
            at: 42,
        }
        .encode()?;
        commit(&pool, &d, &who, grant, &note).await?;
        commit(&pool, &d, &who, grant, &note).await?;
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM privchat_login_notices")
            .fetch_one(&pool)
            .await?;
        assert_eq!(left, 0);
        // Skip live locks, retain fresh and business claims, then verify a
        // post-delete lease refusal rolls back the last eligible row.
        sqlx::query("INSERT INTO privchat_message_dedup(dedup_key,message_id,created_at)
            VALUES ('client:locked',1,0),('client:expired',2,1),('client:fresh',3,now_millis()),
                   ('payment:forever',4,0),('call-summary:old',5,0),('assistant-welcome:old',6,0),
                   ('service-notice:old',7,0)").execute(&pool).await?;
        let mut locked = pool.begin().await?;
        sqlx::query("SELECT 1 FROM privchat_message_dedup WHERE dedup_key='client:locked' FOR UPDATE")
            .execute(&mut *locked).await?;
        let expire = || commit_command(&pool, &d, &who, grant, Command::ExpireClientKeys(false));
        assert_eq!(expire().await?, [1, 71, 0, 0, 0, 1]);
        assert_eq!(expire().await?, [1, 71, 0, 0, 0, 0]);
        locked.rollback().await?;
        d.drain(&who, grant).await?;
        assert!(expire().await.is_err());
        let retained: Vec<i64> = sqlx::query_scalar(
            "SELECT message_id FROM privchat_message_dedup WHERE message_id BETWEEN 1 AND 7 ORDER BY 1",
        ).fetch_all(&pool).await?;
        assert_eq!(retained, [1,3,4,5,6,7]);
        assert!(set_pin(3).await.is_err());
        assert!(open().await.is_err());
        assert_eq!(state().await?, pinned);
        assert!(commit(&pool, &d, &who, grant, &request().encode()?)
            .await
            .is_err());
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM privchat_login_logs WHERE user_id=$1")
                .bind(user)
                .fetch_one(&pool)
                .await?;
        assert_eq!(count, 1);

        let mut tx = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
            .bind(WRITER_DRAIN)
            .execute(&mut *tx)
            .await?;
        drop(guard);
        let replacement = SingleInstanceGuard::acquire(&url);
        tokio::pin!(replacement);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut replacement)
                .await
                .is_err()
        );
        tx.rollback().await?;
        let _new_guard = tokio::time::timeout(Duration::from_secs(3), replacement).await??;
        Ok(())
    }
}
