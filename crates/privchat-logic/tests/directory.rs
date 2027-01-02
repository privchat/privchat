//! Run against an explicitly provisioned, disposable database only.
#[cfg(all(unix, feature = "directory-link"))]
#[path = "directory/difference.rs"]
mod difference;
#[cfg(all(unix, feature = "directory-link"))]
#[path = "directory/profile.rs"]
mod profile;
#[cfg(all(unix, feature = "directory-link"))]
#[path = "directory/catalog.rs"]
mod catalog;
use anyhow::Result;
use privchat_internal::directory::{Role, Token};
use privchat_logic::{
    directory::{Directory, Principal},
    migrate,
};
use sqlx::PgPool;
use uuid::Uuid;

fn peer(role: Role, node: &str, port: u16) -> Principal {
    Principal {
        role,
        node: node.to_owned(),
        address: ([127, 0, 0, 1], port).into(),
        capabilities: 3,
    }
}
async fn start(d: &Directory, p: &Principal, epoch: Uuid) -> Result<Token> {
    Ok(d.register(p, epoch, Uuid::new_v4(), Uuid::new_v4(), None)
        .await?
        .token)
}

#[tokio::test]
#[ignore = "requires PRIVCHAT_TEST_DIRECTORY_URL for a disposable PostgreSQL database"]
async fn two_logic_replicas_fence_replays_and_restore() -> Result<()> {
    let url = std::env::var("PRIVCHAT_TEST_DIRECTORY_URL")?;
    let first = PgPool::connect(&url).await?;
    let mut conn = first.acquire().await?;
    migrate::apply_pending(&mut conn, |_| {}).await?;
    assert!(migrate::apply_pending(&mut conn, |_| {}).await?.is_empty());
    drop(conn);
    let cluster = Uuid::new_v4().to_string();
    let a = Directory::open(first.clone(), cluster.clone()).await?;
    let b = Directory::connect(&url, cluster.clone()).await?;
    let initial = a.version().await?;
    assert_eq!(initial, b.version().await?);
    let epoch = initial.epoch;
    let gate = peer(Role::Gate, "edge", 8000);
    let msg = peer(Role::Msg, "primary", 8100);
    let gate_token = start(&a, &gate, epoch).await?;
    let empty = b.discover(&gate, gate_token, Role::Msg, None).await?;
    assert!(empty.changes.is_empty());
    assert!(b
        .discover(&gate, gate_token, Role::File, None)
        .await
        .is_err());

    let boot = Uuid::new_v4();
    let req = Uuid::new_v4();
    let (left, right) = tokio::join!(
        a.register(&msg, epoch, boot, req, None),
        b.register(&msg, epoch, boot, req, None)
    );
    let (one, two) = (left?, right?);
    assert!(one.token == two.token);
    assert_eq!(one.revision, two.revision);
    let old = one.token;
    assert!(start(&a, &msg, epoch).await.is_err());
    assert!(b
        .discover(&gate, gate_token, Role::Msg, None)
        .await?
        .changes
        .is_empty());
    let grant = b.renew(&msg, old, 1, 1).await?;
    let delta = a
        .discover(&gate, gate_token, Role::Msg, Some(empty.through))
        .await?;
    assert_eq!(delta.through.revision, grant.revision);
    assert_eq!(delta.changes.len(), 1);
    assert_eq!(
        delta.changes[0].endpoint.as_ref().unwrap().address,
        msg.address
    );
    assert!(b.renew(&msg, old, 1, 2).await.is_err());
    assert!(b.renew(&msg, old, 2, 4).await.is_err());
    let mut changed = msg.clone();
    changed.address.set_port(8888);
    assert!(b.renew(&changed, old, 2, 1).await.is_err());
    let expire="UPDATE public.privchat_service_slots SET expires_at=clock_timestamp()+interval '4 seconds' WHERE cluster=$1 AND node='primary'";
    sqlx::query(expire).bind(&cluster).execute(&first).await?;
    let retry = a.renew(&msg, old, 1, 1).await?;
    assert_eq!(retry.revision, grant.revision);
    assert!(retry.remaining_ms <= 4000);
    sqlx::query("UPDATE public.privchat_service_slots SET expires_at=clock_timestamp()-interval '90 days' WHERE cluster=$1 AND node='primary'")
        .bind(&cluster).execute(&first).await?;
    assert!(a
        .discover(&gate, gate_token, Role::Msg, None)
        .await?
        .changes
        .is_empty());
    assert!(b.renew(&msg, old, 2, 1).await.is_err());
    assert!(a.register(&msg, epoch, boot, req, None).await.is_err());
    assert!(a
        .register(&msg, epoch, boot, Uuid::new_v4(), None)
        .await
        .is_err());
    let new = b
        .register(&msg, epoch, boot, Uuid::new_v4(), Some(old))
        .await?
        .token;
    assert_eq!(new.generation, old.generation + 1);
    assert!(a.drain(&msg, old).await.is_err());
    assert!(a.unregister(&msg, new).await.is_err());
    let drain = a.drain(&msg, new).await?;
    assert_eq!(b.drain(&msg, new).await?, drain);
    assert!(b.renew(&msg, new, 2, 1).await.is_err());
    let removed = b
        .discover(&gate, gate_token, Role::Msg, Some(delta.through))
        .await?;
    assert_eq!(removed.changes.len(), 1);
    assert!(removed.changes[0].endpoint.is_none());
    let retired = a.unregister(&msg, new).await?;
    assert_eq!(b.unregister(&msg, new).await?, retired);
    assert!(b
        .register(&msg, epoch, boot, Uuid::new_v4(), Some(new))
        .await
        .is_err());
    let (x, y) = tokio::join!(start(&a, &msg, epoch), start(&b, &msg, epoch));
    assert_ne!(x.is_ok(), y.is_ok());
    let winner = x.or(y)?;
    assert!(a.unregister(&msg, new).await.is_err());
    assert_eq!(winner.generation, new.generation + 1);
    assert!(b.rotate_after_restore(initial).await.is_err());
    let restored = a.rotate_after_restore(b.version().await?).await?;
    assert_ne!(restored.epoch, epoch);
    assert!(b.renew(&msg, winner, 1, 1).await.is_err());
    assert!(a
        .discover(&gate, gate_token, Role::Msg, None)
        .await
        .is_err());
    assert!(start(&a, &gate, epoch).await.is_err());
    let fresh = start(&b, &gate, restored.epoch).await?;
    assert!(a
        .discover(&gate, fresh, Role::Msg, Some(removed.through))
        .await
        .is_err());
    assert!(b
        .discover(&gate, fresh, Role::Msg, None)
        .await?
        .changes
        .is_empty());
    Ok(())
}

#[cfg(feature = "directory-link")]
#[tokio::test]
#[ignore = "requires PRIVCHAT_TEST_DIRECTORY_URL for a disposable PostgreSQL database"]
async fn mtls_principals_register_and_discover_over_msgtrans() -> Result<()> {
    use privchat_internal::{
        directory::Cache,
        directory_link::{Answer, Call, Client, Request},
    };
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
    use sha2::{Digest, Sha256};
    use std::time::{Duration, Instant};
    let pool = PgPool::connect(&std::env::var("PRIVCHAT_TEST_DIRECTORY_URL")?).await?;
    let mut conn = pool.acquire().await?;
    migrate::apply_pending(&mut conn, |_| {}).await?;
    drop(conn);
    let dir = Directory::open(pool, Uuid::new_v4().to_string()).await?;
    let mut params = CertificateParams::new(Vec::<String>::new())?;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(params, KeyPair::generate()?)?;
    let leaf = || -> Result<_> {
        let key = KeyPair::generate()?;
        let cert = CertificateParams::new(vec!["localhost".into()])?.signed_by(&key, &ca)?;
        let hash: [u8; 32] = Sha256::digest(cert.der().as_ref()).into();
        Ok((cert.pem(), key.serialize_pem(), hash))
    };
    let (cert, key, _) = leaf()?;
    let (gate_cert, gate_key, gate_pin) = leaf()?;
    let (msg_cert, msg_key, msg_pin) = leaf()?;
    let (unknown_cert, unknown_key, _) = leaf()?;
    let msg = peer(Role::Msg, "msg-1", 9311);
    let policy = [
        (gate_pin, peer(Role::Gate, "gate-1", 9211)),
        (msg_pin, msg.clone()),
    ]
    .into_iter()
    .collect();
    let addr = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let server =
        privchat_logic::directory_link::listener(dir, addr, &cert, &key, &ca.pem(), policy, 4)
            .await?;
    let srv = server.clone();
    let task = tokio::spawn(async move { srv.serve().await });
    tokio::time::sleep(Duration::from_millis(150)).await;
    let gate = Client::connect(addr, "localhost", &ca.pem(), &gate_cert, &gate_key).await?;
    let voter = Client::connect(addr, "localhost", &ca.pem(), &msg_cert, &msg_key).await?;
    let unknown =
        Client::connect(addr, "localhost", &ca.pem(), &unknown_cert, &unknown_key).await?;
    let id = Uuid::new_v4();
    let hello = Request::new(Call::Version);
    assert!(matches!(unknown.call(&hello, id).await?, Answer::Denied));
    let Answer::Version(ver) = gate.call(&hello, id).await? else {
        anyhow::bail!("missing version")
    };
    let register = || {
        Request::new(Call::Register {
            epoch: ver.epoch,
            boot: Uuid::new_v4(),
            previous: None,
        })
    };
    let a = register();
    let b = register();
    let (g, m) = tokio::join!(
        gate.call(&a, Uuid::new_v4()),
        voter.call(&b, Uuid::new_v4())
    );
    let (Answer::Granted(g), Answer::Granted(m)) = (g?, m?) else {
        anyhow::bail!("not registered")
    };
    let Answer::Granted(retry) = gate.call(&a, Uuid::new_v4()).await? else {
        anyhow::bail!("retry failed")
    };
    assert!(g.token == retry.token);
    let renew = Request::new(Call::Renew {
        token: m.token,
        seq: 1,
        ready: 1,
    });
    assert!(matches!(gate.call(&renew, id).await?, Answer::Denied));
    assert!(matches!(voter.call(&renew, id).await?, Answer::Granted(_)));
    let discover = |from| {
        Request::new(Call::Discover {
            token: g.token,
            role: Role::Msg,
            from,
        })
    };
    let mut cache = Cache::new(Role::Msg, ver.epoch);
    let sent = Instant::now();
    let Answer::Directory(snapshot) = gate.call(&discover(None), id).await? else {
        anyhow::bail!("no snapshot")
    };
    cache.apply(snapshot, sent, Instant::now())?;
    let until = sent + Duration::from_secs(60);
    assert_eq!(
        cache.eligible(Instant::now(), until, 1).next(),
        Some(("msg-1", msg.address, 1))
    );
    assert_eq!(cache.eligible(until, until, 1).count(), 0);
    assert!(matches!(
        voter.call(&Request::new(Call::Drain(m.token)), id).await?,
        Answer::Withdrawn(_)
    ));
    let sent = Instant::now();
    let Answer::Directory(delta) = gate.call(&discover(cache.version()), id).await? else {
        anyhow::bail!("no delta")
    };
    cache.apply(delta, sent, Instant::now())?;
    assert_eq!(cache.eligible(Instant::now(), until, 1).count(), 0);
    assert!(matches!(
        voter
            .call(&Request::new(Call::Unregister(m.token)), id)
            .await?,
        Answer::Withdrawn(_)
    ));
    gate.shutdown().await?;
    voter.shutdown().await?;
    unknown.shutdown().await?;
    server.shutdown().await;
    task.await??;
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
#[path = "directory/control_busy.rs"]
mod control_busy;

#[cfg(all(unix, feature = "directory-link"))]
#[path = "directory/group_send.rs"]
mod group_send;

#[cfg(all(unix, feature = "directory-link"))]
#[test]
#[ignore = "requires disposable PRIVCHAT_TEST_DIRECTORY_URL and two Logic processes"]
fn renewal_busy_reuses_session_then_fails_over() -> Result<()> {
    run_logic_agents(AgentMode::Busy)
}

#[cfg(all(unix, feature = "directory-link"))]
#[test]
#[ignore = "requires disposable PRIVCHAT_TEST_DIRECTORY_URL and real lease expiry"]
fn failover_and_expiry() -> Result<()> {
    run_logic_agents(AgentMode::Failover)
}

#[cfg(all(unix, feature = "directory-link"))]
#[test]
#[ignore = "requires disposable PRIVCHAT_TEST_DIRECTORY_URL with application migrations"]
fn remote_moderation_checks_claim_role_and_lease() -> Result<()> {
    run_logic_agents(AgentMode::Regional)
}

#[cfg(all(unix, feature = "directory-link"))]
fn run_logic_agents(mode: AgentMode) -> Result<()> {
    // The unoptimized integration future spans the full directory and projection fixture.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || -> Result<()> {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(Box::pin(exercise_agents(mode)))
        })?
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

#[cfg(all(unix, feature = "directory-link"))]
enum AgentMode { Failover, Busy, Regional, Standalone }

#[cfg(all(unix, feature = "directory-link"))]
#[test]
#[ignore = "requires disposable PRIVCHAT_TEST_DIRECTORY_URL and a standalone Logic process"]
fn remote_standalone_receipts() -> Result<()> {
    run_logic_agents(AgentMode::Standalone)
}

#[cfg(all(unix, feature = "directory-link"))]
async fn exercise_agents(mode: AgentMode) -> Result<()> {
    let moderation = matches!(mode, AgentMode::Regional);
    let standalone = matches!(mode, AgentMode::Standalone);
    let inject_busy = matches!(mode, AgentMode::Busy);
    use privchat_internal::directory_agent::{Agent, Settings};
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        process::{Child, Command},
        time::Duration,
    };
    struct Server(Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    async fn wait(f: impl Fn() -> bool) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(35), async {
            while !f() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await?;
        Ok(())
    }
    // Standalone and regional suites intentionally use the same business IDs.
    let db = match (&mode, std::env::var("PRIVCHAT_TEST_STANDALONE_DIRECTORY_URL")) {
        (AgentMode::Standalone, Ok(url)) => url,
        (AgentMode::Standalone, Err(e @ std::env::VarError::NotUnicode(_))) => return Err(e.into()),
        _ => std::env::var("PRIVCHAT_TEST_DIRECTORY_URL")?,
    };
    let admin_db = std::env::var("PRIVCHAT_TEST_ADMIN_READER_URL").unwrap_or_else(|_| db.clone());
    let pool = PgPool::connect(&db).await?;
    let mut conn = pool.acquire().await?;
    migrate::apply_pending(&mut conn, |_| {}).await?;
    drop(conn);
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
    let msg_pin = leaf("msg")?;
    let peers = json!([
 {"role":"gate","node":"gate","address":"127.0.0.1:9211","fingerprint":leaf("gate")?,"capabilities":1},
 {"role":"msg","node":"msg","address":"127.0.0.1:9311","fingerprint":msg_pin,"capabilities":1}]);
    let bind = || std::net::TcpListener::bind("127.0.0.1:0");
    let sockets = [bind()?, bind()?, bind()?];
    let addr = sockets[2].local_addr()?;
    let seeds = vec![sockets[0].local_addr()?, sockets[1].local_addr()?];
    drop(sockets);
    // The worker sees only expired or absent notifications. No
    // external HTTP delivery is permitted in the directory fixture.
    fs::write(path("push.key"), KeyPair::generate()?.serialize_pem())?;
    fs::write(path("push.json"), serde_json::to_vec(&json!({
        "enabled":true, "apns":{"enabled":true,"bundle_id":"dev.privchat.fixture",
            "team_id":"test","key_id":"test","private_key_path":path("push.key")}
    }))?)?;
    fs::write(path("rtc.json"), serde_json::to_vec(&json!({
        "enabled":true, "push":{"enabled":standalone}, "peer":{"enabled":true}, "livekit_url":"wss://media.invalid",
        "api_key_env":"PC_FIXTURE_RTC_KEY", "api_secret_env":"PC_FIXTURE_RTC_SECRET"
    }))?)?;
    let launch = |i: usize| -> Result<Server> {
        let mut directory_db = db.clone();
        if inject_busy {
            let mut endpoint = url::Url::parse(&db)?;
            endpoint.query_pairs_mut().append_pair("application_name", &format!("logic-{i}"));
            directory_db = endpoint.to_string();
        }
        let cfg = json!({"projection_bind":(moderation && i==0).then_some(addr),"cluster":cluster,"bind":seeds[i],"certificate":path("server"),"key":path("server.key"),"ca":path("ca"),"peers":peers,"max_inflight":32});
        let file = path(&format!("logic{i}.json"));
        fs::write(&file, serde_json::to_vec(&cfg)?)?;
        Ok(Server(
            Command::new(
                std::env::var_os("PRIVCHAT_TEST_BIN_DIR")
                    .map(|dir| std::path::PathBuf::from(dir).join("privchat-logic"))
                    .unwrap_or_else(|| env!("CARGO_BIN_EXE_privchat-logic").into()),
            )
                .env("DATABASE_URL", &directory_db)
                .env_remove("PRIVCHAT_LOGIC_CATALOG_RPC")
                .envs((moderation || standalone).then_some(("PRIVCHAT_LOGIC_CATALOG_RPC","1")))
                .env_remove("PRIVCHAT_LOGIC_CATALOG_PUSH_UPDATE")
                .env_remove("PRIVCHAT_LOGIC_CATALOG_CALL_UNREGISTER")
                .env_remove("PRIVCHAT_LOGIC_CATALOG_CALL_REGISTER")
                .envs(standalone.then_some(("PRIVCHAT_LOGIC_CATALOG_PUSH_UPDATE","1")))
                .envs(standalone.then_some(("PRIVCHAT_LOGIC_CATALOG_CALL_UNREGISTER","1")))
                .envs(standalone.then_some(("PRIVCHAT_LOGIC_CATALOG_CALL_REGISTER","1")))
                .env_remove("PRIVCHAT_LOGIC_CATALOG_PUSH_STATUS")
                .envs(standalone.then_some(("PRIVCHAT_LOGIC_CATALOG_PUSH_STATUS","1")))
                .env_remove("PRIVCHAT_LOGIC_CATALOG_PUSH_WRITE")
                .envs(standalone.then_some(("PRIVCHAT_LOGIC_CATALOG_PUSH_WRITE","1")))
                .env_remove("PRIVCHAT_LOGIC_CATALOG_PUSH")
                .envs(standalone.then_some(("PRIVCHAT_LOGIC_CATALOG_PUSH","1")))
                .env_remove("PRIVCHAT_LOGIC_CATALOG_CONTACT_LISTS")
                .envs(standalone.then_some(("PRIVCHAT_LOGIC_CATALOG_CONTACT_LISTS","1")))
                .env_remove("PRIVCHAT_LOGIC_CATALOG_BLOCK_WRITE")
                .envs(standalone.then_some(("PRIVCHAT_LOGIC_CATALOG_BLOCK_WRITE","1")))
                .env_remove("PRIVCHAT_LOGIC_CATALOG_CONTACTS")
                .envs(standalone.then_some(("PRIVCHAT_LOGIC_CATALOG_CONTACTS","1")))
                .env_remove("PRIVCHAT_LOGIC_CATALOG_PRIVACY_WRITE")
                .envs(standalone.then_some(("PRIVCHAT_LOGIC_CATALOG_PRIVACY_WRITE","1")))
                .env_remove("PRIVCHAT_LOGIC_CATALOG_PRIVACY")
                .envs(standalone.then_some(("PRIVCHAT_LOGIC_CATALOG_PRIVACY","1")))
                .env_remove("PRIVCHAT_CALL_EFFECT_DATABASE_URL")
                .envs(moderation.then(|| ("PRIVCHAT_CALL_EFFECT_DATABASE_URL", &db)))
                .env_remove("PRIVCHAT_RTC_DATABASE_URL")
                .envs(moderation.then(|| ("PRIVCHAT_RTC_DATABASE_URL", &db)))
                .env_remove("PRIVCHAT_CALL_PEER_DATABASE_URL")
                .envs(moderation.then(|| ("PRIVCHAT_CALL_PEER_DATABASE_URL", &db)))
                .env_remove("PRIVCHAT_CALL_MUTATION_DATABASE_URL")
                .envs((moderation || standalone).then(|| ("PRIVCHAT_CALL_MUTATION_DATABASE_URL", &db)))
                .env_remove("PRIVCHAT_CALL_CONFIG")
                .envs((moderation || standalone).then(|| ("PRIVCHAT_CALL_CONFIG", path("rtc.json"))))
                .env("PC_FIXTURE_RTC_KEY", "local-fixture")
                .env("PC_FIXTURE_RTC_SECRET", Uuid::new_v4().to_string())
                .env_remove("PRIVCHAT_CALL_INVITE_DATABASE_URL")
                .envs(moderation.then(|| ("PRIVCHAT_CALL_INVITE_DATABASE_URL", &db)))
                .env_remove("PRIVCHAT_CALL_SWEEP_DATABASE_URL")
                .envs(moderation.then(|| ("PRIVCHAT_CALL_SWEEP_DATABASE_URL", &db)))
                .env_remove("PRIVCHAT_CALL_PUSH_CONFIG")
                .envs((moderation || standalone).then(|| ("PRIVCHAT_CALL_PUSH_CONFIG", path("push.json"))))
                .env("PRIVCHAT_PROJECTION_DATABASE_URL", &db)
                .env("PRIVCHAT_MODERATION_DATABASE_URL", &db)
                .env_remove("PRIVCHAT_MODERATION_PLAN_DATABASE_URL")
                .envs(moderation.then_some(("PRIVCHAT_MODERATION_PLAN_DATABASE_URL", &db)))
                .env_remove("PRIVCHAT_ADMIN_READ_DATABASE_URL")
                .envs(standalone.then_some(("PRIVCHAT_ADMIN_READ_DATABASE_URL", &admin_db)))
                .env_remove("PRIVCHAT_CHANNEL_DATABASE_URL")
                .env_remove("PRIVCHAT_MESSAGE_COMMIT_DATABASE_URL")
                .envs(standalone.then_some(("PRIVCHAT_CHANNEL_DATABASE_URL", &db)))
                .envs(standalone.then_some(("PRIVCHAT_MESSAGE_COMMIT_DATABASE_URL", &db)))
                .env_remove("PRIVCHAT_PUBLICATION_DATABASE_URL")
                .args([
                    if moderation || standalone {
                        "--reads"
                    } else {
                        "--directory-only"
                    },
                    "--config-file",
                ])
                .arg(file)
                .spawn()?,
        ))
    };
    let settings = |name: &str| Settings {
        cluster: cluster.clone(),
        node: name.into(),
        server_name: "localhost".into(),
        seeds: if standalone { vec![seeds[0]] } else { seeds.clone() },
        ca: path("ca"),
        certificate: path(name),
        key: path(&format!("{name}.key")),
    };
    let gate = Agent::start(settings("gate"), Role::Gate, None)?;
    let view = gate.view();
    assert!(view.targets().is_empty());
    let first = launch(0)?;
    wait(|| view.live()).await?;
    if inject_busy {
        let _second = launch(1)?;
        Box::pin(control_busy::exercise(&pool, settings("msg"))).await?;
        gate.shutdown().await;
        return Ok(());
    }
    if standalone {
        let msg = Agent::start(settings("msg"), Role::Msg, Some("127.0.0.1:9311".parse()?))?;
        let mut lease = msg.view();
        lease.enable_moderation(&settings("msg"))?;
        wait(|| lease.live()).await?;
        lease.set_ready(true);
        wait(|| view.targets().len() == 1 && lease.locally_ready()).await?;
        let remote = privchat_internal::directory_link::moderation::Remote {
            view: &lease, trace: Uuid::new_v4(),
        };
        use privchat_logic::notices::{remote_standalone, Request};
        assert!(remote_standalone(&remote, Request::Claim).await.is_err());
        let inactive = privchat_logic::channel::entities::Reads::Linked(privchat_internal::directory_link::moderation::Remote { view: &lease, trace: Uuid::new_v4() });
        assert!(inactive.standalone_member(123, 1, privchat_logic::membership::admin::Action::Add).await.is_err());
        let access = channel_access(&inactive, false)?;
        let request = access.request(Uuid::new_v4())?;
        assert!(request.register_room(123, true, 100).await.is_err());
        assert!(inactive.pin(privchat_logic::channel::pin::Request {
            actor: 1, group: 1, channel: 0, message: 0, action: 0,
        }, false).await.is_err());
        assert!(request.change_approval(privchat_logic::approval::write::Command::Expire("unfenced".into())).await.is_err());
        assert!(inactive.group_profile(profile_patch(111, 112, 113)?, false).await.is_err());
        assert!(inactive.user_qr(privchat_logic::channel::user_qr::Request::Rotate(1, "A".repeat(16))).await.is_err());
        assert!(inactive.group_qr(privchat_logic::channel::qr::Request::Rotate(1, 1, "A".repeat(16))).await.is_err());
        use privchat_logic::identity::refresh::store::{self, Command as RefreshCommand, Selector};
        let revoke = RefreshCommand::Revoke {
            target: Selector::Id("before-writer".into()), reason: "test".into(), at: 100,
        };
        assert!(store::remote(&remote, &revoke, false).await.is_err());
        assert!(remote.platform_search(Some(false)).await.is_err());
        assert!(remote.privacy_write(77100555, 1, 1).await.is_err());
        let guard = privchat_logic::single_instance_guard::SingleInstanceGuard::acquire(&db).await?;
        privchat_logic::directory_link::mark_login_writer(&guard, &cluster, "msg", lease.boot_id()).await?;
        Box::pin(catalog::preferences(&pool, settings("gate"), &view, &lease, &guard)).await?;
        Box::pin(check_standalone_receipts(&pool, &remote)).await?;
        Box::pin(check_group_qr(&pool, &pool, Some(&remote))).await?;
        drop(first);
        wait(|| !lease.live()).await?;
        let local = privchat_logic::channel::entities::Reads::Embedded(&pool);
        assert_eq!(local.badge(i64::MAX, None).await?, 0);
        assert!(inactive.badge(i64::MAX, None).await.is_err());
        assert!(remote.platform_search(None).await.is_err());
        assert!(remote.platform_search(Some(false)).await.is_err());
        assert!(remote.privacy_write(77100555, 1, 1).await.is_err());
        assert!(inactive.admin_messages(privchat_logic::admin_messages::Request::Detail(1)).await.is_err());
        msg.shutdown().await;
        gate.shutdown().await;
        return Ok(());
    }
    if moderation {
        assert_eq!(view.probe_logic_routes(&settings("gate")).await?, [94,95]);
        assert!(view.probe_logic_routes(&settings("msg")).await.is_err());
        use privchat_internal::{directory_link::moderation::Remote, moderation::Moderation};
        let msg = Agent::start(settings("msg"), Role::Msg, Some("127.0.0.1:9311".parse()?))?;
        let mut lease = msg.view();
        lease.enable_moderation_plans(&settings("msg"))?;
        {
            use privchat_internal::directory_link::{Answer, Call, Client, Request};
            wait(|| lease.live()).await?;
            let cfg = settings("msg");
            let voter = Client::connect(seeds[0], &cfg.server_name,
                &std::fs::read_to_string(&cfg.ca)?, &std::fs::read_to_string(&cfg.certificate)?,
                &std::fs::read_to_string(&cfg.key)?).await?;
            for token in [lease.projection_grant()?, view.projection_grant()?] {
                let request = Request::new(Call::LogicRoutes(token));
                assert!(matches!(voter.call(&request, Uuid::new_v4()).await?, Answer::Denied));
            }
            voter.shutdown().await?;
        }
        let g = (Uuid::new_v4().as_u128() % 1_000_000_000_000) as i64 + 100;
        let (owner, member) = (g + 1, g + 2);
        for user in [owner, member] {
            sqlx::query("INSERT INTO privchat_users(user_id,username,display_name,qr_key) VALUES ($1,$2,$2,$3)").bind(user).bind(format!("test{user}")).bind(Uuid::new_v4().simple().to_string()[..16].to_owned()).execute(&pool).await?;
        }
        sqlx::query("INSERT INTO privchat_groups(group_id,name,owner_id,qr_key) VALUES($1,'moderation',$2,$3)").bind(g).bind(owner).bind(Uuid::new_v4().simple().to_string()[..16].to_owned()).execute(&pool).await?;
        sqlx::query(
            "INSERT INTO privchat_channels(channel_id,channel_type,group_id) VALUES ($1,1,$1)",
        )
        .bind(g)
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO privchat_group_members(group_id,user_id,role) VALUES($1,$2,0),($1,$3,2)",
        )
        .bind(g)
        .bind(owner)
        .bind(member)
        .execute(&pool)
        .await?;
        Box::pin(check_group_writes(&pool, None, g as u64, owner as u64, member as u64)).await?;
        group_send::exercise(&pool, g, owner, member).await?;
        Box::pin(live_push::exercise(
            &pool, &db, settings("msg"), &path("server"), &path("server.key"), &msg_pin, g, owner, member,
        )).await?;
        // A separate listener admits a leased Msg before it becomes routable.
        wait(|| lease.live()).await?;
        assert!(!lease.locally_ready());
        Box::pin(async {
            use privchat_internal::ports::{
                FenceLost, ProjectionBatch, ProjectionSource, ProjectionTarget, RouteWrite,
            };
            use privchat_logic::{
                image::Image,
                remote_projection::{Remote as Projector, RemoteStartup},
            };
            struct Source(bool, i64, i64);
            impl ProjectionSource for Source {
                type Image = Image;
                async fn read_prefix(
                    &mut self,
                    pos: (u64, i64),
                ) -> Result<Option<ProjectionBatch<Image>>> {
                    match pos {
                        (0, 0) => Ok(Some(ProjectionBatch {
                            entries: vec![(
                                vec![],
                                Image::Mute {
                                    channel: self.1,
                                    user: self.2,
                                    until: Some(123),
                                    ts: 100,
                                },
                            )],
                            last_term: 3,
                        })),
                        (1, 3) => Ok(None),
                        _ => anyhow::bail!("unexpected projection cursor"),
                    }
                }
                fn route(&self, _: &[u8], _: &Image) -> Result<RouteWrite> {
                    Ok(RouteWrite::None)
                }
                fn attempting(&mut self, next: (u64, i64)) -> Result<()> {
                    assert_eq!(next, (1, 3));
                    self.0 = true;
                    Ok(())
                }
            }
            let remote = Projector::new(lease.clone(), &settings("msg"), vec![addr])?;
            check_remote_bootstrap(&remote, &db, &pool, g, owner).await?;
            use privchat_internal::ports::ProjectionBootstrap;
            let guard =
                privchat_logic::single_instance_guard::SingleInstanceGuard::acquire(&db).await?;
            remote.mark_writer(&guard, 7).await?;
            let startup = RemoteStartup::open(&(remote.clone(), 7), 1, async { Ok(()) }).await?;
            let (startup, _, _) = startup
                .fence(0, "a".into(), 7, 0, |_| async { Ok((0, ())) })
                .await?;
            startup.finish().await?;
            let mut source = Source(false, g, member);
            let timeout = Duration::from_secs(5);
            // Stall only the write reply. The first cursor request must
            // traverse the relay before the write reaches our table lock.
            // Keep both sockets open while the second seed proves commit.
            Box::pin(async {
                let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                let recovering = Projector::new(
                    lease.clone(), &settings("msg"), vec![relay.local_addr()?, addr],
                )?;
                let mut barrier = pool.begin().await?;
                sqlx::query("LOCK TABLE privchat_group_members IN SHARE MODE")
                    .execute(&mut *barrier).await?;
                let project = recovering.project("a".into(), 0, 7, timeout, &mut source);
                tokio::pin!(project);
                let _held = tokio::select! {
                    result = &mut project => anyhow::bail!("write escaped barrier: {result:?}"),
                    pair = cut_reply(&relay, addr, barrier, "privchat_group_members", None) => pair?,
                };
                assert_eq!(project.await?, 1);
                // A separate short deadline cannot fit another probe. The
                // confirmed connection must replace the wedged one.
                let mut verify = Source(false, g, member);
                assert_eq!(recovering.project("a".into(), 0, 7,
                    Duration::from_secs(1), &mut verify).await?, 1);
                assert!(!verify.0);
                Ok::<_, anyhow::Error>(())
            }).await?;
            assert!(source.0);
            let until: Option<i64> = sqlx::query_scalar(
                "SELECT mute_until FROM privchat_group_members WHERE group_id=$1 AND user_id=$2",
            )
            .bind(g)
            .bind(member)
            .fetch_one(&pool)
            .await?;
            assert_eq!(until, Some(123));
            sqlx::query("UPDATE privchat_group_members SET mute_until=NULL WHERE group_id=$1 AND user_id=$2").bind(g).bind(member).execute(&pool).await?;
            source.0 = false;
            // Stall group 1 in TLS. Group 0 must connect and read the real
            // cursor before that deadline, then reuse its socket afterwards.
            Box::pin(async {
                let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                let isolated = Projector::new(lease.clone(), &settings("msg"), vec![relay.local_addr()?])?;
                let mut stalled = Source(false, g, member);
                let mut blocked = Box::pin(isolated.project("b".into(), 1, 7, timeout, &mut stalled));
                let (_silent, _) = tokio::select! {
                    accepted = relay.accept() => accepted?,
                    result = &mut blocked => anyhow::bail!("expected stalled handshake: {result:?}"),
                };
                let exercise = async {
                    let (mut incoming, _) = relay.accept().await?;
                    let mut upstream = tokio::net::TcpStream::connect(addr).await?;
                    tokio::io::copy_bidirectional(&mut incoming, &mut upstream).await
                };
                let checks = Box::pin(async {
                    let first = isolated.project("a".into(), 0, 7, timeout, &mut source);
                    tokio::select! {
                        biased;
                        result = &mut blocked => anyhow::bail!("healthy group blocked: {result:?}"),
                        cursor = first => assert_eq!(cursor?, 1),
                    }
                    assert!(blocked.await.is_err());
                    // No second accept: an unrelated invalidation would time out.
                    assert_eq!(isolated.project("a".into(), 0, 7, timeout, &mut source).await?, 1);
                    assert!(!source.0);
                    assert!(isolated.project("a".into(), 16, 7, timeout, &mut source).await.is_err());
                    Ok::<_, anyhow::Error>(())
                });
                tokio::select! {
                    result = exercise => anyhow::bail!("projection relay closed: {result:?}"),
                    result = checks => result,
                }
            }).await?;
            // A failed first seed must rotate without retrying the write.
            let closed = bind()?.local_addr()?;
            let rotating = Projector::new(lease.clone(), &settings("msg"), vec![closed, addr])?;
            assert!(rotating
                .project("a".into(), 0, 7, timeout, &mut source)
                .await
                .is_err());
            assert!(!source.0);
            assert_eq!(
                rotating
                    .project("a".into(), 0, 7, timeout, &mut source)
                    .await?,
                1
            );
            assert!(!source.0);
            use privchat_internal::ports::RouteDirectory;
            sqlx::raw_sql(
                "UPDATE privchat_raft_retired SET device_id=(SELECT last_value+100 FROM privchat_user_devices_id_seq)",
            ).execute(&pool).await?;
            assert!(matches!(remote.recover(7,vec![2]).await, Err(e) if e.is::<FenceLost>()));
            assert!(remote
                .recover(7, vec![1])
                .await?
                .directory()
                .await?
                .is_empty());
            let high: i64 =
                sqlx::query_scalar("SELECT last_value FROM privchat_user_devices_id_seq")
                    .fetch_one(&pool)
                    .await?;
            let retired: i64 = sqlx::query_scalar("SELECT device_id FROM privchat_raft_retired")
                .fetch_one(&pool)
                .await?;
            assert!(high >= retired);
            // A delayed retry must not repair again after the original receipt.
            sqlx::query("UPDATE privchat_raft_retired SET device_id=$1")
                .bind(high + 100)
                .execute(&pool)
                .await?;
            remote.recover(7, vec![1]).await?;
            let same: i64 =
                sqlx::query_scalar("SELECT last_value FROM privchat_user_devices_id_seq")
                    .fetch_one(&pool)
                    .await?;
            assert_eq!(same, high);
            sqlx::raw_sql(
                "INSERT INTO privchat_raft_cursor(slot,identity,term,persisted,persisted_term) VALUES (2,'b',11,4,3);
                 INSERT INTO privchat_raft_retired VALUES(2,0,0,0,0,0)",
            ).execute(&pool).await?;
            remote.mark_writer(&guard, 8).await?;
            let startup = RemoteStartup::open(&(remote.clone(), 8), 2, async {
                anyhow::bail!("unexpected fresh")
            })
            .await?;
            let (startup, _, _) = startup
                .fence(0, "a".into(), 8, 1, |_| async { Ok((3, ())) })
                .await?;
            let (startup, slot_term, _) = startup
                .fence(1, "b".into(), 8, 4, |_| async { Ok((3, ())) })
                .await?;
            assert_eq!(slot_term, 12);
            startup.finish().await?;
            assert!(matches!(remote.recover(7,vec![1]).await, Err(e) if e.is::<FenceLost>()));
            assert!(
                matches!(remote.project("a".into(),0,7,timeout,&mut source).await,Err(e) if e.is::<FenceLost>())
            );
            assert!(matches!(remote.recover(8,vec![1,5]).await, Err(e) if e.is::<FenceLost>()));
            let alternate = Projector::new(lease.clone(), &settings("msg"), vec![closed, addr])?;
            if admission_fixture(&pool).await? {
                let before: Vec<(i16, i64)> = sqlx::query_as(
                    "SELECT slot,recovered_term FROM privchat_raft_projector ORDER BY slot")
                    .fetch_all(&pool).await?;
                let refused = with_prepared(&pool, "pcadm1:", remote.recover(8, vec![1, 4])).await;
                assert!(matches!(refused, Err(e) if e.is::<FenceLost>()));
                let after: Vec<(i16, i64)> = sqlx::query_as(
                    "SELECT slot,recovered_term FROM privchat_raft_projector ORDER BY slot")
                    .fetch_all(&pool).await?;
                assert_eq!(before.len(), 2);
                assert_eq!(before, after);
                let unchanged: i64 = sqlx::query_scalar(
                    "SELECT last_value FROM privchat_user_devices_id_seq",
                )
                .fetch_one(&pool)
                .await?;
                assert_eq!(unchanged, high);
                eprintln!("verified admission gate at two-group recovery");
            }
            let routes = alternate.recover(8, vec![1, 4]).await?.directory().await?;
            assert_eq!(routes.len(), 4096);
            assert!(routes
                .iter()
                .enumerate()
                .all(|(n, r)| r.partition == n && r.owner == n % 2 && r.epoch == 0));
            let repaired: i64 =
                sqlx::query_scalar("SELECT last_value FROM privchat_user_devices_id_seq")
                    .fetch_one(&pool)
                    .await?;
            assert_eq!(repaired, high + 100);
            lease.set_ready(true);
            wait(|| view.targets().len() == 1 && lease.locally_ready()).await?;
            let push_link = Remote { view: &lease, trace: Uuid::new_v4() };
            Box::pin(check_dispatch_complete(&pool, &push_link, g, owner, member, 100, true)).await?;
            let pins = privchat_logic::channel::entities::Reads::Linked(Remote { view: &lease, trace: Uuid::new_v4() });
            Box::pin(check_assistant(&pool, &push_link, true)).await?;
            Box::pin(check_catalog(&pool, &pins, g, true)).await?;
            let authority = channel_access(&pins, true)?;
            let request = authority.request(Uuid::new_v4())?;
            Box::pin(check_room_authority(&pins, g, true)).await?;
            use privchat_logic::channel::pin::{Request as Pin, Reply as PinReply};
            let message = g + 5_000_000_000_000;
            sqlx::query("INSERT INTO privchat_messages(message_id,channel_id,sender_id,pts,message_type,content) VALUES ($1,$2,$3,88111,1,'regional pin')")
                .bind(message).bind(g).bind(owner).execute(&pool).await?;
            let pin = Pin { actor: owner, group: g, channel: g, message, action: 1 };
            assert!(matches!(pins.pin(pin, true).await?, PinReply::Pinned(by, _) if by == owner));
            assert_eq!(pins.pin(Pin { action: 2, ..pin }, true).await?, PinReply::Removed);
            Box::pin(check_push_devices(&pool, &pins, true)).await?;
            Box::pin(check_push_handoff(&pool, &push_link, g, owner, member)).await?;
            // The handoff changes the projector term and boot identity.
            use privchat_logic::identity::push::registration::Action::Connected;
            assert!(pins.change_push_device(77100778, "push-handset", Connected(true), true).await.is_err());
            assert!(push_link.writer_ready(true).await.is_err());
            assert!(pins.pin(pin, true).await.is_err());
            assert!(request.revoke_room(g, owner, "late", 3000).await.is_err());
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM privchat_group_pinned_messages WHERE group_id=$1 AND message_id=$2")
                .bind(g).bind(message).fetch_one(&pool).await?;
            assert_eq!(count, 0);
            sqlx::query("DELETE FROM privchat_messages WHERE message_id=$1").bind(message).execute(&pool).await?;
            let stale = privchat_logic::dispatch::Completion {
                event_id: g, user_id: owner, lease_token: 101, attempts: 1,
                state: 1, retry_at: 100, error: None,
            };
            assert!(privchat_logic::dispatch::wire::remote(&push_link, true, &mut [stale]).await.is_err());
            assert!(
                matches!(remote.project("a".into(),0,9,timeout,&mut source).await,Err(e) if e.is::<FenceLost>())
            );
            assert!(matches!(remote.recover(9,vec![1,4]).await,Err(e) if e.is::<FenceLost>()));
            sqlx::raw_sql("DROP TABLE privchat_raft_routes,privchat_raft_retired,privchat_raft_projector,privchat_raft_cursor")
                .execute(&pool)
                .await?;
            Ok::<(), anyhow::Error>(())
        }).await?;
        lease.set_ready(true);
        wait(|| view.targets().len() == 1 && lease.locally_ready()).await?;
        let trace = Uuid::new_v4();
        let remote = Remote {
            view: &lease,
            trace,
        };
        let catalog = privchat_logic::sticker::StickerService::new();
        for key in [None, Some("animals"), Some("classic"), Some("food"), Some("missing")] {
            assert_eq!(catalog.read(Some(&remote), key).await?, catalog.response(key));
        }
        let login_request = audit_planning(&pool, &remote, member).await?;
        use privchat_logic::privacy;
        let subject = member as u64;
        let access = privchat_logic::channel::entities::Reads::bind(
            Some(Remote { view: &lease, trace }),
            || panic!("linked privacy access requested a local database"),
        );
        assert!(access.platform_username_searchable().await?);
        assert!(access.set_platform_username_searchable(false).await.is_err());
        assert!(access.write_privacy(subject, Default::default()).await.is_err());
        assert!(remote.platform_search(None).await?);
        assert!(remote.platform_search(Some(false)).await.is_err());
        assert!(remote.privacy_write(member,1,1).await.is_err());
        let setting = privchat_logic::image::Image::PlatformSearch { enabled:false, at:1234 };
        assert_eq!(setting.partition()?,0);
        let mut tx = pool.begin().await?;
        setting.persist(&mut tx).await?;
        assert_eq!(sqlx::query_scalar::<_,bool>("SELECT (value #>> '{}')::boolean FROM privchat_platform_settings WHERE key='privacy.username_searchable'").fetch_one(&mut *tx).await?,false);
        tx.rollback().await?;
        assert!(remote.platform_search(None).await?);
        let original = access.privacy_settings(subject).await?;
        assert!(original.allow_receive_message_from_non_friend);
        let change = |value: serde_json::Value| {
            sqlx::query("UPDATE privchat_users SET privacy_settings=$2 WHERE user_id=$1")
                .bind(member)
                .bind(value)
                .execute(&pool)
        };
        change(json!({
            "allow_receive_message_from_non_friend": false,
            "allow_view_by_non_friend": true,
            "allow_search_by_phone": false,
            "unknown": 42
        })).await?;
        let changed = privacy::remote(&remote, subject).await?;
        assert_eq!(changed.user_id, subject);
        assert!(!changed.allow_receive_message_from_non_friend);
        assert!(changed.allow_view_by_non_friend);
        assert!(!changed.allow_search_by_phone);
        let patch = privacy::PrivacySettingsUpdate {
            allow_receive_message_from_non_friend: Some(true),
            allow_view_by_non_friend: Some(false),
            ..Default::default()
        };
        {
            use privchat_logic::image::Image;
            Box::pin(check_qr_plan(&pool, &remote, subject)).await?;
            let plan = || access.plan_privacy(subject, &patch);
            let (delta, predicted) = plan().await?.unwrap();
            let (stale, _) = plan().await?.unwrap();
            assert!(predicted.allow_receive_message_from_non_friend);
            assert!(!predicted.allow_view_by_non_friend);
            assert!(!predicted.allow_search_by_phone);
            // Both plans are speculative, even when the first reply is lost.
            assert!(!privacy::remote(&remote, subject).await?.allow_receive_message_from_non_friend);
            let image = Image::Account(Box::new(delta));
            let wire = serde_json::to_vec(&image)?;
            let replay: Image = serde_json::from_slice(&wire)?;
            replay.validate()?;
            let mut tx = pool.begin().await?;
            image.persist(&mut tx).await?;
            replay.persist(&mut tx).await?;
            tx.commit().await?;
            let after = privacy::remote(&remote, subject).await?;
            assert!(after.allow_receive_message_from_non_friend);
            assert!(!after.allow_view_by_non_friend);
            assert!(!after.allow_search_by_phone);
            let unknown: i32 = sqlx::query_scalar(
                "SELECT (privacy_settings->>'unknown')::int FROM privchat_users WHERE user_id=$1",
            ).bind(member).fetch_one(&pool).await?;
            assert_eq!(unknown, 42);
            let mut tx = pool.begin().await?;
            assert!(stale.persist(&mut tx).await.is_err());
            tx.rollback().await?;
            assert!(privacy::plan::remote(&remote, i64::MAX as u64, &patch).await?.is_none());
        }
        change(json!({"allow_receive_message_from_non_friend": null})).await?;
        assert!(privacy::plan::remote(&remote, subject, &Default::default()).await.is_err());
        assert!(privacy::plan::remote(&remote, subject, &patch).await?.is_some());
        assert!(access.privacy_settings(subject).await.is_err());
        assert!(privacy::remote(&remote, i64::MAX as u64).await.is_err());
        change(json!({})).await?;
        assert!(privacy::remote(&remote, subject).await?.allow_receive_message_from_non_friend);
        use privchat_logic::channel::{DirectPlan, GroupIntent, InitialGroup};
        let group_plan = |ids: &[u64], capacity: usize| {
            GroupIntent::new(
                InitialGroup {
                    owner: owner as u64,
                    member_ids: ids,
                    capacity,
                    name: Some("remote group"),
                    description: Some("frozen"),
                },
                Uuid::new_v4().simple().to_string()[..16].to_owned(),
            )
        };
        assert!(group_plan(&[member as u64], 1).is_err());
        assert!(group_plan(&[i64::MAX as u64], 2)?
            .remote(&remote)
            .await
            .is_err());
        let initial_group = group_plan(&[member as u64, owner as u64, member as u64], 2)?;
        let command = initial_group.remote(&remote).await?;
        let group_id = command.channel;
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_groups WHERE group_id=$1)")
                .bind(group_id)
                .fetch_one(&pool)
                .await?;
        assert!(!exists, "group preflight leaked rows");
        let mut tx = pool.begin().await?;
        privchat_logic::image::Image::CreateGroup(Box::new(command))
            .persist(&mut tx)
            .await?;
        let counts:(i64,i64,i64,i64,i64)=sqlx::query_as("SELECT membership_version,
          (SELECT count(*) FROM privchat_group_members WHERE group_id=$1),
          (SELECT count(*) FROM privchat_channel_participants WHERE channel_id=$1),
          (SELECT count(*) FROM privchat_user_channels WHERE channel_id=$1),
          (SELECT count(*) FROM privchat_channel_membership_interval WHERE channel_id=$1 AND joined_pts=0)
          FROM privchat_channels WHERE channel_id=$1").bind(group_id).fetch_one(&mut *tx).await?;
        assert_eq!(counts, (2, 2, 2, 2, 2));
        tx.commit().await?;
        use privchat_logic::channel::entities::Reads as EntityReads;
        let pages = EntityReads::Linked(Remote { view: &lease, trace });
        let local_pages = EntityReads::Embedded(&pool);
        let uid = owner as u64;
        Box::pin(check_message_lookup(&pool, pages.remote().unwrap(), group_id, owner)).await?;
        Box::pin(check_account_creation(&pool,&pages,true)).await?;
        Box::pin(check_admin_account(&pool,&pages,true)).await?;
        Box::pin(check_account_reads(&pool,&pages)).await?;
        Box::pin(check_own_profile(&pool,&pages,true)).await?;
        Box::pin(check_bot(&pool,&pages,true)).await?;
        let gid = group_id as u64;
        sqlx::query("INSERT INTO privchat_messages(message_id,channel_id,sender_id,pts,message_type,content)
            VALUES ($1,$1,$2,1,0,repeat('x',80)||'needle红包'||repeat('y',80))")
            .bind(group_id).bind(owner).execute(&pool).await?;
        {
            use privchat_logic::admin_messages::Request as Admin;
            let page=|page,search|Admin::Page{channel:Some(gid),sender:Some(uid),start:Some(0),end:Some(i64::MAX),page,size:1,search};
            for reads in [&pages,&local_pages] {
                let (rows,total)=reads.admin_messages(page(1,None)).await?.unwrap();
                assert_eq!(total,1);
                assert_eq!(rows[0]["message_id"],gid);
                assert_eq!(reads.admin_messages(Admin::After{channel:gid,after:0,limit:1}).await?.unwrap().0,rows);
                assert_eq!(reads.admin_messages(page(2,None)).await?,Some((vec![],1)));
                let hits=reads.admin_messages(page(1,Some(("NEEDLE红包".into(),Some(0))))).await?.unwrap();
                assert_eq!(hits.1,1);
                assert_eq!(hits.0[0]["message_type"],0);
                assert_eq!(reads.admin_messages(page(1,Some(("needle".into(),Some(1))))).await?,Some((vec![],0)));
                let detail=reads.admin_messages(Admin::Detail(gid)).await?.unwrap();
                assert_eq!(detail.0[0]["content"],rows[0]["content"]);
                assert!(reads.admin_messages(Admin::After{channel:gid,after:i64::MAX as u64,limit:1}).await?.is_none());
                assert!(reads.admin_messages(page(0,None)).await.is_err());
            }
            assert!(remote.admin_messages(&[255;12]).await.is_err());
        }
        {
            use privchat_logic::message_commit::reaction::{Request,Action,Outcome};
            let q=Request{target:gid,actor:uid,message:77222229,action:Action::Set("👍".into())};
            assert!(pages.reaction(q.clone(),false).await.is_err());
            let Outcome::Changed(_,Some(image))=pages.reaction(q,true).await? else{panic!("missing plan")};
            let lookup=||sqlx::query_scalar::<_,String>("SELECT emoji FROM privchat_message_reactions WHERE message_id=$1 AND user_id=$2").bind(group_id).bind(uid as i64);
            let mut tx=pool.begin().await?;
            assert!(lookup().fetch_optional(&mut *tx).await?.is_none());
            image.persist(&mut tx).await?;
            assert_eq!(lookup().fetch_one(&mut *tx).await?,"👍");
            tx.rollback().await?;
        }
        {
            use privchat_logic::message_commit::revoke::{Request as Revoke,Refusal};
            let command=Revoke::client(gid,gid,uid,77222221,0);
            assert!(pages.revoke(command,false).await.is_err());
            assert!(matches!(pages.revoke(Revoke::client(gid,gid,member as u64,77222222,0),true).await?,Err(Refusal::Denied)));
            let planned=pages.revoke(command,true).await?.unwrap();
            let mut tx=pool.begin().await?;
            let revoked=|| sqlx::query_scalar::<_,bool>("SELECT revoked FROM privchat_messages WHERE message_id=$1").bind(group_id);
            assert!(!revoked().fetch_one(&mut *tx).await?);
            planned.image.unwrap().persist(&mut tx).await?;
            assert!(revoked().fetch_one(&mut *tx).await?);
            tx.rollback().await?;
        }
        let searcher = member as u64;
        use privchat_logic::history_page::Request as History;
        let window = History::around(searcher, gid, gid, 0, 0);
        let remote_anchor = pages.history_page(window).await?.unwrap().anchor;
        assert_eq!(remote_anchor, local_pages.history_page(window).await?.unwrap().anchor);
        assert_eq!(remote_anchor.unwrap()["message_id"], gid);
        let first_page = History::older(searcher, gid, None, 10);
        assert_eq!(pages.history_page(first_page).await?.unwrap().before.len(), 1);
        assert!(pages.history_page(History::older(searcher, gid, Some(gid), 10))
            .await?.unwrap().before.is_empty());
        assert!(pages.history_page(History::older(searcher, gid, Some(g as u64), 10))
            .await?.is_none());
        assert!(remote.history_page(&[0; 27]).await.is_err());
        assert!(remote.history_search(&[0; 24]).await.is_err());
        let hits = pages.history_search(searcher, Some(gid), "needle红包", None, 5).await?;
        assert_eq!(hits, local_pages.history_search(searcher, Some(gid), "needle红包", None, 5).await?);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].ranges, vec![(25,33)]);
        assert!(hits[0].snippet.starts_with('…') && hits[0].snippet.ends_with('…'));
        let key = (hits[0].created_at, hits[0].message_id);
        assert!(pages.history_search(searcher, None, "needle红包", Some(key), 5).await?.is_empty());
        let groups = pages.groups(uid, 0, 200).await?;
        assert_eq!(groups, local_pages.groups(uid, 0, 200).await?);
        assert!(groups.0.iter().any(|r| r.group_id == group_id));
        let (first, more) = pages.members(uid, 0, gid, 1).await?;
        assert!(more && first.len() == 1);
        let since = first[0].sync_version as u64;
        let second = pages.members(uid, since, gid, 1).await?;
        assert_eq!(second, local_pages.members(uid, since, gid, 1).await?);
        assert!(!second.1 && second.0.len() == 1 && second.0[0].user_id != first[0].user_id);
        assert!(pages.members(i64::MAX as u64, 0, gid, 200).await?.0.is_empty());
        // The channel participant still exists when the group membership expires.
        sqlx::query("UPDATE privchat_group_members SET left_at=now_millis() WHERE group_id=$1 AND user_id=$2")
            .bind(group_id).bind(member).execute(&pool).await?;
        for reads in [&pages, &local_pages] {
            assert!(reads.history_page(window).await?.is_none());
            assert!(reads.history_page(first_page).await?.is_none());
            for scope in [None, Some(gid)] {
                assert!(reads.history_search(searcher, scope, "needle红包", None, 5).await?.is_empty());
            }
        }
        sqlx::query("UPDATE privchat_group_members SET left_at=NULL WHERE group_id=$1 AND user_id=$2")
            .bind(group_id).bind(member).execute(&pool).await?;
        assert!(pages.history_page(window).await?.is_some());
        sqlx::query("UPDATE privchat_channel_participants SET left_at=now_millis() WHERE channel_id=$1 AND user_id=$2")
            .bind(group_id).bind(member).execute(&pool).await?;
        assert!(pages.members(member as u64, 0, gid, 200).await?.0.is_empty());
        assert!(pages.history_page(window).await?.is_none());
        assert!(pages.history_page(first_page).await?.is_none());
        assert!(pages.history_search(searcher, Some(gid), "needle红包", None, 5).await?.is_empty());
        sqlx::query("DELETE FROM privchat_messages WHERE message_id=$1 AND channel_id=$1")
            .bind(group_id).execute(&pool).await?;
        sqlx::query("UPDATE privchat_channel_participants SET left_at=NULL WHERE channel_id=$1 AND user_id=$2")
            .bind(group_id).bind(member).execute(&pool).await?;
        use privchat_logic::channel::snapshot;
        sqlx::query("UPDATE privchat_channel_participants SET role=0,mute_until=111,nickname='test' WHERE channel_id=$1 AND user_id=$2")
            .bind(group_id).bind(member).execute(&pool).await?;
        sqlx::query(
            "UPDATE privchat_group_members SET mute_until=222 WHERE group_id=$1 AND user_id=$2",
        )
        .bind(group_id)
        .bind(member)
        .execute(&pool)
        .await?;
        sqlx::query(
            "UPDATE privchat_groups SET all_muted=true,allow_member_invite=false WHERE group_id=$1",
        )
        .bind(group_id)
        .execute(&pool)
        .await?;
        let channels = [group_id, i64::MAX];
        let heads = remote.visible_heads(member, &channels).await?;
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[&group_id], 0);
        Box::pin(difference::exercise(&pool,&pages,&local_pages,searcher,group_id)).await?;
        let mut many = (1..=2048).filter(|&id| id != group_id && id != g).collect::<Vec<_>>();
        many.extend([group_id, i64::MAX-1, i64::MAX]);
        many.sort_unstable();
        assert!(many.len() > 2048);
        assert_eq!(pages.visible_heads(searcher, &many).await?, heads);
        assert_eq!(local_pages.visible_heads(searcher, &many).await?, heads);
        assert!(pages.visible_heads(searcher, &[]).await?.is_empty());
        assert!(pages.visible_heads(searcher, &[group_id, group_id]).await.is_err());
        sqlx::query("UPDATE privchat_group_members SET left_at=now_millis() WHERE group_id=$1 AND user_id=$2")
            .bind(group_id).bind(member).execute(&pool).await?;
        assert!(pages.group_settings(gid, member as u64).await?.is_none());
        assert!(pages.group_friendship(gid, owner as u64, member as u64).await?.is_none());
        assert!(pages.visible_heads(searcher, &channels).await?.is_empty());
        assert!(matches!(pages.difference(searcher,&difference::request(gid),None).await?,
            privchat_logic::difference::Read::Missing));
        sqlx::query("UPDATE privchat_group_members SET left_at=NULL WHERE group_id=$1 AND user_id=$2")
            .bind(group_id).bind(member).execute(&pool).await?;
        assert!(remote.visible_heads(i64::MAX, &channels).await?.is_empty());
        for reader in [&pages, &local_pages] {
            let settings = reader.group_settings(gid, member as u64).await?.unwrap();
            assert!(settings.all_muted && !settings.member_can_invite);
            assert!(reader.group_policy(gid).await?.unwrap().all_muted);
            assert!(reader.group_settings(gid, i64::MAX as u64).await?.is_none());
            assert!(reader.group_settings(gid, 0).await.is_err());
            assert!(reader.group_friendship(gid, member as u64, 0).await.is_err());
        }
        sqlx::query("UPDATE privchat_groups SET allow_member_add_friend=false WHERE group_id=$1")
            .bind(group_id).execute(&pool).await?;
        assert_eq!(pages.group_friendship(gid, member as u64, owner as u64).await?, Some(true));
        assert_eq!(pages.group_friendship(gid, owner as u64, member as u64).await?, Some(true));
        assert_eq!(pages.group_friendship(gid, member as u64, member as u64).await?, Some(false));
        sqlx::query("UPDATE privchat_groups SET allow_member_add_friend=true WHERE group_id=$1")
            .bind(group_id).execute(&pool).await?;
        let full = snapshot::remote(&remote, group_id, None).await?.unwrap();
        let policy = full.policy.unwrap();
        assert_eq!(policy.owner_id, owner);
        assert!(policy.all_muted && !policy.allow_member_invite);
        assert_eq!(full.members.len(), 2);
        assert_eq!(full.members[0].role, 0);
        assert_eq!(full.members[1].role, 2);
        assert_eq!(full.members[1].nickname.as_deref(), Some("test"));
        // Interrupt only the established mTLS read connection. Registration
        // stays live and the single follow-up call must reach replica B.
        {
            let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let mut config = settings("msg");
            config.seeds = vec![relay.local_addr()?, seeds[1]];
            let mut reader = msg.view();
            reader.enable_moderation_plans(&config)?;
            let read = Remote {
                view: &reader,
                trace,
            };
            let grant = reader.projection_grant()?;
            let primary = seeds[0];
            let tunnel = tokio::spawn(async move {
                let (mut incoming, _) = relay.accept().await?;
                drop(relay);
                let mut upstream = tokio::net::TcpStream::connect(primary).await?;
                tokio::io::copy_bidirectional(&mut incoming, &mut upstream).await
            });
            let initial = snapshot::remote(&read, group_id, None).await?.unwrap();
            assert_eq!(initial.members[1].nickname.as_deref(), Some("test"));
            let _backup = launch(1)?;
            tokio::time::timeout(Duration::from_secs(5), async {
                while tokio::net::TcpStream::connect(seeds[1]).await.is_err() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await?;
            tunnel.abort();
            assert!(tunnel.await.unwrap_err().is_cancelled());
            let rename = |name: &'static str| {
                sqlx::query(
                    "UPDATE privchat_channel_participants SET nickname=$3
                     WHERE channel_id=$1 AND user_id=$2",
                )
                .bind(group_id)
                .bind(member)
                .bind(name)
                .execute(&pool)
            };
            rename("after-disconnect").await?;
            let recovered = snapshot::remote(&read, group_id, None).await?.unwrap();
            assert_eq!(
                recovered.members[1].nickname.as_deref(),
                Some("after-disconnect")
            );
            // A TCP connection can remain open after the read path stops.
            // Test both a blocked TLS handshake and a silent established peer.
            for warm in [false, true] {
                let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                config.seeds = vec![relay.local_addr()?, seeds[1]];
                let mut stalled = msg.view();
                stalled.enable_moderation_plans(&config)?;
                let caller = Remote { view: &stalled, trace };
                let (stop, paused) = tokio::sync::oneshot::channel::<()>();
                let (observed, mut blocked) = tokio::sync::oneshot::channel();
                let tunnel = tokio::spawn(async move {
                    let (mut incoming, _) = relay.accept().await?;
                    drop(relay);
                    let mut upstream = tokio::net::TcpStream::connect(primary).await?;
                    if warm {
                        tokio::select! {
                            _ = paused => (),
                            _ = tokio::io::copy_bidirectional(&mut incoming, &mut upstream) =>
                                anyhow::bail!("relay closed before pause"),
                        }
                    }
                    let _ = observed.send(());
                    // Keep both sockets open without relaying more bytes.
                    std::future::pending::<()>().await;
                    Ok::<_, anyhow::Error>(())
                });
                if warm {
                    snapshot::remote(&caller, group_id, None).await?.unwrap();
                    stop.send(()).unwrap();
                    tokio::time::timeout(Duration::from_secs(1), &mut blocked).await??;
                }
                let name = if warm { "after-stalled-rpc" } else { "after-stalled-tls" };
                rename(name).await?;
                let result = snapshot::remote(&caller, group_id, None).await;
                let blocked_peer = !tunnel.is_finished() && (warm || blocked.try_recv().is_ok());
                tunnel.abort();
                let _ = tunnel.await;
                assert!(blocked_peer);
                let updated = result?.unwrap();
                assert_eq!(updated.members[1].nickname.as_deref(), Some(name));
                assert!(stalled.projection_grant()? == grant);
            }
            // Hold the first TLS handshake open while other heads calls
            // queue behind it. Their retries must reach the live second seed
            // without waiting for the first seed to accept another socket.
            {
                let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                config.seeds = vec![silent.local_addr()?, seeds[1]];
                let mut stalled = msg.view();
                stalled.enable_moderation_plans(&config)?;
                let caller = Remote { view: &stalled, trace };
                let first = caller.visible_heads(member, &channels);
                tokio::pin!(first);
                let (_blocked, _) = tokio::select! {
                    socket = silent.accept() => socket?,
                    _ = &mut first => anyhow::bail!("heads bypassed the first seed"),
                };
                let (first, second, hidden) = tokio::join!(
                    first,
                    caller.visible_heads(member, &channels),
                    caller.visible_heads(i64::MAX, &channels),
                );
                assert_eq!(first?, heads);
                assert_eq!(second?, heads);
                assert!(hidden?.is_empty());
                assert_eq!(caller.visible_heads(member, &channels).await?, heads);
                assert!(stalled.projection_grant()? == grant);
                assert!(tokio::time::timeout(Duration::from_millis(30), silent.accept())
                    .await.is_err(), "heads reconnected to the stalled seed");
            }
            rename("test").await?;
            assert_eq!(recovered.policy.unwrap().owner_id, owner);
            assert_eq!(recovered.members.len(), 2);
            assert!(reader.projection_grant()? == grant);
        }
        use privchat_logic::channel::index;
        sqlx::query("UPDATE privchat_user_channels SET is_hidden=true,is_muted=true WHERE channel_id=$1 AND user_id=$2")
            .bind(group_id).bind(member).execute(&pool).await?;
        assert!(index::remote(&remote, member, 0)
            .await?
            .iter()
            .any(|r| *r == (group_id, 5)));
        assert!(index::remote(&remote, member, group_id).await?.is_empty());
        use privchat_logic::channel::cursors;
        sqlx::query("INSERT INTO privchat_channel_read_cursor(channel_id,user_id,last_read_pts) VALUES ($1,$2,9),($1,$3,15)")
            .bind(group_id).bind(owner).bind(member).execute(&pool).await?;
        let page = cursors::remote(&remote, member, 0, Some(group_id), 1).await?;
        assert_eq!(page.len(), 2);
        assert_eq!((page[0].kind, page[0].reader, page[0].pts), (2, 0, 9));
        assert_eq!((page[1].kind, page[1].reader, page[1].pts), (2, member, 15));
        assert_eq!(
            cursors::remote(&remote, member, page[0].version, None, 1).await?,
            page[1..]
        );
        use privchat_internal::moderation::DetailQuery;
        use privchat_logic::channel::detail::{self, Denied};
        let receipt = DetailQuery {
            channel: group_id,
            user: member,
            message: group_id,
            days: 7,
            after: 0,
            limit: 1,
        };
        sqlx::query("INSERT INTO privchat_messages(message_id,channel_id,sender_id,pts,message_type,content) VALUES ($1,$1,$2,9,1,'receipt')")
            .bind(group_id).bind(member).execute(&pool).await?;
        let receipt_uuid = Uuid::new_v4();
        let receipt_text = receipt_uuid.to_string();
        let receipt_device = receipt_text.as_str();
        assert!(remote.projected_receipt(member, receipt_device, u64::MAX).await?.is_none());
        use privchat_internal::timeline::{wire_claim_key, LegacyReceipt, WireReceipt};
        let wire = || remote.wire_receipt(member, receipt_device, u64::MAX);
        assert!(wire().await?.is_none());
        let key = wire_claim_key(member as u64, receipt_device, u64::MAX);
        sqlx::query("INSERT INTO privchat_message_dedup(dedup_key,message_id,created_at) VALUES($1,$2,1)")
            .bind(&key).bind(group_id).execute(&pool).await?;
        let wrong_key = wire_claim_key(owner as u64, receipt_device, u64::MAX);
        sqlx::query("INSERT INTO privchat_message_dedup(dedup_key,message_id,created_at) VALUES($1,$2,1)")
            .bind(&wrong_key).bind(group_id).execute(&pool).await?;
        assert!(remote.wire_receipt(owner, receipt_device, u64::MAX).await.is_err());
        sqlx::query("DELETE FROM privchat_message_dedup WHERE dedup_key=$1")
            .bind(&wrong_key).execute(&pool).await?;
        let expected = WireReceipt::Legacy(LegacyReceipt { channel: group_id, message: group_id, pts: 9 });
        assert_eq!(wire().await?, Some(expected));
        assert!(remote.wire_receipt(member, "other", u64::MAX).await?.is_none());
        sqlx::query("UPDATE privchat_message_dedup SET message_id=-1 WHERE dedup_key=$1")
            .bind(&key).execute(&pool).await?;
        assert!(wire().await.is_err());
        sqlx::query("UPDATE privchat_message_dedup SET message_id=$2 WHERE dedup_key=$1")
            .bind(&key).bind(group_id).execute(&pool).await?;
        sqlx::query("UPDATE privchat_messages SET local_message_id=2 WHERE message_id=$1")
            .bind(group_id).execute(&pool).await?;
        assert!(wire().await.is_err());
        sqlx::query("UPDATE privchat_messages SET local_message_id=NULL WHERE message_id=$1")
            .bind(group_id).execute(&pool).await?;
        sqlx::query("INSERT INTO privchat_client_msg_registry(sender_id,device_id,local_message_id,
            channel_id,channel_type,pts,server_msg_id) VALUES($1,$2,-1,$3,2,9,$3)")
            .bind(member).bind(receipt_device).bind(group_id).execute(&pool).await?;
        assert!(wire().await.is_err());
        // Missing local ID cannot turn a conflicting claim into a fresh send.
        assert!(remote.projected_receipt(member, receipt_device, u64::MAX).await.is_err());
        let created:i64 = sqlx::query_scalar("UPDATE privchat_messages SET local_message_id=-1
            WHERE message_id=$1 RETURNING created_at").bind(group_id).fetch_one(&pool).await?;
        let projected = remote.projected_receipt(member, receipt_device, u64::MAX).await?.unwrap();
        assert_eq!((projected.message, projected.channel, projected.pts, projected.timestamp),
            (group_id, group_id, 9, created));
        assert!(projected.live);
        Box::pin(check_send_confirmation(&pool, &remote, member, receipt_uuid, group_id, created)).await?;
        assert_eq!(wire().await?, Some(WireReceipt::Registry(projected)));
        sqlx::query("INSERT INTO privchat_messages(message_id,channel_id,sender_id,pts,local_message_id,
            message_type,content,created_at) VALUES ($1,$1,$2,9,-1,1,'ambiguous receipt',$3)")
            .bind(group_id).bind(member).bind(created+1).execute(&pool).await?;
        assert!(remote.projected_receipt(member, receipt_device, u64::MAX).await.is_err());
        sqlx::query("DELETE FROM privchat_messages WHERE message_id=$1 AND created_at=$2")
            .bind(group_id).bind(created+1).execute(&pool).await?;
        assert!(remote.projected_receipt(member, "other", u64::MAX).await?.is_none());
        sqlx::query("DELETE FROM privchat_client_msg_registry WHERE sender_id=$1 AND device_id=$2")
            .bind(member).bind(receipt_device).execute(&pool).await?;
        assert_eq!(wire().await?, Some(expected));
        sqlx::query("INSERT INTO privchat_messages(message_id,channel_id,sender_id,pts,local_message_id,
            message_type,content,created_at) VALUES ($1,$1,$2,9,-1,1,'ambiguous legacy receipt',$3)")
            .bind(group_id).bind(member).bind(created+1).execute(&pool).await?;
        assert!(wire().await.is_err());
        sqlx::query("DELETE FROM privchat_messages WHERE message_id=$1 AND created_at=$2")
            .bind(group_id).bind(created+1).execute(&pool).await?;
        sqlx::query("DELETE FROM privchat_message_dedup WHERE dedup_key=$1")
            .bind(&key).execute(&pool).await?;
        use privchat_internal::moderation::{ReadTask, ReadWork};
        use privchat_logic::read_cursor::work::{self, Reply};
        let expected = privchat_logic::read_cursor::badge_count(&pool, owner, Some(group_id)).await?;
        assert!(matches!(work::remote(&remote, ReadWork {
            reader: owner, channel: group_id, task: ReadTask::Badge,
        }).await?, Reply::Badge(value) if value == expected));
        let preview = |requested, accepted| ReadWork {
            reader: owner,
            channel: group_id,
            task: ReadTask::Preview {
                requested,
                accepted,
            },
        };
        sqlx::query("INSERT INTO privchat_channel_pts(channel_id,current_pts) VALUES ($1,20) ON CONFLICT(channel_id) DO UPDATE SET current_pts=20")
            .bind(group_id).execute(&pool).await?;
        assert_eq!(remote.visible_heads(owner, &channels).await?[&group_id], 20);
        assert_eq!(privchat_logic::channel::heads::current(&pool, &[gid,i64::MAX as u64,gid]).await?,
            vec![(gid,20),(i64::MAX as u64,0),(gid,20)]);
        assert!(matches!(
            work::remote(&remote, preview(21, 10)).await?,
            Reply::BeyondHead(20)
        ));
        assert!(matches!(
            work::remote(&remote, preview(9, 8)).await?,
            Reply::Unchanged(9)
        ));
        let Reply::Advance(change) = work::remote(&remote, preview(20, 12)).await? else {
            anyhow::bail!("missing cursor preview")
        };
        assert_eq!((change.previous, change.pts, change.head), (9, 12, 20));
        let notify = ReadWork {
            reader: owner,
            channel: group_id,
            task: ReadTask::Notify {
                previous: 0,
                pts: 9,
                after: 0,
            },
        };
        // The author owns the maximum (15). The runner-up is 9, not the rolled-back preview (12).
        assert!(
            matches!(work::remote(&remote,notify).await?,Reply::Group(rows) if rows==vec![(member,9)])
        );
        let mut tx = pool.begin().await?;
        let image = privchat_logic::image::Image::ReadCursor(change);
        image.persist(&mut tx).await?;
        tx.commit().await?;
        assert!(matches!(
            work::remote(&remote, preview(12, 12)).await?,
            Reply::Unchanged(12)
        ));
        assert!(
            matches!(work::remote(&remote,notify).await?,Reply::Group(rows) if rows==vec![(member,12)])
        );
        let skip = ReadWork {
            task: ReadTask::Notify {
                previous: 9,
                pts: 12,
                after: 0,
            },
            ..notify
        };
        assert!(matches!(work::remote(&remote,skip).await?,Reply::Group(rows) if rows.is_empty()));
        let next = ReadWork {
            task: ReadTask::Notify {
                previous: 0,
                pts: 12,
                after: member,
            },
            ..notify
        };
        assert!(matches!(work::remote(&remote,next).await?,Reply::Group(rows) if rows.is_empty()));
        assert_eq!(
            privchat_logic::read_cursor::head(&pool, group_id).await?,
            20
        );
        let first = detail::remote(&remote, receipt).await?.unwrap();
        assert_eq!((first.recipients, first.reads, first.more), (1, 1, false));
        assert_eq!(first.readers.len(), 1);
        assert_eq!(first.readers[0].id, owner);
        assert!(first.readers[0].loaded);
        assert_eq!(detail::load(&pool, receipt).await?.unwrap(), first);
        let count = detail::remote(
            &remote,
            DetailQuery {
                limit: 0,
                ..receipt
            },
        )
        .await?
        .unwrap();
        assert_eq!(
            (count.reads, count.readers.len(), count.more),
            (1, 0, false)
        );
        assert!(detail::remote(
            &remote,
            DetailQuery {
                after: owner,
                ..receipt
            }
        )
        .await?
        .unwrap()
        .readers
        .is_empty());
        assert_eq!(
            detail::remote(
                &remote,
                DetailQuery {
                    user: owner,
                    ..receipt
                }
            )
            .await?,
            Err(Denied::Sender)
        );
        assert_eq!(
            detail::remote(
                &remote,
                DetailQuery {
                    channel: g,
                    ..receipt
                }
            )
            .await?,
            Err(Denied::Channel)
        );
        // A reader leaving exactly at the message PTS remains eligible. A join at
        // that PTS does not count, even with an advanced cursor.
        for (uid, joined, left) in [(g + 30, 1_i64, Some(9_i64)), (g + 40, 9, None)] {
            sqlx::query("INSERT INTO privchat_users(user_id,qr_key) VALUES($1,$2)")
                .bind(uid)
                .bind(Uuid::new_v4().simple().to_string()[..16].to_owned())
                .execute(&pool)
                .await?;
            sqlx::query("INSERT INTO privchat_channel_membership_interval(channel_id,user_id,joined_pts,left_pts) VALUES($1,$2,$3,$4)").bind(group_id).bind(uid).bind(joined).bind(left).execute(&pool).await?;
            sqlx::query("INSERT INTO privchat_channel_read_cursor(channel_id,user_id,last_read_pts) VALUES ($1,$2,10)").bind(group_id).bind(uid).execute(&pool).await?;
        }
        let p1 = detail::remote(&remote, receipt).await?.unwrap();
        assert_eq!((p1.reads, p1.recipients, p1.more), (2, 2, true));
        assert_eq!(p1.readers[0].nickname, format!("test{owner}"));
        let p2 = detail::remote(
            &remote,
            DetailQuery {
                after: p1.readers[0].id,
                ..receipt
            },
        )
        .await?
        .unwrap();
        assert_eq!((p2.readers[0].id, p2.more), (g + 30, false));
        for (set, reason) in [
            ("revoked=true", Denied::Revoked),
            ("revoked=false,read_detail_expires_at=1", Denied::Expired),
        ] {
            sqlx::query(&format!(
                "UPDATE privchat_messages SET {set} WHERE message_id=$1"
            ))
            .bind(group_id)
            .execute(&pool)
            .await?;
            assert_eq!(detail::remote(&remote, receipt).await?, Err(reason));
        }
        sqlx::query("UPDATE privchat_messages SET read_detail_expires_at=NULL WHERE message_id=$1")
            .bind(group_id)
            .execute(&pool)
            .await?;
        let partial = snapshot::remote(&remote, group_id, Some(member))
            .await?
            .unwrap();
        assert!(partial.policy.is_none());
        assert!(partial.posting.unwrap().all_muted);
        sqlx::query("UPDATE privchat_groups SET all_muted=false,allow_member_post=false WHERE group_id=$1")
            .bind(group_id).execute(&pool).await?;
        let changed = snapshot::remote(&remote, group_id, Some(member)).await?.unwrap();
        assert_eq!(changed.posting, Some(snapshot::Posting {
            all_muted: false, allow_member_post: false,
        }));
        sqlx::query("UPDATE privchat_groups SET all_muted=true,allow_member_post=true WHERE group_id=$1")
            .bind(group_id).execute(&pool).await?;
        assert_eq!(partial.members.len(), 1);
        assert_eq!(partial.members[0].mute_until, Some(222));
        sqlx::query(
            "UPDATE privchat_group_members SET left_at=333 WHERE group_id=$1 AND user_id=$2",
        )
        .bind(group_id)
        .bind(member)
        .execute(&pool)
        .await?;
        assert_eq!(
            snapshot::remote(&remote, group_id, None)
                .await?
                .unwrap()
                .members
                .len(),
            1
        );
        assert!(snapshot::remote(&remote, group_id, Some(member))
            .await?
            .unwrap()
            .members
            .is_empty());
        assert!(snapshot::remote(&remote, i64::MAX, None).await?.is_none());

        assert_eq!(
            cursors::remote(&remote, member, 0, Some(group_id), 200).await?,
            page[1..]
        );
        assert_eq!(
            detail::remote(&remote, receipt).await?,
            Err(Denied::Membership)
        );
        assert!(
            matches!(work::remote(&remote,notify).await?,Reply::Group(rows) if rows.is_empty())
        );
        assert!(work::remote(
            &remote,
            ReadWork {
                reader: member,
                ..preview(18, 18)
            }
        )
        .await
        .is_err());
        let ready = || privchat_logic::channel::DirectRow::ready_remote(&remote, owner, member, None, None);
        assert!(ready().await?.is_none());
        let DirectPlan::New(cmd) =
            DirectPlan::remote(&remote, owner, member, Some("invite"), Some("42")).await?
        else {
            anyhow::bail!("expected new direct channel");
        };
        let direct = cmd.channel;
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM privchat_channels WHERE channel_id=$1)",
        )
        .bind(direct)
        .fetch_one(&pool)
        .await?;
        assert!(!exists, "preview must roll back");
        let mut tx = pool.begin().await?;
        cmd.persist(&mut tx).await?;
        tx.commit().await?;
        let row:(String,String,i64)=sqlx::query_as("SELECT create_source,create_source_id,(SELECT count(*) FROM privchat_channel_participants WHERE channel_id=$1) FROM privchat_channels WHERE channel_id=$1")
            .bind(direct).fetch_one(&pool).await?;
        assert_eq!(row, ("invite".into(), "42".into(), 2));
        assert!(
            matches!(DirectPlan::remote(&remote,owner,member,None,None).await?,DirectPlan::Existing(id) if id==direct as u64)
        );
        use privchat_logic::identity::system_sender::{EventTarget, Reads as EventReads};
        let notices = EventReads::Linked(Remote { view: &lease, trace });
        let target = || notices.event_target(direct as u64, owner as u64);
        assert_eq!(target().await?, None);
        for (kind, expected) in [(1i16, Some(EventTarget::System(member))), (3, None), (0, None)] {
            sqlx::query("UPDATE privchat_users SET user_type=$1 WHERE user_id=$2")
                .bind(kind).bind(member).execute(&pool).await?;
            assert_eq!(target().await?, expected);
            assert_eq!(notices.event_target(group_id as u64, owner as u64).await?, None);
        }
        use privchat_logic::channel::preference;
        let pin = preference::remote(&remote, direct, owner, 4).await?.unwrap();
        assert!(preference::remote(&remote, direct, owner, 3).await?.is_none());
        let mut tx = pool.begin().await?;
        pin.persist(&mut tx).await?;
        tx.commit().await?;
        assert!(preference::remote(&remote, direct, owner, 4).await?.is_none());
        assert!(preference::remote(&remote, direct, i64::MAX, 4).await.is_err());
        {
            let channels = pages.channels(uid, 0, None, 200).await?;
            assert_eq!(channels, local_pages.channels(uid, 0, None, 200).await?);
            let pinned = channels.0.iter().find(|r| r.channel_id == direct).unwrap();
            assert!(pinned.is_pinned);
            let after = channels.0[0].channel_id as u64;
            let rest = pages.channels(uid, 0, Some(after), 200).await?;
            assert_eq!(rest.0, channels.0[1..]);
            assert!(pages.channels(uid, channels.0.last().unwrap().sync_version as u64, None, 200).await?.0.is_empty());
        }
        sqlx::query("DELETE FROM privchat_user_channels WHERE channel_id=$1")
            .bind(direct).execute(&pool).await?;
        assert!(ready().await?.is_none());
        let DirectPlan::Repair(repair) = DirectPlan::remote(&remote, owner, member, None, None).await?
        else {
            anyhow::bail!("expected a direct repair");
        };
        let count = "SELECT count(*) FROM privchat_user_channels WHERE channel_id=$1";
        assert_eq!(sqlx::query_scalar::<_,i64>(count).bind(direct).fetch_one(&pool).await?, 0);
        let mut tx = pool.begin().await?;
        repair.persist(&mut tx).await?;
        tx.commit().await?;
        assert_eq!(sqlx::query_scalar::<_,i64>(count).bind(direct).fetch_one(&pool).await?, 2);
        assert!(matches!(DirectPlan::remote(&remote,owner,member,None,None).await?,
            DirectPlan::Existing(id) if id==direct as u64));
        assert!(remote.direct(member, owner, None, None).await.is_err());
        let projected =
            privchat_logic::channel::DirectRow::remote(&remote, owner, member, direct).await?;
        assert_eq!(projected.channel_id, direct);
        let seq = "SELECT last_value FROM privchat_channel_entity_sync_version_seq";
        let before: i64 = sqlx::query_scalar(seq).fetch_one(&pool).await?;
        let (first, second) = tokio::try_join!(ready(), ready())?;
        assert_eq!(first.unwrap().channel_id, direct);
        assert_eq!(second.unwrap().sync_version, projected.sync_version);
        assert_eq!(sqlx::query_scalar::<_, i64>(seq).fetch_one(&pool).await?, before);
        assert_eq!(index::remote(&remote, member, 0).await?, vec![(direct, 0)]);
        assert_eq!(index::remote(&remote, owner, 0).await?.len(), 2);
        for (pts, previous, advanced) in [(7, 0, true), (6, 7, false)] {
            let stored = privchat_logic::read_cursor::standalone_upsert(
                &pool,
                owner as u64,
                direct as u64,
                pts,
                None,
            )
            .await?;
            assert_eq!(
                (stored.previous_pts, stored.last_read_pts, stored.advanced),
                (previous, 7, advanced)
            );
        }
        let dm_page = cursors::remote(&remote, member, 0, Some(direct), 200).await?;
        assert_eq!(dm_page.len(), 1);
        assert_eq!(
            (dm_page[0].kind, dm_page[0].reader, dm_page[0].pts),
            (1, owner, 7)
        );
        assert!(cursors::remote(&remote, i64::MAX, 0, None, 200)
            .await?
            .is_empty());
        assert!(
            matches!(work::remote(&remote,ReadWork{channel:direct,..notify}).await?,Reply::Direct(peer) if peer==member)
        );
        use privchat_internal::timeline::DeliveryCheck;
        use privchat_logic::delivery;
        sqlx::query("INSERT INTO privchat_messages(message_id,channel_id,sender_id,pts,message_type,content) VALUES ($1,$1,$2,1,1,'direct delivery')")
            .bind(direct).bind(owner).execute(&pool).await?;
        let ack = DeliveryCheck {
            message: direct,
            peer: member,
            session: u64::MAX,
            at: chrono::Utc::now().timestamp_millis(),
            expected: None,
        };
        // A stalled receipt table must leave a planner connection for the
        // channel snapshot required by sync/submit. Observe actual lock waits
        // before reading the snapshot, then release all eight remote callers.
        {
            let mut lock = pool.begin().await?;
            sqlx::query("LOCK TABLE privchat_message_delivery_receipts IN ACCESS EXCLUSIVE MODE")
                .execute(&mut *lock)
                .await?;
            let foreground = async {
                tokio::time::timeout(Duration::from_millis(350), async {
                    loop {
                        let waiting: i64 = sqlx::query_scalar(
                            "SELECT count(*) FROM pg_locks
                             WHERE relation='privchat_message_delivery_receipts'::regclass
                               AND database=(SELECT oid FROM pg_database WHERE datname=current_database())
                               AND NOT granted AND mode='AccessShareLock'",
                        ).fetch_one(&mut *lock).await?;
                        anyhow::ensure!(waiting <= 3, "delivery exhausted the planner pool");
                        if waiting == 3 {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    let channel = snapshot::remote(&remote, direct, Some(owner)).await?;
                    anyhow::ensure!(channel.is_some(), "missing foreground snapshot");
                    lock.rollback().await?;
                    Ok::<_,anyhow::Error>(())
                }).await??;
                Ok::<_, anyhow::Error>(())
            };
            let read = || delivery::remote(&remote, ack);
            let (_, a, b, c, d, e, f, g, h) = tokio::try_join!(
                foreground,
                read(),
                read(),
                read(),
                read(),
                read(),
                read(),
                read(),
                read()
            )?;
            for row in [a, b, c, d, e, f, g, h] {
                assert_eq!(row, Some(ack.receipt(direct, owner)?));
            }
        }
        let second = DeliveryCheck {
            session: 3,
            at: 900,
            ..ack
        };
        for bad in [
            DeliveryCheck { peer: owner, ..ack },
            DeliveryCheck {
                peer: g + 99,
                ..ack
            },
            DeliveryCheck {
                message: group_id,
                peer: owner,
                ..ack
            },
        ] {
            assert!(delivery::remote(&remote, bad).await?.is_none());
        }
        assert!(delivery::standalone(&pool, ack, Some(group_id as u64))
            .await?
            .is_none());
        let (a, b) = tokio::try_join!(
            delivery::remote(&remote, ack),
            delivery::remote(&remote, second)
        )?;
        let a = a.unwrap();
        assert_eq!(a, ack.receipt(direct, owner)?);
        let won = DeliveryCheck {
            expected: Some((direct, owner)),
            ..ack
        };
        assert!(delivery::remote(&remote, won).await?.is_none());
        // A delayed earlier timestamp cannot replace the first applied ACK.
        let mut tx = pool.begin().await?;
        for candidate in [a.clone(), b.unwrap(), a.clone()] {
            privchat_logic::image::Image::Delivered(candidate)
                .persist(&mut tx)
                .await?;
        }
        tx.commit().await?;
        assert_eq!(delivery::remote(&remote, won).await?, Some(a.clone()));
        use privchat_logic::notices::{
            remote as queue,
            Request::{Claim, Finish},
        };
        let first = queue(&remote, Claim).await?;
        assert_eq!(first.rows.len(), 1);
        assert_eq!(first.rows[0].server_message_id, direct);
        assert_eq!(first.rows[0].delivered_at, ack.at);
        assert!(queue(&remote, Claim).await?.rows.is_empty());
        let expire =
            "UPDATE privchat_message_delivery_receipts SET notify_due=0 WHERE server_message_id=$1";
        sqlx::query(expire).bind(direct).execute(&pool).await?;
        let retry = queue(&remote, Claim).await?;
        assert_eq!(retry.rows.len(), 1);
        assert!(queue(&remote, Finish(first.id, vec![direct]))
            .await
            .is_err());
        queue(&remote, Finish(retry.id, vec![])).await?;
        assert!(queue(&remote, Claim).await?.rows.is_empty());
        sqlx::query(expire).bind(direct).execute(&pool).await?;
        let last = queue(&remote, Claim).await?;
        queue(&remote, Finish(last.id, vec![direct])).await?;
        let mut replay = pool.begin().await?;
        privchat_logic::image::Image::Delivered(a)
            .persist(&mut replay)
            .await?;
        replay.commit().await?;
        assert!(queue(&remote, Claim).await?.rows.is_empty());
        assert!(delivery::remote(&remote, ack).await?.is_none());
        for losing in [
            DeliveryCheck { session: 3, ..won },
            DeliveryCheck { at: 900, ..won },
            DeliveryCheck {
                expected: Some((group_id, owner)),
                ..won
            },
        ] {
            assert!(delivery::remote(&remote, losing).await?.is_none());
        }
        let dm = snapshot::remote(&remote, direct, None).await?.unwrap();
        assert_eq!(dm.head.direct_user1_id, Some(owner));
        assert_eq!(dm.head.direct_user2_id, Some(member));
        assert!(dm.members.is_empty() && dm.policy.is_none());
        assert!(remote.direct_read(owner, member + 1, direct).await.is_err());
        assert!(remote.direct_read(owner, member, g).await.is_err());
        use privchat_internal::moderation::Action;
        use privchat_logic::membership::Membership;
        let until = chrono::Utc::now().timestamp_millis() + 60000;
        let action = Action::Member {
            operator: owner,
            until: Some(until),
        };
        assert!(remote.confirmed_refusal(g, member).await.is_err());
        let device = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO privchat_devices(device_id,user_id,device_type) VALUES($1,$2,'test')",
        )
        .bind(device)
        .bind(member)
        .execute(&pool)
        .await?;
        Box::pin(catalog::exercise(&pool, settings("gate"), &view, member, device)).await?;
        Box::pin(check_device_list(&pool, &pages, &local_pages, device, member, owner)).await?;
        Box::pin(check_refresh_commands(&remote, device, member, true)).await?;
        Box::pin(check_session_fences(&pool, &remote, device, member, owner)).await?;
        Box::pin(check_device_commands(&pool, &remote, member)).await?;
        let plan = remote.plan(g, member, action).await?.unwrap();
        let command = Membership::from_moderation(g, member, action, plan)?;
        assert_eq!(remote.ordinary_until(g, member).await?, Some(0));
        assert!(remote
            .plan(
                g,
                member,
                Action::Member {
                    operator: g,
                    until: Some(until)
                }
            )
            .await
            .is_err());
        assert!(remote.plan(g, member, Action::Group(true)).await.is_err());
        assert!(remote.plan(g, member, Action::Expire(1)).await?.is_none());
        let mut stale = pool.begin().await?;
        sqlx::query("UPDATE privchat_channels SET membership_version=membership_version+1 WHERE channel_id=$1").bind(g).execute(&mut *stale).await?;
        assert!(command
            .persist(&mut stale)
            .await
            .unwrap_err()
            .to_string()
            .contains("membership predecessor mismatch"));
        stale.rollback().await?;
        let mut tx = pool.begin().await?;
        command.persist(&mut tx).await?;
        tx.commit().await?;
        assert_eq!(remote.ordinary_until(g, member).await?, Some(until));
        let version: i64 = sqlx::query_scalar(
            "SELECT membership_version FROM privchat_channels WHERE channel_id=$1",
        )
        .bind(g)
        .fetch_one(&pool)
        .await?;
        assert_eq!(remote.confirmed_refusal(g, member).await?, version);
        let unmute = Action::Member {
            operator: owner,
            until: None,
        };
        let plan = remote.plan(g, member, unmute).await?.unwrap();
        let clear = Membership::from_moderation(g, member, unmute, plan)?;
        assert_eq!(remote.ordinary_until(g, member).await?, Some(until));
        let mut tx = pool.begin().await?;
        clear.persist(&mut tx).await?;
        tx.commit().await?;
        assert_eq!(remote.ordinary_until(g, member).await?, Some(0));
        sqlx::query(
            "UPDATE privchat_group_members SET mute_until=1 WHERE group_id=$1 AND user_id=$2",
        )
        .bind(g)
        .bind(member)
        .execute(&pool)
        .await?;
        let expire = Action::Expire(1);
        let plan = remote.plan(g, member, expire).await?.unwrap();
        let expiry = Membership::from_moderation(g, member, expire, plan)?;
        assert_eq!(remote.ordinary_until(g, member).await?, Some(1));
        assert!(remote.confirmed_refusal(g, member).await.is_err());
        let mut tx = pool.begin().await?;
        expiry.persist(&mut tx).await?;
        tx.commit().await?;
        assert_eq!(remote.ordinary_until(g, member).await?, Some(0));
        let group = Action::Group(true);
        let plan = remote.plan(g, owner, group).await?.unwrap();
        let group_command = Membership::from_moderation(g, owner, group, plan)?;
        assert!(
            !sqlx::query_scalar::<_, bool>(
                "SELECT all_muted FROM privchat_groups WHERE group_id=$1"
            )
            .bind(g)
            .fetch_one(&pool)
            .await?
        );
        let mut tx = pool.begin().await?;
        group_command.persist(&mut tx).await?;
        tx.rollback().await?;
        // Only the explicit replay commits. Every preflight must roll back.
        // Account planning and projection can advance the sequence past the seeded members.
        let newcomer: i64 = sqlx::query_scalar("SELECT nextval('privchat_users_user_id_seq')")
            .fetch_one(&pool).await?;
        sqlx::query(
            "INSERT INTO privchat_users(user_id,username,display_name,qr_key) VALUES ($1,$2,$2,$3)",
        )
        .bind(newcomer)
        .bind(format!("test{newcomer}"))
        .bind(Uuid::new_v4().simple().to_string()[..16].to_owned())
        .execute(&pool)
        .await?;
        let join = Action::Join {
            role: 2,
            inviter: Some(owner),
        };
        assert!(remote
            .plan(
                g,
                newcomer,
                Action::Join {
                    role: 2,
                    inviter: Some(g)
                }
            )
            .await
            .is_err());
        let joined = remote.plan(g, newcomer, join).await?.unwrap();
        assert_eq!(joined.role, None);
        assert_eq!(remote.ordinary_until(g, newcomer).await?, None);
        let mut tx = pool.begin().await?;
        Membership::from_moderation(g, newcomer, join, joined)?
            .persist(&mut tx)
            .await?;
        tx.commit().await?;
        assert_eq!(remote.ordinary_until(g, newcomer).await?, Some(0));
        assert!(remote.plan(g, newcomer, join).await?.is_none());
        assert!(remote.plan(g, owner, Action::Leave).await.is_err());
        assert!(remote
            .plan(
                g,
                newcomer,
                Action::Role {
                    role: 1,
                    operator: Some(member)
                }
            )
            .await
            .is_err());
        let promote = Action::Role {
            role: 1,
            operator: Some(owner),
        };
        let promotion = remote.plan(g, newcomer, promote).await?.unwrap();
        assert_eq!(promotion.role, Some(2));
        assert_eq!(remote.ordinary_until(g, newcomer).await?, Some(0));
        let mut tx = pool.begin().await?;
        Membership::from_moderation(g, newcomer, promote, promotion)?
            .persist(&mut tx)
            .await?;
        tx.commit().await?;
        assert_eq!(remote.ordinary_until(g, newcomer).await?, None);
        let leave = remote.plan(g, newcomer, Action::Leave).await?.unwrap();
        assert_eq!(leave.role, Some(1));
        let mut tx = pool.begin().await?;
        Membership::from_moderation(g, newcomer, Action::Leave, leave)?
            .persist(&mut tx)
            .await?;
        tx.commit().await?;
        assert!(remote.plan(g, newcomer, Action::Leave).await?.is_none());
        let closed:bool=sqlx::query_scalar("SELECT left_pts IS NOT NULL FROM privchat_channel_membership_interval WHERE channel_id=$1 AND user_id=$2").bind(g).bind(newcomer).fetch_one(&pool).await?;
        assert!(closed);
        let transfer = Action::Transfer { previous: owner };
        let successor = remote.plan(g, member, transfer).await?.unwrap();
        assert_eq!(successor.owner, owner);
        let mut tx = pool.begin().await?;
        Membership::from_moderation(g, member, transfer, successor)?
            .persist(&mut tx)
            .await?;
        tx.commit().await?;
        assert_eq!(remote.ordinary_until(g, owner).await?, Some(0));
        assert!(remote.plan(g, member, Action::Leave).await.is_err());
        assert!(remote.plan(g, member, transfer).await.is_err());
        assert!(remote.plan(g, owner, Action::Group(true)).await.is_err());
        assert!(remote.plan(g, member, Action::Group(true)).await?.is_some());
        extended_membership(&pool, &remote, g, member, newcomer).await?;
        let device = Uuid::new_v4().to_string();
        let key = format!("client:11:{device}:7");
        sqlx::query(
            "INSERT INTO privchat_message_dedup(dedup_key,message_id,created_at) VALUES ($1,7,1)",
        )
        .bind(&key)
        .execute(&pool)
        .await?;
        assert!(!remote.claimed(11, &device, 7, None).await?);
        assert!(remote.claimed(11, &device, 7, Some(&key)).await?);
        assert!(remote.claimed(11, &device, 7, Some("other")).await.is_err());
        assert_eq!(remote.ordinary_until(42, 11).await?, None);
        let mut gate_lease = gate.view();
        gate_lease.enable_moderation(&settings("gate"))?;
        gate_lease.set_ready(true);
        let wrong = Remote {
            view: &gate_lease,
            trace,
        };
        let gate_search = EntityReads::Linked(Remote { view: &gate_lease, trace });
        assert!(gate_search.revoke(privchat_logic::message_commit::revoke::Request::admin(gid,uid,77222223),true).await.is_err());
        assert!(gate_search.admin_messages(privchat_logic::admin_messages::Request::Detail(gid)).await.is_err());
        assert!(gate_search.group_settings(gid, member as u64).await.is_err());
        assert!(gate_search.bot_follow(privchat_logic::channel::bot::Request{user:77100661,bot:77100662,follow:false},true).await.is_err());
        assert!(gate_search.group_policy(gid).await.is_err());
        assert!(gate_search.history_page(first_page).await.is_err());
        assert!(gate_search.visible_heads(searcher, &many).await.is_err());
        assert!(gate_search.difference(searcher,&difference::request(gid),None).await.is_err());
        assert!(gate_search.history_search(uid, None, "needle", None, 5).await.is_err());
        let gate_notices = EventReads::Linked(Remote { view: &gate_lease, trace });
        assert!(gate_notices.event_target(direct as u64, owner as u64).await.is_err());
        assert!(queue(&wrong, Claim).await.is_err());
        assert!(delivery::remote(&wrong, ack).await.is_err());
        assert!(delivery::remote(&wrong, won).await.is_err());
        assert!(work::remote(&wrong, notify).await.is_err());
        assert!(work::remote(&wrong, preview(14, 14)).await.is_err());
        assert!(detail::remote(&wrong, receipt).await.is_err());
        assert!(cursors::remote(&wrong, member, 0, None, 200).await.is_err());
        assert!(index::remote(&wrong, owner, 0).await.is_err());
        assert!(snapshot::remote(&wrong, group_id, None).await.is_err());
        let history = privchat_logic::identity::login::history::Request::Detail(1).encode()?;
        assert!(wrong.device_session(member, receipt_uuid).await.is_err());
        assert!(privchat_logic::identity::refresh::store::remote(
            &wrong, &privchat_logic::identity::refresh::store::Command::Lookup("probe".into()), true,
        ).await.is_err());
        assert!(wrong.device_list(member).await.is_err());
        assert!(wrong.login_history(&history).await.is_err());
        assert!(wrong.login_plan(&login_request).await.is_err());
        assert!(wrong.wire_receipt(member, receipt_device, 1).await.is_err());
        assert!(wrong.projected_receipt(member, receipt_device, 1).await.is_err());
        assert!(wrong.visible_heads(member, &channels).await.is_err());
        assert!(wrong.platform_search(None).await.is_err());
        assert!(privacy::remote(&wrong, subject).await.is_err());
        assert!(privacy::plan::remote(&wrong, subject, &patch).await.is_err());
        Box::pin(check_profile(&pool, &pages, true)).await?;
        assert!(initial_group.remote(&wrong).await.is_err());
        assert!(wrong.direct(owner, member, None, None).await.is_err());
        assert!(wrong.claimed(11, &device, 7, Some(&key)).await.is_err());
        let mut stale = lease.clone();
        stale.enable_moderation(&settings("gate"))?;
        assert!(Remote {
            view: &stale,
            trace
        }
        .claimed(11, &device, 7, Some(&key))
        .await
        .is_err());
        lease.set_ready(false);
        assert!(remote.writer_ready(true).await.is_err());
        assert!(privchat_logic::dispatch::backlog::remote(&remote, true).await.is_err());
        assert!(remote.device_session(member, receipt_uuid).await.is_err());
        assert!(privchat_logic::identity::refresh::store::remote(
            &remote, &privchat_logic::identity::refresh::store::Command::Lookup("probe".into()), true,
        ).await.is_err());
        assert!(pages.device_list(member).await.is_err());
        assert!(remote.login_history(&history).await.is_err());
        assert!(remote.login_plan(&login_request).await.is_err());
        assert!(remote.wire_receipt(member, receipt_device, 1).await.is_err());
        assert!(remote.projected_receipt(member, receipt_device, 1).await.is_err());
        assert!(remote.visible_heads(member, &channels).await.is_err());
        assert!(privacy::plan::remote(&remote, subject, &patch).await.is_err());
        assert!(privacy::remote(&remote, subject).await.is_err());
        assert!(delivery::remote(&remote, ack).await.is_err());
        assert!(delivery::remote(&remote, won).await.is_err());
        assert!(remote.direct(owner, member, None, None).await.is_err());
        assert!(remote.claimed(11, &device, 7, Some(&key)).await.is_err());
        sqlx::query("DELETE FROM privchat_message_dedup WHERE dedup_key=$1")
            .bind(&key)
            .execute(&pool)
            .await?;
        msg.shutdown().await;
        gate.shutdown().await;
        drop(first);
        return Ok(());
    }
    // Hold only the history INSERT. Forward opaque TLS bytes until the
    // registration reaches PostgreSQL, then stop forwarding the reply.
    let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mut config = settings("msg");
    // First two attempts use a relay. The next one goes straight to replica B.
    config.seeds = vec![relay.local_addr()?, relay.local_addr()?, seeds[1], seeds[0]];
    let mut barrier = pool.begin().await?;
    sqlx::query("LOCK TABLE public.privchat_service_registrations IN SHARE MODE")
        .execute(&mut *barrier)
        .await?;
    let msg = Agent::start(config, Role::Msg, Some("127.0.0.1:9311".parse()?))?;
    async fn cut_reply(
        relay: &tokio::net::TcpListener,
        target: std::net::SocketAddr,
        mut barrier: sqlx::Transaction<'_, sqlx::Postgres>,
        table: &str,
        ready: Option<&privchat_internal::directory_agent::View>,
    ) -> Result<(tokio::net::TcpStream, tokio::net::TcpStream)> {
        let (mut incoming, _) =
            tokio::time::timeout(Duration::from_secs(6), relay.accept()).await??;
        let mut upstream = tokio::net::TcpStream::connect(target).await?;
        if let Some(view) = ready {
            tokio::select! {
                result=tokio::io::copy_bidirectional(&mut incoming,&mut upstream)=>anyhow::bail!("relay closed before readiness {result:?}"),
                result=wait(||view.live())=>result?,
            }
            sqlx::query("LOCK TABLE public.privchat_service_slots IN SHARE MODE")
                .execute(&mut *barrier)
                .await?;
            view.set_ready(true);
        }
        let blocked = async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM pg_locks WHERE
            relation=$1::text::regclass AND NOT granted
            AND mode='RowExclusiveLock' AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))",
            )
            .bind(table)
            .fetch_one(&mut *barrier)
            .await?
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            result=tokio::io::copy_bidirectional(&mut incoming,&mut upstream)=>anyhow::bail!("relay closed early {result:?}"),
            result=tokio::time::timeout(Duration::from_secs(4),blocked)=>result??,
        }
        barrier.commit().await?;
        Ok((incoming, upstream))
    }
    let lost = cut_reply(
        &relay,
        seeds[0],
        barrier,
        "public.privchat_service_registrations",
        None,
    )
    .await?;
    let expire = async {
        loop {
            let result=sqlx::query("UPDATE public.privchat_service_slots SET expires_at=clock_timestamp()-interval '1 second'
                WHERE cluster=$1 AND role=2 AND generation=1 AND seq=0 AND ready=0")
                .bind(&cluster).execute(&pool).await?;
            if result.rows_affected() == 1 {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(3), expire).await??;
    assert!(!msg.view().live() && view.targets().is_empty());
    drop(lost);
    let second = launch(1)?;
    let lost = cut_reply(
        &relay,
        seeds[0],
        pool.begin().await?,
        "public.privchat_service_slots",
        Some(&msg.view()),
    )
    .await?;
    // The first heartbeat advertised zero. The second committed readiness,
    // but its response is held by the relay. Record the exact lease deadline.
    let state = || async {
        sqlx::query_as::<_,(i64,i64,String)>("SELECT seq,revision,expires_at::text FROM public.privchat_service_slots WHERE cluster=$1 AND role=2 AND ready=1")
            .bind(&cluster).fetch_optional(&pool).await
    };
    let committed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(value) = state().await? {
                return Ok::<_, anyhow::Error>(value);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert_eq!(committed.0, 2);
    drop((lost, relay));
    wait(|| view.targets().len() == 1).await?;
    let history: (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*),count(DISTINCT boot_id),count(DISTINCT request_id)
        FROM public.privchat_service_registrations WHERE cluster=$1 AND role=2",
    )
    .bind(&cluster)
    .fetch_one(&pool)
    .await?;
    assert_eq!(history, (2, 1, 2));
    let target = view.targets().remove(0);
    drop(first);
    // Force a subsequent heartbeat. A retry with a new sequence would either
    // have extended the deadline or consumed sequence 3 before this change.
    assert_eq!(state().await?, Some(committed));
    msg.view().set_ready(false);
    wait(|| view.live() && view.targets().is_empty()).await?;
    let seq: i64 = sqlx::query_scalar(
        "SELECT seq FROM public.privchat_service_slots WHERE cluster=$1 AND role=2 AND ready=0",
    )
    .bind(&cluster)
    .fetch_one(&pool)
    .await?;
    assert_eq!(seq, 3);
    msg.view().set_ready(true);
    wait(|| view.permits(&target)).await?;
    drop(second);
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert!(!view.live() && !msg.view().live() && view.targets().is_empty());
    let _restart = launch(1)?;
    wait(|| view.targets().len() == 1).await?;
    assert!(!view.permits(&target));
    msg.shutdown().await;
    wait(|| view.targets().is_empty()).await?;
    gate.shutdown().await;
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn extended_membership(
    pool: &PgPool,
    remote: &privchat_internal::directory_link::moderation::Remote<'_>,
    g: i64,
    owner: i64,
    user: i64,
) -> Result<()> {
    use chrono::{Duration, Utc};
    use privchat_logic::{
        application::{Application, JoinMethod, JoinRequest, JoinRequestStatus},
        membership::{Change, Membership},
    };
    let plan = |uid, change: Change| async move {
        let req = change.encode_extended()?;
        let reply = remote.membership(g, uid, &req).await?;
        Membership::from_extended(g, uid, change, &reply)
    };
    let apply = |uid, change| async move {
        let command = plan(uid, change).await?.unwrap();
        let mut tx = pool.begin().await?;
        command.persist(&mut tx).await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let old: String = sqlx::query_scalar("SELECT qr_key FROM privchat_groups WHERE group_id=$1")
        .bind(g)
        .fetch_one(pool)
        .await?;
    let key = Uuid::new_v4().simple().to_string()[..16].to_owned();
    let rotate = Change::RotateQr {
        previous: old.clone(),
        next: key.clone(),
    };
    assert!(plan(user, rotate.clone()).await.is_err());
    apply(owner, rotate.clone()).await?;
    assert!(plan(owner, rotate).await.is_err());
    let create = |id: &str, expired: bool| {
        let created = Utc::now() - Duration::hours(2);
        Change::Application(Application::Create(Box::new(JoinRequest {
            request_id: id.to_owned(),
            group_id: g as u64,
            user_id: user as u64,
            method: JoinMethod::QRCode {
                qr_code_id: key.clone(),
            },
            status: JoinRequestStatus::Pending,
            message: Some("申请".into()),
            created_at: created,
            updated_at: created,
            expires_at: expired.then_some(created + Duration::hours(1)),
            handler_id: None,
            reject_reason: None,
        })))
    };
    let request = Uuid::new_v4().to_string();
    apply(user, create(&request, true)).await?;
    use privchat_logic::approval::{self, Answer, Read};
    let read = |query: Read| async move {
        let reply = remote.approval(&query.encode()?).await?;
        query.decode_reply(&reply)
    };
    assert!(
        matches!(read(Read::Expired(Utc::now())).await?,Answer::Expired(ids) if ids.contains(&request))
    );
    assert!(matches!(
        read(Read::Pending {
            group: g as u64,
            user: user as u64,
            qr: Some("obsolete".into())
        })
        .await?,
        Answer::QrChanged
    ));
    assert!(
        matches!(read(Read::Pending{group:g as u64,user:user as u64,qr:Some(key.clone())}).await?,Answer::Row(Some(row)) if row.request_id==request)
    );
    assert!(
        matches!(read(Read::One(request.clone())).await?,Answer::Row(Some(row)) if row.message.as_deref()==Some("申请"))
    );
    assert!(
        matches!(read(Read::Moderated(g as u64,owner as u64,None)).await?,Answer::Page(rows,false) if rows.len()==1&&rows[0].request_id==request)
    );
    assert!(approval::load_pending(pool)
        .await?
        .iter()
        .any(|r| r.request_id == request));
    apply(
        user,
        Change::Application(Application::Expire {
            request,
            at: Utc::now(),
        }),
    )
    .await?;
    let request = Uuid::new_v4().to_string();
    apply(user, create(&request, false)).await?;
    apply(
        user,
        Change::Application(Application::Reject {
            request,
            at: Utc::now(),
            handler: owner,
            reason: Some("test".into()),
        }),
    )
    .await?;
    let request = Uuid::new_v4().to_string();
    apply(user, create(&request, false)).await?;
    let approve = Change::Approve {
        request,
        handler: owner,
        at: Utc::now(),
    };
    apply(user, approve.clone()).await?;
    assert!(plan(user, approve).await?.is_none());
    let policy = Change::Policy {
        allow_search: Some(true),
        join_policy: Some(2),
        allow_member_invite: None,
        allow_member_add_friend: None,
        all_muted: None,
        allow_member_post: None,
        forbid_forward: None,
        mute_only: false,
        description: Some("test".into()),
        announcement: Some("notice".into()),
        max_members: Some(100),
    };
    assert!(plan(user, policy.clone()).await.is_err());
    apply(owner, policy).await?;
    let leave = remote
        .plan(g, user, privchat_internal::moderation::Action::Leave)
        .await?
        .unwrap();
    let mut tx = pool.begin().await?;
    Membership::from_moderation(g, user, privchat_internal::moderation::Action::Leave, leave)?
        .persist(&mut tx)
        .await?;
    tx.commit().await?;
    assert!(plan(user, Change::QrJoin { key: old }).await.is_err());
    apply(user, Change::QrJoin { key: key.clone() }).await?;
    assert!(plan(user, Change::AdminDissolve).await.is_err());
    assert!(
        matches!(read(Read::Moderated(g as u64,owner as u64,None)).await?,Answer::Page(rows,false) if rows.is_empty())
    );
    let prefix = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO privchat_group_join_requests(request_id,group_id,user_id,method_type,status,created_at,updated_at) SELECT $1::text||i::text,$2,$3,'qrcode',2,now(),now() FROM generate_series(1,130) i")
        .bind(&prefix).bind(g).bind(user).execute(pool).await?;
    let mut cursor = None;
    let mut seen = std::collections::HashSet::new();
    for index in 0..3 {
        let query = Read::History(user as u64, cursor.take());
        let response = remote.approval(&query.encode()?).await?;
        assert!(Read::History(owner as u64, None)
            .decode_reply(&response)
            .is_err());
        assert!(query.decode_reply(&response[..response.len() - 1]).is_err());
        let Answer::Page(rows, more) = query.decode_reply(&response)? else {
            anyhow::bail!("wrong history response")
        };
        assert_eq!(more, index != 2);
        for r in &rows {
            assert!(seen.insert(r.request_id.clone()));
        }
        cursor = rows.last().map(|r| (r.created_at, r.request_id.clone()));
    }
    assert_eq!(seen.len(), 133);
    let Change::Application(Application::Create(req)) = create(&Uuid::new_v4().to_string(), false)
    else {
        unreachable!()
    };
    approval::insert(pool, &req).await?;
    assert!(
        approval::update(
            pool,
            &req.request_id,
            JoinRequestStatus::Rejected,
            Some(owner as u64),
            None,
            Utc::now(),
            true
        )
        .await?
    );
    assert!(
        !approval::update(
            pool,
            &req.request_id,
            JoinRequestStatus::Expired,
            None,
            None,
            Utc::now(),
            true
        )
        .await?
    );
    assert!(
        matches!(read(Read::One(req.request_id.clone())).await?,Answer::Row(Some(r)) if r.status==JoinRequestStatus::Rejected)
    );
    let dissolve = plan(owner, Change::AdminDissolve).await?.unwrap();
    let mut tx = pool.begin().await?;
    let retired = dissolve.retired_versions(&mut tx).await?.unwrap();
    assert!(retired.group > 0 && retired.member > 0);
    dissolve.persist(&mut tx).await?;
    tx.rollback().await?;
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn with_prepared<T>(
    pool: &PgPool,
    prefix: &str,
    run: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    assert!(matches!(prefix, "pcadm1:" | "other:"));
    let gid = format!("{prefix}{}", Uuid::new_v4().simple());
    sqlx::raw_sql(&format!("BEGIN; SELECT 1; PREPARE TRANSACTION '{gid}'"))
        .execute(pool).await?;
    let result = run.await;
    // ROLLBACK must still find our ticket. Bootstrap may never release it.
    sqlx::raw_sql(&format!("ROLLBACK PREPARED '{gid}'")).execute(pool).await?;
    result
}

#[cfg(all(unix, feature = "directory-link"))]
async fn admission_fixture(pool: &PgPool) -> Result<bool> {
    let enabled: bool = sqlx::query_scalar("SELECT current_setting('max_prepared_transactions')::int > 0")
        .fetch_one(pool).await?;
    if !enabled {
        eprintln!("SKIP admission bootstrap injection: max_prepared_transactions=0");
    }
    Ok(enabled)
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_device_permits(
    remote: &privchat_logic::remote_projection::Remote,
    pool: &PgPool,
    channel: i64,
    sender: i64,
) -> Result<()> {
    use privchat_internal::{
        admission_claim::Claim,
        directory_link::admissions::permit::{Action, DeviceSend, Reply, Request},
    };
    let device = Uuid::new_v4();
    sqlx::query("INSERT INTO privchat_devices(device_id,user_id,device_type,session_version)
        VALUES($1,$2,'test',2)").bind(device).bind(sender).execute(pool).await?;
    let trace = Uuid::new_v4();
    let send = |message, version| DeviceSend {
        sender, identity: privchat_internal::directory_link::admissions::permit::Sender::Device(device, version), message, kind: 1, pending_head: false, files: vec![],
    };
    let call = |id, action| async move {
        remote.permit(&Request { term: 7, id, action }, trace).await
    };
    let prepare = |rows| Action::Prepare { digest: [3;32], channel, rows };
    let blocked = || async {
        match sqlx::query("SELECT 1 FROM privchat_channels WHERE channel_id=$1 FOR UPDATE NOWAIT")
            .bind(channel).fetch_one(pool).await {
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("55P03") => Ok(true),
            Ok(_) => Ok(false),
            Err(e) => Err(e),
        }
    };
    let batch = || prepare(vec![send(11,2), send(12,2)]);
    assert_eq!(call(Uuid::new_v4(), batch()).await?, Reply::Unavailable);
    sqlx::query("UPDATE privchat_raft_projector SET recovered_term=7 WHERE slot=1")
        .execute(pool).await?;
    assert_eq!(call(Uuid::new_v4(),prepare(vec![send(11,2),send(12,1)])).await?,Reply::Stale(1));
    assert!(!blocked().await?);
    let mut attachment = send(15,2);
    attachment.files.push(i64::MAX);
    assert_eq!(call(Uuid::new_v4(),prepare(vec![attachment])).await?,Reply::InvalidFile(0,i64::MAX));
    assert!(!blocked().await?);
    let first = Uuid::new_v4();
    assert!(matches!(call(first,prepare(vec![send(10,2)])).await?,Reply::Prepared(_)));
    assert!(blocked().await?);
    assert_eq!(call(first,Action::Cancel).await?, Reply::Released);
    assert!(!blocked().await?);
    let id = Uuid::new_v4();
    let Reply::Prepared(accepted) = call(id,batch()).await? else { anyhow::bail!("missing permit") };
    assert_eq!(accepted.len(),2);
    assert!(accepted.iter().all(|v|v.recipients.contains(&sender)));
    assert_eq!(call(id,batch()).await?,Reply::Reconcile);
    assert_eq!(call(id,prepare(vec![send(12,2),send(11,2)])).await?, Reply::Unavailable);
    assert!(blocked().await?);
    let claim = Claim { request: *id.as_bytes(), writer_term: 7, channel,
        messages: vec![(11,[5;32]),(12,[6;32])] };
    assert!(call(id,Action::Applied(claim.clone())).await.is_err());
    assert_eq!(call(id,Action::Bind(claim.clone())).await?,Reply::Bound);
    assert_eq!(call(id,Action::Bind(claim.clone())).await?,Reply::Reconcile);
    assert!(call(id,Action::Cancel).await.is_err());
    let mut altered = claim.clone();
    altered.messages[1].1[0] ^= 1;
    assert!(call(id,Action::Applied(altered)).await.is_err());
    assert!(blocked().await?);
    assert_eq!(call(id,Action::Applied(claim)).await?,Reply::Released);
    assert!(!blocked().await?);
    assert_eq!(call(id,batch()).await?,Reply::Reconcile);
    let refused = Uuid::new_v4();
    assert!(matches!(call(refused,prepare(vec![send(16,2)])).await?,Reply::Prepared(_)));
    let claim = Claim { request: *refused.as_bytes(), writer_term: 7, channel,
        messages: vec![(16,[4;32])] };
    assert_eq!(call(refused,Action::Bind(claim.clone())).await?,Reply::Bound);
    assert!(blocked().await?);
    assert_eq!(call(refused,Action::NotSubmitted(claim)).await?,Reply::Released);
    assert!(!blocked().await?);
    sqlx::query("DELETE FROM privchat_devices WHERE device_id=$1").bind(device).execute(pool).await?;
    eprintln!("verified single and paired permits, row locks, stale device, cancellation, binding and replay");
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_remote_bootstrap(
    remote: &privchat_logic::remote_projection::Remote,
    db: &str,
    pool: &PgPool,
    channel: i64,
    sender: i64,
) -> Result<()> {
    use privchat_internal::ports::{FenceLost, ProjectionBootstrap};
    use privchat_logic::{
        remote_projection::RemoteStartup as Startup, single_instance_guard::SingleInstanceGuard,
    };
    let guard = SingleInstanceGuard::acquire(db).await?;
    let source = (remote.clone(), 7);
    // Even an authenticated voter cannot install a new writer by registration alone.
    assert!(matches!(Startup::open(&source,2,async{Ok(())}).await,Err(e) if e.is::<FenceLost>()));
    assert!(matches!(remote.recover_admissions(7).await, Err(e) if e.is::<FenceLost>()));
    remote.mark_writer(&guard, 7).await?;
    assert_eq!(remote.recover_admissions(7).await?.count(), 0);
    assert!(matches!(remote.recover_admissions(8).await, Err(e) if e.is::<FenceLost>()));
    assert!(
        Startup::open(&source, 2, async { anyhow::bail!("missing WAL") })
            .await
            .is_err()
    );
    let empty = |pos| async move {
        assert_eq!(pos, 0);
        Ok((0, ()))
    };
    let build = || async {
        let start = Startup::open(&source, 2, async { Ok(()) }).await?;
        let (start, _, _) = start.fence(0, "a".into(), 7, 0, empty).await?;
        let (start, _, _) = start.fence(1, "b".into(), 7, 0, empty).await?;
        Ok::<_, anyhow::Error>(start)
    };
    if admission_fixture(pool).await? {
        let dbid: i64 = sqlx::query_scalar(
            "SELECT oid::bigint FROM pg_database WHERE datname=current_database()",
        ).fetch_one(pool).await?;
        let prepare = |term: i64, digest: Option<Vec<u8>>| async move {
            let request = Uuid::new_v4();
            let gid = format!("pcadm1:{dbid}:42:{}:{term}:{}", Uuid::new_v4().simple(), request.simple());
            sqlx::query("INSERT INTO public.privchat_raft_admission_requests
                (request_id,gid,fingerprint,channel_id,message_ids) VALUES ($1,$2,$3,77,ARRAY[11,12])")
                .bind(request).bind(&gid).bind(vec![1u8; 32]).execute(pool).await?;
            if let Some(bytes) = digest {
                sqlx::query("INSERT INTO public.privchat_raft_admission_payloads VALUES ($1,$2)")
                    .bind(request).bind(bytes).execute(pool).await?;
            }
            sqlx::raw_sql(&format!("BEGIN; SELECT 1; PREPARE TRANSACTION '{gid}'"))
                .execute(pool).await?;
            Ok::<_, anyhow::Error>((request, gid))
        };
        let (request, bound) = prepare(6, Some(vec![9; 64])).await?;
        let capacity: i32 = sqlx::query_scalar("SELECT current_setting('max_prepared_transactions')::int")
            .fetch_one(pool).await?;
        if capacity >= 4 {
            let (unbound, _) = prepare(5, None).await?;
            let (closed, _) = prepare(6, Some(Vec::new())).await?;
            let (_, current) = prepare(7, None).await?;
            let refused = remote.recover_admissions(7).await;
            sqlx::raw_sql(&format!("ROLLBACK PREPARED '{current}'")).execute(pool).await?;
            assert!(matches!(refused, Err(e) if e.is::<FenceLost>()));
            let changed: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM public.privchat_raft_admission_payloads WHERE request_id=$1)",
            ).bind(unbound).fetch_one(pool).await?;
            assert!(!changed);
            for _ in 0..2 {
                assert_eq!(remote.recover_admissions(7).await?.count(), 1);
            }
            let sealed: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM public.privchat_raft_admission_payloads
                 WHERE request_id IN ($1,$2) AND octet_length(digests)=0",
            ).bind(unbound).bind(closed).fetch_one(pool).await?;
            assert_eq!(sealed, 2);
            eprintln!("verified mixed takeover, durable close and retry");
        } else {
            eprintln!("SKIP mixed takeover: needs four prepared transactions");
        }
        let receipt = remote.recover_admissions(7).await;
        sqlx::raw_sql(&format!("ROLLBACK PREPARED '{bound}'")).execute(pool).await?;
        let receipt = receipt?;
        assert_eq!(receipt.count(), 1);
        assert_eq!(receipt.bound, vec![privchat_internal::admission_claim::Claim {
            request: *request.as_bytes(), writer_term: 6, channel: 77,
            messages: vec![(11, [9; 32]), (12, [9; 32])],
        }]);
        assert_eq!(remote.recover_admissions(7).await?.count(), 0);
        let refused = with_prepared(pool, "pcadm1:", Startup::open(&source, 2, async { Ok(()) })).await;
        assert!(matches!(refused, Err(e) if e.is::<FenceLost>()));
        let interrupted = build().await?;
        let refused = with_prepared(pool, "pcadm1:", interrupted.finish()).await;
        assert!(matches!(refused, Err(e) if e.is::<FenceLost>()));
        with_prepared(pool, "other:", build()).await?;
        eprintln!("verified admission gate at bootstrap probe and binding");
    }
    let a = build().await?;
    let duplicate = build().await?;
    let absent: bool = sqlx::query_scalar("SELECT to_regclass('privchat_raft_cursor') IS NULL")
        .fetch_one(pool)
        .await?;
    assert!(absent);
    a.finish().await?;
    duplicate.finish().await?;
    let snapshot = || async {
        sqlx::query_as::<_,(i16,i64,i64)>("SELECT c.slot,c.term,p.term FROM privchat_raft_cursor c JOIN privchat_raft_projector p USING(slot) ORDER BY c.slot").fetch_all(pool).await
    };
    assert_eq!(snapshot().await?, vec![(1, 7, 7), (2, 7, 7)]);
    if admission_fixture(pool).await? {
        Box::pin(check_device_permits(remote, pool, channel, sender)).await?;
    }
    remote.mark_writer(&guard, 8).await?;
    if admission_fixture(pool).await? {
        use privchat_internal::directory_link::admissions::settlement::{Group, Prefix, Proof};
        use sha2::{Digest, Sha256};
        // The prior writer finished recovery before it accepted the batch.
        sqlx::query("UPDATE privchat_raft_projector SET recovered_term=7 WHERE slot=1")
            .execute(pool).await?;
        let (cluster, node, boot) = remote.writer_identity();
        let mut h = Sha256::new();
        h.update(b"privchat-projection-writer-v1");
        for field in [cluster, node] {
            h.update((field.len() as u64).to_be_bytes());
            h.update(field.as_bytes());
        }
        h.update(boot.as_bytes());
        h.update(7i64.to_be_bytes());
        let marker = i64::from_be_bytes(h.finalize()[..8].try_into()?);
        let dbid: i64 = sqlx::query_scalar(
            "SELECT oid::bigint FROM pg_database WHERE datname=current_database()",
        ).fetch_one(pool).await?;
        let request = Uuid::new_v4();
        let gid = format!("pcadm1:{dbid}:{marker}:{}:7:{}", boot.simple(), request.simple());
        sqlx::query("INSERT INTO public.privchat_raft_admission_requests
            (request_id,gid,fingerprint,channel_id,message_ids) VALUES ($1,$2,$3,91,ARRAY[101,102])")
            .bind(request).bind(&gid).bind(vec![2u8; 32]).execute(pool).await?;
        sqlx::query("INSERT INTO public.privchat_raft_admission_payloads VALUES ($1,$2)")
            .bind(request).bind(vec![8u8; 64]).execute(pool).await?;
        sqlx::raw_sql(&format!("BEGIN; SELECT 1; PREPARE TRANSACTION '{gid}'"))
            .execute(pool).await?;
        let mut proof = Proof {
            term: 8,
            groups: vec![
                Group { identity: "a".into(), term: 8, applied: 4 },
                Group { identity: "b".into(), term: 9, applied: 6 },
            ],
            inventory: remote.recover_admissions(8).await?,
            prefixes: vec![Prefix { count: 1, group: 1, index: 4, term: 6, pts: 12 }],
        };
        proof.groups[1].identity = "foreign".into();
        assert!(remote.settle_admissions(&proof).await.is_err());
        proof.groups[1].identity = "b".into();
        proof.inventory.bound[0].messages[1].1[0] ^= 1;
        assert!(remote.settle_admissions(&proof).await.is_err());
        proof.inventory.bound[0].messages[1].1[0] ^= 1;
        assert_eq!(remote.recover_admissions(8).await?.count(), 1);
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM public.privchat_raft_admission_settlements WHERE request_id=$1",
        ).bind(request).fetch_one(pool).await?;
        assert_eq!(count, 0);
        remote.settle_admissions(&proof).await?;
        // Simulate replay after losing the reply to successful settlement.
        remote.settle_admissions(&proof).await?;
        assert_eq!(remote.recover_admissions(8).await?.count(), 0);
        proof.prefixes[0].count = 2;
        assert!(remote.settle_admissions(&proof).await.is_err());
        let actual: (i64,i16,i16,i64,i64,i64) = sqlx::query_as(
            "SELECT recovery_term,applied_count,group_id,first_index,log_term,first_pts
             FROM public.privchat_raft_admission_settlements WHERE request_id=$1",
        ).bind(request).fetch_one(pool).await?;
        assert_eq!(actual, (8,1,1,4,6,12));
        eprintln!("verified bound settlement, partial apply, foreign group, wrong digest and lost receipt");
    }
    let next = (remote.clone(), 8);
    let new = || async {
        let s = Startup::open(&next, 2, async {
            anyhow::bail!("unexpected fresh database")
        })
        .await?;
        let (s, _, _) = s.fence(0, "a".into(), 8, 0, empty).await?;
        let (s, _, _) = s
            .fence(1, "b".into(), 8, 2, |pos| async move {
                Ok((if pos == 0 { 0 } else { 3 }, ()))
            })
            .await?;
        Ok::<_, anyhow::Error>(s)
    };
    let pending = new().await?;
    sqlx::query("UPDATE privchat_raft_cursor SET persisted=2,persisted_term=3 WHERE slot=2")
        .execute(pool)
        .await?;
    assert!(matches!(pending.finish().await,Err(e) if e.is::<FenceLost>()));
    assert_eq!(snapshot().await?, vec![(1, 7, 7), (2, 7, 7)]);
    new().await?.finish().await?;
    assert_eq!(snapshot().await?, vec![(1, 8, 8), (2, 8, 8)]);
    drop(guard);
    sqlx::raw_sql("DROP TABLE privchat_raft_routes,privchat_raft_retired,privchat_raft_projector,privchat_raft_cursor").execute(pool).await?;
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn audit_planning(
    pool: &PgPool,
    remote: &privchat_internal::directory_link::moderation::Remote<'_>,
    user_id: i64,
) -> Result<Vec<u8>> {
    use privchat_logic::identity::login::{
        planning::{Reply, Request},
        CreateLoginLogRequest, LoginAudit,
    };
    let mut req = CreateLoginLogRequest {
        user_id,
        device_id: Uuid::new_v4(),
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
        is_new_location: true,
        risk_factors: Some(vec!["new".into()]),
        metadata: Some(serde_json::json!({"via":"gate"})),
    };
    let create = Request::Create(Box::new(req.clone()));
    let data = create.encode()?;
    // Missing devices must fail before a Raft proposal can be produced.
    assert!(remote.login_plan(&data).await.is_err());
    sqlx::query("INSERT INTO privchat_devices(device_id,user_id,device_type) VALUES($1,$2,'test')")
        .bind(req.device_id).bind(user_id).execute(pool).await?;
    let first = remote.login_plan(&data).await?;
    let Reply::Login { row, created: true } = create.decode_reply(&first)? else {
        anyhow::bail!("missing new audit")
    };
    assert!(row.is_new_device);
    let id = row.log_id;
    let exists = |id| {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM privchat_login_logs WHERE log_id=$1)",
        )
        .bind(id)
        .fetch_one(pool)
    };
    assert!(!exists(id).await?);
    let mut tx = pool.begin().await?;
    privchat_logic::identity::login::persist(&LoginAudit::Created(row.clone()), &mut tx).await?;
    tx.commit().await?;
    let Reply::Login {
        row: old,
        created: false,
    } = create.decode_reply(&remote.login_plan(&data).await?)?
    else {
        anyhow::bail!("audit duplicated")
    };
    assert_eq!(old, row);
    audit_history(pool, remote, &row).await?;
    standalone_login_race(pool, req.clone()).await?;
    let mut conflict = req.clone();
    conflict.device_id = Uuid::new_v4();
    assert!(remote
        .login_plan(&Request::Create(Box::new(conflict)).encode()?)
        .await
        .is_err());
    req.token_jti = Uuid::new_v4().to_string();
    let refresh = Request::Create(Box::new(req));
    let Reply::Login {
        row: next,
        created: true,
    } = refresh.decode_reply(&remote.login_plan(&refresh.encode()?).await?)?
    else {
        anyhow::bail!("no new token")
    };
    assert!(!next.is_new_device && !exists(next.log_id).await?);
    let at = row.created_at + 1;
    let notify = Request::Notify {
        id,
        method: "push".into(),
        at,
    };
    let key = notify.encode()?;
    let Reply::Notification {
        user,
        method,
        submit: true,
        ..
    } = notify.decode_reply(&remote.login_plan(&key).await?)?
    else {
        anyhow::bail!("no notification")
    };
    assert_eq!(user, user_id);
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT notification_sent FROM privchat_login_logs WHERE log_id=$1"
        )
        .bind(id)
        .fetch_one(pool)
        .await?
    );
    let mut tx = pool.begin().await?;
    privchat_logic::identity::login::persist(&LoginAudit::Notified { user, id, method, at }, &mut tx)
    .await?;
    tx.commit().await?;
    assert!(matches!(
        notify.decode_reply(&remote.login_plan(&key).await?)?,
        Reply::Notification { submit: false, .. }
    ));
    let conflict = Request::Notify {
        id,
        method: "mail".into(),
        at,
    };
    assert!(remote.login_plan(&conflict.encode()?).await.is_err());
    let mut trailing = data.clone();
    trailing.push(0);
    assert!(remote.login_plan(&trailing).await.is_err());
    assert!(remote.login_plan(&vec![1; 65537]).await.is_err());
    Ok(data)
}

#[cfg(all(unix, feature = "directory-link"))]
async fn audit_history(
    pool: &PgPool,
    remote: &privchat_internal::directory_link::moderation::Remote<'_>,
    row: &privchat_logic::identity::login::LoginLog,
) -> Result<()> {
    use privchat_logic::identity::login::{
        history::{Answer, LoginLogQuery, Request},
        LoginAudit,
    };
    let mut second = row.clone();
    second.log_id = sqlx::query_scalar("SELECT nextval('privchat_login_logs_log_id_seq')")
        .fetch_one(pool)
        .await?;
    second.token_jti = Uuid::new_v4().to_string();
    second.is_new_device = false;
    let mut tx = pool.begin().await?;
    privchat_logic::identity::login::persist(&LoginAudit::Created(Box::new(second.clone())), &mut tx)
        .await?;
    tx.commit().await?;
    let q = LoginLogQuery {
        user_id: Some(row.user_id),
        device_id: Some(row.device_id),
        ip_address: Some(row.ip_address.clone()),
        status: Some(row.status),
        start_time: Some(row.created_at),
        end_time: Some(row.created_at),
        limit: Some(1),
        offset: Some(0),
    };
    assert_eq!(q.count(pool).await?, 2);
    assert_eq!(q.rows(pool).await?, vec![second.clone()]);
    for (offset, expected) in [(0, Some(second.log_id)), (1, Some(row.log_id)), (2, None)] {
        let request = Request::Page(LoginLogQuery {
            offset: Some(offset),
            ..q.clone()
        });
        let bytes = remote.login_history(&request.encode()?).await?;
        for token in [&row.token_jti, &second.token_jti] {
            assert!(!bytes.windows(token.len()).any(|s| s == token.as_bytes()));
        }
        let Answer::Page { total, logs } = request.decode_reply(&bytes)? else {
            anyhow::bail!("missing audit page")
        };
        assert_eq!(total, 2);
        assert_eq!(logs.first().map(|r| r.log_id), expected);
        let Answer::Page {
            total: direct,
            logs: local,
        } = request.execute(pool).await?
        else {
            anyhow::bail!("missing local page")
        };
        assert_eq!((total, logs), (direct, local));
    }
    let filter = Request::Page(LoginLogQuery {
        ip_address: Some("x' OR TRUE --".into()),
        ..q
    });
    assert!(
        matches!(filter.decode_reply(&remote.login_history(&filter.encode()?).await?)?,
        Answer::Page{total:0,logs} if logs.is_empty())
    );
    let detail = Request::Detail(row.log_id);
    let bytes = remote.login_history(&detail.encode()?).await?;
    assert!(matches!(detail.decode_reply(&bytes)?,Answer::Detail(Some(found)) if *found==*row));
    assert!(Request::Detail(second.log_id).decode_reply(&bytes).is_err());
    let absent = Request::Detail(-1);
    assert!(matches!(
        absent.decode_reply(&remote.login_history(&absent.encode()?).await?)?,
        Answer::Detail(None)
    ));
    let mut trailing = detail.encode()?;
    trailing.push(1);
    assert!(remote.login_history(&trailing).await.is_err());
    assert!(remote.login_history(&vec![1; 1025]).await.is_err());
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn standalone_login_race(
    pool: &PgPool,
    mut first: privchat_logic::identity::login::CreateLoginLogRequest,
) -> Result<()> {
    use privchat_logic::identity::login::standalone::{self, create as create_standalone};
    first.device_id = Uuid::new_v4();
    first.token_jti = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO privchat_devices(device_id,user_id,device_type) VALUES($1,$2,'test')")
        .bind(first.device_id)
        .bind(first.user_id)
        .execute(pool)
        .await?;
    let mut refresh = first.clone();
    refresh.token_jti = Uuid::new_v4().to_string();
    refresh.risk_score = 80;
    let (a, retry, b) = tokio::try_join!(
        create_standalone(pool, first.clone()),
        create_standalone(pool, first.clone()),
        create_standalone(pool, refresh),
    )?;
    assert_eq!(a.0, retry.0);
    assert_ne!(a.1, retry.1);
    assert!(b.1);
    assert_ne!(a.0.is_new_device, b.0.is_new_device);
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE is_new_device) FROM privchat_login_logs WHERE device_id=$1",
    ).bind(first.device_id).fetch_one(pool).await?;
    assert_eq!(counts, (2, 1));
    assert!(standalone::prior_device(pool, first.user_id, first.device_id).await?);
    assert_eq!(
        standalone::token_owner(pool, &first.token_jti).await?,
        Some((first.user_id, first.device_id))
    );
    assert!(standalone::recent_ips(pool, first.user_id, 0)
        .await?
        .contains(&first.ip_address));
    assert!(standalone::suspicious(pool, 100).await?.contains(&b.0));
    standalone::notify(pool, a.0.log_id, "push", 42).await?;
    standalone::notify(pool, a.0.log_id, "push", 42).await?;
    assert!(standalone::notify(pool, a.0.log_id, "other", 42)
        .await
        .is_err());
    first.device_id = Uuid::new_v4();
    let err = create_standalone(pool, first).await.unwrap_err();
    assert!(err.to_string().contains("audit identity mismatch"));
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_device_list(
    pool: &PgPool,
    pages: &privchat_logic::channel::entities::Reads<'_>,
    local_pages: &privchat_logic::channel::entities::Reads<'_>,
    device: Uuid,
    member: i64,
    owner: i64,
) -> Result<()> {
    let initial = pages.device_list(member).await?;
    assert!(initial == local_pages.device_list(member).await?);
    assert!(initial.iter().any(|d| d.device_id == device && d.app_id.is_empty()));
    sqlx::query("INSERT INTO privchat_devices(device_id,user_id,device_type) VALUES($1,$2,'second')")
        .bind(device).bind(owner).execute(pool).await?;
    use privchat_logic::channel::device_list::AdminQuery;
    let detail = AdminQuery::Detail(*device.as_bytes());
    let end = AdminQuery::Page(u32::MAX, 100);
    let (empty, count) = pages.admin_devices(end).await?;
    assert!(empty.is_empty() && count >= 2);
    assert_eq!(count, local_pages.admin_devices(end).await?.1);
    for (active, expected) in [(owner, "second"), (member, "test")] {
        sqlx::query("UPDATE privchat_devices SET last_active_at=CASE WHEN user_id=$2 THEN 20 ELSE 10 END WHERE device_id=$1")
            .bind(device).bind(active).execute(pool).await?;
        for source in [pages, local_pages] {
            let (rows, total) = source.admin_devices(detail).await?;
            assert_eq!(total, 1);
            assert_eq!(rows[0].device_type, expected);
        }
    }
    for (user, app, status, used) in [
        (member, "old", 0_i16, 10_i64),
        (member, "ios", 0, 11),
        (member, "blocked", 2, 12),
        (owner, "other-account", 0, 13),
    ] {
        sqlx::query("INSERT INTO privchat_login_logs
            (user_id,device_id,token_jti,token_created_at,token_first_used_at,device_type,
             app_id,ip_address,login_method,status)
            VALUES($1,$2,$3,1,$4,'test',$5,'127.0.0.1','test',$6)")
            .bind(user).bind(device).bind(Uuid::new_v4().to_string())
            .bind(used).bind(app).bind(status).execute(pool).await?;
    }
    let observed = pages.device_list(member).await?;
    assert!(observed == local_pages.device_list(member).await?);
    assert!(observed.iter().any(|d| d.device_id == device && d.app_id == "ios"));
    assert!(pages.device_list(owner).await?.iter().any(|d|
        d.device_id == device && d.app_id == "other-account" && d.device_type == "second"));
    sqlx::query("DELETE FROM privchat_login_logs WHERE device_id=$1")
        .bind(device).execute(pool).await?;
    sqlx::query("DELETE FROM privchat_devices WHERE device_id=$1 AND user_id=$2")
        .bind(device).bind(owner).execute(pool).await?;
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_send_confirmation(
    pool: &PgPool,
    remote: &privchat_internal::directory_link::moderation::Remote<'_>,
    sender: i64,
    device: Uuid,
    channel: i64,
    timestamp: i64,
) -> Result<()> {
    use privchat_internal::moderation::SendProof;
    sqlx::query("INSERT INTO privchat_devices(user_id,device_id,device_type) VALUES($1,$2,'test')")
        .bind(sender).bind(device).execute(pool).await?;
    let event = sqlx::query_scalar("INSERT INTO privchat_commit_log
        (pts,server_msg_id,local_message_id,channel_id,channel_type,message_type,content,server_timestamp,sender_id)
        VALUES(9,$1,-1,$1,2,'text','{}',$2,$3) RETURNING id")
        .bind(channel).bind(timestamp).bind(sender).fetch_one(pool).await?;
    let proof = SendProof {
        sender, device, version: 1, local: u64::MAX, channel, message: channel,
        pts: 9, event, timestamp,
    };
    assert!(remote.confirm_send(proof).await?);
    assert!(!remote.confirm_send(SendProof { event: event+1, ..proof }).await?);
    assert!(!remote.confirm_send(SendProof { version: 2, ..proof }).await?);
    sqlx::query("DELETE FROM privchat_commit_log WHERE id=$1")
        .bind(event).execute(pool).await?;
    assert!(!remote.confirm_send(proof).await?);
    sqlx::query("DELETE FROM privchat_devices WHERE user_id=$1 AND device_id=$2")
        .bind(sender).bind(device).execute(pool).await?;
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_standalone_receipts(
    pool: &PgPool,
    remote: &privchat_internal::directory_link::moderation::Remote<'_>,
) -> Result<()> {
    use privchat_internal::timeline::{wire_claim_key, LegacyReceipt};
    let id = (Uuid::new_v4().as_u128() % 1_000_000_000_000) as i64 + 100;
    let sender = id + 1;
    let device = Uuid::new_v4();
    let name = device.to_string();
    sqlx::query("INSERT INTO privchat_users(user_id,username,display_name,qr_key) VALUES ($1,$2,$2,$3)")
        .bind(sender).bind(format!("test{sender}")).bind(&device.simple().to_string()[..16])
        .execute(pool).await?;
    sqlx::query("INSERT INTO privchat_devices(device_id,user_id,device_type) VALUES($1,$2,'test')")
        .bind(device).bind(sender).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_groups(group_id,name,owner_id,qr_key) VALUES($1,'legacy',$2,$3)")
        .bind(id).bind(sender).bind(&Uuid::new_v4().simple().to_string()[..16]).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,group_id) VALUES ($1,1,$1)")
        .bind(id).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_user_channels(user_id,channel_id,unread_count) VALUES ($1,$2,7)")
        .bind(sender).bind(id).execute(pool).await?;
    let reads = privchat_logic::channel::entities::Reads::bind(Some(privchat_internal::directory_link::moderation::Remote {
            view: remote.view, trace: Uuid::new_v4(),
        }), || panic!("linked request evaluated local pool"));
    Box::pin(check_message_lookup(pool, remote, id, sender)).await?;
    assert_eq!(reads.badge(sender, None).await?, 7);
    assert_eq!(reads.badge(sender, Some(id)).await?, 7);
    assert_eq!(reads.badge(sender, Some(id + 1)).await?, 0);
    assert_eq!(reads.badge(sender + 1, None).await?, 0);
    assert!(reads.badge(sender, Some(0)).await.is_err());
    sqlx::query("DELETE FROM privchat_user_channels WHERE user_id=$1 AND channel_id=$2")
        .bind(sender).bind(id).execute(pool).await?;
    let legacy = || remote.legacy_receipt(sender, &name, u64::MAX);
    let submit = || remote.submit_receipt(sender, &name, u64::MAX);
    assert!(legacy().await?.is_none() && submit().await?.is_none());
    sqlx::query("INSERT INTO privchat_client_msg_registry(sender_id,device_id,local_message_id,
        channel_id,channel_type,pts,server_msg_id) VALUES($1,$2,-1,$3,2,8,$3+2)")
        .bind(sender).bind(&name).bind(id).execute(pool).await?;
    assert_eq!(submit().await?.unwrap().pts, 8);
    assert!(legacy().await?.is_none());
    sqlx::query("INSERT INTO privchat_messages(message_id,channel_id,sender_id,pts,message_type,content,local_message_id)
        VALUES ($1,$1,$2,9,1,'legacy',-1)").bind(id).bind(sender).execute(pool).await?;
    {
        use privchat_logic::admin_messages::Request as Admin;
        let reads = privchat_logic::channel::entities::Reads::Linked(privchat_internal::directory_link::moderation::Remote{view:remote.view,trace:remote.trace});
        let detail=reads.admin_messages(Admin::Detail(id as u64)).await?.unwrap();
        assert_eq!(detail.0[0]["content"],"legacy");
        let page=reads.admin_messages(Admin::After{channel:id as u64,after:0,limit:1}).await?.unwrap();
        assert_eq!(page.0[0]["message_id"],id);
        if std::env::var_os("PRIVCHAT_TEST_ADMIN_READER_URL").is_some() {
            sqlx::query("REVOKE SELECT(content) ON privchat_messages FROM admin_reader").execute(pool).await?;
            let denied=reads.admin_messages(Admin::Detail(id as u64)).await;
            sqlx::query("GRANT SELECT(content) ON privchat_messages TO admin_reader").execute(pool).await?;
            assert!(denied.is_err(),"must not fall back to the Msg pool");
            assert_eq!(reads.admin_messages(Admin::Detail(id as u64)).await?,Some(detail));
        }
    }
    let key = wire_claim_key(sender as u64, &name, u64::MAX);
    sqlx::query("INSERT INTO privchat_message_dedup(dedup_key,message_id,created_at) VALUES($1,$2,1)")
        .bind(&key).bind(id).execute(pool).await?;
    assert_eq!(legacy().await?, Some(LegacyReceipt { channel: id, message: id, pts: 9 }));
    assert_eq!(submit().await?.unwrap().pts, 8);
    assert!(remote.legacy_receipt(sender, "other", u64::MAX).await?.is_none());
    assert!(remote.wire_receipt(sender, &name, u64::MAX).await.is_err());
    sqlx::query("UPDATE privchat_messages SET local_message_id=1 WHERE message_id=$1")
        .bind(id).execute(pool).await?;
    assert!(legacy().await.is_err());
    Box::pin(check_delivery_queue(pool, remote, sender)).await?;
    Box::pin(check_refresh_commands(remote, device, sender, false)).await?;
    check_session_fences(pool, remote, device, sender, id).await
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_session_fences(
    pool: &PgPool,
    remote: &privchat_internal::directory_link::moderation::Remote<'_>,
    device: Uuid,
    member: i64,
    owner: i64,
) -> Result<()> {
    assert_eq!(remote.device_session(member, device).await?, Some((1, 0)));
    assert_eq!(remote.device_session(owner, device).await?, None);
    assert!(remote.receipt_session(member, 1, device).await?);
    assert!(!remote.receipt_session(owner, 1, device).await?);
    sqlx::query("UPDATE privchat_devices SET session_version=2 WHERE device_id=$1")
        .bind(device)
        .execute(pool)
        .await?;
    assert!(!remote.receipt_session(member, 1, device).await?);
    assert!(remote.receipt_session(member, 2, device).await?);
    sqlx::query("UPDATE privchat_devices SET session_state=1 WHERE user_id=$1 AND device_id=$2")
        .bind(member).bind(device).execute(pool).await?;
    assert_eq!(remote.device_session(member, device).await?, Some((2, 1)));
    assert!(!remote.receipt_session(member, 2, device).await?);
    sqlx::query("DELETE FROM privchat_devices WHERE device_id=$1")
        .bind(device)
        .execute(pool)
        .await?;
    assert!(!remote.receipt_session(member, 2, device).await?);
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_device_commands(
    pool: &PgPool,
    remote: &privchat_internal::directory_link::moderation::Remote<'_>,
    user: i64,
) -> Result<()> {
    use privchat_logic::identity::device::{command::{self, Action, Command, Outcome}, persist, session};
    let id = Uuid::new_v4();
    let register = |kind: &str| Action::Register {
        id, kind: kind.into(), name: "test".into(), model: "test".into(),
        os: "test".into(), app: "1".into(), ip: "127.0.0.1".into(),
    };
    let request = |action| Command { user, now: 100, action };
    let first = request(register("ios"));
    assert!(command::remote(remote, &first, false).await.is_err());
    let (result, image) = command::remote(remote, &first, true).await?;
    assert!(matches!(result, Outcome::Registered(true, 1)));
    assert_eq!(session(pool, user, id).await?, None);
    let image = image.unwrap();
    let mut tx = pool.begin().await?;
    persist(&image, &mut tx).await?;
    persist(&image, &mut tx).await?;
    tx.commit().await?;
    assert_eq!(session(pool, user, id).await?, Some((1, 0)));
    let (result, image) = command::remote(remote, &request(register("ohos")), true).await?;
    assert!(matches!(result, Outcome::Registered(false, 2)));
    assert_eq!(session(pool, user, id).await?, Some((1, 0)));
    let mut tx = pool.begin().await?;
    persist(&image.unwrap(), &mut tx).await?;
    tx.commit().await?;
    for (version, now, ip) in [(2, 200, "127.0.0.2"), (1, 300, "127.0.0.3"), (2, 150, "127.0.0.4")] {
        let q = Command { user, now, action: Action::Observe(id, version, ip.into()) };
        let (result, image) = command::remote(remote, &q, true).await?;
        assert!(matches!(result, Outcome::Done) && image.is_none());
    }
    let row: (String, String, i64) = sqlx::query_as(
        "SELECT device_type,last_ip,last_active_at FROM privchat_devices WHERE user_id=$1 AND device_id=$2")
        .bind(user).bind(id).fetch_one(pool).await?;
    assert_eq!(row, ("ohos".into(), "127.0.0.2".into(), 200));
    for (version, rejected) in [(1, false), (3, true)] {
        let (result, image) = command::remote(remote, &request(Action::Logout(id, version)), true).await?;
        assert_eq!(matches!(result, Outcome::InvalidVersion), rejected);
        assert!(image.is_none());
    }
    for (action, expected) in [
        (Action::Logout(id, 2), (3, 0)),
        (Action::Kick(id, None, "kick".into()), (4, 1)),
        (register("ios"), (5, 0)),
        (Action::Revoke("test".into()), (6, 3)),
        (Action::Reactivate(id), (6, 0)),
        (Action::Increment(id, "test".into()), (7, 0)),
        (Action::Bump, (8, 0)),
        (Action::KickOthers(Uuid::new_v4(), "test".into()), (9, 1)),
    ] {
        let (_, image) = command::remote(remote, &request(action), true).await?;
        let mut tx = pool.begin().await?;
        persist(&image.unwrap(), &mut tx).await?;
        tx.commit().await?;
        assert_eq!(session(pool, user, id).await?, Some(expected));
    }
    // Login restores kicked/revoked devices, never frozen or pending verification.
    for state in [3_i16, 2, 4] {
        sqlx::query("UPDATE privchat_devices SET session_state=$3 WHERE user_id=$1 AND device_id=$2")
            .bind(user).bind(id).bind(state).execute(pool).await?;
        let (result, image) = command::remote(remote, &request(register("ios")), true).await?;
        let Outcome::Registered(false, version) = result else { anyhow::bail!("expected re-login") };
        let mut tx = pool.begin().await?;
        persist(&image.unwrap(), &mut tx).await?;
        tx.commit().await?;
        let expected = if state == 3 { 0 } else { state };
        assert_eq!(session(pool, user, id).await?, Some((version, expected)));
    }
    sqlx::query("DELETE FROM privchat_devices WHERE user_id=$1 AND device_id=$2")
        .bind(user).bind(id).execute(pool).await?;
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_call_bindings(
    pool: &PgPool,
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    actor: i64,
) -> Result<()> {
    use privchat_logic::call_push::{remote, Binding, Status};
    use privchat_protocol::rpc::call::{CallPushPlatform, CallPushRegisterRequest};
    let device = Uuid::new_v4();
    let request = |version, register: bool| Binding {
        actor, device, version,
        registration: register.then(|| CallPushRegisterRequest {
            platform: CallPushPlatform::ApnsVoip,
            token: "AB".repeat(32),
        }),
    };
    assert!(remote(link, request(1, true), false).await.is_err());
    assert!(remote(link, request(1, true), true).await? == Status::Inactive);
    sqlx::query("INSERT INTO privchat_devices(user_id,device_id,device_type) VALUES($1,$2,'ios')")
        .bind(actor).bind(device).execute(pool).await?;
    assert!(remote(link, request(1, true), true).await? == Status::Registered);
    sqlx::query("UPDATE privchat_devices SET session_version=2 WHERE user_id=$1 AND device_id=$2")
        .bind(actor).bind(device).execute(pool).await?;
    assert!(remote(link, request(2, true), true).await? == Status::Registered);
    for register in [false, true] {
        assert!(remote(link, request(1, register), true).await? == Status::Stale);
    }
    let row: (String, i64) = sqlx::query_as(
        "SELECT token,session_version FROM privchat_call_push_devices WHERE user_id=$1 AND device_id=$2")
        .bind(actor).bind(device).fetch_one(pool).await?;
    assert!(row == ("ab".repeat(32), 2));
    assert!(remote(link, request(2, false), true).await? == Status::Removed);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM privchat_call_push_devices WHERE user_id=$1 AND device_id=$2")
        .bind(actor).bind(device).fetch_one(pool).await?;
    assert_eq!(count, 0);
    sqlx::query("DELETE FROM privchat_devices WHERE user_id=$1 AND device_id=$2")
        .bind(actor).bind(device).execute(pool).await?;
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_expired_delivery(
    pool: &PgPool,
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    channel: i64,
    owner: i64,
    member: i64,
) -> Result<()> {
    let document = serde_json::json!({
        "channel_type":1, "claims":{}, "call":{
            "call_id":channel, "channel_id":channel, "initiator_id":owner,
            "media_kind":"audio", "state":"ringing", "version":1,
            "created_at_ms":1, "expires_at_ms":2,
            "participants":[{"user_id":member,"state":"invited"}]
        }
    });
    sqlx::query("INSERT INTO privchat_calls(call_id,channel_id,state,document,updated_at)
                 VALUES($1,$1,'ringing',$2,1)")
        .bind(channel).bind(document).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_call_push_outbox(call_id,user_id,device_id,kind,call_version,expires_at)
                 VALUES($1,$2,$3,'incoming',1,2)")
        .bind(channel).bind(member).bind(Uuid::new_v4()).execute(pool).await?;
    assert_eq!(link.call_delivery(true, 3).await?, 1);
    let row: (String,i32) = sqlx::query_as(
        "SELECT status,attempts FROM privchat_call_push_outbox WHERE call_id=$1")
        .bind(channel).fetch_one(pool).await?;
    assert_eq!(row, ("expired".into(), 0));
    sqlx::query("DELETE FROM privchat_call_push_outbox WHERE call_id=$1").bind(channel).execute(pool).await?;
    sqlx::query("DELETE FROM privchat_calls WHERE call_id=$1").bind(channel).execute(pool).await?;
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_push_handoff(
    pool: &PgPool,
    push_link: &privchat_internal::directory_link::moderation::Remote<'_>,
    g: i64,
    owner: i64,
    member: i64,
) -> Result<()> {
    use privchat_logic::call_store::reads::{remote as read, Lookup};
    assert!(matches!(read(push_link, true, member as u64, None).await?, Lookup::Active(c) if c.is_empty()));
    let presence = privchat_logic::presence::link::Client {
        link: privchat_internal::directory_link::moderation::Remote {
            view: push_link.view,
            trace: Uuid::new_v4(),
        },
        regional: true,
    };
    let user = owner as u64;
    presence.observe(&[(user, 10), (user, 20)]).await?;
    presence.observe(&[(user, 15)]).await?;
    assert_eq!(presence.seen(&[user]).await?.get(&user), Some(&20));
    assert!(presence.stats().await?.total_records >= 1);
    let channels = presence.channels(user).await?;
    assert!(!channels.contains(&(g as u64)));
    let visible = presence.visible(user, &[user, member as u64]).await?;
    assert!(!visible.contains(&user));
    assert_eq!(push_link.call_sweep(true).await?, 0);
    assert_eq!(push_link.call_delivery(true, 0).await?, 1);
    Box::pin(live_push::check_invites(pool, push_link, true, g, owner, member)).await?;
    Box::pin(check_expired_delivery(pool, push_link, g, owner, member)).await?;
    assert_eq!(push_link.call_delivery(true, 3).await?, 0);
    assert!(push_link.call_delivery(false, 3).await.is_err());
    Box::pin(check_call_bindings(pool, push_link, member)).await?;
    sqlx::query("UPDATE privchat_raft_cursor SET term=term+1")
        .execute(pool)
        .await?;
    sqlx::query("UPDATE privchat_raft_projector SET term=term+1,boot=$1")
        .bind(Uuid::new_v4())
        .execute(pool)
        .await?;
    assert!(read(push_link, true, member as u64, None).await.is_err());
    use privchat_logic::call_store::rtc;
    assert!(rtc::remote(push_link,true,&rtc::Request::Admin).await.is_err());
    assert!(rtc::remote(push_link,true,&live_push::disable("stale")).await.is_err());
    use privchat_logic::call_store::effects;
    assert!(effects::remote(push_link,true,effects::Request::Poll).await.is_err());
    let stale_peer = live_push::events(owner, "stale", g as u64, 0);
    assert!(privchat_logic::call_store::peer::remote(push_link,true,&stale_peer).await.is_err());
    let stale_command = live_push::command("heartbeat", owner, "stale", g as u64);
    assert!(privchat_logic::call_store::mutation::remote(push_link, true, &stale_command).await.is_err());
    let stale_invite = live_push::invitation(g, owner, member);
    assert!(privchat_logic::call_store::invite::remote(push_link, true, &stale_invite).await.is_err());
    assert!(presence.observe(&[(user, 30)]).await.is_err());
    assert!(presence.cleanup(30, 1).await.is_err());
    let persisted: i64 = sqlx::query_scalar(
        "SELECT last_seen_at FROM privchat_user_last_seen WHERE user_id=$1")
        .bind(owner).fetch_one(pool).await?;
    assert_eq!(persisted, 20);
    assert!(push_link.call_sweep(true).await.is_err());
    assert!(push_link.call_delivery(true, 3).await.is_err());
    let stale = privchat_logic::call_push::Binding {
        actor: member, device: Uuid::new_v4(), version: 1, registration: None,
    };
    assert!(privchat_logic::call_push::remote(push_link, stale, true).await.is_err());
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
#[path = "directory/live_push.rs"]
mod live_push;


async fn check_group_writes(pool: &sqlx::PgPool, remote: Option<privchat_internal::directory_link::moderation::Remote<'_>>, group: u64, owner: u64, member: u64) -> anyhow::Result<()> {
    use privchat_logic::channel::{entities::Reads, policy::{Mutation, Outcome, Patch}};
    let local = Reads::bind(remote, || pool);
    let before = local.group_settings(group, owner).await?.unwrap();
    let patch = |limit| Mutation::Settings {
        patch: Patch { join_policy: Some(1), ..Default::default() },
        description: Some("intro".into()), announcement: Some("news".into()), max_members: Some(limit),
    };
    assert!(matches!(local.write_policy(group, member, patch(9)).await?, Outcome::Forbidden));
    assert!(matches!(local.write_policy(group, member, Mutation::Mute(true)).await?, Outcome::Forbidden));
    assert!(matches!(local.write_policy(group, owner, patch(1)).await?, Outcome::Invalid));
    assert_eq!(local.group_settings(group, owner).await?.unwrap().description, before.description);
    assert!(matches!(local.write_policy(group, owner, patch(9)).await?, Outcome::Applied { description_changed: true, .. }));
    assert!(matches!(local.write_policy(group, owner, Mutation::Mute(true)).await?, Outcome::Applied { .. }));
    let after = local.group_settings(group, member).await?.unwrap();
    assert!(after.all_muted && after.join_need_approval);
    assert_eq!(after.max_members, 9);
    assert_eq!(after.announcement.as_deref(), Some("news"));
    assert_eq!(after.description.as_deref(), Some("intro"));
    sqlx::query("UPDATE privchat_groups SET description=DEFAULT,settings=DEFAULT,max_members=DEFAULT,join_policy=DEFAULT,all_muted=DEFAULT WHERE group_id=$1")
        .bind(group as i64).execute(pool).await?;
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_delivery_queue(
    pool: &PgPool,
    remote: &privchat_internal::directory_link::moderation::Remote<'_>,
    sender: i64,
) -> Result<()> {
    use privchat_internal::timeline::DeliveryCheck;
    use privchat_logic::{delivery::remote_standalone as record, notices::{remote_standalone as queue, Request::*}};
    let peer = sender + 1;
    let message = sender + 2;
    sqlx::query("INSERT INTO privchat_users(user_id,username,display_name,qr_key) VALUES ($1,$2,$2,$3)")
        .bind(peer).bind(format!("test{peer}")).bind(&Uuid::new_v4().simple().to_string()[..16])
        .execute(pool).await?;
    sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id,direct_user2_id)
        VALUES ($1,0,$2,$3)").bind(message).bind(sender).bind(peer).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_messages(message_id,channel_id,sender_id,pts,message_type,content,local_message_id)
        VALUES ($1,$1,$2,9,1,'direct',2)").bind(message).bind(sender).execute(pool).await?;
    let at = sqlx::query_scalar("SELECT (extract(epoch from now())*1000)::bigint").fetch_one(pool).await?;
    check_dispatch_complete(pool, remote, message, sender, peer, at, false).await?;
    let q = DeliveryCheck { message, peer, session: 42, at, expected: None };
    let channel = Some(message as u64);
    assert!(record(remote, q, Some(sender as u64)).await?.is_none());
    assert!(record(remote, DeliveryCheck { peer: sender, ..q }, None).await?.is_none());
    assert_eq!(record(remote, q, channel).await?.unwrap().sender_id, sender as u64);
    assert!(record(remote, q, None).await?.is_none());
    let first = queue(remote, Claim).await?;
    assert!(first.rows.iter().any(|r| r.server_message_id == message && r.notify_pts == 9));
    assert!(queue(remote, Finish(Uuid::new_v4(), vec![message])).await.is_err());
    sqlx::query("UPDATE privchat_message_delivery_receipts SET notify_due=0 WHERE server_message_id=$1")
        .bind(message).execute(pool).await?;
    let next = queue(remote, Claim).await?;
    assert!(next.rows.iter().any(|r| r.server_message_id == message));
    assert_ne!(first.id, next.id);
    assert!(queue(remote, Finish(first.id, vec![message])).await.is_err());
    queue(remote, Finish(next.id, vec![message])).await?;
    assert!(sqlx::query_scalar::<_, bool>("SELECT notify_sent IS NOT NULL AND notify_owner IS NULL
        AND notify_due IS NULL AND notify_attempts=2 FROM privchat_message_delivery_receipts WHERE server_message_id=$1")
        .bind(message).fetch_one(pool).await?);
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_dispatch_complete(
    pool: &PgPool,
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    message: i64,
    sender: i64,
    peer: i64,
    now: i64,
    regional: bool,
) -> Result<()> {
    use privchat_logic::dispatch::{wire::remote, Completion};
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !link.view.serving_confirmed() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await?;
    link.writer_ready(regional).await?;
    assert!(link.writer_ready(!regional).await.is_err());
    let event = message + 2_000_000_000_000;
    sqlx::query("INSERT INTO privchat_commit_log
        (id,pts,server_msg_id,local_message_id,channel_id,channel_type,message_type,content,server_timestamp,sender_id,created_at)
        VALUES ($1,999999,$1,$1,$4,$5,'text','{}',$2,$3,$2)")
        .bind(event).bind(now).bind(sender).bind(message).bind(if regional { 2i16 } else { 1i16 }).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_message_dispatch_outbox
        (event_id,channel_id,channel_type,pts,sender_id,event_kind,membership_version,status,created_at)
        VALUES ($1,$4,$5,999999,$2,1,0,0,$3)")
        .bind(event).bind(sender).bind(now).bind(message).bind(i16::from(regional)).execute(pool).await?;
    for user in [sender, peer] {
        sqlx::query("INSERT INTO privchat_message_dispatch_recipient
            (event_id,user_id) VALUES ($1,$2)")
            .bind(event).bind(user).execute(pool).await?;
    }
    use privchat_logic::dispatch::backlog;
    if !regional {
        Box::pin(check_backlog_limits()).await?;
    }
    let (pending, _) = backlog::sample(pool).await?;
    assert!(pending > 0);
    let (observed, _) = backlog::remote(link, regional).await?;
    assert_eq!(observed, pending);
    assert!(backlog::remote(link, !regional).await.is_err());
    use privchat_logic::dispatch::claim::remote as claim;
    assert!(claim(link, !regional, Some(event), 2).await.is_err());
    assert!(claim(link, regional, Some(0), 2).await.is_err());
    sqlx::query("UPDATE privchat_commit_log SET canonical_event=decode(repeat('ab',3145728),'hex') WHERE id=$1")
        .bind(event).execute(pool).await?;
    assert!(claim(link, regional, Some(event), 2).await?.is_empty());
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM privchat_message_dispatch_recipient
        WHERE event_id=$1 AND attempts=0 AND lease_owner IS NULL AND next_attempt_at>0 AND last_error IS NOT NULL")
        .bind(event).fetch_one(pool).await?, 2);
    sqlx::query("UPDATE privchat_commit_log SET canonical_event=NULL WHERE id=$1").bind(event).execute(pool).await?;
    sqlx::query("UPDATE privchat_message_dispatch_recipient SET next_attempt_at=0 WHERE event_id=$1")
        .bind(event).execute(pool).await?;
    let first = claim(link, regional, Some(event), 1).await?.pop().unwrap();
    let (_, leases) = first.into_parts();
    assert_eq!(leases.len(), 1);
    let old = leases.into_iter().next().unwrap();
    assert_eq!(old.user_id, sender);
    sqlx::query("UPDATE privchat_message_dispatch_recipient SET lease_until=0 WHERE event_id=$1 AND user_id=$2")
        .bind(event).bind(sender).execute(pool).await?;
    let mut events = claim(link, regional, Some(event), 2).await?;
    assert_eq!(events.len(), 1);
    let (payload, leases) = events.pop().unwrap().into_parts();
    assert_eq!(payload.event_id, event);
    let leases: Vec<_> = leases.collect();
    assert_eq!(leases.len(), 2);
    assert_eq!((leases[0].attempts, leases[1].attempts), (2, 1));
    let token = leases[0].lease_token;
    assert_ne!(old.lease_token, token);
    assert!(claim(link, regional, Some(event), 2).await?.is_empty());
    let row = |user_id, lease_token| Completion {
        event_id: event, user_id, lease_token, attempts: if user_id == sender { 2 } else { 1 }, state: 1, retry_at: now, error: None,
    };
    assert!(remote(link, !regional, &mut [row(peer, token)]).await.is_err());
    assert!(remote(link, regional, &mut [row(peer, token), row(peer, token)]).await.is_err());
    let mut batch = [row(peer, old.lease_token), row(sender, token)];
    assert_eq!(remote(link, regional, &mut batch).await?, [false, true]);
    assert_eq!(remote(link, regional, &mut batch).await?, [false, false]);
    let status = || sqlx::query_scalar::<_,i16>(
        "SELECT status FROM privchat_message_dispatch_outbox WHERE event_id=$1"
    ).bind(event).fetch_one(pool);
    assert_eq!(status().await?, 0);
    assert_eq!(remote(link, regional, &mut [row(peer, token)]).await?, [true]);
    assert_eq!(status().await?, 1);
    use privchat_logic::dispatch::wire::{maintain, Maintenance::*};
    assert!(maintain(link, !regional, Expire, 1).await.is_err());
    sqlx::query("UPDATE privchat_message_dispatch_outbox SET status=0, dispatched_at=NULL WHERE event_id=$1")
        .bind(event).execute(pool).await?;
    assert!(maintain(link, regional, Reconcile, 100).await? >= 1);
    assert_eq!(status().await?, 1);
    sqlx::query("UPDATE privchat_message_dispatch_outbox SET status=0, dispatched_at=NULL WHERE event_id=$1")
        .bind(event).execute(pool).await?;
    sqlx::query("UPDATE privchat_message_dispatch_recipient SET state=0,attempts=8,lease_until=0 WHERE event_id=$1")
        .bind(event).execute(pool).await?;
    assert_eq!(maintain(link, regional, Expire, 1).await?, 1);
    assert_eq!(status().await?, 0);
    assert_eq!(maintain(link, regional, Expire, 1).await?, 1);
    assert_eq!(status().await?, 2);
    Box::pin(check_recovery_audit(link, regional, event, peer, sender)).await?;
    // A two-day-old DEAD event still needs its recovery window.
    sqlx::query("UPDATE privchat_message_dispatch_outbox SET created_at=(extract(epoch FROM now())*1000)::bigint-172800000 WHERE event_id=$1")
        .bind(event).execute(pool).await?;
    maintain(link, regional, Cleanup, 1000).await?;
    assert_eq!(status().await?, 2);
    sqlx::query("UPDATE privchat_message_dispatch_outbox SET created_at=0 WHERE event_id=$1")
        .bind(event).execute(pool).await?;
    assert!(maintain(link, regional, Cleanup, 1000).await? >= 1);
    assert!(sqlx::query_scalar::<_,bool>(
        "SELECT EXISTS(SELECT FROM privchat_commit_log WHERE id=$1)
         AND NOT EXISTS(SELECT FROM privchat_message_dispatch_outbox WHERE event_id=$1)
         AND NOT EXISTS(SELECT FROM privchat_message_dispatch_recipient WHERE event_id=$1)"
    ).bind(event).fetch_one(pool).await?);
    sqlx::query("DELETE FROM privchat_commit_log WHERE id=$1").bind(event).execute(pool).await?;
    Ok(())
}

async fn check_recovery_audit(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    regional: bool,
    event: i64,
    user: i64,
    other: i64,
) -> Result<()> {
    use privchat_logic::dispatch::{recovery::{claim, finish}, Error};
    let id = uuid::Uuid::new_v4();
    let fp = "sha256:0123456789abcdef";
    let request = || claim(link, regional, id, event, user, fp);
    let (a, b) = tokio::join!(request(), request());
    let (row, first) = a?;
    assert_ne!(first, b?.1);
    assert_eq!(row.notified_sessions, None);
    assert_eq!(row.wire_channel_type, if regional { 2 } else { 1 });
    for _ in 0..2 {
        finish(link, regional, id, event, user, 2).await?;
    }
    assert!(matches!(finish(link, regional, id, event, user, 3).await, Err(Error::Duplicate(_))));
    assert!(matches!(claim(link, regional, id, event, other, fp).await, Err(Error::Duplicate(_))));
    let (row, first) = request().await?;
    assert!(!first);
    assert_eq!(row.notified_sessions, Some(2));
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_backlog_limits() -> Result<()> {
    use privchat_logic::dispatch::backlog::sample;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&std::env::var("PRIVCHAT_TEST_DIRECTORY_URL")?).await?;
    sqlx::raw_sql("CREATE TEMP TABLE privchat_message_dispatch_outbox
                    (status smallint, created_at bigint NOT NULL);
                   INSERT INTO privchat_message_dispatch_outbox VALUES (1,0),(2,0)")
        .execute(&pool).await?;
    assert_eq!(sample(&pool).await?, (0, 0));
    sqlx::query("INSERT INTO privchat_message_dispatch_outbox VALUES (0,9223372036854775807)")
        .execute(&pool).await?;
    assert_eq!(sample(&pool).await?, (1, 0));
    sqlx::raw_sql("INSERT INTO privchat_message_dispatch_outbox
                   SELECT 0, now_millis() FROM generate_series(1, 1001);
                   INSERT INTO privchat_message_dispatch_outbox VALUES (0, now_millis()-12000)")
        .execute(&pool).await?;
    let (count, age) = sample(&pool).await?;
    assert_eq!(count, 1000);
    assert!(age >= 12000);
    pool.close().await;
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_refresh_commands(
    remote: &privchat_internal::directory_link::moderation::Remote<'_>,
    device: Uuid,
    user: i64,
    regional: bool,
) -> Result<()> {
    use privchat_logic::identity::refresh::store::{self, Command, Selector};
    let hash = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let jti = Uuid::new_v4().to_string();
    let lookup = Command::Lookup(jti.clone());
    let sessions = privchat_logic::identity::sessions::Sessions::bind(Some(remote.view.clone()),
        || panic!("remote sessions must not construct an embedded backend"))?;
    assert_eq!(sessions.session(user, device, remote.trace).await?, Some((1, 0)));
    assert!(sessions.devices(user, remote.trace).await?.iter().any(|row| row.device_id == device));
    let issue = Command::Issue {
        user, device: device.to_string(), jti: jti.clone(), hash: hash.clone(),
        session: 1, at: 100, expires: 900,
    };
    assert!(store::remote(remote, &lookup, regional).await?.row.is_none());
    assert!(store::remote(remote, &issue, !regional).await.is_err());
    let issued = sessions.refresh(&issue, regional, remote.trace).await?;
    assert_eq!(issued.count, 1);
    assert_eq!(issued.image.is_some(), regional);
    let row = store::remote(remote, &lookup, regional).await?.row;
    if regional {
        assert!(row.is_none(), "planning must roll back");
        return Ok(());
    }
    assert_eq!(row.unwrap().user_id, user);
    let touch = |at| Command::Touch { jti: jti.clone(), at };
    store::remote(remote, &touch(200), false).await?;
    store::remote(remote, &touch(150), false).await?;
    assert!(store::remote(remote, &touch(900), false).await.is_err());
    let revoke = Command::Revoke {
        target: Selector::Hash(hash), reason: "test".into(), at: 300,
    };
    assert_eq!(store::remote(remote, &revoke, false).await?.count, 1);
    assert_eq!(store::remote(remote, &revoke, false).await?.count, 0);
    assert!(store::remote(remote, &touch(310), false).await.is_err());
    let row = store::remote(remote, &lookup, false).await?.row.unwrap();
    assert_eq!(row.last_used_at, Some(200));
    assert_eq!(row.revoked_at, Some(300));
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
#[tokio::test]
#[ignore = "requires an isolated migrated database and PRIVCHAT_TEST_QR_WRITER_URL"]
async fn restricted_group_qr() -> Result<()> {
    let admin = PgPool::connect(&std::env::var("PRIVCHAT_TEST_DIRECTORY_URL")?).await?;
    let writer = PgPool::connect(&std::env::var("PRIVCHAT_TEST_QR_WRITER_URL")?).await?;
    check_group_qr(&admin, &writer, None).await
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_group_qr(
    pool: &PgPool,
    operations: &PgPool,
    remote: Option<&privchat_internal::directory_link::moderation::Remote<'_>>,
) -> Result<()> {
    use privchat_logic::channel::{
        entities::Reads,
        qr::{Reply as R, Request as Q},
    };
    let reads = Reads::bind(remote.map(
            |remote| privchat_internal::directory_link::moderation::Remote {
                view: remote.view,
                trace: remote.trace,
            },
        ), || operations);
    let group = 100 + (Uuid::new_v4().as_u128() % 1_000_000_000_000) as u64;
    let owner = group + 1;
    let member = group + 2;
    let applicant = group + 3;
    let other = group + 4;
    let key = || Uuid::new_v4().simple().to_string()[..16].to_owned();
    let old = key();
    for id in [owner, member, applicant, other] {
        sqlx::query("INSERT INTO privchat_users(user_id,username,qr_key) VALUES ($1,$2,$3)")
            .bind(id as i64)
            .bind(format!("qr{id}"))
            .bind(key())
            .execute(pool)
            .await?;
    }
    Box::pin(check_personal_qr(pool, &reads, owner, member)).await?;
    Box::pin(check_profile(pool, &reads, false)).await?;
    sqlx::query("INSERT INTO privchat_groups(group_id,name,owner_id,qr_key,join_policy) VALUES ($1,'qr',$2,$3,2)")
        .bind(group as i64).bind(owner as i64).bind(&old).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,group_id) VALUES ($1,1,$1)")
        .bind(group as i64)
        .execute(pool)
        .await?;
    for (user, role) in [(owner, 0i16), (member, 2i16)] {
        sqlx::query("INSERT INTO privchat_group_members(group_id,user_id,role) VALUES ($1,$2,$3)")
            .bind(group as i64)
            .bind(user as i64)
            .bind(role)
            .execute(pool)
            .await?;
    }
    if remote.is_some() {
        Box::pin(check_assistant(pool, reads.remote().unwrap(), false)).await?;
        Box::pin(check_catalog(pool, &reads, group as i64, false)).await?;
        Box::pin(check_membership_writer(pool, &reads)).await?;
        Box::pin(check_room_authority(&reads, group as i64, false)).await?;
        Box::pin(check_pins(pool, &reads, group as i64)).await?;
    }
    assert!(matches!(reads.group_qr(Q::Get(group, member)).await?, R::Key(k) if k==old));
    assert!(matches!(
        reads.group_qr(Q::Get(group, applicant)).await?,
        R::Forbidden
    ));
    assert!(matches!(
        reads.group_qr(Q::Rotate(group, member, key())).await?,
        R::Forbidden
    ));
    assert!(matches!(
        reads.group_qr(Q::Rotate(group, owner, old.clone())).await?,
        R::Conflict
    ));
    let collision = key();
    sqlx::query(
        "INSERT INTO privchat_groups(group_id,name,owner_id,qr_key) VALUES ($1,'collision',$2,$3)",
    )
    .bind(group as i64 + 9)
    .bind(owner as i64)
    .bind(&collision)
    .execute(pool)
    .await?;
    assert!(matches!(
        reads.group_qr(Q::Rotate(group, owner, collision)).await?,
        R::Conflict
    ));
    assert!(matches!(reads.group_qr(Q::Candidate(group,owner,key())).await?,R::Key(k) if k==old));
    let (a, b) = (key(), key());
    let (x, y) = tokio::join!(
        reads.group_qr(Q::Rotate(group, owner, a.clone())),
        reads.group_qr(Q::Rotate(group, owner, b.clone()))
    );
    let (R::Key(x), R::Key(y)) = (x?, y?) else {
        anyhow::bail!("missing QR rotation")
    };
    let current = if x == old {
        assert_eq!(y, a);
        b
    } else {
        assert_eq!(y, old);
        assert_eq!(x, b);
        a
    };
    assert!(matches!(
        reads.group_qr(Q::Resolve(old.clone())).await?,
        R::Missing
    ));
    let join = |user, key: String, approval| Q::Join {
        group,
        user,
        key,
        approval,
        message: None,
    };
    assert!(matches!(
        reads.group_qr(join(applicant, old, false)).await?,
        R::Missing
    ));
    assert!(matches!(
        reads
            .group_qr(join(applicant, current.clone(), true))
            .await?,
        R::Forbidden
    ));
    assert!(matches!(
        reads
            .group_qr(join(applicant, current.clone(), false))
            .await?,
        R::Joined
    ));
    assert!(matches!(
        reads
            .group_qr(join(applicant, current.clone(), false))
            .await?,
        R::AlreadyMember
    ));
    sqlx::query("UPDATE privchat_groups SET join_policy=1 WHERE group_id=$1")
        .bind(group as i64)
        .execute(pool)
        .await?;
    assert!(matches!(
        reads.group_qr(join(other, current.clone(), false)).await?,
        R::Forbidden
    ));
    sqlx::query("UPDATE privchat_groups SET max_members=3 WHERE group_id=$1")
        .bind(group as i64)
        .execute(pool)
        .await?;
    assert!(matches!(
        reads.group_qr(join(other, current.clone(), true)).await?,
        R::Full
    ));
    sqlx::query("UPDATE privchat_groups SET max_members=500 WHERE group_id=$1")
        .bind(group as i64)
        .execute(pool)
        .await?;
    let R::Pending(first) = reads.group_qr(join(other, current.clone(), true)).await? else {
        anyhow::bail!("missing request")
    };
    assert!(
        matches!(reads.group_qr(join(other,current.clone(),true)).await?,R::Pending(r) if r.request_id==first.request_id)
    );
    sqlx::query("UPDATE privchat_group_join_requests SET expires_at=now()-interval '1 second' WHERE request_id=$1")
        .bind(&first.request_id).execute(pool).await?;
    assert!(
        matches!(reads.group_qr(join(other,current.clone(),true)).await?,R::Pending(r) if r.request_id!=first.request_id)
    );
    Box::pin(check_approval_changes(pool,&reads,owner,member,first)).await?;
    sqlx::query("UPDATE privchat_groups SET status=1 WHERE group_id=$1")
        .bind(group as i64)
        .execute(pool)
        .await?;
    assert!(matches!(
        reads.group_qr(join(other, current, true)).await?,
        R::Missing
    ));
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_personal_qr(
    pool: &PgPool,
    reads: &privchat_logic::channel::entities::Reads<'_>,
    owner: u64,
    member: u64,
) -> Result<()> {
    use privchat_logic::channel::user_qr::{Reply as R, Request as Q};
    let R::Key(old) = reads.user_qr(Q::Get(owner)).await? else {
        panic!("no user key")
    };
    let R::Key(taken) = reads.user_qr(Q::Get(member)).await? else {
        panic!("no user key")
    };
    for k in [old.clone(), taken] {
        assert!(matches!(
            reads.user_qr(Q::Rotate(owner, k)).await?,
            R::Conflict
        ));
    }
    let key = || Uuid::new_v4().simple().to_string()[..16].to_owned();
    let (a, b) = (key(), key());
    let (first, second) = tokio::join!(
        reads.user_qr(Q::Rotate(owner, a.clone())),
        reads.user_qr(Q::Rotate(owner, b.clone()))
    );
    let (R::Rotated(x), R::Rotated(y)) = (first?, second?) else {
        panic!("rotation failed")
    };
    let current = if x == old {
        assert!(y == a);
        b
    } else {
        assert!(y == old && x == b);
        a
    };
    assert!(matches!(reads.user_qr(Q::Get(owner)).await?,R::Key(k) if k==current));
    // The restricted write role deliberately cannot read avatars.
    if reads.remote().is_some() {
        assert!(matches!(
            reads.user_qr(Q::Resolve(member, old)).await?,
            R::Missing
        ));
        assert!(
            matches!(reads.user_qr(Q::Resolve(member,current.clone())).await?,R::Card(id,..) if id==owner)
        );
        sqlx::query("UPDATE privchat_users SET user_type=3 WHERE user_id=$1")
            .bind(owner as i64)
            .execute(pool)
            .await?;
        assert!(matches!(
            reads.user_qr(Q::Resolve(member, current.clone())).await?,
            R::Missing
        ));
        assert!(
            matches!(reads.user_qr(Q::Resolve(owner,current)).await?,R::Card(id,..) if id==owner)
        );
        sqlx::query("UPDATE privchat_users SET user_type=0 WHERE user_id=$1")
            .bind(owner as i64)
            .execute(pool)
            .await?;
    }
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_qr_plan(
    pool: &PgPool,
    remote: &privchat_internal::directory_link::moderation::Remote<'_>,
    user: u64,
) -> Result<()> {
    use privchat_logic::channel::{
        entities::Reads,
        user_qr::{Reply as R, Request as Q},
    };
    let reads = Reads::Linked(privchat_internal::directory_link::moderation::Remote {
            view: remote.view,
            trace: remote.trace,
        });
    let candidate = Uuid::new_v4().simple().to_string()[..16].to_owned();
    let R::Planned(old, previous, next, at) =
        reads.user_qr(Q::Plan(user, candidate.clone())).await?
    else {
        panic!("no QR plan")
    };
    assert!(matches!(reads.user_qr(Q::Get(user)).await?,R::Key(k) if k==old));
    let change = privchat_logic::identity::account::Account::qr_change(
        user as i64,
        previous,
        next,
        at,
        candidate.clone(),
    )?;
    let mut tx = pool.begin().await?;
    change.persist(&mut tx).await?;
    change.persist(&mut tx).await?;
    let key: String = sqlx::query_scalar("SELECT qr_key FROM privchat_users WHERE user_id=$1")
        .bind(user as i64)
        .fetch_one(&mut *tx)
        .await?;
    assert!(key == candidate);
    tx.rollback().await?;
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
fn profile_patch(
    group: u64,
    actor: u64,
    message: u64,
) -> Result<privchat_logic::channel::profile::Request> {
    use privchat_protocol::rpc::group::group::{GroupProfilePatch, GroupUpdateRequest};
    privchat_logic::channel::profile::Request::new(
        actor,
        GroupUpdateRequest {
            group_id: group,
            profile: GroupProfilePatch {
                name: Some("new".into()),
                description: None,
            },
        },
        message,
    )
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_profile(
    pool: &PgPool,
    reads: &privchat_logic::channel::entities::Reads<'_>,
    plan: bool,
) -> Result<()> {
    use privchat_logic::channel::profile::Outcome;
    let group = 100 + (Uuid::new_v4().as_u128() % 1_000_000_000_000) as u64;
    let owner = group + 1;
    let member = group + 2;
    sqlx::query("INSERT INTO privchat_users(user_id,username,qr_key) VALUES (1,'profile-system','profile-system') ON CONFLICT(user_id) DO NOTHING").execute(pool).await?;
    for id in [owner, member] {
        sqlx::query("INSERT INTO privchat_users(user_id,username,qr_key) VALUES($1,$2,$2)")
            .bind(id as i64)
            .bind(format!("p{id}"))
            .execute(pool)
            .await?;
    }
    sqlx::query(
        "INSERT INTO privchat_groups(group_id,name,owner_id,qr_key) VALUES($1,'old',$2,$3)",
    )
    .bind(group as i64)
    .bind(owner as i64)
    .bind(format!("p{group}"))
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,group_id) VALUES($1,1,$1)")
        .bind(group as i64)
        .execute(pool)
        .await?;
    for (id, role) in [(owner, 0i16), (member, 2)] {
        sqlx::query("INSERT INTO privchat_group_members(group_id,user_id,role) VALUES($1,$2,$3)")
            .bind(group as i64)
            .bind(id as i64)
            .bind(role)
            .execute(pool)
            .await?;
    }
    if reads.remote().is_some() {
        assert_eq!(
            reads.group_profile_recipients(group).await?,
            vec![owner, member]
        );
    }
    let change = |actor| profile_patch(group, actor, group + 3);
    assert!(matches!(
        reads.group_profile(change(member)?, plan).await?,
        Outcome::Forbidden
    ));
    let Outcome::Updated(result, true, true, image) =
        reads.group_profile(change(owner)?, plan).await?
    else {
        anyhow::bail!("missing rename")
    };
    assert_eq!(result.name, "new");
    let state = || {
        sqlx::query_as::<_,(String,i64,i64)>("SELECT name,(SELECT count(*) FROM privchat_messages WHERE channel_id=$1),(SELECT count(*) FROM privchat_commit_log WHERE channel_id=$1) FROM privchat_groups WHERE group_id=$1").bind(group as i64).fetch_one(pool)
    };
    assert_eq!(image.is_some(), plan);
    if let Some(image) = image {
        assert_eq!(state().await?, ("old".into(), 0, 0));
        let mut tx = pool.begin().await?;
        image.persist(&mut tx).await?;
        tx.commit().await?;
    }
    assert!(matches!(
        reads.group_profile(change(owner)?, plan).await?,
        Outcome::Updated(_, false, false, None)
    ));
    assert_eq!(state().await?, ("new".into(), 1, 1));
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_approval_changes(
    pool: &PgPool,
    reads: &privchat_logic::channel::entities::Reads<'_>,
    owner: u64,
    member: u64,
    mut row: privchat_logic::application::JoinRequest,
) -> Result<()> {
    use privchat_logic::approval::{
        write::{Command as C, Reply as R},
        Answer, Read,
    };
    let group = row.group_id;
    let user = row.user_id;
    let authority = channel_access(reads, false)?;
    let reads = authority.request(Uuid::new_v4())?;
    let lookup = |q: Read| reads.approval(q);
    assert!(matches!(
        lookup(Read::Moderated(group, member, None)).await?,
        Answer::Allowed(false)
    ));
    let Answer::Page(pending, false) = lookup(Read::Moderated(group, owner, None)).await? else {
        anyhow::bail!("missing list")
    };
    assert_eq!(pending.len(), 1);
    let key = pending[0].request_id.clone();
    let reject = |handler| C::Reject {
        request: key.clone(),
        handler,
        reason: Some("not now".into()),
    };
    assert!(reads.change_approval(reject(member)).await.is_err());
    assert!(matches!(
        reads.change_approval(reject(owner)).await?,
        R::Changed
    ));
    assert!(matches!(
        reads.change_approval(reject(owner)).await?,
        R::Unchanged
    ));
    assert!(
        matches!(lookup(Read::One(key.clone())).await?,Answer::Row(Some(r)) if r.reject_reason.as_deref()==Some("not now"))
    );
    row.request_id = Uuid::new_v4().to_string();
    let expired = row.request_id.clone();
    assert!(
        matches!(reads.change_approval(C::Create(row.clone())).await?,R::Pending(r) if r.request_id==expired)
    );
    assert!(matches!(
        reads.change_approval(C::Expire(expired.clone())).await?,
        R::Unchanged
    ));
    sqlx::query("UPDATE privchat_group_join_requests SET expires_at=now()-interval '1 second' WHERE request_id=$1").bind(&expired).execute(pool).await?;
    assert!(matches!(
        reads
            .change_approval(C::Approve {
                request: expired.clone(),
                group,
                user,
                handler: owner
            })
            .await?,
        R::Unchanged
    ));
    assert!(matches!(
        reads.change_approval(C::Expire(expired)).await?,
        R::Changed
    ));
    row.request_id = Uuid::new_v4().to_string();
    let key = row.request_id.clone();
    assert!(
        matches!(reads.change_approval(C::Create(row.clone())).await?,R::Pending(r) if r.request_id==key)
    );
    row.request_id = Uuid::new_v4().to_string();
    assert!(
        matches!(reads.change_approval(C::Create(row)).await?,R::Pending(r) if r.request_id==key)
    );
    let approve = |user, handler| C::Approve {
        request: key.clone(),
        group,
        user,
        handler,
    };
    assert!(matches!(
        reads.change_approval(approve(member, owner)).await?,
        R::Unchanged
    ));
    assert!(reads.change_approval(approve(user, member)).await.is_err());
    sqlx::query("UPDATE privchat_groups SET max_members=3 WHERE group_id=$1")
        .bind(group as i64)
        .execute(pool)
        .await?;
    assert!(reads.change_approval(approve(user, owner)).await.is_err());
    sqlx::query("UPDATE privchat_groups SET max_members=500 WHERE group_id=$1")
        .bind(group as i64)
        .execute(pool)
        .await?;
    // Force the last insert in the membership transaction to fail.
    let constraint = format!("fail_user_{user}");
    sqlx::query(&format!("ALTER TABLE privchat_user_channels ADD CONSTRAINT {constraint} CHECK (user_id <> {user}) NOT VALID")).execute(pool).await?;
    let failed = reads.change_approval(approve(user, owner)).await;
    sqlx::query(&format!(
        "ALTER TABLE privchat_user_channels DROP CONSTRAINT {constraint}"
    ))
    .execute(pool)
    .await?;
    assert!(failed.is_err());
    assert!(
        matches!(lookup(Read::Moderated(group,owner,None)).await?,Answer::Page(rows,false) if rows.len()==1)
    );
    let count = || {
        sqlx::query_scalar::<_,i64>("SELECT count(*) FROM privchat_group_members WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL").bind(group as i64).bind(user as i64).fetch_one(pool)
    };
    assert_eq!(count().await?, 0);
    let (a, b) = tokio::join!(
        reads.change_approval(approve(user, owner)),
        reads.change_approval(approve(user, owner))
    );
    assert!(matches!(
        (a?, b?),
        (R::Changed, R::Unchanged) | (R::Unchanged, R::Changed)
    ));
    assert_eq!(count().await?, 1);
    assert!(
        matches!(lookup(Read::Moderated(group,owner,None)).await?,Answer::Page(rows,false) if rows.is_empty())
    );
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_pins(pool: &PgPool, reads: &privchat_logic::channel::entities::Reads<'_>, group: i64) -> Result<()> {
    use privchat_logic::channel::{entities::Reads, pin::{Reply as R, Request}};
    let local = Reads::Embedded(pool);
    let owner = group + 1;
    let member = group + 2;
    let admin = group + 3;
    let pin = Request { actor: owner, group, channel: group, message: group, action: 1 };
    let list = Request { actor: member, channel: 0, message: 0, action: 0, ..pin };
    let remove = Request { action: 2, ..pin };
    sqlx::query("INSERT INTO privchat_group_members(group_id,user_id,role) VALUES ($1,$2,1)")
        .bind(group).bind(admin).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_messages(message_id,channel_id,sender_id,pts,message_type,content) VALUES ($1,$1,$2,1,1,'pin')")
        .bind(group).bind(member).execute(pool).await?;
    assert!(reads.pin(pin, true).await.is_err());
    assert_eq!(reads.pin(Request { actor: group+4, ..list }, false).await?, R::Forbidden);
    assert_eq!(reads.pin(Request { actor: member, ..pin }, false).await?, R::Forbidden);
    assert_eq!(reads.pin(Request { channel: group+1, ..pin }, false).await?, R::Invalid);
    assert_eq!(reads.pin(Request { message: group+1, ..pin }, false).await?, R::Missing);
    let R::Pinned(by, at) = reads.pin(pin, false).await? else { anyhow::bail!("pin failed") };
    assert_eq!(by, owner);
    assert_eq!(reads.pin(Request { actor: admin, ..pin }, false).await?, R::Pinned(by, at));
    assert_eq!(reads.pin(Request { actor: admin, ..remove }, false).await?, R::Forbidden);
    assert_eq!(reads.pin(list, false).await?, R::List(vec![(group, group, owner, at)]));
    assert_eq!(local.pin(list, false).await?, reads.pin(list, false).await?);
    sqlx::query("UPDATE privchat_messages SET revoked=true WHERE message_id=$1").bind(group).execute(pool).await?;
    assert_eq!(reads.pin(pin, false).await?, R::Revoked);
    assert_eq!(reads.pin(remove, false).await?, R::Removed);
    assert_eq!(local.pin(remove, false).await?, R::Removed);
    assert_eq!(reads.pin(list, false).await?, R::List(vec![]));
    sqlx::query("DELETE FROM privchat_group_members WHERE group_id=$1 AND user_id=$2")
        .bind(group).bind(admin).execute(pool).await?;
    sqlx::query("DELETE FROM privchat_messages WHERE message_id=$1").bind(group).execute(pool).await?;
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
fn channel_access(reads: &privchat_logic::channel::entities::Reads<'_>, regional: bool)
    -> Result<privchat_logic::channel::access::Access> {
    privchat_logic::channel::access::Access::bind(
        reads.remote().map(|r| r.view.clone()), regional, || match reads {
            privchat_logic::channel::entities::Reads::Embedded(pool) => (*pool).clone(),
            _ => panic!("remote channel requested a pool"),
        },
    )
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_room_authority(
    reads: &privchat_logic::channel::entities::Reads<'_>,
    channel: i64,
    regional: bool,
) -> Result<()> {
    let authority = channel_access(reads, regional)?;
    let reads = authority.request(Uuid::new_v4())?;
    assert!(!reads.room_policy(channel).await?);
    reads.register_room(channel, true, 100).await?;
    reads.register_room(channel, false, 101).await?;
    assert!(reads.room_policy(channel).await?);
    assert_eq!(reads.revoke_room(channel, 7, "a", 2000).await?, 2000);
    assert_eq!(reads.revoke_room(channel, 7, "a", 1500).await?, 2000);
    let mut pairs = vec![(7, "b".to_string()); 257];
    pairs[0] = (7, "a".into());
    pairs[255] = (8, "a".into());
    pairs[256] = (7, "a".into());
    let times = reads.room_cutoffs(channel, &pairs).await?;
    assert_eq!(times[0], Some(2000));
    assert!(times[1..256].iter().all(Option::is_none));
    assert_eq!(times[256], Some(2000));
    reads.revoke_room(channel, 7, "", 1800).await?;
    let times = reads.room_cutoffs(channel, &pairs).await?;
    assert_eq!(times[0], Some(2000));
    assert!(times[1..255].iter().all(|t| *t == Some(1800)));
    assert_eq!(times[255], None);
    assert_eq!(times[256], Some(2000));
    assert!(reads.revoke_room(channel, 7, "bad", -1).await.is_err());
    Ok(())
}

async fn check_assistant(
    pool: &PgPool,
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    regional: bool,
) -> Result<()> {
    use privchat_logic::relationship::command::{remote, Action, Command, Outcome};
    let owner = 77100001;
    let assistant = owner + 1;
    for (id, kind) in [(owner, 0i16), (assistant, 3), (owner + 2, 0)] {
        sqlx::query("INSERT INTO privchat_users(user_id,user_type,status,username,qr_key) VALUES($1,$2,0,$3,$4)")
            .bind(id as i64).bind(kind).bind(format!("assistant_{id}")).bind(format!("qr_{id}"))
            .execute(pool).await?;
    }
    let cmd = Command::new(owner, assistant, Action::ProvisionAssistant)?;
    let (outcome, image) = remote(link, &cmd, regional).await?;
    let Outcome::Provisioned(channel, true) = outcome else {
        anyhow::bail!("expected new assistant channel");
    };
    let lookup = || privchat_logic::identity::system_sender::owner_channel(pool, owner, assistant);
    if regional {
        assert_eq!(lookup().await?, None);
        let mut tx = pool.begin().await?;
        privchat_logic::relationship::persist(&image.unwrap(), &mut tx).await?;
        tx.commit().await?;
    } else {
        assert!(image.is_none());
    }
    assert_eq!(lookup().await?, Some(channel as u64));
    sqlx::query("UPDATE privchat_user_channels SET is_hidden=true WHERE channel_id=$1 AND user_id=$2")
        .bind(channel).bind(owner as i64).execute(pool).await?;
    let (retry, image) = remote(link, &cmd, regional).await?;
    assert!(retry == Outcome::Provisioned(channel, false) && image.is_none());
    let hidden: bool = sqlx::query_scalar("SELECT is_hidden FROM privchat_user_channels WHERE channel_id=$1 AND user_id=$2")
        .bind(channel).bind(owner as i64).fetch_one(pool).await?;
    assert!(hidden);
    let other = Command::new(owner + 2, assistant, Action::ProvisionAssistant)?;
    let (denied, image) = remote(link, &other, regional).await?;
    assert!(denied == Outcome::AssistantDenied && image.is_none());
    Box::pin(check_admin_friends(pool, link, regional, owner, assistant)).await
}

async fn check_admin_friends(
    pool: &PgPool,
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    regional: bool,
    owner: u64,
    assistant: u64,
) -> Result<()> {
    use privchat_logic::relationship::{command::{remote, Action, Command, Outcome}, read::{self, Read, Rows}};
    let peer = owner + 2;
    sqlx::query("INSERT INTO privchat_friendships(user_id,friend_id,status,source,alias) VALUES($1,$2,2,'qr','saved')")
        .bind(owner as i64).bind(peer as i64).execute(pool).await?;
    let cmd = Command::new(peer, owner, Action::AdminBefriend)?;
    let (result, image) = remote(link, &cmd, regional).await?;
    assert!(result == Outcome::Changed(true));
    if regional {
        let mut tx = pool.begin().await?;
        privchat_logic::relationship::persist(&image.unwrap(), &mut tx).await?;
        tx.commit().await?;
    } else {
        assert!(image.is_none());
    }
    let retry = Command::new(owner, peer, Action::AdminBefriend)?;
    let (result, image) = remote(link, &retry, regional).await?;
    assert!(result == Outcome::Changed(false) && image.is_none());
    let Rows::Friendship(Some(row)) = read::remote(link, owner as i64, Read::Friendship(peer as i64), regional).await? else {
        anyhow::bail!("missing restored friendship");
    };
    assert_eq!((row.2, row.3.as_deref(), row.5.as_deref()), (1, Some("qr"), Some("saved")));
    let Rows::DirectPeers(ids) = read::remote(link, owner as i64, Read::DirectPeers, regional).await? else {
        anyhow::bail!("missing Direct peers");
    };
    assert_eq!(ids, vec![assistant as i64]);
    for page in [1, u32::MAX] {
        let Rows::DirectPage(rows, total) = read::remote(link, 0, Read::DirectPage(page, 1), regional).await? else {
            anyhow::bail!("missing Direct page");
        };
        assert!(total > 0);
        assert_eq!(rows.len(), usize::from(page == 1));
    }
    Ok(())
}

async fn check_catalog(
    pool: &PgPool,
    reads: &privchat_logic::channel::entities::Reads<'_>, group: i64, regional: bool,
) -> Result<()> {
    use privchat_logic::channel::{catalog::{Query::*,Reply},entities::Reads};
    let local = Reads::Embedded(pool);
    let direct = privchat_logic::channel::lookup_direct(pool, 77100001, 77100002).await?.unwrap();
    let member: i64 = sqlx::query_scalar("SELECT user_id FROM privchat_group_members WHERE group_id=$1 AND left_at IS NULL ORDER BY user_id LIMIT 1")
        .bind(group).fetch_one(pool).await?;
    for q in [Groups(1,100), Group(group), Channel(group), Channel(direct), Channels(1,10,None,None),
        Channels(1,10,Some(0),Some(77100001)), Members(group,1,200), Participants(group,1,100),
        Participants(direct,1,100), UserGroups(member), Stats, Groups(u32::MAX,100), Group(i64::MAX)] {
        let remote = reads.catalog(q,regional).await?;
        assert_eq!(remote,local.catalog(q,regional).await?,"{q:?}");
        match (q,remote) {
            (Participants(id,..),Reply::Members(rows,n)) if id==direct => {
                assert_eq!(n,2);
                assert_eq!(rows.iter().map(|r|r.user_id).collect::<Vec<_>>(),[77100001,77100002]);
            }
            (Members(..)|Participants(..),Reply::Members(_,n))=>assert!(n>0),
            (Group(id),Reply::Channels(_,n))=>assert_eq!(n,u32::from(id==group)),
            (Channels(_,_,_,Some(_)),Reply::Channels(rows,n))=>{assert_eq!(n,1);assert_eq!(rows[0].channel_id,direct);}
            (UserGroups(_),Reply::UserGroups(rows))=>assert!(rows.iter().any(|r|r.group_id==group)),
            _=>{}
        }
    }
    // An imported channel can have a different ID from its group.
    let gid = 77100100i64;
    let cid = gid + 1;
    sqlx::query("INSERT INTO privchat_groups(group_id,name,owner_id,qr_key) VALUES($1,'catalog',77100001,'catalog_fixture')")
        .bind(gid).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,group_id) VALUES($1,1,$2)")
        .bind(cid).bind(gid).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_group_members(group_id,user_id,role,joined_at,left_at)
        VALUES($1,77100001,0,10,NULL),($1,77100003,2,10,20)")
        .bind(gid).execute(pool).await?;
    for q in [Participants(cid,1,100), Members(gid,1,100)] {
        let Reply::Members(rows,1) = reads.catalog(q,regional).await? else {
            anyhow::bail!("expected only the active owner");
        };
        assert_eq!(rows[0].user_id,77100001);
    }
    let Reply::UserGroups(groups) = reads.catalog(UserGroups(77100003),regional).await? else {
        anyhow::bail!("expected user group list");
    };
    assert!(!groups.iter().any(|r|r.group_id==gid));
    for q in [Groups(0,1),Members(group,1,201),Channel(-1),Channels(1,10,None,Some(0))] {
        assert!(reads.catalog(q,regional).await.is_err());
    }
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
#[tokio::test]
#[ignore = "requires isolated migrated PostgreSQL with message_writer grants"]
async fn restricted_membership_writer() -> Result<()> {
    let pool = PgPool::connect(&std::env::var("PRIVCHAT_TEST_DIRECTORY_URL")?).await?;
    let writer = PgPool::connect(&std::env::var("PRIVCHAT_TEST_QR_WRITER_URL")?).await?;
    let reads = privchat_logic::channel::entities::Reads::Embedded(&writer);
    for id in [77100001i64,77100003] {
        sqlx::query("INSERT INTO privchat_users(user_id,username,qr_key) VALUES($1,$2,$2)")
            .bind(id).bind(format!("scope_{id}")).execute(&pool).await?;
    }
    check_membership_writer(&pool, &reads).await
}

async fn check_membership_writer(pool:&PgPool, reads: &privchat_logic::channel::entities::Reads<'_>) -> Result<()> {
    use privchat_logic::membership::admin::{Action::*, Outcome::*};
    Box::pin(check_account_creation(pool,reads,false)).await?;
    Box::pin(check_admin_account(pool,reads,false)).await?;
    Box::pin(check_account_reads(pool,reads)).await?;
    Box::pin(check_own_profile(pool,reads,false)).await?;
    Box::pin(check_bot(pool,reads,false)).await?;
    Box::pin(check_privacy_writer(pool,reads)).await?;
    let (g, owner, peer) = (77100110i64, 77100001i64, 77100003i64);
    sqlx::query("INSERT INTO privchat_groups(group_id,name,owner_id,qr_key) VALUES($1,'members',$2,'members_fixture')")
        .bind(g).bind(owner).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,group_id) VALUES($1,1,$1)")
        .bind(g).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_group_members(group_id,user_id,role) VALUES($1,$2,0)")
        .bind(g).bind(owner).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_channel_participants(channel_id,user_id,role) VALUES($1,$2,0)")
        .bind(g).bind(owner).execute(pool).await?;
    let write = |user, action| reads.standalone_member(g,user,action);
    assert_eq!(write(peer, Invite {admin:false, inviter:peer}).await?, Denied);
    assert_eq!(write(peer, Invite {admin:true, inviter:owner}).await?, Applied);
    let deadline=chrono::Utc::now().timestamp_millis()+600_000;
    let mute = |operator, until| Moderate {operator,until};
    let current = || sqlx::query_scalar::<_,Option<i64>>("SELECT mute_until FROM privchat_group_members
        WHERE group_id=$1 AND user_id=$2").bind(g).bind(peer).fetch_one(pool);
    assert_eq!(write(owner,mute(peer,Some(deadline))).await?,Denied);
    assert_eq!(write(peer,mute(peer,Some(deadline))).await?,Denied);
    assert_eq!(write(peer,mute(owner,Some(deadline))).await?,Applied);
    assert_eq!(write(peer,Expire(deadline)).await?,Missing);
    assert_eq!(current().await?,Some(deadline));
    let expired=deadline-610_000;
    let seed = || sqlx::query("UPDATE privchat_group_members SET mute_until=$3 WHERE group_id=$1 AND user_id=$2")
        .bind(g).bind(peer).bind(expired).execute(pool);
    seed().await?;
    assert_eq!(write(peer,mute(owner,Some(deadline))).await?,Applied);
    assert_eq!(write(peer,Expire(expired)).await?,Missing);
    assert_eq!(current().await?,Some(deadline));
    assert_eq!(write(peer,mute(owner,None)).await?,Applied);
    assert_eq!(current().await?,None);
    seed().await?;
    assert_eq!(write(peer,Expire(expired)).await?,Applied);
    assert_eq!(write(peer,Expire(expired)).await?,Missing);
    assert_eq!(current().await?,None);
    assert_eq!(write(peer, Kick(77100002)).await?, Denied);
    assert_eq!(write(peer, Kick(owner)).await?, Applied);
    assert_eq!(write(peer, Invite {admin:false, inviter:owner}).await?, Applied);
    assert_eq!(write(peer, Invite {admin:true, inviter:peer}).await?, Denied);
    assert_eq!(write(peer, Add).await?, Duplicate);
    assert_eq!(write(owner, Remove).await?, Invalid);
    assert_eq!(write(peer, Role {admin:true, operator:Some(peer)}).await?, Denied);
    assert_eq!(write(peer, Role {admin:true, operator:Some(owner)}).await?, Applied);
    let roles = || sqlx::query_as::<_, (i16,i16)>("SELECT m.role,p.role FROM privchat_group_members m
        JOIN privchat_channel_participants p ON p.channel_id=m.group_id AND p.user_id=m.user_id
        WHERE m.group_id=$1 AND m.user_id=$2").bind(g).bind(peer).fetch_one(pool);
    assert_eq!(roles().await?, (1,1));
    assert_eq!(write(peer, Remove).await?, Applied);
    assert_eq!(write(peer, Remove).await?, Missing);
    assert_eq!(write(peer, Add).await?, Applied);
    assert_eq!(roles().await?, (2,2));
    assert_eq!(write(peer, Transfer(owner)).await?, Applied);
    assert_eq!(roles().await?, (0,0));
    assert_eq!(write(owner, Role {admin:true,operator:Some(owner)}).await?, Denied);
    let state:(i64,i32)=sqlx::query_as("SELECT owner_id,member_count FROM privchat_groups WHERE group_id=$1")
        .bind(g).fetch_one(pool).await?;
    assert_eq!(state,(peer,2));
    assert_eq!(write(0,Dissolve).await?, Applied);
    assert_eq!(write(0,Dissolve).await?, Missing);
    Box::pin(check_create_group(pool,reads)).await?;
    Ok(())
}

async fn check_create_group(pool:&PgPool, reads:&privchat_logic::channel::entities::Reads<'_>)->Result<()> {
    use privchat_logic::channel::{GroupIntent,InitialGroup};
    let intent=GroupIntent::new(InitialGroup {
        owner:77100001, member_ids:&[77100003,77100001,77100003],capacity:2,
        name:Some("atomic-group"),description:Some("test"),
    },"atomicGroup00001".into())?;
    let create=|| async {
        match reads.remote() {
            Some(link)=>intent.commit_remote(link).await,
            None=>intent.commit(pool).await,
        }
    };
    // Fail the last projection. An attempt must not leak the group or its roster.
    sqlx::query("ALTER TABLE privchat_channel_membership_interval ADD CONSTRAINT reject_initial
        CHECK (user_id<>77100003) NOT VALID").execute(pool).await?;
    assert!(create().await.is_err());
    sqlx::query("ALTER TABLE privchat_channel_membership_interval DROP CONSTRAINT reject_initial").execute(pool).await?;
    let leaked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_groups WHERE qr_key='atomicGroup00001')")
        .fetch_one(pool).await?;
    assert!(!leaked);
    let group=create().await?;
    assert_eq!(group.members,[77100001,77100003]);
    let counts:(i32,i64,i64,i64,i64,i64)=sqlx::query_as("SELECT g.member_count,c.membership_version,
        (SELECT count(*) FROM privchat_group_members WHERE group_id=$1 AND left_at IS NULL),
        (SELECT count(*) FROM privchat_channel_participants WHERE channel_id=$1 AND left_at IS NULL),
        (SELECT count(*) FROM privchat_user_channels WHERE channel_id=$1),
        (SELECT count(*) FROM privchat_channel_membership_interval WHERE channel_id=$1 AND joined_pts=0 AND left_pts IS NULL)
        FROM privchat_groups g JOIN privchat_channels c USING(group_id) WHERE g.group_id=$1 AND c.channel_id=$1")
        .bind(group.channel).fetch_one(pool).await?;
    assert_eq!(counts,(2,2,2,2,2,2));
    Box::pin(check_revoke(pool,reads,group.channel)).await?;
    Ok(())
}

async fn check_revoke(
    pool: &PgPool,
    reads: &privchat_logic::channel::entities::Reads<'_>,
    channel: i64,
) -> Result<()> {
    use privchat_logic::message_commit::revoke::{Refusal::*, Request};
    let (owner, peer) = (77100001u64, 77100003u64);
    let target = 77333101u64;
    sqlx::query("INSERT INTO privchat_messages(message_id,channel_id,sender_id,pts,message_type,content,created_at)
        VALUES ($1,$2,$3,1,1,'revoke test',now_millis()-120000),($1+1,$2,$4,2,1,'other',now_millis())")
        .bind(target as i64).bind(channel).bind(peer as i64).bind(owner as i64).execute(pool).await?;
    sqlx::query(
        "INSERT INTO privchat_channel_pts(channel_id,current_pts,created_at,updated_at)
        VALUES($1,2,now_millis(),now_millis()) ON CONFLICT(channel_id) DO UPDATE SET current_pts=2",
    )
    .bind(channel)
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE privchat_user_channels SET unread_count=1 WHERE channel_id=$1 AND user_id=$2",
    )
    .bind(channel)
    .bind(owner as i64)
    .execute(pool)
    .await?;
    let client = |user, limit| Request::client(target, channel as u64, user, target + 2, limit);
    assert!(matches!(
        reads.revoke(client(peer, 1), false).await?,
        Err(Expired)
    ));
    assert!(matches!(
        reads.revoke(client(77100002, 0), false).await?,
        Err(Denied)
    ));
    let other = Request::client(target + 1, channel as u64, peer, target + 3, 0);
    assert!(matches!(reads.revoke(other, false).await?, Err(Denied)));
    assert!(reads
        .revoke(Request::client(target, 0, peer, target + 2, 0), false)
        .await
        .is_err());
    if reads.remote().is_some() {
        assert!(reads.revoke(client(owner, 1), true).await.is_err());
    }
    let change = |role: i16, left: Option<i64>| {
        sqlx::query(
            "UPDATE privchat_group_members SET role=$3,left_at=$4 WHERE group_id=$1 AND user_id=$2",
        )
        .bind(channel)
        .bind(peer as i64)
        .bind(role)
        .bind(left)
        .execute(pool)
    };
    change(1, None).await?;
    let mut downgrade = pool.begin().await?;
    sqlx::query("SELECT channel_id FROM privchat_channels WHERE channel_id=$1 FOR UPDATE")
        .bind(channel)
        .fetch_one(&mut *downgrade)
        .await?;
    sqlx::query("UPDATE privchat_group_members SET role=2 WHERE group_id=$1 AND user_id=$2")
        .bind(channel)
        .bind(peer as i64)
        .execute(&mut *downgrade)
        .await?;
    let pending = reads.revoke(other, false);
    tokio::pin!(pending);
    tokio::select! {
        _ = &mut pending => panic!("revoke completed before demotion committed"),
        _ = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
    }
    downgrade.commit().await?;
    assert!(matches!(pending.await?, Err(Denied)));
    change(2, Some(1)).await?;
    assert!(matches!(
        reads.revoke(client(peer, 0), false).await?,
        Err(Denied)
    ));
    change(2, None).await?;
    let check = || {
        sqlx::query_as::<_, (bool, i64, i32, i64)>(
            "SELECT m.revoked,p.current_pts,u.unread_count,
        (SELECT count(*) FROM privchat_message_dispatch_outbox o WHERE o.channel_id=m.channel_id)
        FROM privchat_messages m JOIN privchat_channel_pts p USING(channel_id)
        JOIN privchat_user_channels u USING(channel_id) WHERE m.message_id=$1 AND u.user_id=$2",
        )
        .bind(target as i64)
        .bind(owner as i64)
        .fetch_one(pool)
    };
    sqlx::query("ALTER TABLE privchat_message_dispatch_outbox ADD CONSTRAINT reject_revoke CHECK(event_kind<>2) NOT VALID")
        .execute(pool).await?;
    assert!(reads.revoke(client(owner, 1), false).await.is_err());
    sqlx::query("ALTER TABLE privchat_message_dispatch_outbox DROP CONSTRAINT reject_revoke")
        .execute(pool)
        .await?;
    assert_eq!(check().await?, (false, 2, 1, 0));
    let accepted = reads.revoke(client(owner, 1), false).await?.unwrap();
    assert_eq!(
        (accepted.channel, accepted.kind, accepted.pts),
        (channel as u64, 2, 3)
    );
    assert!(accepted.image.is_none());
    assert!(matches!(
        reads.revoke(client(owner, 1), false).await?,
        Err(Already)
    ));
    assert_eq!(check().await?, (true, 3, 0, 1));
    {
        use privchat_logic::message_commit::reaction::{Request,Action,Outcome};
        let q=|actor,message,action|Request{target:target+1,actor,message,action};
        let set=||q(peer,target+4,Action::Set("👍".into()));
        assert!(matches!(reads.reaction(q(77100002,0,Action::Read),false).await?,Outcome::Denied));
        assert!(matches!(reads.reaction(Request{target,..set()},false).await?,Outcome::Denied));
        sqlx::query("ALTER TABLE privchat_message_dispatch_outbox ADD CONSTRAINT reject_reaction CHECK(event_kind<>3) NOT VALID").execute(pool).await?;
        assert!(reads.reaction(set(),false).await.is_err());
        sqlx::query("ALTER TABLE privchat_message_dispatch_outbox DROP CONSTRAINT reject_reaction").execute(pool).await?;
        assert_eq!(check().await?,(true,3,0,1));
        let stats=||reads.reaction(q(owner,0,Action::Read),false);
        assert!(matches!(stats().await?,Outcome::Stats(s) if s.total_count==0));
        assert!(matches!(reads.reaction(set(),false).await?,Outcome::Changed(_,None)));
        assert!(matches!(reads.reaction(set(),false).await?,Outcome::Unchanged));
        assert!(matches!(reads.reaction(q(peer,target+5,Action::Set("❤️".into())),false).await?,Outcome::Changed(_,None)));
        assert!(matches!(stats().await?,Outcome::Stats(s) if s.total_count==1 && s.reactions["❤️"]==vec![peer]));
        let remove=||reads.reaction(q(peer,target+6,Action::Remove),false);
        assert!(matches!(remove().await?,Outcome::Changed(_,None)));
        assert!(matches!(remove().await?,Outcome::Unchanged));
        assert!(matches!(stats().await?,Outcome::Stats(s) if s.total_count==0));
        assert_eq!(check().await?,(true,6,0,4));
    }
    assert_eq!(
        reads
            .revoke(Request::admin(target + 1, owner, target + 3), false)
            .await?
            .unwrap()
            .pts,
        7
    );
    Ok(())
}

async fn check_privacy_writer(
    pool: &PgPool,
    reads: &privchat_logic::channel::entities::Reads<'_>,
) -> Result<()> {
    use privchat_logic::privacy::{self, PrivacySettingsUpdate};
    let user = 77100555u64;
    sqlx::query("INSERT INTO privchat_users(user_id,username,qr_key,privacy_settings) VALUES($1,'privacy_fixture','privacy_fixture',jsonb_build_object('future',42))")
        .bind(user as i64).execute(pool).await?;
    let one = PrivacySettingsUpdate {
        allow_search_by_username: Some(false),
        ..Default::default()
    };
    let two = PrivacySettingsUpdate {
        allow_search_by_phone: Some(false),
        ..Default::default()
    };
    if let Some(link) = reads.remote() {
        assert!(link.platform_search(None).await?);
        reads.set_platform_username_searchable(false).await?;
        assert!(!reads.platform_username_searchable().await?);
        assert!(reads.search(77100001, "privacy_fixture").await?.is_none());
        assert!(link.platform_search(Some(true)).await?);
        assert!(reads.search(77100001, "privacy_fixture").await?.is_some());
        sqlx::query("UPDATE privchat_platform_settings SET value='null'::jsonb WHERE key='privacy.username_searchable'").execute(pool).await?;
        assert!(reads.platform_username_searchable().await.is_err());
        assert!(reads.search(77100001, "privacy_fixture").await?.is_none());
        assert!(link.platform_search(Some(true)).await?);
        assert!(privacy::plan::remote(link, user, &one).await.is_err());
        assert!(privacy::plan::standalone(link, i64::MAX as u64, &one)
            .await?
            .is_none());
        let (a, b) = tokio::try_join!(
            reads.write_privacy(user, one),
            reads.write_privacy(user, two)
        )?;
        assert!(!a.unwrap().allow_search_by_username && !b.unwrap().allow_search_by_phone);
        let saved = reads.privacy_settings(user).await?;
        assert!(!saved.allow_search_by_username && !saved.allow_search_by_phone);
        assert!(reads.search(77100001, "privacy_fixture").await?.is_none());
    } else {
        privacy::set_username_searchable(pool, false).await?;
        assert_eq!(privacy::username_searchable(pool).await?, Some(false));
        privacy::set_username_searchable(pool, true).await?;
        let mut tx = pool.begin().await?;
        assert!(
            !privacy::patch(&mut tx, user, one)
                .await?
                .unwrap()
                .allow_search_by_username
        );
        assert!(
            !privacy::patch(&mut tx, user, two)
                .await?
                .unwrap()
                .allow_search_by_phone
        );
        tx.commit().await?;
    }
    let unknown: i32 = sqlx::query_scalar(
        "SELECT (privacy_settings->>'future')::int FROM privchat_users WHERE user_id=$1",
    )
    .bind(user as i64)
    .fetch_one(pool)
    .await?;
    assert_eq!(unknown, 42);
    Ok(())
}

async fn check_bot(
    pool: &PgPool,
    reads: &privchat_logic::channel::entities::Reads<'_>,
    regional: bool,
) -> Result<()> {
    use privchat_internal::channel_record::BotDirect;
    use privchat_logic::{
        channel::bot::{Outcome, Request},
        image::Image,
    };
    let q = Request {
        user: 77100661,
        bot: 77100662,
        follow: true,
    };
    let off = Request { follow: false, ..q };
    for (id, kind) in [(q.user, 0i16), (q.bot, 2)] {
        sqlx::query("INSERT INTO privchat_users(user_id,user_type,status,username,qr_key) VALUES($1,$2,0,$3,$3)")
            .bind(id).bind(kind).bind(format!("bot_{id}")).execute(pool).await?;
    }
    let run = |q| reads.bot_follow(q, regional);
    assert!(matches!(run(off).await?, Outcome::NotFollowing));
    assert!(matches!(
        run(Request { bot: 77100663, ..q }).await?,
        Outcome::Missing
    ));
    assert!(matches!(
        run(Request {
            user: q.bot,
            bot: q.user,
            ..q
        })
        .await?,
        Outcome::NotBot
    ));
    assert!(run(Request { user: q.bot, ..q }).await.is_err());
    if reads.remote().is_some() {
        assert!(reads.bot_follow(q, !regional).await.is_err());
    }
    let count = || {
        sqlx::query_scalar::<_,i64>("SELECT count(*) FROM privchat_channels WHERE direct_user1_id=$1 AND direct_user2_id=$2")
        .bind(q.user).bind(q.bot).fetch_one(pool)
    };
    sqlx::query("ALTER TABLE privchat_bot_follow ADD CONSTRAINT deny_test_bot CHECK(bot_user_id<>77100662) NOT VALID").execute(pool).await?;
    assert!(run(q).await.is_err());
    sqlx::query("ALTER TABLE privchat_bot_follow DROP CONSTRAINT deny_test_bot")
        .execute(pool)
        .await?;
    assert_eq!(count().await?, 0);
    let first = if regional {
        let Outcome::Apply(first) = run(q).await? else {
            panic!("missing bot plan")
        };
        assert_eq!(count().await?, 0);
        first
    } else {
        let (a, b) = tokio::try_join!(run(q), run(q))?;
        match (a, b) {
            (Outcome::Apply(c), Outcome::Already { channel, .. })
            | (Outcome::Already { channel, .. }, Outcome::Apply(c)) => {
                assert_eq!(c.channel, channel);
                c
            }
            _ => panic!("duplicate bot subscription"),
        }
    };
    assert!(first.changed() && matches!(first.direct, BotDirect::New(_)));
    let project = |change| async move {
        if regional {
            let data = serde_json::to_vec(&Image::BotFollow(Box::new(change)))?;
            let image: Image = serde_json::from_slice(&data)?;
            let mut tx = pool.begin().await?;
            image.persist(&mut tx).await?;
            tx.commit().await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    project(first.clone()).await?;
    assert_eq!(count().await?, 1);
    let channel = first.channel;
    assert!(matches!(run(q).await?,Outcome::Already{channel:c,..} if c==channel));
    sqlx::query(
        "UPDATE privchat_user_channels SET is_pinned=true WHERE channel_id=$1 AND user_id=$2",
    )
    .bind(channel)
    .bind(q.user)
    .execute(pool)
    .await?;
    sqlx::query("DELETE FROM privchat_user_channels WHERE channel_id=$1 AND user_id=$2")
        .bind(channel)
        .bind(q.bot)
        .execute(pool)
        .await?;
    let Outcome::Apply(repair) = run(q).await? else {
        panic!("missing repair")
    };
    assert!(!repair.changed() && matches!(repair.direct, BotDirect::Repair(_)));
    project(repair).await?;
    assert_eq!(
        sqlx::query_as::<_, (i64, bool)>(
            "SELECT count(*),bool_or(is_pinned) FROM privchat_user_channels WHERE channel_id=$1"
        )
        .bind(channel)
        .fetch_one(pool)
        .await?,
        (2, true)
    );
    sqlx::query("UPDATE privchat_users SET status=1 WHERE user_id=$1")
        .bind(q.bot)
        .execute(pool)
        .await?;
    assert!(matches!(run(q).await?, Outcome::Disabled));
    let Outcome::Apply(cancel) = run(off).await? else {
        panic!("missing unfollow")
    };
    assert_eq!(cancel.id, first.id);
    project(cancel.clone()).await?;
    assert!(matches!(run(off).await?, Outcome::NotFollowing));
    if regional {
        assert!(project(cancel).await.is_err());
    }
    sqlx::query("UPDATE privchat_users SET status=0 WHERE user_id=$1")
        .bind(q.bot)
        .execute(pool)
        .await?;
    let Outcome::Apply(revive) = run(q).await? else {
        panic!("missing revive")
    };
    assert!(revive.changed() && revive.id == first.id && revive.channel == channel);
    project(revive).await?;
    assert_eq!(count().await?, 1);
    Ok(())
}

async fn check_own_profile(
    pool: &PgPool,
    reads: &privchat_logic::channel::entities::Reads<'_>,
    regional: bool,
) -> Result<()> {
    use privchat_logic::identity::account::profile::Request;
    let user = 77100777i64;
    sqlx::query("INSERT INTO privchat_users(user_id,username,qr_key,avatar_url,privacy_settings) VALUES($1,'my_profile','my_profile','old',jsonb_build_object('future',42))")
        .bind(user).execute(pool).await?;
    use privchat_logic::identity::account::credential::Verification;
    assert!(matches!(reads.verify_builtin("my_profile", "secret").await?, Verification::External));
    sqlx::query("UPDATE privchat_users SET password_hash=$1,email='Test_Profile@example.org' WHERE user_id=$2")
        .bind(bcrypt::hash("secret", 4)?).bind(user).execute(pool).await?;
    for account in ["MY_PROFILE", "test_profile@example.org"] {
        assert!(matches!(reads.verify_builtin(account, "secret").await?, Verification::Valid(id) if id == user as u64));
        assert!(matches!(reads.verify_builtin(account, "incorrect").await?, Verification::Invalid));
    }
    assert!(matches!(reads.verify_builtin("absent_profile", "secret").await?, Verification::Invalid));
    assert!(reads.verify_builtin("my_profile", &"x".repeat(65536)).await.is_err());
    let name = || Request {
        user,
        display_name: Some("  昵称  ".into()),
        avatar_url: None,
    };
    let avatar = || Request {
        user,
        display_name: None,
        avatar_url: Some("new".into()),
    };
    if reads.remote().is_some() {
        assert!(reads.own_profile(name(), !regional).await.is_err());
    }
    assert!(reads
        .own_profile(
            Request {
                user: i64::MAX,
                ..name()
            },
            regional
        )
        .await?
        .is_none());
    assert!(reads
        .own_profile(
            Request {
                display_name: Some("x".repeat(33)),
                ..name()
            },
            regional
        )
        .await
        .is_err());
    let row = || {
        sqlx::query_as::<_,(Option<String>,String,i64,i32)>("SELECT display_name,avatar_url,sync_version,(privacy_settings->>'future')::int FROM privchat_users WHERE user_id=$1").bind(user).fetch_one(pool)
    };
    let before = row().await?;
    if regional {
        let (profile, delta) = reads.own_profile(name(), true).await?.unwrap();
        assert_eq!(profile.display_name.as_deref(), Some("昵称"));
        assert_eq!(profile.avatar_url.as_deref(), Some("old"));
        assert_eq!(row().await?, before);
        let change = delta.unwrap();
        assert_eq!(change.fields.len(), 3);
        assert!(change.fields.contains_key("display_name"));
        let stale = reads.own_profile(avatar(), true).await?.unwrap().1.unwrap();
        let mut tx = pool.begin().await?;
        change.persist(&mut tx).await?;
        tx.commit().await?;
        let mut tx = pool.begin().await?;
        assert!(stale.persist(&mut tx).await.is_err());
        tx.rollback().await?;
        let next = reads.own_profile(avatar(), true).await?.unwrap().1.unwrap();
        let mut tx = pool.begin().await?;
        next.persist(&mut tx).await?;
        tx.commit().await?;
    } else {
        let (a, b) = tokio::try_join!(
            reads.own_profile(name(), false),
            reads.own_profile(avatar(), false)
        )?;
        assert!(a.unwrap().1.is_none() && b.unwrap().1.is_none());
    }
    let (n, a, v, extra) = row().await?;
    assert_eq!(n.as_deref(), Some("昵称"));
    assert_eq!(a, "new");
    assert!(v > before.2 && extra == 42);
    let (cleared, _) = reads
        .own_profile(
            Request {
                display_name: Some(" ".into()),
                ..name()
            },
            regional,
        )
        .await?
        .unwrap();
    assert!(cleared.display_name.is_none());
    assert_eq!(cleared.avatar_url.as_deref(), Some("new"));
    Ok(())
}

async fn check_account_creation(pool:&PgPool, reads:&privchat_logic::channel::entities::Reads<'_>, regional:bool)->Result<()> {
    use privchat_logic::identity::create::{NewAccount,Outcome};
    let request = |id, name:&str| NewAccount {
        id, username:Some(name.into()), password_hash:None, phone:None,
        email:Some(format!("{name}@example.org")), display_name:Some("测试".into()),
        avatar_url:None,user_type:0,status:0,privacy:r#"{"test":true}"#.into(),
        created:1710000000000,updated:1710000000000,active:None,business:None,
    };
    if reads.remote().is_some() {
        assert!(reads.create_account(request(None,"wrong_mode"), !regional).await.is_err());
    }
    for (fixed,name) in [(None,"auto_login"),(Some(77100778),"explicit_login")] {
        let Outcome::Created(id,delta) = reads.create_account(request(fixed,name),regional).await? else { panic!("creation refused") };
        if let Some(fixed)=fixed {assert_eq!(id,fixed);}
        assert_eq!(delta.is_some(),regional);
        if let Some(change)=delta {
            let mut tx=pool.begin().await?;
            assert!(!sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT FROM privchat_users WHERE user_id=$1)").bind(id).fetch_one(&mut *tx).await?);
            change.persist(&mut tx).await?;
            change.persist(&mut tx).await?;
            tx.commit().await?;
        }
        let qr:String=sqlx::query_scalar("SELECT qr_key FROM privchat_users WHERE user_id=$1 AND username=$2 AND privacy_settings->>'test'='true'")
            .bind(id).bind(name).fetch_one(pool).await?;
        assert!(privchat_logic::channel::user_qr::valid_key(&qr));
        assert!(matches!(reads.create_account(request(None,&name.to_uppercase()),regional).await?,Outcome::Duplicate(_)));
    }
    if !regional {
        let (a,b)=tokio::join!(reads.create_account(request(None,"test_case"),false), reads.create_account(request(None,"Test_Case"),false));
        assert!(matches!((a?,b?), (Outcome::Duplicate(_),Outcome::Created(..)) | (Outcome::Created(..),Outcome::Duplicate(_))));
    }
    Ok(())
}

async fn check_admin_account(pool:&PgPool,reads:&privchat_logic::channel::entities::Reads<'_>,plan:bool)->Result<()>{
    use privchat_logic::identity::account::admin::{Action,Command,Patch,Reply};
    let user=77100778;
    Box::pin(check_push_preferences(pool, reads, plan)).await?;
    if !plan { Box::pin(check_push_devices(pool, reads, false)).await?; }
    let edit=|p|Command{user,action:Action::Edit(p)};
    let status=||edit(Patch{status:Some(2),..Default::default()});
    if reads.remote().is_some(){assert!(reads.administer(status(),!plan).await.is_err());}
    assert!(matches!(reads.administer(Command{user:77100779,action:Action::Touch},plan).await?,(Reply::Missing,None)));
    assert!(matches!(reads.administer(edit(Patch{username:Some("AUTO_LOGIN".into()),..Default::default()}),plan).await?,(Reply::Duplicate(_),None)));
    let name=||edit(Patch{display_name:Some("updated".into()),email:Some("  ".into()),..Default::default()});
    if plan{
        let (_,stale)=reads.administer(name(),true).await?;
        let (Reply::Applied(row),Some(change))=reads.administer(status(),true).await? else{panic!("status preflight")};
        assert_eq!((row.previous_status,row.status),(0,2));
        assert_eq!(change.fields.len(),3);
        assert_eq!(sqlx::query_scalar::<_,i16>("SELECT status FROM privchat_users WHERE user_id=$1").bind(user).fetch_one(pool).await?,0);
        let mut tx=pool.begin().await?;
        change.persist(&mut tx).await?;
        change.persist(&mut tx).await?;
        assert!(stale.unwrap().persist(&mut tx).await.is_err());
        tx.commit().await?;
        let (_,Some(change))=reads.administer(name(),true).await? else{panic!("patch preflight")};
        let mut tx=pool.begin().await?;
        change.persist(&mut tx).await?;
        tx.commit().await?;
    }else{
        let (a,b)=tokio::join!(reads.administer(name(),false),reads.administer(status(),false));
        assert!(matches!(a?,(Reply::Applied(_),None)));
        let (Reply::Applied(row),None)=b? else{panic!("status update")};
        assert_eq!(row.previous_status,0);
    }
    let (Reply::Applied(row),delta)=reads.administer(Command{user,action:Action::Touch},plan).await? else{panic!("touch")};
    assert_eq!(delta.is_some(),plan);
    assert_eq!(row.last_active_at,Some(row.updated_at));
    assert_eq!(row.status,2);
    assert_eq!(row.display_name.as_deref(),Some("updated"));
    assert!(row.email.is_none());
    Ok(())
}

async fn check_account_reads(pool:&PgPool,reads:&privchat_logic::channel::entities::Reads<'_>)->Result<()> {
    use privchat_logic::identity::account::read::{Query::*,Answer};
    let start=77111000i64;
    sqlx::query("INSERT INTO privchat_users(user_id,username,qr_key,user_type,status,phone,email,created_at)
        SELECT $1::bigint+i,'paging_test_'||i,'paging_test_'||i,(i%2)::smallint,(i%3)::smallint,'800'||i,'paging'||i||'@test.invalid',1770000000000
        FROM generate_series(1,60) i").bind(start).execute(pool).await?;
    Box::pin(profile::verify(pool, reads, (start+2) as u64, (start+4) as u64)).await?;
    let id=start+1;
    for q in [Id(id),Username("PAGING_TEST_1".into()),Email("PAGING1@test.invalid".into()),Phone("8001".into())] {
        let Answer::Rows(rows)=reads.accounts(q).await? else{panic!("missing row")};
        assert_eq!(rows.len(),1);
        assert_eq!(rows[0].user_id,id);
    }
    assert!(matches!(reads.accounts(Exists(id)).await?,Answer::Exists(true)));
    assert!(matches!(reads.accounts(Exists(start)).await?,Answer::Exists(false)));
    assert!(matches!(reads.accounts(Count).await?,Answer::Count(n) if n>=60));
    let page=|page|Page{page,size:3,kind:Some(1),status:Some(1),search:Some("PAGING_TEST_".into())};
    let Answer::Page(rows,n)=reads.accounts(page(1)).await? else{panic!("missing page")};
    assert_eq!(n,10);
    assert_eq!(rows.iter().map(|r|r.user_id-start).collect::<Vec<_>>(),[55,49,43]);
    assert!(matches!(reads.accounts(page(5)).await?,Answer::Page(v,10) if v.is_empty()));
    assert!(reads.accounts(page(0)).await.is_err());
    let Answer::Members(rows)=reads.accounts(Members(vec![id,id+1,start])).await? else{panic!("missing members")};
    assert_eq!(rows.len(),2);
    let Answer::Rows(rows)=reads.accounts(Related(vec![id,id+1],0,1)).await? else{panic!("missing profiles")};
    assert_eq!(rows.len(),1);
    let next=Related(vec![id,id+1],rows[0].sync_version,1);
    assert!(matches!(reads.accounts(next).await?,Answer::Rows(v) if v.len()==1 && v[0].user_id!=rows[0].user_id));
    Ok(())
}

async fn check_push_preferences(
    pool: &PgPool,
    reads: &privchat_logic::channel::entities::Reads<'_>,
    plan: bool,
) -> Result<()> {
    use privchat_logic::identity::push::{persist, preference::PushPreference};
    let user = 77100778;
    assert_eq!(reads.push_preference(user).await?, PushPreference::default());
    assert!(reads.merge_push_preference(user, None, None, plan).await.is_err());
    if reads.remote().is_some() {
        assert!(reads.merge_push_preference(user, Some(false), None, !plan).await.is_err());
    }
    sqlx::query("INSERT INTO privchat_user_settings(user_id,setting_key,value_json)
                 VALUES(77100778,'notifications.push','{\"other\":42}')")
        .execute(pool).await?;
    if plan {
        let (pref, command) = reads.merge_push_preference(user, Some(false), Some(true), true).await?;
        assert!(!pref.show_preview && pref.global_mute);
        assert_eq!(reads.push_preference(user).await?, PushPreference::default());
        let command = command.expect("missing push plan");
        let mut tx = pool.begin().await?;
        persist(&command, &mut tx).await?;
        persist(&command, &mut tx).await?;
        tx.commit().await?;
    } else {
        let (a,b) = tokio::join!(
            reads.merge_push_preference(user, Some(false), None, false),
            reads.merge_push_preference(user, None, Some(true), false)
        );
        assert!(a?.1.is_none() && b?.1.is_none());
    }
    let result = reads.push_preference(user).await?;
    assert!(!result.show_preview && result.global_mute);
    assert!(!reads.push_enabled(user).await?);
    sqlx::query("INSERT INTO privchat_user_devices(user_id,device_id,platform,vendor,apns_armed)
        VALUES(77100778,'one','ios','apns',true),(77100778,'two','ios','apns',true)")
        .execute(pool).await?;
    assert!(reads.push_enabled(user).await?);
    sqlx::query("UPDATE privchat_user_devices SET apns_armed=false WHERE user_id=77100778 AND device_id='two'")
        .execute(pool).await?;
    assert!(!reads.push_enabled(user).await?);
    sqlx::query("DELETE FROM privchat_user_devices WHERE user_id=77100778").execute(pool).await?;
    sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id,direct_user2_id)
        SELECT 77100778,0,least(user_id,77100778),greatest(user_id,77100778)
        FROM privchat_users WHERE username='auto_login'").execute(pool).await?;
    sqlx::query("INSERT INTO privchat_user_channels(user_id,channel_id,is_muted,unread_count)
        VALUES(77100778,77100778,true,17)").execute(pool).await?;
    let ctx = reads.push_context(user, user).await?;
    assert!(ctx.muted && ctx.global_mute && !ctx.show_preview && ctx.unread_total == 17);
    let ctx = reads.push_context(user, 0).await?;
    assert!(!ctx.muted && ctx.global_mute && !ctx.show_preview && ctx.unread_total == 17);
    sqlx::query("DELETE FROM privchat_channels WHERE channel_id=77100778").execute(pool).await?;
    let row: (i64, String) = sqlx::query_as("SELECT version,value_json->>'other' FROM privchat_user_settings
        WHERE user_id=77100778 AND setting_key='notifications.push'").fetch_one(pool).await?;
    assert_eq!(row, (if plan {2} else {3}, "42".into()));
    Ok(())
}

async fn check_push_devices(
    pool: &PgPool,
    reads: &privchat_logic::channel::entities::Reads<'_>,
    plan: bool,
) -> Result<()> {
    use privchat_logic::identity::push::{persist, registration::Action::*};
    let user = 77100778;
    let key = "push-handset";
    let change = |action| reads.change_push_device(user, key, action, plan);
    let register = || Register {platform:"ios".into(), vendor:"apns".into(), token:"original".into()};
    if reads.remote().is_some() {
        assert!(reads.change_push_device(user, key, register(), !plan).await.is_err());
    }
    assert!(reads.push_devices(user, Some("")).await.is_err());
    for action in [register(), Update {armed:true,token:Some("new".into()),vendor:None,
            locale:Some("zh".into()),sound:Some(false)},
            Update {armed:true,token:None,vendor:None,locale:None,sound:None}] {
        let before: Option<i64> = sqlx::query_scalar("SELECT push_revision FROM privchat_user_devices
            WHERE user_id=77100778 AND device_id='push-handset'").fetch_optional(pool).await?;
        let delta = change(action).await?;
        assert_eq!(delta.is_some(), plan);
        if let Some(image) = delta {
            let mut tx = pool.begin().await?;
            let current: Option<i64> = sqlx::query_scalar("SELECT push_revision FROM privchat_user_devices
                WHERE user_id=77100778 AND device_id='push-handset'").fetch_optional(&mut *tx).await?;
            assert_eq!(before,current);
            persist(&image,&mut tx).await?;
            persist(&image,&mut tx).await?;
            tx.commit().await?;
        }
    }
    assert!(change(Invalidate("original".into())).await?.is_none());
    assert!(change(Connected(true)).await?.is_none());
    let rows = reads.push_devices(user,None).await?;
    assert_eq!(rows.len(),1);
    let row = &rows[0];
    assert!(row.device_id==key && row.push_token.as_deref()==Some("new")
        && row.connected && !row.push_sound && row.locale.as_deref()==Some("zh"));
    for action in [Invalidate("new".into()),Delete] {
        let delta = change(action).await?;
        assert_eq!(delta.is_some(),plan);
        if let Some(image) = delta {
            let mut tx = pool.begin().await?;
            persist(&image,&mut tx).await?;
            tx.commit().await?;
        }
        assert!(reads.push_devices(user,None).await?.is_empty());
    }
    assert!(change(Delete).await?.is_none());
    assert!(reads.push_devices(user,Some(key)).await?.is_empty());
    Ok(())
}

#[cfg(all(unix, feature = "directory-link"))]
async fn check_message_lookup(
    pool: &PgPool,
    remote: &privchat_internal::directory_link::moderation::Remote<'_>,
    channel: i64,
    sender: i64,
) -> Result<()> {
    use privchat_logic::message_commit::wire::lookup::Lookup::*;
    let reads = privchat_logic::channel::entities::Reads::bind(Some(privchat_internal::directory_link::moderation::Remote {
            view: remote.view, trace: Uuid::new_v4(),
        }), || panic!("linked request evaluated local pool"));
    let id = 710000000000000001i64;
    let key = format!("probe:{channel}");
    let device = Uuid::new_v4().to_string();
    let by_key = || reads.projected_one(Dedup(key.clone()));
    let claim = || reads.projected_one(Registry(sender as u64, device.clone(), u64::MAX));
    assert!(by_key().await?.is_none() && claim().await?.is_none());
    sqlx::query("INSERT INTO privchat_message_dedup(dedup_key,message_id,created_at) VALUES($1,$2,1)")
        .bind(&key).bind(id).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_client_msg_registry(sender_id,device_id,local_message_id,
        channel_id,channel_type,pts,server_msg_id) VALUES($1,$2,-1,$3,2,88888,$4)")
        .bind(sender).bind(&device).bind(channel).bind(id).execute(pool).await?;
    assert!(by_key().await.is_err() && claim().await.is_err());
    let insert = |ts:i64| sqlx::query("INSERT INTO privchat_messages(message_id,channel_id,sender_id,pts,
        message_type,content,metadata,local_message_id,created_at)
        VALUES($1,$2,$3,88888,1,'lookup','{\"tags\":[1,true]}',-1,$4)")
        .bind(id).bind(channel).bind(sender).bind(ts).execute(pool);
    insert(1768000000000).await?;
    let mid = id as u64;
    let cid = channel as u64;
    assert_eq!(reads.projected_index(&key).await?,Some((mid,1)));
    assert_eq!(reads.projected_channel(mid).await?,Some(cid));
    for row in [by_key().await?,claim().await?,reads.projected_one(Id(mid)).await?,
        reads.projected_one(Position(cid,88888)).await?] {
        let m = row.unwrap();
        assert_eq!((m.message_id,m.local_message_id,m.channel_id),(mid,Some(u64::MAX),cid));
        assert_eq!(m.metadata["tags"][1],true);
    }
    assert_eq!(reads.projected_page(cid,1,Some(1768000000001)).await?[0].message_id,mid);
    assert!(reads.projected_page(cid,101,None).await.is_err());
    sqlx::query("UPDATE privchat_client_msg_registry SET pts=88889 WHERE server_msg_id=$1")
        .bind(id).execute(pool).await?;
    assert!(claim().await.is_err());
    sqlx::query("UPDATE privchat_client_msg_registry SET pts=88888 WHERE server_msg_id=$1")
        .bind(id).execute(pool).await?;
    insert(1770000000000).await?;
    assert!(by_key().await.is_err() && claim().await.is_err());
    sqlx::query("DELETE FROM privchat_client_msg_registry WHERE server_msg_id=$1").bind(id).execute(pool).await?;
    sqlx::query("DELETE FROM privchat_message_dedup WHERE dedup_key=$1").bind(&key).execute(pool).await?;
    sqlx::query("DELETE FROM privchat_messages WHERE message_id=$1").bind(id).execute(pool).await?;
    Ok(())
}
