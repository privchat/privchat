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
    admit_ready(
        &mut batches,
        None,
        &mut commands,
        now,
        &mut nodes[..1],
        &persisted,
    )?;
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
