//! Raft execution and bounded concurrent WAL workers for one region.
//! The caller supplies a business image inspector. The runtime has no
//! dependency on the server process, database or RPC handlers.
use super::{
    kernel,
    storage::{self, Disk, Inspect},
};
use anyhow::{ensure, Context, Result};
use kernel::{
    batching::{Answer, Batches, Call},
    config::Config,
    forward::WriteAnswer,
    log_context, metrics, net, plan_file, pressure, projector,
    routing::ReadPosition,
};
use prost::Message as _;
use raft::{prelude::*, RawNode, StateRole, Storage};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{mpsc, watch};

#[path = "coordinator.rs"]
pub mod coordinator;
#[path = "region/archive.rs"]
pub mod archive;
#[path = "region/membership.rs"]
mod membership;
#[path = "region/shard.rs"]
mod shard;

#[derive(Default)]
pub struct JournalStats {
    pub queue: metrics::Flush,
    pub dispatch: metrics::Flush,
    pub full: metrics::Flush,
    pub append: metrics::AppendMix,
    pub apply: metrics::Flush,
    pub flushes: u64,
    pub replayable: u64,
    pub flush_micros: u64,
    pub recent_flush_us: u64,
    pub paired_dispatches: u64,
    pub mixed_receipts: u64,
    pub standalone_receipt_batches: u64,
    pub queued_receipt_merges: u64,
    pub parallel_rounds: u64,
    pub overlapping_reads: u64,
    pub draining_read_replies: u64,
    pub draining_read_probes: u64,
    pub overlapping_responses: u64,
    pub overlapping_commits: u64,
    pub previous_tail_completions: u64,
    pub channel_batches: u64,
    pub channel_batch_entries: u64,
}

#[derive(PartialEq, Eq)]
pub struct EagerTail {
    pub applied: u64,
    pub term: u64,
    pub last: u64,
}

impl EagerTail {
    // Bound the extra work scheduled while a neighboring group is busy.
    // A mixed batch still earns just one completion slot, like a single entry.
    pub fn saved(applied: u64, entries: &[Entry]) -> Option<Self> {
        let term = entries.first()?.term;
        if entries.len() > 32 {
            return None;
        }
        let mut last = applied;
        let mut remaining = 256usize * 1024;
        for entry in entries {
            last = last.checked_add(1)?;
            remaining = remaining.checked_sub(entry.encoded_len())?;
            if entry.term != term || entry.index != last || !log_context::ordinary_entry(entry) {
                return None;
            }
        }
        Some(Self {
            applied,
            term,
            last,
        })
    }
}

pub struct Node<C: Inspect> {
    pub eager_tail: Option<EagerTail>,
    pub journal: JournalStats,
    pub projection_stats: Arc<projector::Stats>,
    pub snapshots: BTreeMap<u64, (u64, u64, std::time::Instant)>,
    pub snapshot_timeouts: u64,
    pub forward: kernel::forward::Forward,
    pub config: Config,
    pub marker: u64,
    pub lag: pressure::Window,
    pub disk_guard: pressure::DiskGuard,
    pub index_guard: pressure::IndexGuard,
    pub archive: Option<archive::Job>,
    pub raw: RawNode<Disk<C>>,
    pub outbound: BTreeMap<u64, net::Links>,
    pub send_budget: Arc<net::Limits>,
    pub reads: HashMap<Vec<u8>, Vec<Answer>>,
    pub writes: BTreeMap<u64, WriteAnswer>,
    pub applied: watch::Sender<u64>,
}
// A worker owns its entire RawNode, including its WAL writer.
// No calls into that group are possible until its Ready cycle finishes.
pub async fn drive_groups<C: Inspect + 'static>(
    nodes: &mut Vec<Node<C>>,
    inbox: &mut net::Inbox,
) -> Result<()> {
    if nodes.len() == 1 {
        return nodes[0].drive_with_marker();
    }
    if !nodes.iter().any(Node::needs_journal) {
        return nodes.iter_mut().try_for_each(Node::drive);
    }
    // Do not schedule another blocking worker on the ordinary fast path.
    // A round still outstanding after a tick can delay unrelated commits.
    let slow_after = tokio::time::Instant::now() + Duration::from_millis(100);
    let mut workers = tokio::task::JoinSet::new();
    // Never run a fifth journal inline. A blocked WAL writer must not
    // prevent the runtime from polling the other groups' completions.
    let mut deferred = Vec::new();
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
    let launch = |mut node: Node<C>| {
        let result = node.drive_with_marker();
        (node, result)
    };
    // During the first append, other groups' leaders may still be sending
    // their matching replication traffic. Keep the LOG lane moving without
    // extending the round after the first completion.
    for i in (0..nodes.len()).rev() {
        let node = &mut nodes[i];
        if node.needs_journal() {
            let node = nodes.swap_remove(i);
            if workers.len() < 4 {
                active |= 1 << node.config.group;
                workers.spawn_blocking(move || launch(node));
            } else {
                deferred.push(node);
            }
        } else if node.raw.has_ready() {
            if let Err(e) = node.drive() {
                error = Some(e);
                break;
            }
        } else if node.raw.raft.state == StateRole::Follower && node.raw.raft.leader_id != 0 {
            let disk = node.raw.store();
            let last = node.raw.raft.raft_log.last_index();
            eligible[node.config.group] = Some(net::Idle::Follower {
                local: node.raw.raft.id,
                read_ceiling: (disk.hard.term == node.raw.raft.term
                    && disk.members.voters_outgoing.is_empty()
                    && disk.members.voters.contains(&node.raw.raft.leader_id)
                    && disk.members.voters.contains(&node.raw.raft.id)
                    && !node.raw.raft.has_pending_conf())
                .then_some(disk.applied),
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
    // Once LOG intake closes, only followers that have stayed idle can
    // respond to an already-applied ReadIndex heartbeat. The coordinator
    // follower can do this without changing the pinned owner or its term.
    // Group zero is never eligible as a forwarding shard leader.
    let mut idle_followers = 0u64;
    for (g, idle) in eligible.iter().enumerate() {
        if matches!(
            idle,
            Some(net::Idle::Follower {
                read_ceiling: Some(_),
                ..
            })
        ) {
            idle_followers |= 1 << g;
        }
    }
    let mut intake = error.is_none();
    let mut idle_reads = 0u64;
    // A previous round may have persisted the entire ordinary tail before
    // any follower replied. It needs no new Ready to become eligible here.
    let mut completions = nodes
        .iter()
        .filter(|n| n.eager_tail.is_some() && n.can_finish_append())
        .fold(0u64, |mask, n| mask | (1 << n.config.group));
    let mut finished_once = 0u64;
    let mut control_open = true;
    // An idle follower can also enter the round with an uncommitted
    // durable tail. Retain that eligibility when the first worker finishes.
    // This mask is only a hint. matches_pending_commit rechecks membership,
    // durable term, local index and leader before a frame leaves the FIFO.
    let mut commit_candidates = eligible
        .iter()
        .enumerate()
        .fold(0u64, |mask, (group, idle)| {
            if group != 0
                && matches!(
                    idle,
                    Some(net::Idle::Follower {
                        pending_end: Some(_),
                        ..
                    })
                )
            {
                mask | (1 << group)
            } else {
                mask
            }
        });
    let mut log_open = commit_candidates != 0;
    while !workers.is_empty() {
        let poll_control = control_open
            && (completions != 0
                || idle_followers & !idle_reads != 0
                || nodes
                    .iter()
                    .any(|n| !n.reads.is_empty() && idle_reads & (1 << n.config.group) == 0));
        let poll_log = log_open && commit_candidates != 0;
        tokio::select! {
            biased;
            result=workers.join_next()=>{
                intake=false;
                match result.expect("nonempty journal workers") {
                    Ok((node,outcome))=>{
                        if outcome.is_ok() && finished_once & (1 << node.config.group) == 0 && node.can_finish_append() {
                            // A parked head may have been waiting for this disk.
                            control_open = true;
                            completions |= 1 << node.config.group;
                        }
                        // A follower can receive a commit immediately after its
                        // durable receipt. Reuse one freed slot for that exact
                        // prefix, even when a different WAL is still blocked.
                        let bit = 1 << node.config.group;
                        if outcome.is_ok() && finished_once & bit == 0 && node.pending_commit().is_some() {
                            log_open = true;
                            commit_candidates |= bit;
                        }
                        if !node.reads.is_empty() {
                            control_open = true;
                        }
                        nodes.push(node);
                        if let Err(e)=outcome {error.get_or_insert(e);}
                    }
                    Err(e)=>{error.get_or_insert(e.into());}
                }
                if error.is_none() {
                    if let Some(node) = deferred.pop() {
                        active |= 1 << node.config.group;
                        workers.spawn_blocking(move || launch(node));
                    }
                }
            }
            // After intake closes, allow one stable same-term response per
            // finished journal, without waiting for the slowest other disk.
            // Never skip an earlier control frame or start a new proposal.
            next=async {
                if intake {
                    (net::LOG, inbox.idle_frame(&eligible,idle_reads, |group, msg| {
                        nodes.iter().any(|n| n.config.group == group && (
                            n.idle_read_reply(msg) || (completions & (1 << group) != 0
                                && n.append_deadline(msg, slow_after)
                                    .is_some_and(|t| t <= tokio::time::Instant::now()))))
                    }).await)
                } else {
                    // Once LOG intake closes, a queued read response must
                    // not wait behind a different group's slow disk. Replies
                    // and probes consume the same one-frame budget per group.
                    inbox.completed_frame(
                        |g,m| {
                            if completions & (1 << g) == 0 { return None; }
                            let node = nodes.iter().find(|n| n.config.group == g)?;
                            node.append_deadline(m, slow_after)
                        },
                        |g,m| idle_reads & (1 << g) == 0 &&
                            nodes.iter().any(|n| n.config.group==g && (n.idle_read_reply(m)
                                || (idle_followers & (1 << g) != 0 && m.to==n.raw.raft.id
                                    && !n.raw.has_ready() && eligible[g].is_some_and(|idle| idle.accepts_read(m))))),
                        |g,m| commit_candidates & (1 << g) != 0 && nodes.iter().any(|n|
                            n.config.group == g && n.matches_pending_commit(m)),
                        poll_control, poll_log
                    ).await
                }
            }, if workers.len() < 4 && (
                (intake && (completions != 0 || eligible.iter().any(Option::is_some)
                    || nodes.iter().any(|n| !n.reads.is_empty())))
                || (!intake && error.is_none() && (poll_control || poll_log))
            ) => {
                let (lane, next) = next;
                let Some((group,msg,_permit))=next else {
                    if intake { intake=false; }
                    else if lane == net::LOG { log_open=false; }
                    else { control_open=false; }
                    continue;
                };
                let i=nodes.iter().position(|n| n.config.group==group).expect("available journal");
                #[cfg(test)]
                if group==1 && fixture_partition(nodes[i].config.node_id,msg.from) {continue}
                if active & (1 << group) == 0 && ((!intake && lane == net::LOG)
                    || msg.get_msg_type() == MessageType::MsgAppendResponse) {
                    let count = &mut nodes[i].journal.previous_tail_completions;
                    *count = count.saturating_add(1);
                }
                if !intake && lane == net::LOG {
                    commit_candidates &= !(1 << group);
                    finished_once |= 1 << group;
                    let count=&mut nodes[i].journal.overlapping_commits;
                    *count=count.saturating_add(1);
                }
                if msg.get_msg_type()==MessageType::MsgAppendResponse {
                    completions &= !(1 << group);
                    finished_once |= 1 << group;
                    let count=&mut nodes[i].journal.overlapping_responses;
                    *count=count.saturating_add(1);
                }
                let read = matches!(msg.get_msg_type(), MessageType::MsgHeartbeat | MessageType::MsgReadIndex
                    | MessageType::MsgHeartbeatResponse | MessageType::MsgReadIndexResp);
                let probe = msg.get_msg_type()==MessageType::MsgHeartbeat;
                if read {
                    idle_reads |= 1 << group;
                } else {
                    // A new append or forwarded proposal invalidates the old tail.
                    completions &= !(1 << group);
                    commit_candidates &= !(1 << group);
                    eligible[group]=None;
                    idle_followers &= !(1 << group);
                }
                if matches!(msg.get_msg_type(),MessageType::MsgPropose|MessageType::MsgReadIndex) {
                    if let Err(e)=nodes[i].receive_shard(msg,owner) {
                        eprintln!("shard request declined: {e}");
                        continue;
                    }
                    if !nodes[i].raw.has_ready() { continue; }
                } else if let Err(e)=nodes[i].raw.step(msg) {
                    eprintln!("raft step: {e}");
                    continue;
                }
                if read {
                    // Same-term read traffic cannot advance this idle group's
                    // durable prefix. A subsequent append is still eligible.
                    if let Err(e)=nodes[i].drive() {
                        error.get_or_insert(e);
                        intake=false;
                    } else {
                        if !intake {
                            let journal=&mut nodes[i].journal;
                            let count=if probe { &mut journal.draining_read_probes }
                                else { &mut journal.draining_read_replies };
                            *count=count.saturating_add(1);
                        }
                        let count=&mut nodes[i].journal.overlapping_reads;
                        *count=count.saturating_add(1);
                    }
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
    nodes.extend(deferred);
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

impl<C: Inspect + 'static> Node<C> {
    pub fn open(
        config: Config,
        disk: Disk<C>,
        outbound: BTreeMap<u64, net::Links>,
        send_budget: Arc<net::Limits>,
    ) -> Result<Self> {
        let voters = config.bootstrap();
        ensure!(!voters.is_empty(), "empty bootstrap voter set");
        let preferred = voters[config.group % voters.len()] == config.node_id;
        // Keep fallback candidates on different election windows. Two
        // simultaneous pre-votes after a crash otherwise cost a second round.
        let backup = voters
            .iter()
            .find(|&&v| v != voters[config.group % voters.len()])
            == Some(&config.node_id);
        let (min_election_tick, max_election_tick) =
            election_window(config.group, config.groups, preferred, backup);
        let rc = raft::Config {
            id: config.node_id,
            applied: disk.applied,
            pre_vote: true,
            check_quorum: true,
            election_tick: ELECTION_TICKS,
            min_election_tick,
            max_election_tick,
            heartbeat_tick: if config.group == 0 { 2 } else { 1 },
            max_size_per_msg: kernel::FRAME_LIMIT as u64 / 2,
            max_inflight_msgs: 8,
            max_uncommitted_size: 8 * 1024 * 1024,
            max_committed_size_per_ready: 4 * 1024 * 1024,
            ..Default::default()
        };

        Self::with_config(config, disk, outbound, send_budget, &rc)
    }

    pub(super) fn with_config(
        config: Config,
        disk: Disk<C>,
        outbound: BTreeMap<u64, net::Links>,
        send_budget: Arc<net::Limits>,
        rc: &raft::Config,
    ) -> Result<Self> {
        ensure!(
            config.node_id == rc.id
                && config.group < config.groups
                && config.groups <= 16
                && rc.applied == disk.applied,
            "invalid Raft group identity or apply marker"
        );
        let (applied, _) = watch::channel(disk.applied);
        Ok(Self {
            projection_stats: Default::default(),
            snapshots: Default::default(),
            snapshot_timeouts: 0,
            eager_tail: None,
            journal: Default::default(),
            forward: Default::default(),
            marker: 0,
            lag: Default::default(),
            disk_guard: Default::default(),
            index_guard: Default::default(),
            archive: None,
            config,
            applied,
            raw: RawNode::new(rc, disk, &slog::Logger::root(slog::Discard, slog::o!()))?,
            outbound,
            send_budget,
            reads: HashMap::new(),
            writes: BTreeMap::new(),
        })
    }

    pub fn drive_with_marker(&mut self) -> Result<()> {
        // A new durable batch already covers the watermark. Only write an
        // independent marker if it survived the whole Ready cycle.
        self.drive()?;
        self.raw.mut_store().flush_marker(std::time::Instant::now())
    }

    pub fn needs_journal(&self) -> bool {
        let raft = &self.raw.raft;
        let disk = self.raw.store();
        let log = &raft.raft_log;
        disk.marker_due()
            || !log.unstable_entries().is_empty()
            || log.unstable_snapshot().is_some()
            || log.committed > disk.applied
            || raft.term != disk.hard.term
            || raft.vote != disk.hard.vote
    }

    // Only the Raft state machine can resolve a read. An idle journal may
    // step a reply during another group's fsync if doing so requires neither
    // advancing its applied prefix nor sending a snapshot to a lagging peer.
    pub fn idle_read_reply(&self, msg: &Message) -> bool {
        let raft = &self.raw.raft;
        let disk = self.raw.store();
        if self.reads.is_empty()
            || self.raw.has_ready()
            || msg.reject
            || msg.to != raft.id
            || msg.from == raft.id
            || msg.term != raft.term
            || disk.hard.term != raft.term
            || raft.has_pending_conf()
            || !disk.members.voters_outgoing.is_empty()
            || !disk.members.voters.contains(&msg.from)
        {
            return false;
        }
        let key = match (raft.state, msg.get_msg_type()) {
            (StateRole::Follower, MessageType::MsgReadIndexResp)
                if msg.from == raft.leader_id
                    && msg.entries.len() == 1
                    && msg.index > 0
                    && msg.index <= disk.applied =>
            {
                &msg.entries[0].data
            }
            (StateRole::Leader, MessageType::MsgHeartbeatResponse)
                if msg.entries.is_empty()
                    && msg.commit <= disk.applied
                    && raft.prs().get(msg.from).is_some_and(|p| {
                        p.matched == raft.raft_log.last_index()
                            && p.pending_request_snapshot == 0
                            && p.state != raft::ProgressState::Snapshot
                    }) =>
            {
                &msg.context
            }
            _ => return false,
        };
        self.reads
            .get(key)
            .is_some_and(|waiters| waiters.iter().any(|tx| !tx.is_closed()))
    }

    fn pending_commit(&self) -> Option<u64> {
        let raft = &self.raw.raft;
        let disk = self.raw.store();
        let last = raft.raft_log.last_index();
        (self.config.group != 0
            && raft.state == StateRole::Follower
            && raft.leader_id != 0
            && raft.term == disk.hard.term
            && disk.members.voters_outgoing.is_empty()
            && disk.members.voters.contains(&raft.leader_id)
            && !raft.has_pending_conf()
            && !self.raw.has_ready()
            && last > disk.applied
            && disk.term(last).ok() == Some(raft.term))
        .then_some(last)
    }

    pub fn matches_pending_commit(&self, msg: &Message) -> bool {
        let raft = &self.raw.raft;
        msg.get_msg_type() == MessageType::MsgAppend
            && !msg.reject
            && msg.entries.is_empty()
            && msg.from == raft.leader_id
            && msg.to == raft.id
            && msg.term == raft.term
            && msg.log_term == raft.term
            && msg.index == msg.commit
            && self.pending_commit() == Some(msg.index)
    }

    pub fn can_finish_append(&self) -> bool {
        let disk = self.raw.store();
        let raft = &self.raw.raft;
        raft.state == StateRole::Leader
            && disk.hard.term == raft.term
            && !raft.has_pending_conf()
            && disk.members.voters_outgoing.is_empty()
            && disk.applied < raft.raft_log.last_index()
            && !self.raw.has_ready()
    }

    pub fn append_deadline(
        &self,
        msg: &Message,
        slow_after: tokio::time::Instant,
    ) -> Option<tokio::time::Instant> {
        if !self.can_finish_append() || !self.matches_append_response(msg) {
            return None;
        }
        if self.eager_tail
            == Some(EagerTail {
                applied: self.raw.store().applied,
                term: msg.term,
                last: msg.index,
            })
        {
            Some(tokio::time::Instant::now())
        } else {
            Some(slow_after)
        }
    }

    pub fn matches_append_response(&self, msg: &Message) -> bool {
        let raft = &self.raw.raft;
        msg.get_msg_type() == MessageType::MsgAppendResponse
            && !msg.reject
            && msg.to == raft.id
            && msg.from != raft.id
            && msg.term == raft.term
            && msg.index == raft.raft_log.last_index()
            && msg.entries.is_empty()
            && self.raw.store().members.voters.contains(&msg.from)
            && raft
                .prs()
                .get(msg.from)
                .is_some_and(|p| p.matched < msg.index && p.state != raft::ProgressState::Snapshot)
    }

    // A failed try_send proves the message was never handed to the
    // transport. A subsequent connection failure cannot prove this.
    pub fn enqueue(&self, m: &Message) -> Result<bool> {
        self.send_budget
            .enqueue(self.config.group, &self.outbound, m)
    }

    // A successful socket write is not proof of installation. Only Raft
    // responses can advance matched. Release a stalled snapshot for probing.
    pub fn expire_snapshots(&mut self, now: std::time::Instant) {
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

    pub fn send(&mut self, msgs: Vec<Message>) -> Result<()> {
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
        // Scheduling hint only. Ready still decides whether the next
        // application needs a synchronous WAL write.
        self.eager_tail = EagerTail::saved(self.raw.store().applied, entries);
        let us = start.elapsed().as_micros() as u64;
        if replayable {
            self.journal.apply.record(us);
            self.journal.replayable = self.journal.replayable.saturating_add(1);
        } else {
            self.journal.full.record(us);
            self.journal.append.record(entries, us);
        }
        // Bound the influence of rare stalls on subsequent requests.
        self.journal.recent_flush_us = (7 * self.journal.recent_flush_us + us.min(64000)) / 8;
        self.journal.flushes = self.journal.flushes.saturating_add(1);
        self.journal.flush_micros = self.journal.flush_micros.saturating_add(us);
        for e in committed {
            if let (Some(ticket), _) = log_context::Ticket::unpack(&e.context)? {
                if let Some(tx) = self.forward.take_applied(ticket) {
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
    pub fn drive(&mut self) -> Result<()> {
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
                    let disk = self.raw.store();
                    let position = ReadPosition::new(state.index, disk.applied, disk.read_floor);
                    for tx in waiters {
                        let _ = tx.send(position);
                    }
                }
            }
        }
        Ok(())
    }
    pub fn index_room(&mut self) -> u64 {
        let retained = self
            .raw
            .raft
            .raft_log
            .last_index()
            .saturating_sub(self.raw.store().floor());
        self.index_guard
            .sample(&self.config.pressure, self.config.groups, retained)
    }

    fn can_serve_calls(&self) -> bool {
        self.raw.raft.leader_id != 0
            && (self.config.group != 0 || self.raw.raft.state == StateRole::Leader)
    }

    fn start_read_round(&mut self, readers: Vec<Answer>) {
        // All waiters arrived before this quorum round began.
        if !readers.is_empty() {
            let key = self.ticket().pack(&[]);
            self.reads.insert(key.clone(), readers);
            self.raw.read_index(key);
        }
    }

    // One local MsgPropose produces distinct ordered entries, with one
    // AppendEntries round and one durable journal flush per voter.
    pub fn calls(
        &mut self,
        calls: Vec<Call>,
        path: &std::path::Path,
        persisted: u64,
    ) -> Result<()> {
        if !self.can_serve_calls() {
            return Ok(());
        }
        let index_room = self.index_room();
        let pressure::Prepared {
            readers,
            entries,
            replies,
            series,
            series_entries,
        } = pressure::AdmissionRound {
            limits: &self.config.pressure,
            routed: self.config.group != 0,
            disk_guard: &mut self.disk_guard,
            index_room,
            index_warning: self.index_guard.band.warning,
            lag: &mut self.lag,
            forward: &self.forward,
            writes: &self.writes,
            read_rounds: self.reads.len(),
        }
        .prepare(calls, path, || {
            self.raw.store().projection_backlog(persisted)
        })?;
        self.journal.channel_batches = self.journal.channel_batches.saturating_add(series);
        self.journal.channel_batch_entries = self
            .journal
            .channel_batch_entries
            .saturating_add(series_entries);
        self.start_read_round(readers);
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

#[cfg(test)]
pub fn fixture_partition(node: u64, from: u64) -> bool {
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

// One tick is 100 ms. Keep the same quorum-check floor on the coordinator
// and data groups. A temporary stall of a remote shard leader must not
// routinely force the shard onto the coordinator and discard its tickets.
const ELECTION_TICKS: usize = 15;
fn election_window(group: usize, groups: usize, preferred: bool, backup: bool) -> (usize, usize) {
    // raft-rs samples the half-open interval [min, max).
    match (group, preferred) {
        (0, _) if groups == 1 => (15, 30),
        (0, true) => (15, 19),
        (0, false) => (21, 30),
        (_, true) => (15, 17),
        (_, false) if backup => (17, 19),
        (_, false) => (20, 25),
    }
}

#[test]
fn data_elections_allow_short_stalls_and_stagger_fallbacks() -> Result<()> {
    for groups in [1, 2, 4, 16] {
        for group in 0..groups {
            let mut prior_end = 0;
            for (preferred, backup) in [(true, false), (false, true), (false, false)] {
                let (min, max) = election_window(group, groups, preferred, backup);
                raft::Config {
                    id: 1,
                    election_tick: ELECTION_TICKS,
                    min_election_tick: min,
                    max_election_tick: max,
                    heartbeat_tick: if group == 0 { 2 } else { 1 },
                    ..Default::default()
                }
                .validate()?;
                if group != 0 {
                    assert!(min >= 15 && min >= prior_end && max <= 25);
                    prior_end = max;
                }
            }
        }
    }
    Ok(())
}

/// Admit a bounded round. Reads bypass the write coalescing deadline.
pub fn admit_ready<C: Inspect + 'static>(
    batches: &mut Batches,
    first: Option<(usize, Call)>,
    commands: &mut mpsc::Receiver<(usize, Call)>,
    now: tokio::time::Instant,
    nodes: &mut [Node<C>],
) {
    let readers = batches.collect_ready(first, commands, now, |g, call| {
        let journal = &mut nodes[g].journal;
        if !matches!(call, Call::Delivery(..)) {
            if let Some(at) = call.queued_at() {
                journal
                    .queue
                    .record(now.saturating_duration_since(at).as_micros() as u64);
            }
        }
        journal.recent_flush_us
    });
    for (g, batch) in readers {
        let node = &mut nodes[g];
        if node.can_serve_calls() {
            let live = pressure::admit_readers(
                batch,
                node.reads.len(),
                &node.forward,
                node.writes.values(),
            );
            node.start_read_round(live);
        }
    }
}

/// Flush eligible groups before returning to the network select loop.
/// Returns true when the caller should drive Raft again immediately.
pub fn dispatch_due<C: Inspect + 'static>(
    batches: &mut Batches,
    commands: &mut mpsc::Receiver<(usize, Call)>,
    now: tokio::time::Instant,
    nodes: &mut [Node<C>],
    persisted: &[watch::Receiver<u64>],
) -> Result<bool> {
    if !batches.due(now) {
        return Ok(false);
    }
    let expired = batches.expired_background(now);
    // A previous Ready can consume the whole batching window.
    // Take one nonblocking pass over commands already present, bounded
    // by the remaining slots. Read traffic cannot extend the deadline.
    if !batches.is_full() && !commands.is_empty() {
        admit_ready(batches, None, commands, now, nodes);
    }
    if let Some(group) = batches.paired_dispatch() {
        let count = &mut nodes[group].journal.paired_dispatches;
        *count = count.saturating_add(1);
    }
    for (g, batch) in batches.take_due(now) {
        let mut deliveries = 0;
        let journal = &mut nodes[g].journal;
        let dispatch = tokio::time::Instant::now();
        for call in &batch {
            if matches!(call, Call::Delivery(..)) {
                deliveries += 1;
            } else if let Some(at) = call.queued_at() {
                journal
                    .dispatch
                    .record(dispatch.saturating_duration_since(at).as_micros() as u64);
            }
        }
        if deliveries == batch.len() {
            journal.standalone_receipt_batches =
                journal.standalone_receipt_batches.saturating_add(1);
        } else {
            if expired & (1 << g) != 0 {
                journal.queued_receipt_merges = journal.queued_receipt_merges.saturating_add(1);
            }
            journal.mixed_receipts = journal.mixed_receipts.saturating_add(deliveries as u64);
        }
        let path = nodes[g].config.path();
        nodes[g].calls(batch, &path, *persisted[g].borrow())?;
    }
    Ok(true)
}
