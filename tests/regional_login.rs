//! Exercise audit replay with synthetic records in two isolated databases.
mod common;
#[path = "common/recording_authority.rs"]
mod recording;
use anyhow::Result;
#[path = "common/regional_device.rs"]
mod devices;
use devices::{fixture, sample, USER};
use privchat::{auth::DeviceManagerDb, regional};
use recording::{project, Recorder};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};

use privchat::repository::{CreateLoginLogRequest, LoginLogRepository};
async fn rows(pool: &PgPool) -> Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT to_jsonb(l)::text FROM privchat_login_logs l ORDER BY log_id")
            .fetch_all(pool)
            .await?,
    )
}
#[tokio::test]
async fn login_audit_order_reconnect_and_notification_replay() -> Result<()> {
    let (_a, src) = fixture("audit_source").await?;
    let (_b, dst) = fixture("audit_restore").await?;
    let recorder = Arc::new(Recorder {
        pool: src.clone(),
        log: Mutex::new(vec![]),
    });
    regional::install(recorder.clone())?;
    let device = sample();
    DeviceManagerDb::new(privchat_logic::identity::sessions::Sessions::embedded(
        Arc::new(src.clone()),
    ))
    .register_or_update_device(&device)
    .await?;
    let logs = LoginLogRepository::new(Arc::new(src.clone()));
    let mut req = login_request(privchat::auth::parse_device_id(&device.device_id)?);
    sqlx::query("ALTER TABLE privchat_login_logs ADD CONSTRAINT reject_audit CHECK(false)")
        .execute(&src)
        .await?;
    assert!(logs.create(req.clone()).await.is_err());
    assert!(
        privchat_logic::identity::login::standalone::token_owner(&src, &req.token_jti)
            .await?
            .is_none()
    );
    assert!(rows(&src).await?.is_empty());
    assert_eq!(recorder.log.lock().unwrap().len(), 1);
    sqlx::query("ALTER TABLE privchat_login_logs DROP CONSTRAINT reject_audit")
        .execute(&src)
        .await?;
    let (a, b) = tokio::try_join!(logs.create(req.clone()), logs.create(req.clone()))?;
    assert_eq!(a.log_id, b.log_id);
    assert!(a.is_new_device);
    let mut mismatch = req.clone();
    mismatch.device_id = privchat::auth::parse_device_id(&sample().device_id)?;
    assert!(logs.create(mismatch).await.is_err());
    logs.mark_notification_sent(a.log_id, "push", 200).await?;
    logs.mark_notification_sent(a.log_id, "push", 200).await?;
    assert!(logs
        .mark_notification_sent(a.log_id, "chat", 201)
        .await
        .is_err());
    req.token_jti = "audit-id-2".into();
    req.risk_factors = Some(vec!["fixture".into()]);
    assert!(!logs.create(req).await?.is_new_device);
    let journal = recorder.log.lock().unwrap().clone();
    assert_eq!(journal.len(), 4);
    // A crash after projection but before notification must preserve exactly
    // one job. Replaying the creation after a receipt must not resurrect it.
    {
        use privchat_logic::identity::login::{planning, LoginAudit};
        use regional::Image;
        let (_c, recovered) = fixture("audit_queued").await?;
        project(&recovered, &journal[0]).await?;
        let Image::LoginAudit(LoginAudit::Created(row)) = serde_json::from_slice(&journal[1])?
        else {
            anyhow::bail!("missing login creation")
        };
        let ack = serde_json::to_vec(&Image::LoginAudit(LoginAudit::Notified {
            user: row.user_id,
            id: row.log_id,
            method: "system".into(),
            at: 987,
        }))?;
        let queued = serde_json::to_vec(&Image::LoginAudit(LoginAudit::Queued(row)))?;
        project(&recovered, &queued).await?;
        project(&recovered, &queued).await?;
        for expected in [1, 0] {
            let data = planning::claim_notices(&recovered).await?;
            let planning::Reply::Notices(rows) =
                planning::Request::ClaimNotices.decode_reply(&data)?
            else {
                anyhow::bail!("missing notices")
            };
            assert_eq!(rows.len(), expected);
        }
        project(&recovered, &ack).await?;
        project(&recovered, &queued).await?;
        project(&recovered, &ack).await?;
        let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM privchat_login_notices")
            .fetch_one(&recovered)
            .await?;
        assert_eq!(pending, 0);
    }
    assert!(project(&dst, &journal[1]).await.is_err());
    project(&dst, &journal[0]).await?;
    assert!(project(&dst, &journal[2]).await.is_err());
    for entry in &journal[1..] {
        project(&dst, entry).await?;
    }
    for entry in &journal[1..] {
        project(&dst, entry).await?;
    }
    assert_eq!(rows(&src).await?, rows(&dst).await?);
    assert_eq!(rows(&dst).await?.len(), 2);
    sqlx::query("UPDATE privchat_login_logs SET risk_score=80 WHERE log_id=$1")
        .bind(a.log_id)
        .execute(&dst)
        .await?;
    assert!(project(&dst, &journal[1]).await.is_err());
    Ok(())
}

#[tokio::test]
async fn system_sender_demotion_serializes_with_admission() -> Result<()> {
    use privchat_logic::identity::system_sender::lock_authorized;
    let (_db, pool) = fixture("sender_role").await?;
    let update = "UPDATE privchat_users SET user_type=$1 WHERE user_id=$2";
    sqlx::query(update)
        .bind(2_i16)
        .bind(USER as i64)
        .execute(&pool)
        .await?;

    let mut admitted = pool.begin().await?;
    assert!(lock_authorized(&mut admitted, USER).await?);
    let mut demotion = pool.begin().await?;
    sqlx::query("SET LOCAL lock_timeout='150ms'")
        .execute(&mut *demotion)
        .await?;
    let blocked = sqlx::query(update)
        .bind(0_i16)
        .bind(USER as i64)
        .execute(&mut *demotion)
        .await
        .unwrap_err();
    assert_eq!(
        blocked.as_database_error().unwrap().code().as_deref(),
        Some("55P03")
    );
    demotion.rollback().await?;
    admitted.commit().await?;

    let mut demotion = pool.begin().await?;
    sqlx::query(update)
        .bind(0_i16)
        .bind(USER as i64)
        .execute(&mut *demotion)
        .await?;
    let mut racing = pool.begin().await?;
    let blocked = lock_authorized(&mut racing, USER).await.unwrap_err();
    let db = blocked
        .downcast_ref::<sqlx::Error>()
        .unwrap()
        .as_database_error()
        .unwrap();
    assert_eq!(db.code().as_deref(), Some("55P03"));
    racing.rollback().await?;
    demotion.commit().await?;
    let mut rejected = pool.begin().await?;
    assert!(!lock_authorized(&mut rejected, USER).await?);
    rejected.rollback().await?;
    Ok(())
}

fn login_request(device_id: uuid::Uuid) -> CreateLoginLogRequest {
    CreateLoginLogRequest {
        user_id: USER as i64,
        device_id,
        token_jti: "audit-id-1".into(),
        token_created_at: 123,
        device_type: "linux".into(),
        device_name: Some("fixture".into()),
        device_model: None,
        os_version: None,
        app_id: "fixture".into(),
        app_version: None,
        ip_address: "192.0.2.1".into(),
        user_agent: None,
        login_method: "connect".into(),
        auth_source: None,
        status: 0,
        risk_score: 5,
        is_new_device: false,
        is_new_location: false,
        risk_factors: None,
        metadata: None,
    }
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires a prebuilt Logic binary and disposable PostgreSQL"]
async fn remote_login_access_without_msg_pool() -> Result<()> {
    use privchat_internal::{
        directory::Role,
        directory_agent::{Agent, Settings},
    };
    use privchat_logic::identity::login::{
        access::Mode,
        history::{Answer, Request},
        planning,
    };
    use privchat_logic::single_instance_guard::SingleInstanceGuard;
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        process::{Child, Command},
        time::Duration,
    };
    use uuid::Uuid;
    struct Logic(Child);
    impl Drop for Logic {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let (db, pool) = fixture("audit_remote").await?;
    // The replay test installs a process-wide Authority. Keep this independent
    // fixture outside its proposal path, even when both run in one process.
    let mut req = login_request(Uuid::new_v4());
    sqlx::query(
        "INSERT INTO privchat_devices(device_id,user_id,device_type) VALUES($1,$2,'linux')",
    )
    .bind(req.device_id)
    .bind(req.user_id)
    .execute(&pool)
    .await?;
    let tmp = tempfile::tempdir()?;
    let path = |name: &str| tmp.path().join(name);
    let mut params = CertificateParams::new(Vec::<String>::new())?;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(params, KeyPair::generate()?)?;
    fs::write(path("ca"), ca.pem())?;
    let leaf = |name: &str| -> Result<String> {
        let key = KeyPair::generate()?;
        let cert = CertificateParams::new(vec!["localhost".into()])?.signed_by(&key, &ca)?;
        fs::write(path(name), cert.pem())?;
        let file = path(&format!("{name}.key"));
        fs::write(&file, key.serialize_pem())?;
        fs::set_permissions(file, fs::Permissions::from_mode(0o600))?;
        Ok(hex::encode(Sha256::digest(cert.der().as_ref())))
    };
    leaf("server")?;
    let cluster = Uuid::new_v4().to_string();
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let bind = listener.local_addr()?;
    let cfg = serde_json::json!({"cluster":cluster,"bind":bind,"certificate":path("server"),"key":path("server.key"),"ca":path("ca"),"peers":[
        {"role":"msg","node":"msg","address":"127.0.0.1:9311","fingerprint":leaf("msg")?,"capabilities":1}],"max_inflight":32});
    fs::write(path("logic.json"), serde_json::to_vec(&cfg)?)?;
    drop(listener);
    let mut cmd = Command::new(std::env::var("PRIVCHAT_TEST_LOGIC_BIN")?);
    cmd.env_clear();
    for key in [
        "DATABASE_URL",
        "PRIVCHAT_MODERATION_DATABASE_URL",
        "PRIVCHAT_CHANNEL_DATABASE_URL",
        "PRIVCHAT_MESSAGE_COMMIT_DATABASE_URL",
        "PRIVCHAT_LOGIN_HISTORY_DATABASE_URL",
        "PRIVCHAT_LOGIN_WRITE_DATABASE_URL",
    ] {
        cmd.env(key, db.url());
    }
    let logic = Logic(
        cmd.args(["--reads", "--config-file"])
            .arg(path("logic.json"))
            .spawn()?,
    );
    let settings = || Settings {
        cluster: cluster.clone(),
        node: "msg".into(),
        server_name: "localhost".into(),
        seeds: vec![bind],
        ca: path("ca"),
        certificate: path("msg"),
        key: path("msg.key"),
    };
    let agent = Agent::start(settings(), Role::Msg, Some("127.0.0.1:9311".parse()?))?;
    let mut view = agent.view();
    let no_pool = || -> Arc<PgPool> { panic!("remote login acquired a Msg pool") };
    assert!(Mode::standalone(None, true).is_err());
    assert!(Mode::Writer(view.clone()).bind(no_pool).is_err());
    view.enable_moderation(&settings())?;
    let trace = Uuid::new_v4();
    let writer = Mode::standalone(Some(view.clone()), true)?.bind(no_pool)?;
    let history = Mode::standalone(Some(view.clone()), false)?.bind(|| Arc::new(pool.clone()))?;
    let mut planner = agent.view();
    planner.enable_moderation_plans(&settings())?;
    use privchat_logic::identity::{refresh::store::Command as Refresh, sessions::Sessions};
    let sessions = Sessions::bind(Some(view.clone()), no_pool)?;
    let plans = Sessions::bind(Some(planner.clone()), no_pool)?;
    use privchat_logic::relationship::{
        access::Access,
        command::{Action, Command as Change, Outcome},
        read::{Read, Rows},
    };
    let no_local = || -> PgPool { panic!("remote relationships acquired a Msg pool") };
    assert!(Access::bind(Some(view.clone()), true, no_local).is_err());
    let relations = Access::bind(Some(view.clone()), false, no_local)?;
    let regional_relations = Access::bind(Some(planner.clone()), true, no_local)?;
    use privchat_logic::{
        application::{Application, JoinMethod, JoinRequest, JoinRequestStatus},
        approval::{
            write::{Command as Write, Reply},
            Answer as ApprovalAnswer, Read as Lookup,
        },
        channel::access::Access as Channels,
    };
    assert!(Channels::bind(Some(view.clone()), true, no_local).is_err());
    assert!(Channels::bind(Some(planner.clone()), false, no_local).is_err());
    let channels = Channels::bind(Some(view.clone()), false, no_local)?;
    let planning = Channels::bind(Some(planner.clone()), true, no_local)?;
    let regional = Mode::Planner(planner).bind(no_pool)?;
    assert!(regional.create(req.clone(), true, trace).await.is_err());
    assert!(writer
        .preview(planning::Request::Create(Box::new(req.clone())), trace)
        .await
        .is_err());
    view.set_ready(true);
    tokio::time::timeout(Duration::from_secs(20), async {
        while !view.serving_confirmed() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    assert!(writer.create(req.clone(), true, trace).await.is_err());
    assert!(rows(&pool).await?.is_empty());
    let guard = SingleInstanceGuard::acquire(&db.url()).await?;
    privchat_logic::directory_link::mark_login_writer(&guard, &cluster, "msg", view.boot_id())
        .await?;
    const PEER: u64 = USER + 1;
    sqlx::query(
        "INSERT INTO privchat_users(user_id,username,qr_key) VALUES($1,'audit_peer','audit_peer')",
    )
    .bind(PEER as i64)
    .execute(&pool)
    .await?;
    let group = (USER + 100) as i64;
    sqlx::query("INSERT INTO privchat_groups(group_id,name,owner_id,qr_key) VALUES($1,'approval',$2,'approval_key_001')")
        .bind(group).bind(USER as i64).execute(&pool).await?;
    sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,group_id) VALUES ($1,1,$1)")
        .bind(group)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO privchat_group_members(group_id,user_id,role) VALUES($1,$2,0)")
        .bind(group)
        .bind(USER as i64)
        .execute(&pool)
        .await?;
    let store = channels.request(trace)?;
    use privchat_logic::channel::{GroupIntent, InitialGroup};
    let intent = || {
        GroupIntent::new(
            InitialGroup {
                owner: USER,
                capacity: 2,
                member_ids: &[PEER],
                name: Some("endpoint"),
                description: None,
            },
            Uuid::new_v4().simple().to_string()[..16].to_owned(),
        )
    };
    assert!(store.group(&intent()?, true).await.is_err());
    let created = store.group(&intent()?, false).await?;
    let channel = created.channel as i64;
    use privchat_internal::moderation::{Audience, Target};
    assert!(store.mute_audience(channel, Target::Group).await.is_err());
    let accounts = privchat::repository::UserRepository::with_authority(channels.clone());
    assert_eq!(accounts.find_by_id(PEER).await?.unwrap().id, PEER);
    let linked = channels.entities(trace);
    assert_eq!(linked.remote().unwrap().trace, trace);
    assert!(linked.channel_snapshot(channel, None).await?.is_some());
    assert!(store
        .preference(channel, USER as i64, 4, true)
        .await
        .is_err());
    assert!(store
        .preference(channel, USER as i64, 4, false)
        .await?
        .is_none());
    let pinned = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT is_pinned FROM privchat_user_channels WHERE channel_id=$1 AND user_id=$2",
        )
        .bind(channel)
        .bind(USER as i64)
        .fetch_one(&pool)
    };
    assert!(pinned().await?);
    store.register_room(group, true, 100).await?;
    assert!(store.room_policy(group).await?);
    assert_eq!(store.revoke_room(group, 7, "a", 2000).await?, 2000);
    assert_eq!(store.revoke_room(group, 7, "a", 1500).await?, 2000);
    let mut pairs = vec![(7, "b".to_owned()); 257];
    pairs[0].1 = "a".into();
    pairs[256].1 = "a".into();
    let times = store.room_cutoffs(group, &pairs).await?;
    assert_eq!(times.len(), 257);
    assert_eq!(times[0], Some(2000));
    assert_eq!(times[256], Some(2000));
    assert!(times[1..256].iter().all(Option::is_none));
    let page = store.channel_index(USER as i64, 0).await?;
    assert!(page
        .iter()
        .any(|&(id, flags)| id == channel && flags & 2 != 0));
    store.finish_index()?;
    let now = chrono::Utc::now();
    let key = Uuid::new_v4().to_string();
    let mut join = JoinRequest {
        request_id: key.clone(),
        group_id: group as u64,
        user_id: PEER,
        method: JoinMethod::MemberInvite {
            inviter_id: USER.to_string(),
        },
        status: JoinRequestStatus::Pending,
        message: None,
        created_at: now,
        updated_at: now,
        expires_at: None,
        handler_id: None,
        reject_reason: None,
    };
    for _ in 0..2 {
        assert!(
            matches!(store.change_approval(Write::Create(join.clone())).await?, Reply::Pending(r) if r.request_id==key)
        );
        join.request_id = Uuid::new_v4().to_string();
    }
    let add = Change::new(USER, PEER, Action::AdminBefriend)?;
    assert!(relations.request(trace).change(&add, true).await.is_err());
    assert!(matches!(
        relations.request(trace).change(&add, false).await?,
        (Outcome::Changed(true), None)
    ));
    let friends = relations
        .request(trace)
        .read(USER as i64, Read::Friends)
        .await?;
    assert!(matches!(friends, Rows::Friends(ref ids) if ids == &[PEER as i64]));
    let (page, more) = relations.request(trace).friends(USER, 0, 10).await?;
    assert!(!more && page.iter().any(|r| r.peer_id == PEER as i64));
    let block = Change::new(USER, PEER, Action::Block(None))?;
    relations.request(trace).change(&block, false).await?;
    assert!(
        relations
            .request(trace)
            .policy(USER as i64, PEER as i64, None)
            .await?
            .outgoing
    );
    relations
        .request(trace)
        .change(&Change::new(USER, PEER, Action::Unblock)?, false)
        .await?;
    relations
        .request(trace)
        .observe(&[(USER, 10), (USER, 30)])
        .await?;
    relations.request(trace).update(USER, 20).await?;
    assert_eq!(relations.request(trace).last_seen(USER).await?, Some(30));
    let version = sessions
        .session(req.user_id, req.device_id, trace)
        .await?
        .unwrap()
        .0;
    assert!(sessions
        .devices(req.user_id, trace)
        .await?
        .iter()
        .any(|d| d.device_id == req.device_id));
    let lookup = Refresh::Lookup("login-test-token".into());
    let issue = Refresh::Issue {
        user: req.user_id,
        device: req.device_id.to_string(),
        jti: "login-test-token".into(),
        hash: "a".repeat(64),
        session: version,
        at: 100,
        expires: 900,
    };
    assert!(plans.refresh(&issue, false, trace).await.is_err());
    assert!(sessions.refresh(&issue, true, trace).await.is_err());
    assert!(sessions.refresh(&lookup, false, trace).await?.row.is_none());
    sessions.refresh(&issue, false, trace).await?;
    assert!(sessions.refresh(&lookup, false, trace).await?.row.is_some());
    let (row, created) = writer.create(req.clone(), true, trace).await?;
    assert!(created && row.is_new_device);
    assert!(!writer.create(req.clone(), true, trace).await?.1);
    let detail = Request::Detail(row.log_id);
    assert!(
        matches!(history.history(detail.clone(), trace).await?, Answer::Detail(Some(record)) if record.token_jti == req.token_jti)
    );
    let notices = writer.pending(trace).await?;
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].log_id, row.log_id);
    writer
        .notify(
            row.log_id,
            "system",
            chrono::Utc::now().timestamp_millis(),
            trace,
        )
        .await?;
    assert!(writer.pending(trace).await?.is_empty());
    drop(logic);
    // Losing the listener must fail closed even before the last grant expires.
    assert!(view.live());
    assert!(store.room_policy(group).await.is_err());
    assert!(history.history(detail.clone(), trace).await.is_err());
    assert!(writer.create(req.clone(), false, trace).await.is_err());
    assert!(view.live());
    let lease = Duration::from_millis(privchat_internal::directory::TTL_MS.into());
    tokio::time::timeout(lease + Duration::from_secs(5), async {
        while view.live() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    assert!(sessions
        .session(req.user_id, req.device_id, trace)
        .await
        .is_err());
    assert!(sessions.refresh(&lookup, false, trace).await.is_err());
    assert!(channels.request(trace).is_err());
    assert!(accounts.find_by_id(PEER).await.is_err());
    assert!(linked.channel_snapshot(channel, None).await.is_err());
    assert!(store
        .preference(channel, USER as i64, 3, false)
        .await
        .is_err());
    assert!(pinned().await?);
    assert!(store.approval(Lookup::One(key.clone())).await.is_err());
    assert!(relations.request(trace).friends(USER, 0, 10).await.is_err());
    assert!(relations
        .request(trace)
        .change(&block, false)
        .await
        .is_err());
    assert!(relations.request(trace).last_seen(USER).await.is_err());
    assert!(relations.request(trace).update(USER, 40).await.is_err());
    req.token_jti = "offline-login".into();
    assert!(writer.create(req.clone(), false, trace).await.is_err());
    assert!(writer.history(detail.clone(), trace).await.is_err());
    assert!(history.history(detail, trace).await.is_err());
    assert!(regional
        .preview(planning::Request::Create(Box::new(req.clone())), trace)
        .await
        .is_err());
    assert_eq!(rows(&pool).await?.len(), 1);
    assert!(history.create(req.clone(), false, trace).await?.1);
    drop(guard);

    // Restart the same directory with a planning-only Logic. The Msg lease
    // must be renewed before preview, and preview must never persist a login.
    for key in [
        "PRIVCHAT_CHANNEL_DATABASE_URL",
        "PRIVCHAT_MESSAGE_COMMIT_DATABASE_URL",
        "PRIVCHAT_LOGIN_HISTORY_DATABASE_URL",
        "PRIVCHAT_LOGIN_WRITE_DATABASE_URL",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("PRIVCHAT_MODERATION_PLAN_DATABASE_URL", db.url());
    let _planner = Logic(cmd.spawn()?);
    tokio::time::timeout(Duration::from_secs(25), async {
        while !view.serving_confirmed() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    assert!(store.room_policy(group).await.is_err());
    assert!(store.finish_index().is_err());
    let planner_accounts = privchat::repository::UserRepository::with_authority(planning.clone());
    assert_eq!(
        planner_accounts
            .find_by_username("audit_peer")
            .await?
            .unwrap()
            .id,
        PEER
    );
    let preview_store = planning.request(trace)?;
    assert!(matches!(
        preview_store.mute_audience(channel, Target::Group).await?,
        Audience::LargeGroup
    ));
    assert!(preview_store.group(&intent()?, false).await.is_err());
    let preview_group = preview_store.group(&intent()?, true).await?;
    let check = planning.entities(trace);
    assert!(check
        .channel_snapshot(preview_group.channel as i64, None)
        .await?
        .is_none());
    assert_eq!(
        check.recipients(channel).await?.unwrap().1,
        vec![USER, PEER]
    );
    assert!(preview_store
        .preference(channel, USER as i64, 3, false)
        .await
        .is_err());
    assert!(preview_store
        .preference(channel, USER as i64, 3, true)
        .await?
        .is_some());
    assert!(pinned().await?);
    assert_eq!(preview_store.room_cutoffs(group, &pairs).await?, times);
    assert!(preview_store
        .change_approval(Write::Create(join))
        .await
        .is_err());
    let reject = Application::Reject {
        request: key.clone(),
        handler: USER as i64,
        reason: None,
        at: chrono::Utc::now(),
    };
    assert!(preview_store
        .preflight(
            group,
            PEER as i64,
            privchat_logic::membership::Change::Application(reject)
        )
        .await?
        .is_some());
    assert!(
        matches!(preview_store.approval(Lookup::One(key)).await?,ApprovalAnswer::Row(Some(r)) if r.status==JoinRequestStatus::Pending)
    );
    assert!(matches!(
        regional_relations
            .request(trace)
            .change(&block, true)
            .await?,
        (Outcome::Changed(true), Some(_))
    ));
    assert!(
        !regional_relations
            .request(trace)
            .policy(USER as i64, PEER as i64, None)
            .await?
            .outgoing
    );
    assert_eq!(
        regional_relations.request(trace).last_seen(USER).await?,
        Some(30)
    );
    req.token_jti = "regional-preview".into();
    let before = rows(&pool).await?;
    let preview = regional
        .preview(planning::Request::Create(Box::new(req)), trace)
        .await?;
    assert!(matches!(
        preview,
        planning::Reply::Login { created: true, .. }
    ));
    assert_eq!(rows(&pool).await?, before);
    assert!(matches!(
        regional.history(Request::Detail(row.log_id), trace).await?,
        Answer::Detail(Some(_))
    ));
    assert!(plans.refresh(&lookup, false, trace).await?.row.is_some());
    agent.shutdown().await;
    Ok(())
}
