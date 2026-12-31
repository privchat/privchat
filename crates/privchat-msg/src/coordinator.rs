//! Fence coordinator startup before the application can acquire a writer.
use super::{kernel, Config, Disk, Inspect, Node};
use anyhow::{ensure, Result};
use kernel::bootstrap::Projector;
use raft::{StateRole, Storage};
use tokio::sync::watch;

/// Validate the entire journal set before opening any network listener.
pub fn open<C: Inspect + 'static>(c: &Config, bootstrap: bool) -> Result<Vec<(Config, Disk<C>)>> {
    ensure!(
        c.groups.is_power_of_two() && c.groups <= 16,
        "invalid group count"
    );
    let mut disks = Vec::with_capacity(c.groups);
    let new_voter = c.new_voter(bootstrap)?;
    for group in 0..c.groups {
        let config = Config { group, ..c.clone() };
        let path = config.path();
        let disk = Disk::open_bounded(
            &path,
            &format!("{}/{}", config.identity(), config.node_id),
            config.bootstrap(),
            config.pressure.index_slots(config.groups),
            new_voter,
        )?;
        ensure!(
            disk.members
                .voters
                .iter()
                .chain(&disk.members.learners)
                .chain(&disk.members.voters_outgoing)
                .all(|id| c.peers.iter().any(|p| p.id == *id)),
            "missing active member route"
        );
        disks.push((config, disk));
    }
    Ok(disks)
}

pub enum Decision {
    Wait,
    Start {
        term: u64,
        projects: Vec<Projector>,
        endpoints: Vec<String>,
    },
    Retire,
}

pub fn follower_ingress<C: Inspect + 'static>(node: &Node<C>) -> bool {
    let raft = &node.raw.raft;
    let voters = &node.raw.store().members.voters;
    raft.state == StateRole::Follower
        && raft.term != 0
        && raft.leader_id != 0
        && raft.leader_id != node.config.node_id
        && voters.contains(&node.config.node_id)
        && voters.contains(&raft.leader_id)
}

/// Called after each Ready round. A leader still waiting for its term's
/// entry or any shard binding may drive Raft but cannot start projection.
pub fn advance<C: Inspect + 'static>(
    nodes: &mut [Node<C>],
    serving: Option<u64>,
    cursors: &[watch::Sender<u64>],
) -> Result<Decision> {
    ensure!(
        !nodes.is_empty() && nodes.len() == nodes[0].config.groups && cursors.len() == nodes.len(),
        "incomplete voter"
    );
    let raft = &nodes[0].raw.raft;
    let owner = (raft.term, raft.leader_id);
    let primary =
        raft.state == StateRole::Leader && owner.1 == nodes[0].config.node_id && owner.0 > 0;
    if serving.is_some_and(|term| !primary || term != owner.0) {
        return Ok(Decision::Retire);
    }
    let mut ready = primary;
    for (i, n) in nodes.iter_mut().enumerate() {
        if i != 0 {
            n.bind_owner(owner)?;
        }
        let disk = n.raw.store();
        let current = disk.applied > 0 && disk.term(disk.applied)? == n.raw.raft.term;
        ready &= current && disk.hard.term == n.raw.raft.term;
        if i != 0 {
            ready &= disk.owner == owner;
            // Old tickets cannot commit once this term's prefix is applied.
            if current {
                n.forward.applied_prefix(n.raw.raft.term);
            }
            if serving.is_some() && n.forward.unresolved() {
                eprintln!("unresolved shard proposal, fencing coordinator");
                return Ok(Decision::Retire);
            }
        }
    }
    if serving.is_some() || !ready {
        return Ok(Decision::Wait);
    }
    let c = &nodes[0].config;
    // Try alternate voters before reconnecting to the last coordinator.
    let endpoints = c
        .peers
        .iter()
        .filter(|p| p.id != c.node_id)
        .chain(c.peers.iter().filter(|p| p.id == c.node_id))
        .map(|p| p.ingress.as_ref().unwrap_or(&p.msg).clone())
        .collect();
    let term = owner.0;
    let projects = nodes
        .iter()
        .zip(cursors)
        .map(|(node, cursor)| {
            (
                node.config.clone(),
                term,
                node.applied.subscribe(),
                cursor.clone(),
                node.raw.store().floor(),
                node.projection_stats.clone(),
            )
        })
        .collect();
    Ok(Decision::Start {
        term,
        projects,
        endpoints,
    })
}
