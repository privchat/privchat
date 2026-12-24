//! Regional Raft groups share one serving coordinator and independent durable logs.
//! Only a leader that has committed its own term may start the Msg runtime.
mod archive;
mod difference;
mod disk;
mod membership;
mod metrics;
const CHECKPOINT: &[u8] = b"pg-checkpoint-v1";
fn checkpoint_default() -> u64 {
    8192
}
mod net;
mod pressure;
mod projection;
mod routes;
mod shard;

use anyhow::{bail, ensure, Context, Result};
use bytes::Bytes;
use disk::Disk;
use privchat::{
    config::ServerConfig,
    regional::{self, Authority},
    ChatServer,
};
use prost::Message as _;
use raft::{prelude::*, RawNode, StateRole, Storage};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::timeout,
};

const FRAME_LIMIT: usize = 2 * 1024 * 1024;
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Peer {
    id: u64,
    region: String,
    addr: String,
    pin: String,
    msg: String,
    #[serde(default)]
    spare: bool,
}
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Config {
    cluster: String,
    region: String,
    node_id: u64,
    dir: PathBuf,
    peers: Vec<Peer>,
    #[serde(default = "checkpoint_default")]
    checkpoint_entries: u64,
    #[serde(default)]
    pressure: pressure::Limits,
    archive_dir: Option<PathBuf>,
    #[serde(default = "one")]
    groups: usize,
    #[serde(skip)]
    group: usize,
}
fn one() -> usize {
    1
}
impl Config {
    fn path(&self) -> PathBuf {
        if self.group == 0 {
            self.dir.join("raft.sqlite")
        } else {
            self.dir
                .join(format!("group-{}", self.group))
                .join("raft.sqlite")
        }
    }
    fn bootstrap(&self) -> Vec<u64> {
        self.peers
            .iter()
            .filter(|p| !p.spare)
            .map(|p| p.id)
            .collect()
    }
    fn identity(&self) -> String {
        let id =
            serde_json::to_string(&("regional-v1", &self.cluster, &self.region, self.bootstrap()))
                .unwrap();
        if self.groups == 1 {
            id
        } else {
            format!("{id}/groups-{}/{}", self.groups, self.group)
        }
    }
    fn validate(&mut self, bind: &str) -> Result<()> {
        self.pressure.validate()?;
        ensure!(
            self.groups.is_power_of_two() && self.groups <= 16,
            "groups must be 1,2,4,8 or 16"
        );
        for s in [&self.cluster, &self.region] {
            ensure!(
                !s.is_empty()
                    && s.len() <= 64
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)),
                "invalid cluster or region"
            );
        }
        ensure!(
            self.peers.len() <= 16
                && self.checkpoint_entries >= 4
                && matches!(self.bootstrap().len(), 3 | 5 | 7),
            "require 3, 5 or 7 initial voters, <=16 endpoints and checkpoint_entries >=4"
        );
        let mut ids = HashSet::new();
        let mut endpoints = HashSet::new();
        for p in &self.peers {
            ensure!(
                p.region == self.region && p.id > 0 && ids.insert(p.id),
                "invalid, duplicate or cross-region voter"
            );
            ensure!(!p.pin.is_empty(), "missing voter pin");
            for s in [&p.addr, &p.msg] {
                let a = s.parse::<std::net::SocketAddr>()?;
                ensure!(
                    a.port() != 0 && !a.ip().is_unspecified() && endpoints.insert(a),
                    "invalid or shared endpoint"
                );
            }
        }
        ensure!(
            self.peers
                .iter()
                .any(|p| p.id == self.node_id && p.msg == bind),
            "missing local endpoint"
        );
        self.peers.sort_by_key(|p| p.id);
        Ok(())
    }
}
// Logical partition v1 is immutable across member and group count changes.
fn channel_partition(channel: u64) -> usize {
    let mut x = channel;
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    ((x ^ (x >> 31)) & 4095) as usize
}
type Permit = tokio::sync::OwnedSemaphorePermit;
type Budget = Arc<tokio::sync::Semaphore>;
fn byte_budget() -> Budget {
    Arc::new(tokio::sync::Semaphore::new(64 * 1024 * 1024))
}
type Answer = oneshot::Sender<u64>;
// Err is reserved for admission failures before handoff to Raft. Losing
// the sender after handoff must remain an unknown outcome.
type WriteAnswer = oneshot::Sender<Result<u64>>;
enum Call {
    Read(Answer),
    Write(Vec<u8>, Vec<u8>, WriteAnswer, pressure::Reservation),
}
// A single bounded window across groups. The deadline belongs to the
// first write and cannot be extended by new arrivals or read traffic.
struct Batches {
    writes: Vec<(usize, Call)>,
    deadline: tokio::time::Instant,
    shared: [Option<tokio::time::Instant>; 16],
}
impl Batches {
    fn new() -> Self {
        Self {
            writes: Vec::with_capacity(32),
            deadline: tokio::time::Instant::now(),
            shared: [None; 16],
        }
    }
    fn push(&mut self, group: usize, call: Call, now: tokio::time::Instant, flush_us: u64) {
        debug_assert!(self.writes.len() < 32 && matches!(call, Call::Write(..)));
        if self.writes.is_empty() {
            // Only pay for extra coalescing when the same group recently
            // combined writes. A lone channel cannot fill a larger window.
            let busy = self.shared[group]
                .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(500));
            let window = if busy {
                flush_us.clamp(5000, 16000)
            } else {
                5000
            };
            self.deadline = now + Duration::from_micros(window);
        } else if self.writes.iter().any(|(g, _)| *g == group) {
            self.shared[group] = Some(now);
        }
        self.writes.push((group, call));
    }
    fn due(&self, now: tokio::time::Instant) -> bool {
        self.writes.len() == 32 || (!self.writes.is_empty() && now >= self.deadline)
    }
    fn take(&mut self) -> BTreeMap<usize, Vec<Call>> {
        let mut batches = BTreeMap::new();
        for (group, call) in self.writes.drain(..) {
            batches.entry(group).or_insert_with(Vec::new).push(call);
        }
        batches
    }
}

#[test]
fn batch_deadline_is_bounded_and_preserves_shard_order() {
    let mut b = Batches::new();
    let start = tokio::time::Instant::now();
    let budget = pressure::Admission::new(2);
    let write = |n| {
        Call::Write(
            vec![n],
            Vec::new(),
            oneshot::channel().0,
            budget.reserve(0, 1).unwrap(),
        )
    };
    b.push(1, write(1), start, 90000);
    let late = start + Duration::from_millis(4);
    b.push(0, write(2), late, 90000);
    b.push(1, write(3), late, 90000);
    assert!(!b.due(late));
    assert!(b.due(start + Duration::from_millis(5)));
    let batches = b.take();
    assert_eq!(batches[&0].len(), 1);
    let values: Vec<_> = batches[&1]
        .iter()
        .map(|c| match c {
            Call::Write(v, ..) => v[0],
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(values, [1, 3]);
    assert!(!b.due(start + Duration::from_secs(1)));
    let next = start + Duration::from_millis(100);
    for (group, us, expected) in [(1, 90000, 16), (1, 8000, 8), (1, 100, 5), (0, 90000, 5)] {
        b.push(group, write(4), next, us);
        assert_eq!(b.deadline, next + Duration::from_millis(expected));
        b.take();
    }
    let idle = next + Duration::from_secs(1);
    b.push(1, write(5), idle, 90000);
    assert_eq!(b.deadline, idle + Duration::from_millis(5));
    b.take();
    for n in 0..32 {
        b.push(0, write(n), idle, 0);
    }
    assert!(b.due(idle));
}

struct Client {
    waits: Vec<metrics::Waits>,
    paths: Vec<PathBuf>,
    readers: Budget,
    hot_pages: Vec<Arc<difference::HotPages>>,
    routes: routes::Routes,
    budget: pressure::Admission,
    calls: mpsc::Sender<(usize, Call)>,
    persisted: Vec<watch::Receiver<u64>>,
}
#[async_trait::async_trait]
impl Authority for Client {
    async fn replicate(&self, bytes: Vec<u8>) -> Result<()> {
        self.route(bytes).await.map(|_| ())
    }
    async fn replicate_projected(&self, bytes: Vec<u8>) -> Result<()> {
        // Keep the original owner even when the route changes after apply.
        let (group, index) = self.route(bytes).await?;
        self.waits[group]
            .projection
            .measure(wait_committed_projection(&self.persisted, group, index))
            .await
    }
    async fn barrier(&self) -> Result<()> {
        timeout(Duration::from_secs(6), async {
            let indexes = self.read_indexes().await?;
            self.wait_projection(indexes).await
        })
        .await
        .context("read barrier timed out")?
    }
    async fn difference_tail(
        &self,
        channel: u64,
        after: u64,
    ) -> Result<Option<regional::DifferenceTail>> {
        self.tail(channel, after).await
    }
}
async fn wait_committed_projection(
    positions: &[watch::Receiver<u64>],
    group: usize,
    index: u64,
) -> Result<()> {
    ensure!(index > 0, "missing committed index");
    let mut pos = positions
        .get(group)
        .context("unknown projection group")?
        .clone();
    timeout(Duration::from_secs(6), pos.wait_for(|n| *n >= index))
        .await
        .context("committed projection timed out")?
        .context("projector stopped")?;
    Ok(())
}
#[tokio::test]
async fn committed_projection_uses_only_original_group_and_exact_index() -> Result<()> {
    let (_other, rx0) = watch::channel(999);
    let (tx, rx1) = watch::channel(4);
    let slots = [rx0, rx1];
    let pending = wait_committed_projection(&slots, 1, 6);
    tokio::pin!(pending);
    assert!(timeout(Duration::from_millis(5), &mut pending)
        .await
        .is_err());
    tx.send_replace(5);
    assert!(timeout(Duration::from_millis(5), &mut pending)
        .await
        .is_err());
    tx.send_replace(6);
    pending.await?;
    drop(tx);
    assert!(wait_committed_projection(&slots, 1, 7).await.is_err());
    assert!(wait_committed_projection(&slots, 2, 7).await.is_err());
    assert!(wait_committed_projection(&slots, 0, 0).await.is_err());
    Ok(())
}
impl Client {
    async fn read_group(&self, group: usize) -> Result<u64> {
        let mut retry = false;
        loop {
            let (tx, rx) = oneshot::channel();
            self.calls
                .try_send((group, Call::Read(tx)))
                .map_err(|_| anyhow::anyhow!("read queue unavailable"))?;
            if retry {
                self.waits[group]
                    .retries
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if group == 0 {
                return Ok(rx.await?);
            }
            // A shard election can lose a ReadIndex. Only repeat this read,
            // with a fresh nonce, under the original shared deadline.
            match timeout(Duration::from_millis(300), rx).await {
                Ok(Ok(index)) => return Ok(index),
                Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(50)).await,
                Err(_) => (),
            }
            retry = true;
        }
    }

    async fn read_indexes(&self) -> Result<Vec<u64>> {
        // One future per group (at most 16). No detached retries on timeout.
        // try_join_all preserves group order even when replies arrive reversed.
        let reads = self
            .waits
            .iter()
            .enumerate()
            .map(|(group, waits)| waits.read.measure(self.read_group(group)));
        timeout(Duration::from_secs(6), futures::future::try_join_all(reads))
            .await
            .context("quorum read timed out")?
    }

    async fn wait_projection(&self, indexes: Vec<u64>) -> Result<()> {
        ensure!(
            indexes.len() == self.persisted.len(),
            "incomplete read vector"
        );
        let positions = self.persisted.iter().cloned().zip(indexes).enumerate().map(
            |(group, (mut pos, idx))| {
                self.waits[group].projection.measure(async move {
                    pos.wait_for(|n| *n >= idx).await?;
                    Ok(())
                })
            },
        );
        timeout(
            Duration::from_secs(6),
            futures::future::try_join_all(positions),
        )
        .await
        .context("read barrier timed out")??;
        Ok(())
    }
}

#[derive(Default)]
struct JournalStats {
    flushes: u64,
    replayable: u64,
    flush_micros: u64,
    recent_flush_us: u64,
    parallel_rounds: u64,
}

struct Node {
    journal: JournalStats,
    projection_stats: Arc<projection::Stats>,
    snapshots: BTreeMap<u64, (u64, u64, std::time::Instant)>,
    snapshot_timeouts: u64,
    forward: shard::Forward,
    config: Config,
    marker: u64,
    lag: pressure::Window,
    disk_guard: pressure::DiskGuard,
    archive: Option<archive::Job>,
    raw: RawNode<Disk>,
    outbound: BTreeMap<u64, net::Links>,
    send_budget: Arc<net::Limits>,
    reads: HashMap<Vec<u8>, Vec<Answer>>,
    writes: BTreeMap<u64, WriteAnswer>,
    nonce: u64,
    applied: watch::Sender<u64>,
}
// A worker owns its entire RawNode, including its SQLite connection.
// No calls into that group are possible until its Ready cycle finishes.
async fn drive_groups(nodes: &mut Vec<Node>, inbox: &mut net::Inbox) -> Result<()> {
    if nodes.len() == 1
        || !nodes
            .iter()
            .any(|n| !n.raw.raft.raft_log.unstable_entries().is_empty())
    {
        return nodes.iter_mut().try_for_each(Node::drive);
    }
    let mut workers = tokio::task::JoinSet::new();
    let mut eligible = [None; 16];
    // A remote coordinator must already be known in our persisted term.
    // No tick, election or owner rebinding can run until all workers join.
    let primary = &nodes[0].raw;
    let owner = (primary.raft.term, primary.raft.leader_id);
    let forwarding = primary.raft.state == StateRole::Follower
        && owner.1 != 0
        && primary.store().hard.term == owner.0
        && !primary.raft.has_pending_conf()
        && primary.raft.raft_log.unstable_snapshot().is_none();
    let mut active = 0u64;
    let mut error = None;
    let launch = |mut node: Node| {
        let result = node.drive();
        (node, result)
    };
    // During the first append, other groups' leaders may still be sending
    // their matching replication traffic. Keep the LOG lane moving without
    // extending the round after the first completion.
    for i in (0..nodes.len()).rev() {
        let node = &mut nodes[i];
        if !node.raw.raft.raft_log.unstable_entries().is_empty() && workers.len() < 4 {
            active |= 1 << node.config.group;
            let node = nodes.swap_remove(i);
            workers.spawn_blocking(move || launch(node));
        } else if node.raw.has_ready() {
            if let Err(e) = node.drive() {
                error = Some(e);
                break;
            }
        } else if node.raw.raft.state == StateRole::Follower && node.raw.raft.leader_id != 0 {
            let disk = node.raw.store();
            let last = node.raw.raft.raft_log.last_index();
            eligible[node.config.group] = Some(net::Idle::Follower {
                pending_end: (last > disk.applied
                    && disk.hard.term == node.raw.raft.term
                    && !node.raw.raft.has_pending_conf())
                .then_some(last),
                term: node.raw.raft.term,
                leader: node.raw.raft.leader_id,
            });
        } else if forwarding
            && node.config.group != 0
            && node.raw.raft.state == StateRole::Leader
            && node.raw.store().owner == owner
            && !node.raw.raft.has_pending_conf()
        {
            eligible[node.config.group] = Some(net::Idle::ShardLeader {
                coordinator: owner.1,
            });
        }
    }
    let mut intake = error.is_none();
    while !workers.is_empty() {
        tokio::select! {
            biased;
            result=workers.join_next()=>{
                intake=false;
                match result.expect("nonempty journal workers") {
                    Ok((node,outcome))=>{
                        nodes.push(node);
                        if let Err(e)=outcome {error.get_or_insert(e);}
                    }
                    Err(e)=>{error.get_or_insert(e.into());}
                }
            }
            next=inbox.idle_frame(&eligible), if intake && workers.len()<4 && eligible.iter().any(Option::is_some)=>{
                let Some((group,msg,_permit))=next else {intake=false;continue};
                eligible[group]=None;
                let i=nodes.iter().position(|n| n.config.group==group).expect("idle follower");
                #[cfg(test)]
                if group==1 && fixture_partition(nodes[i].config.node_id,msg.from) {continue}
                if msg.get_msg_type()==MessageType::MsgPropose {
                    if let Err(e)=nodes[i].receive_shard(msg,owner) {
                        eprintln!("shard request declined: {e}");
                        continue;
                    }
                    if !nodes[i].raw.has_ready() { continue; }
                } else if let Err(e)=nodes[i].raw.step(msg) {
                    eprintln!("raft step: {e}");
                    continue;
                }
                active |= 1 << group;
                let node=nodes.swap_remove(i);
                workers.spawn_blocking(move ||launch(node));
            }
        }
    }
    // Restore stable group addressing before observing the coordinator,
    // membership, projection or serving state. Fail closed on any error.
    nodes.sort_unstable_by_key(|n| n.config.group);
    if active.count_ones() > 1 {
        for node in nodes {
            if active & (1 << node.config.group) != 0 {
                node.journal.parallel_rounds = node.journal.parallel_rounds.saturating_add(1);
            }
        }
    }
    if let Some(e) = error {
        return Err(e);
    }
    Ok(())
}

impl Node {
    // A failed try_send proves the message was never handed to the
    // transport. A subsequent connection failure cannot prove this.
    fn enqueue(&self, m: &Message) -> Result<bool> {
        let class = net::lane(m);
        let len = m.encoded_len() + usize::from(self.config.groups > 1);
        ensure!(len <= FRAME_LIMIT, "oversized raft transfer");
        let links = self.outbound.get(&m.to).context("invalid voter route")?;
        let Some(permit) = self
            .send_budget
            .reserve(self.config.group, m.to, class, len)
        else {
            return Ok(false);
        };
        let mut data = Vec::with_capacity(len);
        if self.config.groups > 1 {
            data.push(self.config.group as u8);
        }
        m.encode(&mut data)?;
        Ok(links[class].try_send((Bytes::from(data), permit)).is_ok())
    }

    // A successful socket write is not proof of installation. Only Raft
    // responses can advance matched. Release a stalled snapshot for probing.
    fn expire_snapshots(&mut self, now: std::time::Instant) {
        let raw = &mut self.raw;
        self.snapshots.retain(|&peer, &mut (term, index, start)| {
            if raw.raft.state != StateRole::Leader
                || raw.raft.term != term
                || !raw.raft.prs().get(peer).is_some_and(|p| {
                    p.state == raft::ProgressState::Snapshot && p.pending_snapshot == index
                })
            {
                return false;
            }
            if now.saturating_duration_since(start) < Duration::from_secs(5) {
                return true;
            }
            raw.report_snapshot(peer, raft::SnapshotStatus::Failure);
            self.snapshot_timeouts = self.snapshot_timeouts.saturating_add(1);
            eprintln!(
                "snapshot timeout group={} peer={peer} term={term} index={index}",
                self.config.group
            );
            false
        });
    }

    fn send(&mut self, msgs: Vec<Message>) -> Result<()> {
        for m in msgs {
            if !self.enqueue(&m)? {
                if m.get_msg_type() == MessageType::MsgSnapshot {
                    self.raw
                        .report_snapshot(m.to, raft::SnapshotStatus::Failure);
                }
                self.raw.report_unreachable(m.to);
            } else if m.get_msg_type() == MessageType::MsgSnapshot {
                self.snapshots.insert(
                    m.to,
                    (
                        m.term,
                        m.get_snapshot().get_metadata().index,
                        std::time::Instant::now(),
                    ),
                );
            }
        }
        Ok(())
    }
    fn save(
        &mut self,
        must_sync: bool,
        entries: &[Entry],
        hs: Option<HardState>,
        committed: &[Entry],
    ) -> Result<()> {
        if entries.is_empty() && hs.is_none() && committed.is_empty() {
            return Ok(());
        }
        let mut configs = BTreeMap::new();
        for e in committed {
            if e.get_entry_type() == EntryType::EntryConfChangeV2 {
                let cc = ConfChangeV2::decode(e.data.as_slice())?;
                let cs = self.raw.apply_conf_change(&cc)?;
                eprintln!(
                    "membership index={} group={} voters={:?} learners={:?} outgoing={:?}",
                    e.index, self.config.group, cs.voters, cs.learners, cs.voters_outgoing
                );
                configs.insert(e.index, cs);
            }
        }
        let start = std::time::Instant::now();
        let replayable = self
            .raw
            .mut_store()
            .save_ready(must_sync, entries, hs, committed, &configs)?;
        if replayable {
            self.journal.replayable = self.journal.replayable.saturating_add(1);
        }
        let us = start.elapsed().as_micros() as u64;
        // Bound the influence of rare stalls on subsequent requests.
        self.journal.recent_flush_us = (7 * self.journal.recent_flush_us + us.min(64000)) / 8;
        self.journal.flushes = self.journal.flushes.saturating_add(1);
        self.journal.flush_micros = self.journal.flush_micros.saturating_add(us);
        for e in committed {
            if let (Some(ticket), _) = shard::Ticket::unpack(&e.context)? {
                if let Some((tx, _)) = self.forward.pending.remove(&ticket) {
                    // Exercise an ambiguous outcome after apply, before the RPC response.
                    #[cfg(test)]
                    if std::env::var("PRIVCHAT_PARTITION_FIXTURE").as_deref() == Ok("1")
                        && e.data
                            .windows(b"after-rejoin".len())
                            .any(|w| w == b"after-rejoin")
                        && std::fs::remove_file("drop-apply-receipt").is_ok()
                    {
                        continue;
                    }
                    let _ = tx.send(Ok(e.index));
                }
            }
        }
        Ok(())
    }
    fn drive(&mut self) -> Result<()> {
        while self.raw.has_ready() {
            let mut r = self.raw.ready();
            let before = self.raw.store().applied;
            if !r.snapshot().is_empty() {
                let hs = r
                    .hs()
                    .cloned()
                    .unwrap_or_else(|| self.raw.store().hard.clone());
                self.raw.mut_store().install(r.snapshot().clone(), hs)?;
                eprintln!(
                    "installed checkpoint {} group={}",
                    self.raw.store().floor(),
                    self.config.group
                );
            }
            let committed = r.take_committed_entries();
            let reads = r.take_read_states();
            // raft-rs separates leader replication traffic from messages
            // requiring stable storage. Let remote fsync overlap local fsync.
            // No vote receipt or client ACK can cross the flush below.
            self.send(r.take_messages())?;
            self.save(r.must_sync(), r.entries(), r.hs().cloned(), &committed)?;
            self.send(r.take_persisted_messages())?;
            let mut light = self.raw.advance_append(r);
            let hs = light.commit_index().map(|commit| {
                let mut hs = self.raw.store().hard.clone();
                hs.commit = commit;
                hs
            });
            self.save(false, &[], hs, &light.take_committed_entries())?;
            self.send(light.take_messages())?;
            if self.raw.store().applied > before {
                let index = self.raw.store().applied;
                self.raw.advance_apply_to(index);
                self.applied.send_replace(index);
                if self.raw.raft.state == StateRole::Leader {
                    while self
                        .writes
                        .first_key_value()
                        .is_some_and(|(&n, _)| n <= index)
                    {
                        let (n, tx) = self.writes.pop_first().unwrap();
                        let _ = tx.send(Ok(n));
                    }
                }
            }
            for state in reads {
                if let Some(waiters) = self.reads.remove(&state.request_ctx) {
                    for tx in waiters {
                        let _ = tx.send(state.index);
                    }
                }
            }
        }
        Ok(())
    }
    // One local MsgPropose produces distinct ordered entries, with one
    // AppendEntries round and one durable journal flush per voter.
    fn calls(&mut self, calls: Vec<Call>, path: &std::path::Path, persisted: u64) -> Result<()> {
        if self.raw.raft.leader_id == 0
            || (self.config.group == 0 && self.raw.raft.state != StateRole::Leader)
        {
            return Ok(());
        }
        let mut readers = Vec::new();
        // Include the current disk sample when sizing this batch. Keep the
        // previous warning for one more batch while recovering from a pause.
        let was_warning = self.disk_guard.band.warning;
        let writable = !self.lag.band.paused
            && calls.iter().any(|c| matches!(c, Call::Write(..)))
            && self.disk_guard.check(&self.config.pressure, path);
        let mut room = if writable {
            pressure::Headroom::new(
                &self.config.pressure,
                self.raw.store(),
                persisted,
                &self.forward,
            )?
        } else {
            pressure::Headroom::default()
        };
        let write_limit = if !writable {
            0
        } else if self.lag.band.warning || was_warning || self.disk_guard.band.warning {
            8
        } else {
            32
        };
        let mut entries = Vec::new();
        let mut replies: Vec<WriteAnswer> = Vec::new();
        let mut size = 0;
        for c in calls {
            match c {
                Call::Read(tx) => {
                    if self.forward.pending.values().any(|(p, _)| p.is_closed())
                        || self.writes.values().any(|p| p.is_closed())
                        || replies.iter().any(|p| p.is_closed())
                        || tx.is_closed()
                        || self.reads.len() >= 2048
                    {
                        continue;
                    }
                    readers.push(tx);
                }
                Call::Write(data, context, tx, _permit) => {
                    if tx.is_closed() {
                        continue;
                    }
                    if self.forward.pending.len() + self.writes.len() + entries.len() >= write_limit
                        || size + data.len() > FRAME_LIMIT / 2
                    {
                        let _ = tx.send(Err(regional::AdmissionRejected("write limit").into()));
                        continue;
                    }
                    let entry = Entry {
                        data,
                        context,
                        ..Default::default()
                    };
                    if !room.take(shard::proposal_bytes(&entry, self.config.group != 0)) {
                        self.lag.rejected = self.lag.rejected.saturating_add(1);
                        let _ =
                            tx.send(Err(regional::AdmissionRejected("projection budget").into()));
                        continue;
                    }
                    size += entry.data.len();
                    entries.push(entry);
                    replies.push(tx);
                }
            }
        }
        // All waiters arrived before this quorum round began.
        if !readers.is_empty() {
            let key = self.ticket().pack(&[]);
            self.reads.insert(key.clone(), readers);
            self.raw.read_index(key);
        }
        if entries.is_empty() {
            return Ok(());
        }
        let mut msg = Message::default();
        msg.set_msg_type(MessageType::MsgPropose);
        msg.from = self.raw.raft.id;
        msg.set_entries(entries);
        if self.config.group != 0 {
            return self.forward_batch(msg, replies);
        }
        let last = self.raw.raft.raft_log.last_index();
        if self.raw.raft.step(msg).is_ok()
            && self.raw.raft.raft_log.last_index() == last + replies.len() as u64
        {
            for (i, tx) in replies.into_iter().enumerate() {
                self.writes.insert(last + i as u64 + 1, tx);
            }
        }
        Ok(())
    }
}

// Drop all serving sockets, pooled connections and background jobs on a lost
// term. A fresh process reopens the same durable journal as a follower.
fn retire() -> ! {
    eprintln!("retiring regional writer");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = std::process::Command::new(std::env::current_exe().unwrap())
            .args(std::env::args_os().skip(1))
            .exec();
        eprintln!("cannot restart voter: {error}");
    }
    std::process::exit(75)
}

pub async fn run(
    file: String,
    cfg: ServerConfig,
    bind: String,
    keys: HashMap<String, String>,
) -> Result<()> {
    let mut c: Config = toml::from_str(&std::fs::read_to_string(file)?)?;
    c.validate(&bind)?;
    let metrics_tx = metrics::start(&c)?;
    let (tx, mut incoming) = net::inbox();
    let (lost, mut failures) = mpsc::channel(32);
    let (calls, mut commands) = mpsc::channel(256);
    let mut nodes = Vec::new();
    let mut positions = Vec::new();
    let mut cursors = Vec::new();
    let mut disks = Vec::new();
    for group in 0..c.groups {
        let config = Config { group, ..c.clone() };
        let path = config.path();
        ensure!(
            path.is_file()
                || (std::env::var("PRIVCHAT_RAFT_BOOTSTRAP").as_deref() == Ok("1")
                    && !path.parent().unwrap().join("owner").exists()),
            "missing voter journal, bootstrap only on a new machine"
        );
        let disk = Disk::open(
            &path,
            &format!("{}/{}", config.identity(), c.node_id),
            c.bootstrap(),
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
    let send_budget = net::Limits::new(c.groups, Some(c.peers.iter().map(|p| p.id)));
    let receive_budget = net::Limits::new(c.groups, None::<std::iter::Empty<u64>>);
    #[cfg(test)]
    let mut drop_snapshot = [c.node_id == 4
        && std::env::var("PRIVCHAT_SNAPSHOT_LOSS_FIXTURE").as_deref() == Ok("1");
        16];
    #[cfg(test)]
    let saturate = std::env::var_os("PRIVCHAT_PROJECTOR_FIXTURE").is_none()
        && std::env::var_os("PRIVCHAT_SNAPSHOT_LOSS_FIXTURE").is_none()
        && std::env::var("PRIVCHAT_PARTITION_FIXTURE").as_deref() == Ok("1");
    #[cfg(test)]
    let _snapshot_inbound = saturate.then(|| {
        let permits = [&send_budget, &receive_budget].map(|lanes| {
            let budget = lanes.total[net::SNAPSHOT].clone();
            let count = budget.available_permits();
            budget.try_acquire_many_owned(count as u32).unwrap()
        });
        (permits, net::hold_snapshot_slots(&tx[net::SNAPSHOT]))
    });
    let outbound = net::serve(&c, &cfg, tx, receive_budget.clone(), lost).await?;
    #[cfg(test)]
    let _snapshot_outbound = saturate.then(|| {
        outbound
            .values()
            .map(|links| net::hold_snapshot_slots(&links[net::SNAPSHOT]))
            .collect::<Vec<_>>()
    });
    for (config, disk) in disks {
        let voters = c.bootstrap();
        let preferred = voters[config.group % voters.len()] == c.node_id;
        // Keep fallback candidates on different election windows. Two
        // simultaneous pre-votes after a crash otherwise cost a second round.
        let backup = voters
            .iter()
            .find(|&&v| v != voters[config.group % voters.len()])
            == Some(&c.node_id);
        let rc = raft::Config {
            id: c.node_id,
            applied: disk.applied,
            pre_vote: true,
            check_quorum: true,
            election_tick: if config.group == 0 { 15 } else { 6 },
            min_election_tick: match (config.group, preferred) {
                (0, _) if c.groups == 1 => 15,
                (0, true) => 15,
                (0, false) => 21,
                (_, true) => 6,
                (_, false) if backup => 9,
                (_, false) => 13,
            },
            max_election_tick: match (config.group, preferred) {
                (0, true) if c.groups > 1 => 19,
                (0, _) => 30,
                (_, true) => 8,
                (_, false) if backup => 11,
                (_, false) => 18,
            },
            heartbeat_tick: if config.group == 0 { 2 } else { 1 },
            max_size_per_msg: FRAME_LIMIT as u64 / 2,
            max_inflight_msgs: 8,
            max_uncommitted_size: 8 * 1024 * 1024,
            max_committed_size_per_ready: 4 * 1024 * 1024,
            ..Default::default()
        };
        let (applied, _) = watch::channel(disk.applied);
        let (persisted, pos) = watch::channel(0);
        positions.push(pos);
        cursors.push(persisted);
        nodes.push(Node {
            projection_stats: Default::default(),
            snapshots: Default::default(),
            snapshot_timeouts: 0,
            journal: Default::default(),
            forward: Default::default(),
            marker: 0,
            lag: Default::default(),
            disk_guard: Default::default(),
            archive: None,
            config,
            applied,
            raw: RawNode::new(&rc, disk, &slog::Logger::root(slog::Discard, slog::o!()))?,
            outbound: outbound.clone(),
            send_budget: send_budget.clone(),
            reads: HashMap::new(),
            writes: BTreeMap::new(),
            nonce: 0,
        });
    }
    let client = Arc::new(Client {
        waits: nodes.iter().map(|_| metrics::Waits::default()).collect(),
        paths: nodes.iter().map(|n| n.config.path()).collect(),
        readers: Arc::new(tokio::sync::Semaphore::new(8)),
        hot_pages: (0..nodes.len())
            .map(|_| Arc::new(difference::HotPages::new(nodes.len())))
            .collect(),
        routes: (0..4096).map(|_| tokio::sync::RwLock::new(None)).collect(),
        budget: pressure::Admission::new(positions.len()),
        calls,
        persisted: positions,
    });
    let mut service = None;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut count = 0u64;
    let mut serving: Option<Vec<u64>> = None;
    let mut batches = Batches::new();
    loop {
        drive_groups(&mut nodes, &mut incoming).await?;
        let owner = (nodes[0].raw.raft.term, nodes[0].raw.raft.leader_id);
        let primary = nodes[0].raw.raft.state == StateRole::Leader;
        if serving
            .as_ref()
            .is_some_and(|active| !primary || active[0] != owner.0)
        {
            retire()
        }
        let mut ready = primary;
        for (i, n) in nodes.iter_mut().enumerate() {
            if i != 0 {
                n.bind_owner(owner)?;
                ready &= n.raw.store().owner == owner;
                // After applying the new term's prefix any remaining old
                // tickets can no longer commit. Release their waiters.
                let disk = n.raw.store();
                if disk.applied > 0 && disk.term(disk.applied)? == n.raw.raft.term {
                    n.forward.pending.retain(|t, _| t.term >= n.raw.raft.term);
                }
                if serving.is_some() && n.forward.pending.values().any(|(tx, _)| tx.is_closed()) {
                    eprintln!("unresolved shard proposal, fencing coordinator");
                    retire();
                }
            }
            let disk = n.raw.store();
            ready &= disk.applied > 0 && disk.term(disk.applied)? == disk.hard.term;
        }
        if serving.is_none() && ready {
            let terms = vec![owner.0; nodes.len()];
            eprintln!("regional leader node={} terms={terms:?}", c.node_id);
            serving = Some(terms.clone());
            regional::install(client.clone())?;
            let (cfg, bind, keys) = (cfg.clone(), bind.clone(), keys.clone());
            let projects: Vec<_> = nodes
                .iter()
                .enumerate()
                .map(|(i, n)| {
                    (
                        n.config.clone(),
                        terms[i],
                        n.applied.subscribe(),
                        cursors[i].clone(),
                        n.raw.store().floor(),
                        n.projection_stats.clone(),
                    )
                })
                .collect();
            let directory = client.clone();
            let plan = c.dir.join("partition.toml");
            service = Some(tokio::spawn(async move {
                let url = cfg.database_url.clone();
                let app = loop {
                    match ChatServer::new(cfg.clone()).await {
                        Ok(app) => break app,
                        Err(e) if e.to_string().contains("单实例门禁失败") => {
                            eprintln!("waiting for previous PostgreSQL writer: {e}");
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                        Err(e) => return Err(e.into()),
                    }
                };
                let (pool, mut workers) = projection::start(projects, &url).await?;
                let serve = async {
                    while let Err(e) = regional::barrier().await {
                        eprintln!("waiting for durable prefix: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    projection::repair_sequences(&pool, terms[0]).await?;
                    directory.load(&pool).await?;
                    tokio::select! {
                        result=app.run_msg(bind,keys)=>result?,
                        result=directory.monitor(plan)=>result?,
                    }
                    Ok::<_, anyhow::Error>(())
                };
                tokio::select! {
                    biased;
                    failure=workers.stopped()=>{
                        eprintln!("regional projection unavailable: {failure}");
                        retire()
                    }
                    result=serve=>result,
                }
            }));
        }
        if batches.due(tokio::time::Instant::now()) {
            for (g, batch) in batches.take() {
                let path = nodes[g].config.path();
                nodes[g].calls(batch, &path, *client.persisted[g].borrow())?;
            }
            continue;
        }
        tokio::select! {
            _=tick.tick()=>{
                count+=1;
                let mut sample=metrics_tx.as_ref().filter(|_|count%10==0).map(|_|metrics::Snapshot::new(&c,&send_budget,&receive_budget));
                for (i,node) in nodes.iter_mut().enumerate(){
                    node.raw.tick();
                    node.expire_snapshots(std::time::Instant::now());
                    if i>0 && serving.is_some() && count%2==0{
                        node.send_progress(owner,*client.persisted[i].borrow())?;
                    }
                    if count%10==0{
                        node.reads.retain(|_,v|v.iter().any(|tx|!tx.is_closed()));
                        let position=if serving.is_some(){Some(*client.persisted[i].borrow())}
                            else{node.forward.progress.filter(|(binding,_)|*binding==owner && *binding==node.raw.store().owner).map(|(_,p)|p)};
                        node.disk_guard.check(&c.pressure,&node.config.path());
                        let mut projection=None;
                        if let Some(persisted)=position.filter(|p|*p>0){
                            if node.raw.raft.state==StateRole::Leader{
                            if let Err(e)=node.maintain(&c,persisted).await{eprintln!("raft maintenance: {e:#}");}
                            }
                            let disk=node.raw.store();
                            let last=disk.last_index()?;
                            let pending=last.saturating_sub(persisted);
                            let bytes=disk.pending_bytes(persisted)?;
                            let (stalled,age,pressured)=node.lag.sample(&c.pressure,std::time::Instant::now(),persisted,last,bytes);
                            projection=Some((persisted,pending,bytes,stalled,age));
                            eprintln!("raft pending={pending} bytes={bytes} stalled_s={stalled} oldest_s={age} throttled={} group={i}",pressured);
                            eprintln!("raft node={} group={i} term={} committed={} applied={} persisted={persisted} checkpoint={}",c.node_id,disk.hard.term,disk.hard.commit,disk.applied,disk.floor());
                        }
                        let pages=&client.hot_pages[i];
                        pages.set_pressure(node.lag.band.warning || node.disk_guard.band.warning);
                        if let Some(sample)=sample.as_mut(){sample.record(node,projection,pages,&client.waits[i]);}
                    }
                }
                if let (Some(tx),Some(sample))=(&metrics_tx,sample){metrics::finish(tx,sample);}
                if service.as_ref().is_some_and(|j|j.is_finished()){
                    service.take().unwrap().await??;
                    return Ok(())
                }
            }
            Some((group,id))=failures.recv()=>{
                let node=&mut nodes[group];
                node.raw.report_unreachable(id);
            },
            Some(first)=incoming.recv()=>{
                let mut next = Some(first);
                let mut seen = 0u64;
                while let Some((group,m,_permit)) = next.take() {
                    if group != 0 && matches!(m.get_msg_type(),MessageType::MsgAppend|MessageType::MsgAppendResponse) {
                        seen |= 1 << group;
                        next = incoming.next_replication(net::lane(&m), seen);
                    }
                    #[cfg(test)]
                    if m.get_msg_type()==MessageType::MsgSnapshot && std::mem::take(&mut drop_snapshot[group]) {
                        eprintln!("fixture dropped snapshot group={group} from={}",m.from);
                        continue;
                    }
                    #[cfg(test)]
                    if group == 1 && fixture_partition(c.node_id, m.from) {
                        continue;
                    }
                    if matches!(m.get_msg_type(),MessageType::MsgPropose|MessageType::MsgReadIndex){
                        if let Err(e)=nodes[group].receive_shard(m,owner){eprintln!("shard request declined: {e}");}
                    }else if let Err(e)=nodes[group].raw.step(m){eprintln!("raft step: {e}");}
                }
            },
            _=tokio::time::sleep_until(batches.deadline), if !batches.writes.is_empty()=>{},
            Some((group,call))=commands.recv()=>{
                let now = tokio::time::Instant::now();
                let mut readers = BTreeMap::new();
                let available = 32 - batches.writes.len();
                for (g,next) in std::iter::once((group,call))
                    .chain(std::iter::from_fn(|| commands.try_recv().ok())).take(available) {
                    match next {
                        Call::Write(..) => batches.push(g,next,now,nodes[g].journal.recent_flush_us),
                        Call::Read(_) => readers.entry(g).or_insert_with(Vec::new).push(next),
                    }
                }
                for (g,batch) in readers {
                    let path=nodes[g].config.path();
                    nodes[g].calls(batch,&path,*client.persisted[g].borrow())?;
                }
            },
            _=tokio::signal::ctrl_c()=>return Ok(()),
            else=>bail!("voter stopped"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partition_v1_is_stable() {
        assert_eq!(
            [0, 1, 42, u64::MAX].map(channel_partition),
            [0, 1509, 1570, 3451]
        );
    }
    pub(super) fn fixture() -> Config {
        Config {
            node_id: 1,
            cluster: "dev".into(),
            region: "east".into(),
            dir: "tmp".into(),
            archive_dir: None,
            checkpoint_entries: 8,
            pressure: Default::default(),
            groups: 1,
            group: 0,
            peers: (1..=3)
                .map(|id| Peer {
                    id,
                    region: "east".into(),
                    addr: format!("127.0.0.1:{}", 9200 + id),
                    msg: format!("127.0.0.1:{}", 9300 + id),
                    pin: "test".into(),
                    spare: false,
                })
                .collect(),
        }
    }
    #[test]
    fn archive_retry_verifies_existing_bytes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = fixture();
        c.dir = dir.path().into();
        c.archive_dir = Some(c.dir.join("archive"));
        let archive = c.archive_dir.as_ref().unwrap();
        std::fs::create_dir(archive)?;
        let mut d = Disk::open(&c.path(), &format!("{}/1", c.identity()), c.bootstrap())?;
        let entry = Entry {
            index: 1,
            term: 1,
            ..Default::default()
        };
        d.save(
            &[entry.clone()],
            Some(HardState {
                term: 1,
                vote: 1,
                commit: 1,
            }),
            &[entry],
            &BTreeMap::new(),
        )?;
        let cert = archive::publish(c.clone(), 0, 1)?;
        assert_eq!(cert, archive::publish(c.clone(), 0, 1)?);
        let path = std::fs::read_dir(archive)?.next().unwrap()?.path();
        std::fs::write(path, b"truncated")?;
        assert!(archive::publish(c.clone(), 0, 1).is_err());
        assert!(archive::publish(c, 0, 2).is_err());
        assert_eq!((d.floor(), d.last_index()?), (0, 1));
        Ok(())
    }
    #[test]
    fn archive_chain_verifies_predecessor_before_replay() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = fixture();
        c.dir = dir.path().into();
        let destination = c.dir.join("archive");
        std::fs::create_dir(&destination)?;
        c.archive_dir = Some(destination.clone());
        let mut d = Disk::open(&c.path(), &format!("{}/1", c.identity()), c.bootstrap())?;
        let mut first = None;
        for index in 1..=5 {
            let mut e = Entry {
                index,
                term: 1,
                ..Default::default()
            };
            if index == 3 || index == 5 {
                e.context = archive::publish(c.clone(), d.floor(), index - 1)?.1;
                if index == 3 {
                    first = Some(std::fs::read_dir(&destination)?.next().unwrap()?.path());
                }
            }
            d.save(
                std::slice::from_ref(&e),
                Some(HardState {
                    term: 1,
                    vote: 1,
                    commit: index,
                }),
                std::slice::from_ref(&e),
                &BTreeMap::new(),
            )?;
        }
        let stage = archive::recover(c.clone(), 1, 4)?;
        let db = rusqlite::Connection::open(stage.file.path())?;
        let indexes: String =
            db.query_row("SELECT group_concat(idx) FROM log", [], |r| r.get(0))?;
        assert_eq!(indexes, "2,3,4");
        let first = first.unwrap();
        let mut data = std::fs::read(&first)?;
        *data.last_mut().unwrap() ^= 1;
        std::fs::write(&first, data)?;
        assert!(archive::recover(c.clone(), 1, 4).is_err());
        std::fs::remove_file(first)?;
        assert!(archive::recover(c.clone(), 1, 4).is_err());
        archive::recover(c, 2, 4)?;
        Ok(())
    }
    type TestQueue = mpsc::Receiver<(Bytes, net::Transfer)>;
    fn voters(group: usize) -> Result<(tempfile::TempDir, Vec<Node>, TestQueue)> {
        // A real three-voter group with an explicitly scheduled transport.
        let root = tempfile::tempdir()?;
        let (tx, queue) = mpsc::channel::<(Bytes, net::Transfer)>(128);
        let mut nodes = vec![];
        for id in 1..=3 {
            let config = Config {
                node_id: id,
                group,
                groups: 2,
                dir: root.path().join(id.to_string()),
                ..fixture()
            };
            let disk = Disk::open(
                &config.path(),
                &format!("{}/{id}", config.identity()),
                config.bootstrap(),
            )?;
            let rc = raft::Config {
                id,
                ..Default::default()
            };
            nodes.push(Node {
                projection_stats: Default::default(),
                snapshots: Default::default(),
                snapshot_timeouts: 0,
                journal: Default::default(),
                raw: RawNode::new(&rc, disk, &slog::Logger::root(slog::Discard, slog::o!()))?,
                forward: Default::default(),
                config,
                marker: 0,
                lag: Default::default(),
                disk_guard: Default::default(),
                archive: None,
                outbound: (1..=3)
                    .map(|v| (v, std::array::from_fn(|_| tx.clone())))
                    .collect(),
                send_budget: net::Limits::new(2, Some(1..=3)),
                reads: HashMap::new(),
                writes: BTreeMap::new(),
                nonce: 0,
                applied: watch::channel(0).0,
            });
        }
        Ok((root, nodes, queue))
    }
    fn pump(
        nodes: &mut [Node],
        queue: &mut mpsc::Receiver<(Bytes, net::Transfer)>,
        isolated: bool,
    ) -> Result<()> {
        for _ in 0..128 {
            for n in nodes.iter_mut() {
                n.drive()?
            }
            let Ok((buf, _)) = queue.try_recv() else {
                return Ok(());
            };
            let msg = Message::decode(&buf[1..])?;
            if isolated && msg.to == 1 {
                continue;
            }
            nodes[msg.to as usize - 1].raw.step(msg)?;
        }
        bail!("transport failed to drain")
    }

    #[tokio::test]
    async fn follower_persists_during_another_groups_blocked_append() -> Result<()> {
        blocked_neighbor(false).await
    }

    #[tokio::test]
    async fn follower_applies_durable_prefix_during_neighbor_flush() -> Result<()> {
        blocked_neighbor(true).await
    }

    async fn blocked_neighbor(commit_only: bool) -> Result<()> {
        let (_a, mut a, mut qa) = voters(0)?;
        let (_b, mut b, mut qb) = voters(1)?;
        a[0].raw.campaign()?;
        b[1].raw.campaign()?;
        pump(&mut a, &mut qa, false)?;
        pump(&mut b, &mut qb, false)?;
        let lock = rusqlite::Connection::open(a[0].config.path())?;
        lock.execute_batch("BEGIN IMMEDIATE")?;
        a[0].raw.propose(vec![], vec![])?;
        b[1].raw.propose(vec![], vec![])?;
        b[1].drive()?;
        let mut append = None;
        while let Ok((buf, _)) = qb.try_recv() {
            let msg = Message::decode(&buf[1..])?;
            if msg.to == 1 && msg.get_msg_type() == MessageType::MsgAppend {
                append = Some(msg);
            }
        }
        let mut append = append.context("no follower append")?;
        if commit_only {
            b[0].raw.step(append)?;
            b[0].drive()?;
            assert_eq!(b[0].raw.store().applied, 1);
            let (buf, _) = qb.try_recv()?;
            b[1].raw.step(Message::decode(&buf[1..])?)?;
            b[1].drive()?;
            let mut commit = None;
            while let Ok((buf, _)) = qb.try_recv() {
                let msg = Message::decode(&buf[1..])?;
                if msg.to == 1 && msg.get_msg_type() == MessageType::MsgAppend && msg.commit == 2 {
                    commit = Some(msg);
                }
            }
            append = commit.context("missing commit-only append")?;
            assert!(append.entries.is_empty());
        }
        let mut local = vec![a.remove(0), b.remove(0)];
        let (send, mut inbox) = net::inbox();
        let budget = net::Limits::new(2, None::<std::iter::Empty<u64>>);
        let deliver = async {
            // The group zero leader has emitted replication traffic and
            // cannot finish its own durable append while the lock is held.
            let (buf, _) = qa.recv().await.context("leader stopped")?;
            assert_eq!(
                Message::decode(&buf[1..])?.get_msg_type(),
                MessageType::MsgAppend
            );
            let permit = budget
                .reserve(1, 0, net::LOG, append.encoded_len())
                .unwrap();
            send[net::LOG].try_send((1, append, permit)).unwrap();
            let response = timeout(Duration::from_secs(2), qb.recv()).await;
            lock.execute_batch("ROLLBACK")?;
            let (buf, _) = response?.context("follower stopped")?;
            let receipt = Message::decode(&buf[1..])?;
            assert_eq!(receipt.get_msg_type(), MessageType::MsgAppendResponse);
            assert!(!receipt.reject);
            assert_eq!((receipt.from, receipt.to, receipt.index), (1, 2, 2));
            Ok::<_, anyhow::Error>(())
        };
        let (drive, delivery) = tokio::join!(drive_groups(&mut local, &mut inbox), deliver);
        delivery?;
        drive?;
        assert_eq!(
            local[1].raw.store().applied,
            if commit_only { 2 } else { 1 }
        );
        for (group, node) in local.iter().enumerate() {
            assert_eq!(node.config.group, group);
            assert_eq!(node.raw.store().last_index()?, 2);
            assert_eq!(node.journal.parallel_rounds, 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn shard_leader_forwards_only_bound_payload_during_coordinator_flush() -> Result<()> {
        let (_a, mut a, mut qa) = voters(0)?;
        let (_b, mut b, mut qb) = voters(1)?;
        a[0].raw.campaign()?;
        b[1].raw.campaign()?;
        pump(&mut a, &mut qa, false)?;
        pump(&mut b, &mut qb, false)?;
        let owner = (a[0].raw.raft.term, 1);
        b[1].bind_owner(owner)?;
        pump(&mut b, &mut qb, false)?;
        let base = b[1].raw.store().applied;
        a[0].raw.propose(vec![], vec![])?;
        a[0].drive()?;
        while let Ok((buf, _)) = qa.try_recv() {
            let msg = Message::decode(&buf[1..])?;
            if msg.to == 2 {
                a[1].raw.step(msg)?;
            }
        }
        assert!(!a[1].raw.raft.raft_log.unstable_entries().is_empty());
        let lock = rusqlite::Connection::open(a[1].config.path())?;
        lock.execute_batch("BEGIN IMMEDIATE")?;
        let mut msg = Message {
            from: 1,
            entries: vec![Entry {
                data: serde_json::to_vec(&regional::Image::Rejected)?,
                ..Default::default()
            }],
            ..Default::default()
        };
        msg.set_msg_type(MessageType::MsgPropose);
        let (tx, mut ack) = oneshot::channel();
        b[0].forward_batch(msg, vec![tx])?;
        let (buf, _) = qb.try_recv()?;
        let forwarded = Message::decode(&buf[1..])?;
        let (send, mut inbox) = net::inbox();
        let budget = net::Limits::new(2, None::<std::iter::Empty<u64>>);
        let permit = budget
            .reserve(1, 0, net::LOG, forwarded.encoded_len())
            .unwrap();
        send[net::LOG].try_send((1, forwarded, permit)).unwrap();
        let mut local = vec![a.remove(1), b.remove(1)];
        let observe = async {
            let result = timeout(Duration::from_secs(2), qb.recv()).await;
            lock.execute_batch("ROLLBACK")?;
            let (buf, _) = result?.context("missing replication")?;
            let replication = Message::decode(&buf[1..])?;
            assert_eq!(replication.get_msg_type(), MessageType::MsgAppend);
            assert_eq!(replication.entries[0].index, base + 1);
            Ok::<_, anyhow::Error>(())
        };
        let (drive, observed) = tokio::join!(drive_groups(&mut local, &mut inbox), observe);
        observed?;
        drive?;
        assert_eq!(local[1].raw.store().last_index()?, base + 1);
        assert_eq!(local[1].raw.store().applied, base);
        assert!(matches!(
            ack.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn parallel_journals_propagate_worker_failure_without_ack() -> Result<()> {
        let (_a, mut a, mut qa) = voters(0)?;
        let (_b, mut b, mut qb) = voters(1)?;
        a[0].raw.campaign()?;
        b[0].raw.campaign()?;
        pump(&mut a, &mut qa, false)?;
        pump(&mut b, &mut qb, false)?;
        let mut leaders = vec![a.remove(0), b.remove(0)];
        let broken = rusqlite::Connection::open(leaders[1].config.path())?;
        broken.execute_batch("CREATE TRIGGER fail_append BEFORE INSERT ON log BEGIN SELECT RAISE(ABORT,'fixture journal failure'); END;")?;
        let mut replies = Vec::new();
        for n in &mut leaders {
            let (tx, rx) = oneshot::channel();
            let idx = n.raw.store().last_index()? + 1;
            n.writes.insert(idx, tx);
            replies.push(rx);
            n.raw.propose(vec![], vec![])?;
        }
        let (_links, mut inbox) = net::inbox();
        let error = drive_groups(&mut leaders, &mut inbox).await.unwrap_err();
        assert!(format!("{error:#}").contains("fixture journal failure"));
        assert!(replies
            .iter_mut()
            .all(|rx| matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty))));
        assert!(leaders.iter().all(|n| n.journal.parallel_rounds == 1));
        assert_eq!(leaders[0].journal.flushes, leaders[1].journal.flushes + 1);
        assert_eq!(leaders[0].raw.store().last_index()?, 2);
        assert_eq!(
            broken.query_row("SELECT max(idx) FROM log", [], |row| row.get::<_, i64>(0))?,
            1
        );
        Ok(())
    }

    #[test]
    fn snapshot_timeout_only_releases_the_current_probe() -> Result<()> {
        let (_root, mut nodes, mut queue) = voters(1)?;
        nodes[1].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        let node = &mut nodes[1];
        let start = std::time::Instant::now();
        let term = node.raw.raft.term;
        let matched = node.raw.raft.prs().get(1).unwrap().matched;
        node.raw
            .raft
            .mut_prs()
            .get_mut(1)
            .unwrap()
            .become_snapshot(20);
        for (t, i) in [(term - 1, 20), (term, 19), (term, 20)] {
            node.snapshots.insert(1, (t, i, start));
            node.expire_snapshots(start + Duration::from_secs(4));
            assert_eq!(node.snapshot_timeouts, 0);
            node.expire_snapshots(start + Duration::from_secs(5));
            assert!(node.snapshots.is_empty());
        }
        assert_eq!(node.snapshot_timeouts, 1);
        let progress = node.raw.raft.prs().get(1).unwrap();
        assert_eq!(progress.state, raft::ProgressState::Probe);
        assert_eq!(progress.matched, matched);
        Ok(())
    }

    #[test]
    fn full_shard_queue_rejects_only_unsent_tickets() -> Result<()> {
        let (_root, mut nodes, mut queue) = voters(1)?;
        nodes[1].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        let owner = (7, 1);
        nodes[1].bind_owner(owner)?;
        pump(&mut nodes, &mut queue, false)?;
        let before = nodes[0].raw.store().applied;
        let (send, mut held) = mpsc::channel(1);
        let original =
            std::mem::replace(&mut nodes[0].outbound.get_mut(&2).unwrap()[net::LOG], send);
        let mut msg = Message {
            from: 1,
            entries: vec![Entry {
                data: serde_json::to_vec(&regional::Image::Rejected)?,
                ..Default::default()
            }],
            ..Default::default()
        };
        msg.set_msg_type(MessageType::MsgPropose);
        let (tx, mut first) = oneshot::channel();
        nodes[0].forward_batch(msg.clone(), vec![tx])?;
        let available = nodes[0].send_budget.total[net::LOG].available_permits();
        let (tx, mut second) = oneshot::channel();
        nodes[0].forward_batch(msg.clone(), vec![tx])?;
        assert!(second
            .try_recv()?
            .unwrap_err()
            .is::<regional::AdmissionRejected>());
        assert_eq!(
            available,
            nodes[0].send_budget.total[net::LOG].available_permits()
        );
        assert_eq!(nodes[0].forward.pending.len(), 1);
        let (payload, _permit) = held.try_recv()?;
        nodes[0].outbound.get_mut(&2).unwrap()[net::LOG] = original;
        let _exhausted = nodes[0].send_budget.total[net::LOG]
            .clone()
            .try_acquire_many_owned(available as u32)?;
        let (tx, mut third) = oneshot::channel();
        nodes[0].forward_batch(msg, vec![tx])?;
        assert!(third
            .try_recv()?
            .unwrap_err()
            .is::<regional::AdmissionRejected>());
        assert_eq!(nodes[0].forward.queue_refusals, 2);
        assert_eq!(nodes[0].forward.pending.len(), 1);
        // Queue acceptance and a subsequent connectivity error are both
        // insufficient evidence of the original proposal's outcome.
        nodes[0].raw.report_unreachable(2);
        assert!(matches!(
            first.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        nodes[1].receive_shard(Message::decode(&payload[1..])?, owner)?;
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(first.try_recv()??, before + 1);
        assert!(nodes[0].forward.pending.is_empty());
        Ok(())
    }

    #[test]
    fn snapshot_saturation_preserves_election_heartbeats_reads_and_replication() -> Result<()> {
        let (root, mut nodes, mut queue) = voters(0)?;
        // Saturate both the message slots and byte permits for each voter.
        let mut held = vec![];
        let mut hot = vec![];
        for node in &mut nodes {
            // Group 1 also exhausts its control and replication allowances
            // to both peers. Group 0 must still elect and commit.
            for peer in 1..=3 {
                if peer == node.config.node_id {
                    continue;
                }
                for class in [net::CONTROL, net::LOG] {
                    while let Some(permit) = node.send_budget.reserve(1, peer, class, 1024) {
                        hot.push(permit);
                    }
                }
            }
            assert_eq!(node.send_budget.refused(1), 4);
            let (tx, rx) = mpsc::channel(1);
            for links in node.outbound.values_mut() {
                links[net::SNAPSHOT] = tx.clone();
            }
            let mut snap = Message {
                to: node.config.node_id % 3 + 1,
                ..Default::default()
            };
            snap.set_msg_type(MessageType::MsgSnapshot);
            assert!(node.enqueue(&snap)?);
            assert!(!node.enqueue(&snap)?);
            let budget = node.send_budget.total[net::SNAPSHOT].clone();
            let permits = budget.available_permits();
            held.push((rx, budget.try_acquire_many_owned(permits as u32)?));
            assert_eq!(node.send_budget.total[net::SNAPSHOT].available_permits(), 0);
        }
        nodes[0].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        let term = nodes[0].raw.raft.term;
        for _ in 0..50 {
            for node in &mut nodes {
                node.raw.tick();
            }
            pump(&mut nodes, &mut queue, false)?;
            assert!(nodes
                .iter()
                .all(|n| n.raw.raft.leader_id == 1 && n.raw.raft.term == term));
        }
        let before = nodes[0].raw.store().applied;
        let data = serde_json::to_vec(&regional::Image::Rejected)?;
        let permit = pressure::Admission::new(1).reserve(0, data.len())?;
        let (write, mut ack) = oneshot::channel();
        let (read, mut index) = oneshot::channel();
        nodes[0].calls(
            vec![Call::Read(read), Call::Write(data, vec![], write, permit)],
            root.path(),
            before,
        )?;
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(index.try_recv()?, before);
        assert_eq!(ack.try_recv()??, before + 1);
        assert!(nodes.iter().all(|n| n.raw.store().applied == before + 1));
        assert!(held.iter().all(|(rx, _)| rx.len() == 1));
        assert_eq!(hot.len(), 3 * 2 * (16 + 8));
        assert!(nodes.iter().all(|n| n.send_budget.refused(0) == 0));
        Ok(())
    }

    #[test]
    fn disk_and_projection_pressure_preserve_quorum_reads_and_ramp_writes() -> Result<()> {
        let (root, mut nodes, mut queue) = voters(0)?;
        nodes[0].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        let budget = pressure::Admission::new(1);
        let mut run = |nodes: &mut [Node], count: usize, expected: usize| -> Result<()> {
            let before = nodes[0].raw.store().applied;
            let (read, mut observed) = oneshot::channel();
            let mut calls = vec![Call::Read(read)];
            let mut receipts = Vec::new();
            for _ in 0..count {
                let bytes = serde_json::to_vec(&regional::Image::Rejected)?;
                let permit = budget.reserve(0, bytes.len())?;
                let (tx, rx) = oneshot::channel();
                calls.push(Call::Write(bytes, vec![], tx, permit));
                receipts.push(rx);
            }
            nodes[0].calls(calls, root.path(), before)?;
            pump(nodes, &mut queue, false)?;
            assert_eq!(observed.try_recv()?, before);
            assert_eq!(nodes[0].raw.store().applied, before + expected as u64);
            for (i, mut receipt) in receipts.into_iter().enumerate() {
                if i < expected {
                    assert_eq!(receipt.try_recv()??, before + i as u64 + 1);
                } else {
                    assert!(receipt
                        .try_recv()?
                        .unwrap_err()
                        .to_string()
                        .contains("rejected before Raft"));
                }
            }
            Ok(())
        };
        let reserve = fs2::available_space(root.path())? / 10 * 9;
        nodes[0].config.pressure = toml::from_str(&format!("min_free_bytes={reserve}"))?;
        run(&mut nodes, 9, 8)?;
        nodes[0].config.pressure = toml::from_str("min_free_bytes=9223372036854775807")?;
        run(&mut nodes, 9, 0)?;
        assert!(nodes[0].disk_guard.band.paused);
        nodes[0].config.pressure = Default::default();
        run(&mut nodes, 9, 8)?;
        run(&mut nodes, 9, 8)?;
        run(&mut nodes, 9, 9)?;
        let limits = toml::from_str("pending_entries=100")?;
        for (pending, accepted) in [(80, 8), (100, 0), (70, 0), (60, 8), (59, 9)] {
            nodes[0]
                .lag
                .sample(&limits, std::time::Instant::now(), 0, pending, 1);
            run(&mut nodes, 9, accepted)?;
        }
        Ok(())
    }

    #[test]
    fn between_samples_admission_bounds_local_writes_and_allows_reads() -> Result<()> {
        let (root, mut nodes, mut queue) = voters(0)?;
        nodes[0].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        let base = nodes[0].raw.store().applied;
        let budget = pressure::Admission::new(1);
        let proposal = || -> Result<_> {
            let data = serde_json::to_vec(&regional::Image::Rejected)?;
            let permit = budget.reserve(0, data.len())?;
            let (reply, rx) = oneshot::channel();
            Ok((Call::Write(data, vec![], reply, permit), rx))
        };
        nodes[0].config.pressure = toml::from_str("pending_entries=2")?;
        let (first, mut first_ack) = proposal()?;
        let (second, mut second_ack) = proposal()?;
        let (over, mut over_ack) = proposal()?;
        nodes[0].calls(vec![first, second, over], root.path(), base)?;
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(first_ack.try_recv()??, base + 1);
        assert_eq!(second_ack.try_recv()??, base + 2);
        assert!(over_ack
            .try_recv()?
            .unwrap_err()
            .to_string()
            .contains("rejected before Raft"));
        // No pressure tick or projection progress since the previous batch.
        let (over, mut over_ack) = proposal()?;
        let (read, mut index) = oneshot::channel();
        nodes[0].calls(vec![over, Call::Read(read)], root.path(), base)?;
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(index.try_recv()?, base + 2);
        assert!(over_ack
            .try_recv()?
            .unwrap_err()
            .to_string()
            .contains("rejected before Raft"));
        assert_eq!(nodes[0].lag.rejected, 2);
        let (next, mut ack) = proposal()?;
        nodes[0].calls(vec![next], root.path(), base + 2)?;
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(ack.try_recv()??, base + 3);
        Ok(())
    }

    #[test]
    fn forwarded_proposal_reserves_bytes_before_local_append() -> Result<()> {
        let (root, mut nodes, mut queue) = voters(1)?;
        nodes[1].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        let owner = (7, 1);
        nodes[1].bind_owner(owner)?;
        pump(&mut nodes, &mut queue, false)?;
        let base = nodes[0].raw.store().applied;
        let budget = pressure::Admission::new(2);
        let data = serde_json::to_vec(&regional::Image::Rejected)?;
        let bytes = shard::proposal_bytes(
            &Entry {
                data: data.clone(),
                ..Default::default()
            },
            true,
        );
        nodes[0].config.pressure = toml::from_str(&format!("pending_bytes={bytes}"))?;
        let proposal = || -> Result<_> {
            let (tx, rx) = oneshot::channel();
            Ok((
                Call::Write(data.clone(), vec![], tx, budget.reserve(1, data.len())?),
                rx,
            ))
        };
        let (one, mut ack) = proposal()?;
        nodes[0].calls(vec![one], root.path(), base)?;
        let (two, mut denied) = proposal()?;
        nodes[0].calls(vec![two], root.path(), base)?;
        assert!(denied
            .try_recv()?
            .unwrap_err()
            .to_string()
            .contains("rejected before Raft"));
        assert_eq!(nodes[0].raw.store().last_index()?, base);
        assert_eq!(nodes[0].forward.pending.len(), 1);
        let (buf, _) = queue.try_recv()?;
        let msg = Message::decode(&buf[1..])?;
        assert_eq!(msg.entries.len(), 1);
        nodes[1].receive_shard(msg, owner)?;
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(ack.try_recv()??, base + 1);
        assert!(nodes[0].forward.pending.is_empty());
        assert!(nodes[0].raw.store().pending_bytes(base)? <= bytes);
        let (next, mut next_ack) = proposal()?;
        nodes[0].calls(vec![next], root.path(), base + 1)?;
        let (buf, _) = queue.try_recv()?;
        nodes[1].receive_shard(Message::decode(&buf[1..])?, owner)?;
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(next_ack.try_recv()??, base + 2);
        Ok(())
    }

    #[test]
    fn shard_pressure_refusal_is_fenced_and_consumes_the_batch() -> Result<()> {
        let (_root, mut nodes, mut queue) = voters(1)?;
        nodes[1].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        let owner = (7, 1);
        nodes[1].bind_owner(owner)?;
        pump(&mut nodes, &mut queue, false)?;
        let base = nodes[1].raw.store().applied;
        let entry = Entry {
            data: serde_json::to_vec(&regional::Image::Rejected)?,
            ..Default::default()
        };
        let mut proposal = Message {
            from: 1,
            entries: vec![entry.clone(), entry],
            ..Default::default()
        };
        proposal.set_msg_type(MessageType::MsgPropose);
        let (a, mut first) = oneshot::channel();
        let (b, mut second) = oneshot::channel();
        nodes[0].forward_batch(proposal.clone(), vec![a, b])?;
        let (buf, _) = queue.try_recv()?;
        let request = Message::decode(&buf[1..])?;
        nodes[1].lag.band.paused = true;
        nodes[1].receive_shard(request.clone(), owner)?;
        let (buf, _) = queue.try_recv()?;
        let refusal = Message::decode(&buf[1..])?;
        assert!(refusal.reject);
        let mut wrong_peer = refusal.clone();
        wrong_peer.from = 3;
        nodes[0].receive_shard(wrong_peer, owner)?;
        nodes[0].receive_shard(refusal.clone(), (8, 1))?;
        let mut truncated = refusal.clone();
        truncated.context.pop();
        nodes[0].receive_shard(truncated, owner)?;
        let mut unknown = refusal.clone();
        *unknown.context.last_mut().unwrap() ^= 64;
        nodes[0].receive_shard(unknown, owner)?;
        assert_eq!(nodes[0].forward.pending.len(), 2);
        nodes[0].receive_shard(refusal.clone(), owner)?;
        assert!(nodes[0].forward.pending.is_empty());
        for rx in [&mut first, &mut second] {
            assert!(rx
                .try_recv()?
                .unwrap_err()
                .is::<regional::AdmissionRejected>());
        }
        nodes[1].lag.band.paused = false;
        nodes[1].receive_shard(request, owner)?;
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(nodes[1].raw.store().last_index()?, base);
        let (a, mut first) = oneshot::channel();
        let (b, mut second) = oneshot::channel();
        nodes[0].forward_batch(proposal, vec![a, b])?;
        nodes[0].receive_shard(refusal, owner)?;
        assert_eq!(nodes[0].forward.pending.len(), 2);
        assert_eq!(nodes[0].forward.refusals, 2);
        let (buf, _) = queue.try_recv()?;
        let retry = Message::decode(&buf[1..])?;
        nodes[1].receive_shard(retry.clone(), owner)?;
        // Even pressure arriving after a successful append cannot turn
        // the duplicate into a definitive negative receipt.
        nodes[1].lag.band.paused = true;
        nodes[1].receive_shard(retry, owner)?;
        assert!(queue.is_empty());
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(first.try_recv()??, base + 1);
        assert_eq!(second.try_recv()??, base + 2);
        Ok(())
    }

    #[test]
    fn all_voters_recover_ack_from_durable_append_without_derived_prefix() -> Result<()> {
        let (root, mut nodes, mut queue) = voters(0)?;
        nodes[0].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        let before = nodes[0].raw.store().applied;
        let data = difference::tests::entry(before + 1, 1).data;
        let permit = pressure::Admission::new(1).reserve(0, data.len())?;
        let (reply, mut ack) = oneshot::channel();
        nodes[0].calls(
            vec![Call::Write(data.clone(), vec![], reply, permit)],
            root.path(),
            before,
        )?;
        nodes[0].drive()?;
        // Deliver both appends but hold their receipts. Save the last FULL
        // state of each voter, before any of them learn the new commit index.
        for _ in 0..2 {
            let (buf, _) = queue.try_recv()?;
            let msg = Message::decode(&buf[1..])?;
            assert_eq!(msg.get_msg_type(), MessageType::MsgAppend);
            let n = &mut nodes[msg.to as usize - 1];
            n.raw.step(msg)?;
            n.drive()?;
        }
        for n in &nodes {
            assert_eq!(n.raw.store().hard.commit, before);
            assert_eq!(n.raw.store().last_index()?, before + 1);
            let image = n.config.dir.join("restart/raft.sqlite");
            std::fs::create_dir_all(image.parent().unwrap())?;
            rusqlite::Connection::open(n.config.path())?
                .execute("VACUUM INTO ?1", [image.to_str().unwrap()])?;
        }
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(ack.try_recv()??, before + 1);
        assert!(nodes
            .iter()
            .all(|n| n.raw.store().applied == before + 1 && n.journal.replayable == 1));
        // Simulate loss of the replayable WAL suffix on every voter. A
        // restart cannot publish the tail until another quorum commits it.
        for n in &mut nodes {
            let id = n.config.node_id;
            let disk = Disk::open(
                &n.config.dir.join("restart/raft.sqlite"),
                &format!("{}/{id}", n.config.identity()),
                n.config.bootstrap(),
            )?;
            assert_eq!(disk.applied, before);
            let rc = raft::Config {
                id,
                applied: before,
                ..Default::default()
            };
            n.raw = RawNode::new(&rc, disk, &slog::Logger::root(slog::Discard, slog::o!()))?;
            n.applied = watch::channel(before).0;
        }
        nodes[1].raw.campaign()?;
        nodes[1].drive()?;
        assert_eq!(nodes[1].raw.store().applied, before);
        pump(&mut nodes, &mut queue, false)?;
        for n in &nodes {
            assert!(n.raw.store().applied > before + 1);
            let db = rusqlite::Connection::open(n.config.dir.join("restart/raft.sqlite"))?;
            let (count,pts,idx,raw):(u64,u64,u64,Vec<u8>)=db.query_row(
                "SELECT count(*),t.pts,t.idx,l.data FROM timeline t JOIN log l USING(idx) WHERE t.channel=7",[],
                |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
            assert_eq!((count, pts, idx), (1, 1, before + 1));
            assert_eq!(Entry::decode(raw.as_slice())?.data, data);
        }
        Ok(())
    }

    #[test]
    fn quorum_commit_without_leader_apply_cannot_ack() -> Result<()> {
        let (root, mut nodes, mut queue) = voters(0)?;
        nodes[0].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        let before = nodes[0].raw.store().applied;
        let bytes = serde_json::to_vec(&regional::Image::Rejected)?;
        let permit = pressure::Admission::new(1).reserve(0, bytes.len())?;
        let (reply, mut ack) = oneshot::channel();
        nodes[0].calls(
            vec![Call::Write(bytes, vec![], reply, permit)],
            root.path(),
            before,
        )?;
        nodes[0].drive()?;
        // Deliver durable follower receipts, but stop before the leader drives Ready.
        for _ in 0..32 {
            let (buf, _) = queue.try_recv()?;
            let msg = Message::decode(&buf[1..])?;
            let n = &mut nodes[msg.to as usize - 1];
            n.raw.step(msg)?;
            if n.raw.raft.id != 1 {
                n.drive()?;
            }
            if nodes[0].raw.raft.raft_log.committed > before {
                break;
            }
        }
        assert_eq!(nodes[0].raw.raft.raft_log.committed, before + 1);
        assert_eq!(nodes[0].raw.store().applied, before);
        assert!(matches!(
            ack.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        nodes[0].drive()?;
        assert_eq!(nodes[0].raw.store().applied, before + 1);
        assert_eq!(ack.try_recv()??, before + 1);
        Ok(())
    }
    #[test]
    fn routed_proposal_requires_local_apply_and_cannot_cross_bindings() -> Result<()> {
        let (_root, mut nodes, mut queue) = voters(1)?;
        nodes[1].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        let owner = (7, 1);
        nodes[1].bind_owner(owner)?;
        pump(&mut nodes, &mut queue, false)?;
        assert!(nodes.iter().all(|n| n.raw.store().owner == owner));
        let before = nodes[1].raw.store().applied;
        let (reply, mut ack) = oneshot::channel();
        let mut proposal = Message {
            from: 1,
            entries: vec![Entry {
                data: serde_json::to_vec(&regional::Image::Rejected)?,
                ..Default::default()
            }],
            ..Default::default()
        };
        proposal.set_msg_type(MessageType::MsgPropose);
        nodes[0].forward_batch(proposal, vec![reply])?;
        let (buf, _) = queue.try_recv()?;
        let msg = Message::decode(&buf[1..])?;
        nodes[1].receive_shard(msg.clone(), owner)?;
        nodes[1].receive_shard(msg.clone(), owner)?;
        pump(&mut nodes, &mut queue, true)?;
        assert_eq!(nodes[1].raw.store().applied, before + 1);
        assert_eq!(nodes[0].raw.store().applied, before);
        assert!(matches!(
            ack.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        for _ in 0..12 {
            nodes[1].raw.tick();
            pump(&mut nodes, &mut queue, false)?;
            if nodes[0].raw.store().applied > before {
                break;
            }
        }
        assert_eq!(ack.try_recv()??, before + 1);
        nodes[1].bind_owner((8, 3))?;
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(nodes[1].raw.store().owner, (8, 3));
        nodes[1].receive_shard(msg.clone(), owner)?;
        nodes[1].receive_shard(msg, (8, 3))?;
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(nodes[1].raw.store().last_index()?, before + 2);
        Ok(())
    }
    #[test]
    fn fixed_regional_voters_only() {
        let mut c = fixture();
        let local = "127.0.0.1:9301";
        c.validate(local).unwrap();
        let identity = c.identity();
        c.peers.reverse();
        c.validate(local).unwrap();
        assert_eq!(identity, c.identity());
        assert!(c.validate("127.0.0.1:9302").is_err());
        c.peers[1].region = "west".into();
        assert!(c.validate(local).is_err());
        c.peers[1].region = "east".into();
        c.peers[2].id = 2;
        assert!(c.validate(local).is_err());
        c.peers.pop();
        assert!(c.validate(local).is_err());
    }
}

#[cfg(test)]
fn fixture_partition(node: u64, from: u64) -> bool {
    if std::env::var("PRIVCHAT_PARTITION_FIXTURE").as_deref() != Ok("1") {
        return false;
    }
    let Ok(mode) = std::fs::read_to_string("isolate-shard") else {
        return false;
    };
    if mode != "all" && mode != node.to_string() && mode != from.to_string() {
        return false;
    }
    let marker = format!("dropped-{mode}-{node}");
    if !std::path::Path::new(&marker).exists() {
        std::fs::write(marker, b"1").expect("partition fixture marker");
    }
    true
}
