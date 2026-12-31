//! Exercise the production voter constructor without linking the application.
use crate::{
    config::Config,
    net,
    runtime::Node,
    storage::{Disk, Effects, Inspect},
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
                    "id":peer,"region":"local","addr":"","pin":"","msg":""
                })
            })
            .collect();
        let config: Config = serde_json::from_value(serde_json::json!({
            "cluster":"test","region":"local","node_id":id,"dir":root.path().join(id.to_string()),"peers":peers
        }))?;
        let disk =
            Disk::<Command>::open(&config.path(), &format!("test/{id}"), config.bootstrap())?;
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
    nodes[0].raw.campaign()?;
    pump(&mut nodes)?;
    assert_eq!(nodes[0].raw.raft.state, StateRole::Leader);
    let before = nodes[0].raw.store().applied;
    nodes[0].raw.propose(vec![], b"sample".to_vec())?;
    nodes[0].drive()?;
    assert_eq!(nodes[0].raw.store().applied, before);
    pump(&mut nodes)?;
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
        let disk = Disk::<Command>::open(
            &config.path(),
            &format!("test/{}", config.node_id),
            config.bootstrap(),
        )?;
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
