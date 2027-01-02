//! Exercise the production voter constructor without linking the application.
use crate::{
    admission::Admission,
    batching::{Batches, Call},
    config::Config,
    net,
    runtime::{
        admit_ready,
        coordinator::{self, Decision},
        dispatch_due, Node,
    },
    storage::{Effects, Inspect},
    wire,
};
use anyhow::{ensure, Result};
use raft::StateRole;
use tokio::sync::mpsc;

struct Command;
impl Inspect for Command {
    fn inspect(data: &[u8]) -> Result<Effects> {
        ensure!(data == b"sample", "unexpected image");
        Ok(Effects {
            position: Some((7, 1)),
            requires_projection: false,
        })
    }
}

#[test]
fn library_voters_commit_only_after_replication_and_reopen_native_wal() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (tx, mut rx) = mpsc::channel(128);
    let mut nodes = Vec::new();
    for id in 1..=3 {
        let peers: Vec<_> = (1..=3)
            .map(|peer| {
                serde_json::json!({
                    "id":peer,"region":"local","addr":"","pin":"","msg":format!("msg-{peer}")
                })
            })
            .collect();
        let config: Config = serde_json::from_value(serde_json::json!({
            "cluster":"test","region":"local","node_id":id,"dir":root.path().join(id.to_string()),"peers":peers
        }))?;
        assert!(coordinator::open::<Command>(&config, false).is_err());
        let (_, disk) = coordinator::open::<Command>(&config, true)?.pop().unwrap();
        let links = (1..=3)
            .map(|v| (v, std::array::from_fn(|_| tx.clone())))
            .collect();
        nodes.push(Node::open(
            config,
            disk,
            links,
            net::Limits::new(1, Some(1..=3)),
        )?);
    }
    let mut pump = |nodes: &mut Vec<Node<Command>>| -> Result<()> {
        for _ in 0..128 {
            for node in nodes.iter_mut() {
                node.drive()?;
            }
            let Ok((frame, _)) = rx.try_recv() else {
                return Ok(());
            };
            let m = wire::decode(&frame)?;
            nodes[m.to as usize - 1].raw.step(m)?;
        }
        anyhow::bail!("voters failed to quiesce")
    };
    let cursors = [tokio::sync::watch::channel(0).0];
    assert!(matches!(
        coordinator::advance(&mut nodes[..1], None, &cursors)?,
        Decision::Wait
    ));
    nodes[0].raw.campaign()?;
    pump(&mut nodes)?;
    assert_eq!(nodes[0].raw.raft.state, StateRole::Leader);
    let Decision::Start {
        term,
        projects,
        endpoints,
    } = coordinator::advance(&mut nodes[..1], None, &cursors)?
    else {
        anyhow::bail!("committed leader must start projection")
    };
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].1, term);
    assert_eq!(endpoints, ["msg-2", "msg-3", "msg-1"]);
    assert!(coordinator::follower_ingress(&nodes[1]));
    assert!(!coordinator::follower_ingress(&nodes[0]));
    assert!(matches!(
        coordinator::advance(&mut nodes[..1], Some(term), &cursors)?,
        Decision::Wait
    ));
    assert!(matches!(
        coordinator::advance(&mut nodes[..1], Some(term + 1), &cursors)?,
        Decision::Retire
    ));
    assert!(matches!(
        coordinator::advance(&mut nodes[1..2], Some(term), &cursors)?,
        Decision::Retire
    ));
    let before = nodes[0].raw.store().applied;
    let mut batches = Batches::new();
    let (queue, mut commands) = mpsc::channel(4);
    let (reply, mut ack) = tokio::sync::oneshot::channel();
    let (_tx, positions) = tokio::sync::watch::channel(before);
    let persisted = [positions];
    let budget = Admission::new(1);
    let write = Call::Write(b"sample".to_vec(), vec![], reply, budget.reserve(0, 6)?);
    assert!(queue.try_send((0, write)).is_ok());
    let now = tokio::time::Instant::now();
    let (readers, mut answers): (Vec<_>, Vec<_>) =
        (0..3).map(|_| tokio::sync::oneshot::channel()).unzip();
    answers.pop();
    for reader in readers {
        assert!(queue.try_send((0, Call::Read(reader))).is_ok());
    }
    admit_ready(&mut batches, None, &mut commands, now, &mut nodes[..1]);
    assert_eq!(nodes[0].reads.len(), 1);
    assert_eq!(nodes[0].reads.values().next().unwrap().len(), 2);
    for answer in &mut answers {
        assert!(matches!(
            answer.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
    }
    pump(&mut nodes)?;
    for answer in &mut answers {
        assert_eq!(answer.try_recv()?.index, before);
    }
    assert!(nodes[0].reads.is_empty());
    assert!(!dispatch_due(
        &mut batches,
        &mut commands,
        now,
        &mut nodes[..1],
        &persisted
    )?);
    let deadline = batches.deadline();
    assert!(dispatch_due(
        &mut batches,
        &mut commands,
        deadline,
        &mut nodes[..1],
        &persisted
    )?);
    assert!(batches.is_empty());
    nodes[0].drive()?;
    assert_eq!(nodes[0].raw.store().applied, before);
    assert!(matches!(
        ack.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    pump(&mut nodes)?;
    assert_eq!(ack.try_recv()??, before + 1);
    // Simulate process loss before deferred apply markers flush. Entries
    // must already be durable. A new quorum recovers the applied prefix.
    let configs: Vec<_> = nodes
        .into_iter()
        .map(|node| {
            assert_eq!(node.raw.store().applied, before + 1);
            node.config
        })
        .collect();
    let mut nodes = Vec::new();
    for config in configs {
        let (_, disk) = coordinator::open::<Command>(&config, false)?.pop().unwrap();
        assert_eq!(
            disk.test_view().read().unwrap().log.entry(before + 1)?.data,
            b"sample"
        );
        assert!(disk.applied == before || disk.applied == before + 1);
        let links = (1..=3)
            .map(|v| (v, std::array::from_fn(|_| tx.clone())))
            .collect();
        nodes.push(Node::open(
            config,
            disk,
            links,
            net::Limits::new(1, Some(1..=3)),
        )?);
    }
    nodes[1].raw.campaign()?;
    pump(&mut nodes)?;
    assert_eq!(nodes[1].raw.raft.state, StateRole::Leader);
    for node in nodes {
        let disk = node.raw.store();
        assert_eq!(disk.applied, before + 2);
        assert_eq!(
            disk.test_view().read().unwrap().timeline[&7].positions[&1],
            before + 1
        );
    }
    Ok(())
}

#[test]
fn standalone_voter_loop_elects_and_serves_over_tls() -> Result<()> {
    use crate::{client::Hooks, ingress::Tls, voter};
    use std::{collections::HashMap, net::TcpListener, time::Duration};

    // Bootstrap switches belong to a process, never mutate the parent test
    // environment. Dropping the child also closes the dedicated TLS listeners.
    const CHILD: &str = "PRIVCHAT_TEST_VOTER_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let keys = serde_json::json!({"1":"a".repeat(32),"2":"b".repeat(32),"3":"c".repeat(32)});
        for groups in ["1", "2"] {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "runtime_test::standalone_voter_loop_elects_and_serves_over_tls",
                    "--nocapture",
                ])
                .env(CHILD, groups)
                .env("PRIVCHAT_RAFT_BOOTSTRAP", "1")
                .env("PRIVCHAT_RAFT_KEYS", keys.to_string())
                .env_remove("PRIVCHAT_RAFT_METRICS_DIR")
                .env_remove("PRIVCHAT_RAFT_GROUP_COMMIT")
                .output()?;
            ensure!(
                output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "voter child failed: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return Ok(());
    }

    let groups = std::env::var(CHILD)?.parse::<usize>()?;
    let root = tempfile::tempdir()?;
    let cert = rcgen::generate_simple_self_signed(vec!["privchat-raft".into()])?;
    let pin = msgtrans::spki_sha256_base64(cert.cert.der()).map_err(anyhow::Error::msg)?;
    let certificate = root.path().join("cert.pem");
    let key = root.path().join("key.pem");
    std::fs::write(&certificate, cert.cert.pem())?;
    std::fs::write(&key, cert.signing_key.serialize_pem())?;
    let held = (0..6)
        .map(|_| TcpListener::bind("127.0.0.1:0"))
        .collect::<std::io::Result<Vec<_>>>()?;
    let peers = (0..3)
        .map(|i| {
            serde_json::json!({
                "id": i + 1, "region":"local", "pin":pin,
                "addr":held[i].local_addr().unwrap().to_string(),
                "msg":held[3+i].local_addr().unwrap().to_string(),
            })
        })
        .collect::<Vec<_>>();
    let configs = (1..=3).map(|id| serde_json::from_value::<Config>(serde_json::json!({
        "cluster":"test","region":"local","groups":groups,"node_id":id,"dir":root.path().join(id.to_string()),"peers":peers
    }))).collect::<serde_json::Result<Vec<_>>>()?;
    drop(held);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()?
        .block_on(async {
            let mut voters = tokio::task::JoinSet::new();
            for config in configs {
                let bind = config.peers[config.node_id as usize - 1].msg.clone();
                let certificate = certificate.clone();
                let key = key.clone();
                voters.spawn(async move {
                    let keys = HashMap::new();
                    let options = voter::Options {
                        tls: Tls {
                            certificate: certificate.to_str().unwrap(),
                            key: key.to_str().unwrap(),
                        },
                        keys: &keys,
                        routed_registration: None,
                        hooks: Hooks {
                            reached: || {},
                        },
                        application_metrics: |_, _| {},
                        retire: || panic!("unexpected term change"),
                    };
                    voter::run_with::<Command, _>(config, &bind, options, |mut lead| {
                        crate::bootstrap::validate_serving(
                            &lead.projects,
                            lead.term,
                            &lead.client.persisted,
                        )?;
                        Ok(async move {
                            let proof = lead.reconcile(Vec::new()).await?;
                            ensure!(proof.coordinator_term == lead.term && proof.boundaries.len() == groups,
                                "missing elected group evidence");
                            ensure!(proof.boundaries.iter().all(|b| b.applied > 0 && b.term > 0));
                            let index = lead.client.submit(0, b"sample".to_vec(), vec![]).await?;
                            ensure!(index > 1, "missing leader term entry");
                            let mut applied = lead.projects[0].2.clone();
                            applied.wait_for(|pos| *pos >= index).await?;
                            // A cursor from another group must reject the whole
                            // launch before opening either a store or a socket.
                            lead.projects[0].3 = tokio::sync::watch::channel(0).0;
                            let service = lead.bind(|_, _, _| -> std::future::Ready<Result<()>> {
                                panic!("opened ingress with mismatched cursor")
                            });
                            let err = service.local_with::<ForbiddenStore, _>(|_| async {
                                panic!("opened store with mismatched cursor")
                            }).await.unwrap_err();
                            ensure!(err.to_string().contains("projection cursor mismatch"), "{err}");
                            Ok(())
                        })
                    })
                    .await
                });
            }
            tokio::time::timeout(Duration::from_secs(25), voters.join_next())
                .await?
                .unwrap()??;
            Ok(())
        })
}

struct ForbiddenStore;
impl privchat_internal::ports::RouteDirectory for ForbiddenStore {
    async fn directory(&self) -> Result<Vec<privchat_internal::ports::PartitionRoute>> {
        unreachable!()
    }
}
#[async_trait::async_trait]
impl privchat_internal::ports::SequenceRepair for ForbiddenStore {
    async fn repair_sequences(&self, _: u64) -> Result<()> {
        unreachable!()
    }
}
