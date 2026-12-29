//! Run against an explicitly provisioned, disposable database only.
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
    let second = PgPool::connect(&url).await?;
    let mut conn = first.acquire().await?;
    migrate::apply_pending(&mut conn, |_| {}).await?;
    assert!(migrate::apply_pending(&mut conn, |_| {}).await?.is_empty());
    drop(conn);
    let cluster = Uuid::new_v4().to_string();
    let a = Directory::open(first.clone(), cluster.clone()).await?;
    let b = Directory::open(second, cluster.clone()).await?;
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
#[tokio::test]
#[ignore = "requires disposable PRIVCHAT_TEST_DIRECTORY_URL and real lease expiry"]
async fn failover_and_expiry() -> Result<()> {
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
        tokio::time::timeout(Duration::from_secs(18), async {
            while !f() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await?;
        Ok(())
    }
    let db = std::env::var("PRIVCHAT_TEST_DIRECTORY_URL")?;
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
    let peers = json!([
 {"role":"gate","node":"gate","address":"127.0.0.1:9211","fingerprint":leaf("gate")?,"capabilities":1},
 {"role":"msg","node":"msg","address":"127.0.0.1:9311","fingerprint":leaf("msg")?,"capabilities":1}]);
    let bind = || std::net::TcpListener::bind("127.0.0.1:0");
    let sockets = [bind()?, bind()?];
    let seeds = vec![sockets[0].local_addr()?, sockets[1].local_addr()?];
    drop(sockets);
    let launch = |i: usize| -> Result<Server> {
        let cfg = json!({"cluster":cluster,"bind":seeds[i],"certificate":path("server"),"key":path("server.key"),"ca":path("ca"),"peers":peers,"max_inflight":32});
        let file = path(&format!("logic{i}.json"));
        fs::write(&file, serde_json::to_vec(&cfg)?)?;
        Ok(Server(
            Command::new(env!("CARGO_BIN_EXE_privchat-logic"))
                .env("DATABASE_URL", &db)
                .args(["--directory-only", "--config-file"])
                .arg(file)
                .spawn()?,
        ))
    };
    let settings = |name: &str| Settings {
        cluster: cluster.clone(),
        node: name.into(),
        server_name: "localhost".into(),
        seeds: seeds.clone(),
        ca: path("ca"),
        certificate: path(name),
        key: path(&format!("{name}.key")),
    };
    let gate = Agent::start(settings("gate"), Role::Gate, None)?;
    let view = gate.view();
    assert!(view.targets().is_empty());
    let first = launch(0)?;
    let msg = Agent::start(settings("msg"), Role::Msg, Some("127.0.0.1:9311".parse()?))?;
    msg.view().set_ready(true);
    wait(|| view.targets().len() == 1).await?;
    let target = view.targets().remove(0);
    drop(first);
    let second = launch(1)?;
    msg.view().set_ready(false);
    wait(|| view.live() && view.targets().is_empty()).await?;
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
