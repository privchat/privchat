//! Run as an isolated test process (installs the process-wide Authority).
//! The Logic executable and PostgreSQL are real. Raft apply is controlled
//! here so a caller can be cancelled at a deterministic point.
use super::*;
use crate::{model::message::Message, repository::message_repo::ClientRegistryClaim};
use privchat_internal::{
    admission_claim::Claim,
    directory::Role,
    directory_agent::{Agent, Settings},
    ports::ProjectionBootstrap,
    remote_projection::{DevicePermits, Remote, RemoteStartup},
};
use privchat_protocol::{ContentMessageType, MessagePayloadEnvelope, NewMessageEvent};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::{Child, Command},
};
use uuid::Uuid;

struct Logic(Child);
impl Drop for Logic {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Capture {
    source: DevicePermits,
    events: tokio::sync::mpsc::UnboundedSender<Vec<Vec<u8>>>,
    apply: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl Authority for Capture {
    fn device_permits(&self) -> Option<&DevicePermits> {
        Some(&self.source)
    }
    async fn barrier(&self) -> Result<()> {
        Ok(())
    }
    async fn replicate(&self, data: Vec<u8>) -> Result<()> {
        self.events.send(vec![data])?;
        self.apply.notified().await;
        Ok(())
    }
    async fn replicate_series(&self, data: Vec<Vec<u8>>) -> Result<()> {
        self.events.send(data)?;
        Ok(())
    }
}

#[tokio::test]
#[ignore = "requires a fresh isolated PostgreSQL, prepared transactions and a Logic binary"]
async fn device_permits_without_msg_database() -> Result<()> {
    let db = std::env::var("PRIVCHAT_TEST_DEVICE_PERMIT_URL")?;
    let pool = sqlx::PgPool::connect(&db).await?;
    let mut conn = pool.acquire().await?;
    let fresh:bool=sqlx::query_scalar("SELECT to_regclass('public.privchat_users') IS NULL AND current_setting('max_prepared_transactions')::int>0").fetch_one(&mut *conn).await?;
    ensure!(
        fresh,
        "expected fresh test database with prepared transactions"
    );
    privchat_logic::migrate::apply_pending(&mut conn, |_| {}).await?;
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
    let listeners = [
        std::net::TcpListener::bind("127.0.0.1:0")?,
        std::net::TcpListener::bind("127.0.0.1:0")?,
    ];
    let bind = listeners[0].local_addr()?;
    let projection = listeners[1].local_addr()?;
    let cfg = json!({"projection_bind":projection,"cluster":cluster,"bind":bind,"certificate":path("server"),"key":path("server.key"),"ca":path("ca"),"peers":[
        {"role":"gate","node":"gate","address":"127.0.0.1:9211","fingerprint":leaf("gate")?,"capabilities":1},
        {"role":"msg","node":"msg","address":"127.0.0.1:9311","fingerprint":leaf("msg")?,"capabilities":1}],"max_inflight":32});
    fs::write(path("logic.json"), serde_json::to_vec(&cfg)?)?;
    drop(listeners);
    let mut cmd =
        Command::new(std::env::var_os("PRIVCHAT_TEST_LOGIC_BIN").context("Logic binary")?);
    cmd.env_clear();
    for key in [
        "DATABASE_URL",
        "PRIVCHAT_PROJECTION_DATABASE_URL",
        "PRIVCHAT_MODERATION_DATABASE_URL",
        "PRIVCHAT_MODERATION_PLAN_DATABASE_URL",
    ] {
        cmd.env(key, &db);
    }
    let mut logic = Logic(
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
    view.enable_moderation_plans(&settings())?;
    tokio::time::timeout(Duration::from_secs(25), async {
        while !view.live() {
            ensure!(logic.0.try_wait()?.is_none(), "Logic exited");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let remote = Remote::new(view.clone(), &settings(), vec![projection])?;
    let writer = privchat_logic::single_instance_guard::SingleInstanceGuard::acquire(&db).await?;
    remote.mark_writer(&writer, 7).await?;
    let start = RemoteStartup::open(&(remote.clone(), 7), 1, async { Ok(()) }).await?;
    let (start, _, _) = start
        .fence(0, "fixture".into(), 7, 0, |_| async { Ok((0, ())) })
        .await?;
    start.finish().await?;
    sqlx::query("UPDATE privchat_raft_projector SET recovered_term=7 WHERE slot=1")
        .execute(&pool)
        .await?;
    sqlx::raw_sql("INSERT INTO privchat_users(user_id,username,display_name,qr_key) VALUES
        (41,'permit_sender','sender','permit_sender'),(42,'permit_peer','peer','permit_peer');
        INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id,direct_user2_id,sync_version)
        VALUES(7,0,41,42,1)").execute(&pool).await?;
    let device = crate::auth::generate_device_id();
    sqlx::query("INSERT INTO privchat_devices(device_id,user_id,device_type) VALUES($1,41,'test')")
        .bind(crate::auth::parse_device_id(&device)?)
        .execute(&pool)
        .await?;
    let (events, mut captured) = tokio::sync::mpsc::unbounded_channel();
    let capture = Arc::new(Capture {
        source: DevicePermits {
            remote,
            term: 7,
            retire: || panic!("unexpected coordinator retirement"),
            claim: |request, writer_term, entries| {
                let mut messages = vec![];
                for bytes in entries {
                    let Image::V1(event) = serde_json::from_slice(bytes)? else {
                        anyhow::bail!("expected message")
                    };
                    messages.push((
                        event.commit["server_msg_id"].as_i64().unwrap(),
                        Sha256::digest(bytes).into(),
                    ));
                }
                Ok(Claim {
                    request,
                    writer_term,
                    channel: 7,
                    messages,
                })
            },
        },
        events,
        apply: Default::default(),
    });
    install(capture.clone())?;
    view.set_ready(true);
    tokio::time::timeout(Duration::from_secs(20), async {
        while !view.locally_ready() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await?;
    let no_pool = || -> Arc<sqlx::PgPool> { panic!("regional writer acquired Msg pool") };
    assert!(PgMessageRepository::bind(Some(view.clone()), false, no_pool).is_err());
    let repo = PgMessageRepository::bind(Some(view), true, no_pool)?;
    assert!(repo.embedded().is_err());
    let request = |id| {
        let mut message = Message::new(7, 41, format!("permit-{id}"), ContentMessageType::Text);
        message.message_id = id;
        message.local_message_id = Some(id);
        AtomicMessageCommitRequest {
            event: CanonicalTimelineEvent::NewMessage(NewMessageEvent {
                message_type: message.message_type,
                payload: MessagePayloadEnvelope {
                    content: message.content.clone(),
                    ..Default::default()
                },
            }),
            message,
            dedup_key: None,
            channel_type: 1,
            sender_username: None,
            attachment_refs: vec![],
            client_registry_claim: Some(ClientRegistryClaim {
                device_id: device.clone(),
                decision: "accepted".into(),
            }),
        }
    };
    let one = request(101);
    let copy = repo.clone();
    let name = device.clone();
    let caller = tokio::spawn(async move {
        copy.propose_one(
            one,
            Some(DeviceFence {
                device: &name,
                version: 1,
            }),
        )
        .await
        .map(|_| ())
    });
    let mut caller = caller;
    let single = tokio::select! {
        data=captured.recv()=>data.unwrap(),
        result=&mut caller=>anyhow::bail!("proposal failed before handoff: {result:?}"),
        _=tokio::time::sleep(Duration::from_secs(15))=>anyhow::bail!("no proposal")
    };
    caller.abort();
    let _ = caller.await;
    let locked =
        sqlx::query("SELECT 1 FROM privchat_channels WHERE channel_id=7 FOR UPDATE NOWAIT")
            .fetch_one(&pool)
            .await;
    ensure!(
        matches!(locked,Err(sqlx::Error::Database(ref e)) if e.code().as_deref()==Some("55P03")),
        "early release"
    );
    capture.apply.notify_one();
    let mut jobs = Vec::new();
    let mut receivers = Vec::new();
    for id in [102, 103] {
        let (answer, rx) = oneshot::channel();
        receivers.push(rx);
        jobs.push(Pending {
            request: request(id),
            version: 1,
            answer,
            since: Instant::now(),
            _permit: SLOTS.try_acquire()?,
        });
    }
    repo.complete_channel_batch(jobs).await;
    for rx in receivers {
        rx.await??;
    }
    let pair = captured.try_recv()?;
    ensure!(
        single.len() == 1 && pair.len() == 2,
        "unexpected serial fallback"
    );
    for entries in [single, pair] {
        let mut digests = Vec::new();
        for bytes in entries {
            digests.extend_from_slice(&Sha256::digest(bytes));
        }
        let matches: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM public.privchat_raft_admission_payloads WHERE digests=$1",
        )
        .bind(digests)
        .fetch_one(&pool)
        .await?;
        ensure!(matches == 1, "wire binding did not cover submitted bytes");
    }
    let server_request = |id| {
        let mut r = request(id);
        r.client_registry_claim = None;
        r.message.local_message_id = None;
        r.dedup_key = Some(format!("server-permit-{id}"));
        r
    };
    let denied = tokio::time::timeout(Duration::from_secs(10),
        repo.commit_admin_message(server_request(104), SenderGuard::System)).await?;
    ensure!(matches!(denied, Err(crate::ServerError::Authorization(_))), "ordinary sender accepted as system");
    ensure!(captured.try_recv().is_err());
    for (id, guard) in [
        (105, None),
        (106, Some(SenderGuard::System)),
        (107, Some(SenderGuard::Assistant(42))),
    ] {
        if id == 106 {
            sqlx::query("UPDATE privchat_users SET user_type=1 WHERE user_id=41").execute(&pool).await?;
        }
        if id == 107 {
            sqlx::raw_sql("UPDATE privchat_users SET user_type=3 WHERE user_id=41;
                UPDATE privchat_channels SET create_source='personal_assistant',create_source_id='42'
                WHERE channel_id=7").execute(&pool).await?;
            let bad = tokio::time::timeout(Duration::from_secs(10),
                repo.commit_admin_message(server_request(108), SenderGuard::Assistant(43))).await?;
            ensure!(matches!(bad, Err(crate::ServerError::Authorization(_))), "wrong owner accepted");
        }
        let proposal = repo.propose_checked(server_request(id), None, || true, guard);
        tokio::pin!(proposal);
        tokio::select! {
            data = captured.recv() => ensure!(data.unwrap().len() == 1),
            result = &mut proposal => {
                result?;
                anyhow::bail!("service proposal returned before handoff");
            }
            _ = tokio::time::sleep(Duration::from_secs(15)) => anyhow::bail!("no service proposal {id}"),
        }
        if id != 105 {
            let blocked = sqlx::query("SELECT 1 FROM privchat_users WHERE user_id=41 FOR UPDATE NOWAIT")
                .fetch_one(&pool).await;
            ensure!(matches!(blocked,Err(sqlx::Error::Database(ref e)) if e.code().as_deref()==Some("55P03")),
                "administrative lock released before receipt");
        }
        capture.apply.notify_one();
        tokio::time::timeout(Duration::from_secs(10), proposal).await??;
        sqlx::query("SELECT 1 FROM privchat_users WHERE user_id=41 FOR UPDATE NOWAIT").fetch_one(&pool).await?;
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_prepared_xacts WHERE database=current_database()",
    )
    .fetch_one(&pool)
    .await?;
    ensure!(count == 0, "permit leaked");
    // A miss from a live authority and an unavailable authority must be distinct.
    let key = "permit-disconnect-probe";
    ensure!(repo.find_message_by_dedup_key(key).await?.is_none());
    drop(logic);
    let disconnected = tokio::time::timeout(
        Duration::from_secs(15),
        repo.find_message_by_dedup_key(key),
    ).await?;
    ensure!(disconnected.is_err(), "lost authority became a local lookup or a miss");
    ensure!(repo.embedded().is_err());
    agent.shutdown().await;
    Ok(())
}
