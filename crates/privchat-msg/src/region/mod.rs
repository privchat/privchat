//! Regional Raft groups share one serving coordinator and independent durable logs.
//! Only a leader that has committed its own term may start the Msg runtime.
mod archive;
mod difference;
mod disk;
mod membership;
mod metrics;
mod coordinator_read;

// Compile the same WAL with test-only fault hooks for binary recovery fixtures.
#[cfg(test)]
mod wal;
#[cfg(test)]
#[path = "../storage.rs"]
mod storage;
#[cfg(test)]
use privchat_msg::{config, log_context, projector, archive::validate_snapshot};
#[cfg(not(test))]
use privchat_msg::storage;
#[cfg(test)]
use privchat_msg::local_file;
use privchat_msg::{net, plan_file, wire, FRAME_LIMIT};
use privchat_msg::config::{channel_partition, Config};
#[cfg(test)]
use privchat_msg::config::Peer;
use privchat_msg::archive::CHECKPOINT;
mod ingress;
mod router;
mod pressure;
mod projection;
#[cfg(test)]
mod recovery_tests;
mod routes;
mod shard;

use anyhow::{bail, ensure, Context, Result};
use bytes::Bytes;
use disk::Disk;
use privchat::{
    config::ServerConfig,
    regional,
    ChatServer,
};
use privchat_internal::authority::{self, Authority};
use prost::Message as _;
use raft::{prelude::*, RawNode, StateRole, Storage};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::timeout,
};

#[cfg(test)]
fn hold_snapshot_slots<T>(queue: &mpsc::Sender<T>) -> Vec<mpsc::OwnedPermit<T>> {
    let held = (0..queue.max_capacity())
        .map(|_| {
            queue
                .clone()
                .try_reserve_owned()
                .expect("fixture snapshot lane must be empty")
        })
        .collect();
    assert_eq!(queue.capacity(), 0);
    held
}


use privchat_msg::admission::{byte_budget, Budget};
// A quorum index may be ahead of local apply on a remote shard.
// Only an applied prefix can certify that a lagging SQL suffix contains
// ordinary timeline entries and no pending authorization changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReadPosition {
    index: u64,
    required: u64,
}
impl ReadPosition {
    fn new(index: u64, applied: u64, floor: u64) -> Self {
        let required = if applied < index {
            index
        } else {
            floor.min(index)
        };
        Self { index, required }
    }
}

type Answer = oneshot::Sender<ReadPosition>;
// Err is reserved for admission failures before handoff to Raft. Losing
// the sender after handoff must remain an unknown outcome.
type WriteAnswer = oneshot::Sender<Result<u64>>;
enum Call {
    Read(Answer),
    Write(Vec<u8>, Vec<u8>, WriteAnswer, pressure::Reservation),
    Delivery(Vec<u8>, Vec<u8>, WriteAnswer, pressure::Reservation),
    Series(Vec<(Entry, WriteAnswer, pressure::Reservation)>),
}
impl Call {
    fn queued_at(&self) -> Option<tokio::time::Instant> {
        match self {
            Self::Write(_, _, _, p) | Self::Delivery(_, _, _, p) => p.queued_at,
            Self::Series(rows) => rows.first().and_then(|(_, _, p)| p.queued_at),
            Self::Read(_) => None,
        }
    }
}
// A single bounded window across groups. The deadline belongs to the
// first write and cannot be extended by new arrivals or read traffic.
struct Batches {
    writes: Vec<(usize, Call)>,
    deadline: tokio::time::Instant,
    shared: [Option<tokio::time::Instant>; 16],
    receipts: [Option<tokio::time::Instant>; 16],
    foreground: u16,
    paired_dispatch: Option<usize>,
    cadence: [Option<(tokio::time::Instant, Duration)>; 16],
}
impl Batches {
    fn new() -> Self {
        Self {
            writes: Vec::with_capacity(32),
            deadline: tokio::time::Instant::now(),
            shared: [None; 16],
            receipts: [None; 16],
            foreground: 0,
            paired_dispatch: None,
            cadence: [None; 16],
        }
    }
    fn push(&mut self, group: usize, call: Call, now: tokio::time::Instant, flush_us: u64) {
        debug_assert!(self.writes.len() < 32 && !matches!(call, Call::Read(..)));
        let bit = 1u16 << group;
        let empty = self.writes.is_empty();
        // Worker joins can keep the receiver busy past an entire window.
        // Charge time since admission, never queue-reservation wait or
        // preflight work. A late arrival cannot move an expired cutoff back.
        let admitted = call.queued_at().unwrap_or(now).min(now);
        let cutoff = |window: Duration| (admitted + window).max(now);
        if matches!(call, Call::Delivery(..)) {
            // Only multi-group background receipts may wait for a matching
            // foreground write. Never extend an existing deadline.
            // A background ACK often arrives between two sequential submits.
            // Allow up to two recent foreground intervals, but never move an
            // existing deadline or borrow cadence from another group.
            let window = self.cadence[group]
                .filter(|(last, _)| {
                    now.saturating_duration_since(*last) < Duration::from_millis(500)
                })
                .map_or(Duration::from_millis(60), |(_, window)| window);
            let until = *self.receipts[group].get_or_insert(cutoff(window));
            self.deadline = if empty {
                until
            } else {
                self.deadline.min(until)
            };
        } else {
            if self.foreground == 0 {
                let busy = self.shared[group].is_some_and(|at| {
                    now.saturating_duration_since(at) < Duration::from_millis(500)
                });
                // A sequential sender has already found a delivery to share
                // this append. Drain commands already queued, but don't sleep
                // for another foreground partner unless this group recently
                // had competing writers. Cold groups keep their first window.
                let paired = self.receipts[group].is_some()
                    && self.cadence[group].is_some_and(|(last, _)| {
                        now.saturating_duration_since(last) < Duration::from_millis(500)
                    });
                let window = if busy {
                    flush_us.clamp(5000, 16000)
                } else if paired {
                    if now < self.deadline && cutoff(Duration::from_millis(5)) > now {
                        self.paired_dispatch = Some(group);
                    }
                    0
                } else {
                    5000
                };
                let until = cutoff(Duration::from_micros(window));
                self.deadline = if empty {
                    until
                } else {
                    self.deadline.min(until)
                };
            } else if self.foreground & bit != 0 {
                self.shared[group] = Some(now);
            }
            if self.foreground & bit == 0 {
                let floor = Duration::from_millis(60);
                let window = self.cadence[group].map_or(floor, |(last, _)| {
                    let gap = now.saturating_duration_since(last);
                    if gap >= Duration::from_millis(500) {
                        floor
                    } else {
                        (gap * 2).clamp(floor, Duration::from_millis(240))
                    }
                });
                self.cadence[group] = Some((now, window));
            }
            self.foreground |= bit;
            // Four active groups already fill the journal worker pool.
            // No cross-group durability dependency or extra waiting window.
            if self.foreground.count_ones() >= 4 {
                self.deadline = self.deadline.min(now);
            }
        }
        self.writes.push((group, call));
    }
    // Count expired standalone receipts before collecting queued work.
    fn expired_background(&self, now: tokio::time::Instant) -> u16 {
        if self.writes.len() == 32 {
            return 0;
        }
        let mut mask = 0;
        for (g, deadline) in self.receipts.iter().enumerate() {
            if deadline.is_some_and(|t| t <= now) {
                mask |= 1 << g;
            }
        }
        mask & !self.foreground
    }

    fn collect_ready(
        &mut self,
        first: Option<(usize, Call)>,
        commands: &mut mpsc::Receiver<(usize, Call)>,
        now: tokio::time::Instant,
        mut recent_flush: impl FnMut(usize, &Call) -> u64,
    ) -> BTreeMap<usize, Vec<Call>> {
        let mut readers = BTreeMap::new();
        let available = 32 - self.writes.len();
        for (g, call) in first
            .into_iter()
            .chain(std::iter::from_fn(|| commands.try_recv().ok()))
            .take(available)
        {
            match call {
                Call::Read(_) => readers.entry(g).or_insert_with(Vec::new).push(call),
                _ => {
                    let us = recent_flush(g, &call);
                    self.push(g, call, now, us);
                }
            }
        }
        readers
    }

    fn admit_ready(
        &mut self,
        first: Option<(usize, Call)>,
        commands: &mut mpsc::Receiver<(usize, Call)>,
        now: tokio::time::Instant,
        nodes: &mut [Node],
        client: &Client,
    ) -> Result<()> {
        let readers = self.collect_ready(first, commands, now, |g, call| {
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
            let path = nodes[g].config.path();
            nodes[g].calls(batch, &path, *client.persisted[g].borrow())?;
        }
        Ok(())
    }

    fn due(&self, now: tokio::time::Instant) -> bool {
        self.writes.len() == 32 || (!self.writes.is_empty() && now >= self.deadline)
    }
    #[cfg(test)]
    fn take(&mut self) -> BTreeMap<usize, Vec<Call>> {
        self.take_due(self.deadline)
    }

    // A disk round can outlast several staggered receipt deadlines. Dispatch
    // every group due at the same admission snapshot, preserving future slots.
    fn take_due(&mut self, now: tokio::time::Instant) -> BTreeMap<usize, Vec<Call>> {
        let mut batches = BTreeMap::new();
        self.paired_dispatch = None;
        let mut ready = std::mem::take(&mut self.foreground);
        for (g, limit) in self.receipts.iter_mut().enumerate() {
            if self.writes.len() == 32
                || ready & (1 << g) != 0
                || limit.is_some_and(|t| t <= now)
            {
                ready |= 1 << g;
                *limit = None;
            }
        }
        let mut held = Vec::new();
        for (group, call) in self.writes.drain(..) {
            if ready & (1 << group) != 0 {
                batches.entry(group).or_insert_with(Vec::new).push(call);
            } else {
                held.push((group, call));
            }
        }
        self.writes.extend(held);
        if let Some(next) = self.receipts.iter().flatten().min() {
            self.deadline = *next;
        }
        batches
    }
}

#[test]
fn stalled_round_dispatches_all_due_receipts_without_flushing_future_groups() {
    let start = tokio::time::Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let budget = pressure::Admission::new(4);
    let mut b = Batches::new();
    for (group, ms) in [(0, 0), (1, 5), (2, 6), (1, 7), (3, 8)] {
        let call = Call::Delivery(
            vec![], vec![], oneshot::channel().0, budget.reserve(group, 1).unwrap(),
        );
        b.push(group, call, at(ms), 0);
    }
    assert_eq!(b.deadline, at(60));
    assert_eq!(b.expired_background(at(65)), 0b0011);
    let ready = b.take_due(at(65));
    assert_eq!(ready.len(), 2);
    assert_eq!(ready[&0].len(), 1);
    assert_eq!(ready[&1].len(), 2);
    assert_eq!(b.deadline, at(66));
    assert!(!b.due(at(65)));
    let next = b.take_due(at(80));
    assert_eq!(next.len(), 2);
    assert_eq!(next[&2].len(), 1);
    assert_eq!(next[&3].len(), 1);
    assert!(b.writes.is_empty());
    assert!(b.receipts.iter().all(Option::is_none));
}

#[test]
fn time_already_queued_counts_toward_the_batch_window() {
    let start = tokio::time::Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let budget = pressure::Admission::new(2);
    let call = |g, ms, delivery| {
        let mut permit = budget.reserve(g, 1).unwrap();
        permit.queued_at = Some(at(ms));
        let tx = oneshot::channel().0;
        if delivery {
            Call::Delivery(vec![], vec![], tx, permit)
        } else {
            Call::Write(vec![], vec![], tx, permit)
        }
    };
    let mut b = Batches::new();
    b.push(1, call(1, 0, true), at(20), 0);
    assert_eq!(b.deadline, at(60));
    b.push(0, call(0, 19, false), at(22), 0);
    assert_eq!(b.deadline, at(24));
    assert!(!b.due(at(23)));
    assert!(b.due(at(24)));
    assert_eq!(b.take()[&0].len(), 1);
    assert_eq!(b.deadline, at(60));
    b.push(1, call(1, 35, false), at(58), 0);
    assert!(b.due(at(58)));
    assert_eq!(b.take()[&1].len(), 2);
    let mut permit = budget.reserve(0, 1).unwrap();
    permit.queued_at = Some(at(60));
    b.push(
        0,
        Call::Series(vec![(Entry::default(), oneshot::channel().0, permit)]),
        at(70),
        0,
    );
    assert!(b.due(at(70)));
}

#[test]
fn foreground_saturates_workers_and_collects_only_remaining_slots() {
    let mut b = Batches::new();
    let start = tokio::time::Instant::now();
    let budget = pressure::Admission::new(4);
    let write = |g| {
        Call::Write(
            vec![],
            vec![],
            oneshot::channel().0,
            budget.reserve(g, 1).unwrap(),
        )
    };
    for g in 0..3 {
        b.push(g, write(g), start, 0);
        assert!(!b.due(start));
    }
    b.push(3, write(3), start, 0);
    assert!(b.due(start));
    let (tx, mut rx) = mpsc::channel(64);
    for i in 0..32 {
        tx.try_send((i % 4, write(i % 4))).ok().unwrap();
    }
    assert!(b.collect_ready(None, &mut rx, start, |_, _| 0).is_empty());
    assert_eq!(rx.len(), 4);
    assert_eq!(b.deadline, start);
    let round = b.take();
    assert_eq!(round.len(), 4);
    assert!(round.values().all(|group| group.len() == 8));
    let next = start + Duration::from_secs(1);
    b.push(0, write(0), next, 0);
    assert_eq!(b.deadline, next + Duration::from_millis(5));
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
    leaders: router::directory::Leaders,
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
    fn ingress_route(&self, channel: u64) -> Option<privchat_internal::ingress::Route> {
        let (group, epoch) = if self.persisted.len() == 1 {
            (0, 0)
        } else {
            (*self.routes[channel_partition(channel)].try_read().ok()?)?
        };
        if group >= self.persisted.len() { return None; }
        let current = self.leaders.route(channel, group, epoch);
        (current.leader != 0 && current.term != 0).then_some(current)
    }

    async fn wait_ingress_route(&self, channel: u64) -> Option<privchat_internal::ingress::Route> {
        if self.persisted.len() == 1 {
            return self.ingress_route(channel);
        }
        let guard = self.read_route(channel_partition(channel)).await.ok()?;
        let (group, epoch) = (*guard)?;
        if group >= self.persisted.len() { return None; }
        // Sample the election after obtaining the published placement.
        let current = self.leaders.route(channel, group, epoch);
        (current.leader != 0 && current.term != 0).then_some(current)
    }

    fn quiet_generation(&self) -> Option<u64> {
        self.budget.generation.quiet()
    }
    fn submit_generation(&self) -> Option<u64> {
        self.budget.generation.snapshot()
    }
    fn reuse_message_generation(&self, n: u64, channel: u64, sender: u64) -> bool {
        if !self.budget.generation.valid(n, (channel, sender)) {
            return false;
        }
        self.waits[0]
            .reused
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }
    fn reuse_caught_up(&self, n: u64, channel: u64, sender: u64, indexes: &[u64]) -> bool {
        // Projection advances monotonically for this authority's lifetime.
        // Recheck generation last, after observing all durable prefixes.
        if channel == 0
            || sender == 0
            || indexes.is_empty()
            || indexes.len() != self.persisted.len()
            || self
                .persisted
                .iter()
                .zip(indexes)
                .any(|(pos, index)| pos.has_changed().is_err() || *pos.borrow() < *index)
            || !self.reuse_message_generation(n, channel, sender)
        {
            return false;
        }
        self.waits[0]
            .caught_up
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }
    fn reuse_generation(&self, n: u64) -> bool {
        if self.quiet_generation() != Some(n) {
            return false;
        }
        self.waits[0]
            .reused
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }
    async fn replicate(&self, bytes: Vec<u8>) -> Result<()> {
        self.route(bytes).await.map(|_| ())
    }
    async fn replicate_message(&self, proposal: authority::MessageProposal) -> Result<()> {
        self.route_message(proposal).await.map(|_| ())
    }
    async fn replicate_series(&self, entries: Vec<Vec<u8>>) -> Result<()> {
        self.route_series(entries).await
    }
    async fn replicate_moderation(
        &self,
        bytes: Vec<u8>,
        applied: Box<dyn FnOnce(watch::Receiver<u64>, u64) + Send>,
    ) -> Result<()> {
        let (group, index) = self.route(bytes).await?;
        applied(self.persisted[group].clone(), index);
        self.waits[group]
            .projection
            .measure(wait_committed_projection(&self.persisted, group, index))
            .await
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
            regional::submit_read_index_reached();
            self.wait_projection(indexes).await
        })
        .await
        .context("read barrier timed out")?
    }
    async fn submit_ingress(&self, sender: Option<u64>) -> Result<authority::SubmitRead> {
        let Some(sender) = sender.filter(|s| *s > 0) else {
            self.barrier().await?;
            return Ok(authority::SubmitRead::Projected);
        };
        // No channel has been authenticated yet. Only a fully projected
        // result can be reused. Otherwise recheck both keys under locks.
        timeout(Duration::from_secs(6), self.wait_message(0, sender))
            .await
            .context("submit policy barrier timed out")?
            .map(|(view, _)| view)
    }
    async fn receipt_policy(&self) -> Result<()> {
        timeout(Duration::from_secs(6), async {
            let positions = self.read_positions().await?;
            self.wait_projection(positions.into_iter().map(|p| p.required).collect())
                .await
        })
        .await
        .context("receipt policy barrier timed out")?
    }
    async fn message_barrier(
        &self,
        channel: u64,
        sender: u64,
        device: &str,
        local: u64,
    ) -> Result<Option<(i64, i64)>> {
        ensure!(
            channel > 0 && sender > 0 && local != 0 && !device.is_empty(),
            "invalid write key"
        );
        let (view, prefix) = timeout(Duration::from_secs(6), self.wait_message(channel, sender))
            .await
            .context("message read barrier timed out")??;
        if let authority::SubmitRead::Tail(receipts) = view {
            // Another request could have claimed this key between ingress
            // and lock acquisition. Never turn a lost race into a new PTS.
            ensure!(
                !receipts
                    .iter()
                    .any(|r| r.device == device && r.local == local),
                "pending registry claim"
            );
        }
        Ok(prefix)
    }
    async fn delivery_barrier(&self, channel: u64) -> Result<()> {
        ensure!(
            (1..=i64::MAX as u64).contains(&channel),
            "invalid dispatch channel"
        );
        if self.persisted.len() == 1 {
            return self.barrier().await;
        }
        // The dispatch and its immutable direct peer pair have already been
        // projected. Only the channel group can order competing receipts.
        // Pin that route through ReadIndex and projection. A later migration
        // drains the old prefix, and submit independently resolves its epoch.
        timeout(Duration::from_secs(6), async {
            let route = self.read_route(channel_partition(channel)).await?;
            let (group, _) = route.context("directory not ready")?;
            ensure!(group < self.persisted.len(), "invalid delivery group");
            let wait = |g: usize| async move {
                let index = self.waits[g].read.measure(self.read_group(g)).await?.index;
                self.waits[g]
                    .projection
                    .measure(wait_committed_projection(&self.persisted, g, index))
                    .await
            };
            if group == 0 {
                wait(0).await?;
            } else {
                tokio::try_join!(wait(0), wait(group))?;
            }
            drop(route);
            Ok(())
        })
        .await
        .context("delivery barrier timed out")?
    }
    async fn pending_heads(&self, ids: &[u64]) -> Result<HashMap<u64, u64>> {
        self.batch_heads(ids).await
    }
    async fn difference_tail(
        &self,
        channel: u64,
        after: u64,
    ) -> Result<Option<authority::DifferenceTail>> {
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
    async fn read_group(&self, group: usize) -> Result<ReadPosition> {
        let mut previous: Option<oneshot::Receiver<ReadPosition>> = None;
        let mut retry = false;
        loop {
            let (tx, rx) = oneshot::channel();
            if let Err(error) = self.calls.try_send((group, Call::Read(tx))) {
                // Full admission is not a reason to invalidate a quorum round
                // already admitted for this read. Never queue another attempt
                // under pressure, and fail closed if the authority stopped.
                if let (mpsc::error::TrySendError::Full(_), Some(old)) = (error, previous.take()) {
                    if let Ok(Ok(position)) = timeout(Duration::from_millis(300), old).await {
                        self.waits[group].late_reads.fetch_add(
                            1, std::sync::atomic::Ordering::Relaxed);
                        return Ok(position);
                    }
                }
                anyhow::bail!("read queue unavailable");
            }
            if retry {
                self.waits[group]
                    .retries
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if group == 0 {
                return self.coordinator_read(rx).await;
            }
            // Both nonces belong to this invocation and were issued after
            // its barrier began. A retry does not invalidate an earlier
            // quorum confirmation. Bound overlap to one prior window and
            // prefer the newer response when both are already available.
            let mut current = rx;
            let mut refused = false;
            let read = async {
                if let Some(mut old) = previous.take() {
                    // A refused retry does not cancel the prior quorum round.
                    // Keep its receiver alive only until this window expires.
                    let late = tokio::select! {
                        biased;
                        result = &mut current => match result {
                            Ok(position) => return Ok(position),
                            Err(_) => {
                                refused = true;
                                old.await
                            }
                        },
                        result = &mut old => match result {
                            Ok(position) => Ok(position),
                            Err(_) => return (&mut current).await,
                        }
                    };
                    if late.is_ok() {
                        self.waits[group].late_reads.fetch_add(
                            1, std::sync::atomic::Ordering::Relaxed);
                    }
                    return late;
                }
                (&mut current).await
            };
            match timeout(Duration::from_millis(300), read).await {
                Ok(Ok(index)) => return Ok(index),
                Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(50)).await,
                Err(_) if refused => (),
                Err(_) => previous = Some(current),
            }
            retry = true;
        }
    }

    async fn read_indexes(&self) -> Result<Vec<u64>> {
        Ok(self
            .read_positions()
            .await?
            .into_iter()
            .map(|p| p.index)
            .collect())
    }

    async fn read_positions(&self) -> Result<Vec<ReadPosition>> {
        // One future per group (at most 16). No detached retries on timeout.
        // try_join_all preserves group order even when replies arrive reversed.
        use std::sync::atomic::{AtomicU16, Ordering::Relaxed};
        let confirmed = AtomicU16::new(0);
        let reads = self.waits.iter().enumerate().map(|(group, waits)| {
            let confirmed = &confirmed;
            async move {
                let position = waits.read.measure(self.read_group(group)).await?;
                confirmed.fetch_or(1 << group, Relaxed);
                Ok(position)
            }
        });
        let result = timeout(Duration::from_secs(6), futures::future::try_join_all(reads)).await;
        if result.is_err() && std::env::var_os("PRIVCHAT_LOOKUP_FAILURES").is_some() {
            let mask = confirmed.load(Relaxed);
            for group in 0..self.waits.len() {
                if mask & (1 << group) == 0 {
                    eprintln!("msg_quorum_timeout {group}");
                }
            }
        }
        result.context("quorum read timed out")?
    }

    async fn wait_projection(&self, indexes: Vec<u64>) -> Result<()> {
        ensure!(
            indexes.len() == self.persisted.len(),
            "incomplete read vector"
        );
        let positions = self.persisted.iter().cloned().zip(indexes.iter().copied()).enumerate().map(
            |(group, (mut pos, idx))| {
                self.waits[group].projection.measure(async move {
                    pos.wait_for(|n| *n >= idx).await?;
                    Ok(())
                })
            },
        );
        let result = timeout(
            Duration::from_secs(6),
            futures::future::try_join_all(positions),
        )
        .await;
        if result.is_err() && std::env::var_os("PRIVCHAT_LOOKUP_FAILURES").is_some() {
            for (group, (pos, target)) in self.persisted.iter().zip(&indexes).enumerate() {
                if *pos.borrow() < *target {
                    eprintln!("msg_projection_timeout {group}");
                }
            }
        }
        result.context("read barrier timed out")??;
        Ok(())
    }
}

#[derive(Default)]
struct JournalStats {
    queue: metrics::Flush,
    dispatch: metrics::Flush,
    full: metrics::Flush,
    append: metrics::AppendMix,
    apply: metrics::Flush,
    flushes: u64,
    replayable: u64,
    flush_micros: u64,
    recent_flush_us: u64,
    paired_dispatches: u64,
    mixed_receipts: u64,
    standalone_receipt_batches: u64,
    queued_receipt_merges: u64,
    parallel_rounds: u64,
    overlapping_reads: u64,
    draining_read_replies: u64,
    draining_read_probes: u64,
    overlapping_responses: u64,
    overlapping_commits: u64,
    previous_tail_completions: u64,
    channel_batches: u64,
    channel_batch_entries: u64,
}

#[derive(PartialEq, Eq)]
struct EagerTail {
    applied: u64,
    term: u64,
    last: u64,
}

impl EagerTail {
    // Bound the extra work scheduled while a neighboring group is busy.
    // A mixed batch still earns just one completion slot, like a single entry.
    fn saved(applied: u64, entries: &[Entry]) -> Option<Self> {
        let term = entries.first()?.term;
        if entries.len() > 32 {
            return None;
        }
        let mut last = applied;
        let mut remaining = 256usize * 1024;
        for entry in entries {
            last = last.checked_add(1)?;
            remaining = remaining.checked_sub(entry.encoded_len())?;
            if entry.term != term || entry.index != last || !Disk::ordinary_entry(entry) {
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

struct Node {
    eager_tail: Option<EagerTail>,
    journal: JournalStats,
    projection_stats: Arc<projection::Stats>,
    snapshots: BTreeMap<u64, (u64, u64, std::time::Instant)>,
    snapshot_timeouts: u64,
    forward: shard::Forward,
    config: Config,
    marker: u64,
    lag: pressure::Window,
    disk_guard: pressure::DiskGuard,
    index_guard: pressure::IndexGuard,
    archive: Option<archive::Job>,
    raw: RawNode<Disk>,
    outbound: BTreeMap<u64, net::Links>,
    send_budget: Arc<net::Limits>,
    reads: HashMap<Vec<u8>, Vec<Answer>>,
    writes: BTreeMap<u64, WriteAnswer>,
    nonce: u64,
    applied: watch::Sender<u64>,
}
// A worker owns its entire RawNode, including its WAL writer.
// No calls into that group are possible until its Ready cycle finishes.
async fn drive_groups(nodes: &mut Vec<Node>, inbox: &mut net::Inbox) -> Result<()> {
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
    let launch = |mut node: Node| {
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

impl Node {
    fn drive_with_marker(&mut self) -> Result<()> {
        // A new durable batch already covers the watermark. Only write an
        // independent marker if it survived the whole Ready cycle.
        self.drive()?;
        self.raw.mut_store().flush_marker(std::time::Instant::now())
    }

    fn needs_journal(&self) -> bool {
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
    fn idle_read_reply(&self, msg: &Message) -> bool {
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

    fn matches_pending_commit(&self, msg: &Message) -> bool {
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

    fn can_finish_append(&self) -> bool {
        let disk = self.raw.store();
        let raft = &self.raw.raft;
        raft.state == StateRole::Leader
            && disk.hard.term == raft.term
            && !raft.has_pending_conf()
            && disk.members.voters_outgoing.is_empty()
            && disk.applied < raft.raft_log.last_index()
            && !self.raw.has_ready()
    }

    fn append_deadline(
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

    fn matches_append_response(&self, msg: &Message) -> bool {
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
    fn enqueue(&self, m: &Message) -> Result<bool> {
        let class = net::lane(m);
        let len = wire::len(m) + usize::from(self.config.groups > 1);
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
        wire::encode(m, &mut data)?;
        debug_assert_eq!(len, data.len());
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
    fn index_room(&mut self) -> u64 {
        let retained = self
            .raw
            .raft
            .raft_log
            .last_index()
            .saturating_sub(self.raw.store().floor());
        self.index_guard
            .sample(&self.config.pressure, self.config.groups, retained)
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
        let index_room = self.index_room();
        let writable = index_room > 0
            && !self.lag.band.paused
            && calls
                .iter()
                .any(|c| matches!(c, Call::Write(..) | Call::Delivery(..) | Call::Series(..)))
            && self.disk_guard.check(&self.config.pressure, path);
        let mut room = if writable {
            pressure::Headroom::new(
                &self.config.pressure,
                self.raw.store(),
                persisted,
                &self.forward,
                index_room,
            )?
        } else {
            pressure::Headroom::default()
        };
        let write_limit = if !writable {
            0
        } else if self.index_guard.band.warning
            || self.lag.band.warning
            || was_warning
            || self.disk_guard.band.warning
        {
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
                Call::Series(rows) => {
                    // No row may be dropped independently: all later PTS
                    // depend on the entire prefix. Test a copy of headroom
                    // before changing this Ready's entries or budget.
                    let mut next = room.clone();
                    let bytes: usize = rows.iter().map(|(e, _, _)| e.data.len()).sum();
                    if rows.iter().any(|(_, tx, _)| tx.is_closed())
                        || self.forward.pending.len()
                            + self.writes.len()
                            + entries.len()
                            + rows.len()
                            > write_limit
                        || size + bytes > FRAME_LIMIT / 2
                        || !rows.iter().all(|(e, _, _)| {
                            next.take(shard::proposal_bytes(e, self.config.group != 0))
                        })
                    {
                        self.lag.rejected = self.lag.rejected.saturating_add(rows.len() as u64);
                        for (_, tx, _) in rows {
                            let _ = tx
                                .send(Err(
                                    authority::AdmissionRejected("channel batch budget").into()
                                ));
                        }
                        continue;
                    }
                    self.journal.channel_batches = self.journal.channel_batches.saturating_add(1);
                    self.journal.channel_batch_entries = self
                        .journal
                        .channel_batch_entries
                        .saturating_add(rows.len() as u64);
                    room = next;
                    size += bytes;
                    for (entry, tx, _permit) in rows {
                        entries.push(entry);
                        replies.push(tx);
                    }
                }
                Call::Write(data, context, tx, _permit)
                | Call::Delivery(data, context, tx, _permit) => {
                    if tx.is_closed() {
                        continue;
                    }
                    if self.forward.pending.len() + self.writes.len() + entries.len() >= write_limit
                        || size + data.len() > FRAME_LIMIT / 2
                    {
                        let _ = tx.send(Err(authority::AdmissionRejected("write limit").into()));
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
                            tx.send(Err(authority::AdmissionRejected("projection budget").into()));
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
            .env_remove("PRIVCHAT_RAFT_BOOTSTRAP")
            .exec();
        eprintln!("cannot restart voter: {error}");
    }
    std::process::exit(75)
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

pub async fn run(
    file: String,
    cfg: ServerConfig,
    bind: String,
    keys: HashMap<String, String>,
    registration: Option<privchat_internal::directory_agent::View>,
    projection_peer: Option<privchat_internal::remote_projection::Remote>,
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
    ensure!(
        std::env::var_os("PRIVCHAT_RAFT_GROUP_COMMIT").is_none(),
        "remove obsolete SQLite journal override"
    );
    let new_voter = c.new_voter(std::env::var("PRIVCHAT_RAFT_BOOTSTRAP").as_deref() == Ok("1"))?;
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
        (permits, hold_snapshot_slots(&tx[net::SNAPSHOT]))
    });
    let leaders = router::directory::Leaders::default();
    let (outbound, ingress_keys) =
        net::serve(
            &c,
            cfg.tls_cert_path.as_deref().context("missing TLS certificate")?,
            cfg.tls_key_path.as_deref().context("missing TLS key")?,
            tx, receive_budget.clone(), lost, &keys,
        ).await?;
    let mut ingress =
        ingress::Ingress::start(&c, &cfg, &keys, leaders.clone(), &ingress_keys).await?;
    #[cfg(test)]
    let _snapshot_outbound = saturate.then(|| {
        outbound
            .values()
            .map(|links| hold_snapshot_slots(&links[net::SNAPSHOT]))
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
        let (min_election_tick, max_election_tick) =
            election_window(config.group, c.groups, preferred, backup);
        let rc = raft::Config {
            id: c.node_id,
            applied: disk.applied,
            pre_vote: true,
            check_quorum: true,
            election_tick: ELECTION_TICKS,
            min_election_tick,
            max_election_tick,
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
            raw: RawNode::new(&rc, disk, &slog::Logger::root(slog::Discard, slog::o!()))?,
            outbound: outbound.clone(),
            send_budget: send_budget.clone(),
            reads: HashMap::new(),
            writes: BTreeMap::new(),
            nonce: 0,
        });
    }
    let client = Arc::new(Client {
        leaders,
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
    let routed_directory = registration.as_ref().filter(|_| {
        std::env::var("PRIVCHAT_DIRECTORY_ROUTED").as_deref() == Ok("1")
    });
    let mut published_follower = false;
    let mut service = None;
    let mut scheduling = metrics::Scheduling::default();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut count = 0u64;
    let mut serving: Option<Vec<u64>> = None;
    let mut batches = Batches::new();

    loop {
        drive_groups(&mut nodes, &mut incoming).await?;
        let owner = (nodes[0].raw.raft.term, nodes[0].raw.raft.leader_id);
        client.leaders.update(nodes.iter().map(|n| (n.raw.raft.term, n.raw.raft.leader_id)));
        ingress.update(owner);
        let primary = nodes[0].raw.raft.state == StateRole::Leader;
        if let Some(view) = routed_directory {
            let raft = &nodes[0].raw.raft;
            let voters = &nodes[0].raw.store().members.voters;
            let eligible = raft.state == StateRole::Follower && owner.0 != 0
                && owner.1 != 0 && owner.1 != c.node_id
                && voters.contains(&c.node_id) && voters.contains(&owner.1);
            if eligible != published_follower {
                view.set_follower_ingress(eligible);
                published_follower = eligible;
            }
        }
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
            let ingress_keys = ingress_keys.clone();
            // Try alternate voters before the last coordinator on disconnect.
            // Include the coordinator last, even if the original seed was a
            // different voter. Only a serving leader can issue a new lease.
            let endpoints = c
                .peers
                .iter()
                .filter(|p| p.id != c.node_id)
                .chain(c.peers.iter().filter(|p| p.id == c.node_id))
                .map(|p| p.ingress.as_ref().unwrap_or(&p.msg).clone())
                .collect();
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
            let registration = registration.clone();
            let projection_peer = projection_peer.clone();
            let plan = c.dir.join("partition.toml");
            service = Some(tokio::spawn(async move {
                let app = ChatServer::new_coordinator(cfg).await?.with_msg_directory(registration);
                eprintln!("coordinator startup runtime_ready");
                let (pool, mut workers) = if let Some(remote) = &projection_peer {
                    app.mark_projection_writer(remote, terms[0]).await?;
                    eprintln!("coordinator startup writer_marked");
                    (None, projection::start_remote(projects, remote.clone()).await?)
                } else {
                    let (pool, workers) = projection::start(projects, app.projection_source()).await?;
                    (Some(pool), workers)
                };
                eprintln!("coordinator startup projectors_started");
                let serve = async move {
                    while let Err(e) = regional::barrier().await {
                        eprintln!("waiting for durable prefix: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    eprintln!("coordinator startup prefix_ready");
                    if let Some(remote) = projection_peer {
                        let positions = directory.persisted.iter().map(|rx| *rx.borrow()).collect();
                        let routes = remote.recover(terms[0], positions).await?;
                        directory.load(&routes).await?;
                    } else {
                        let pool = pool.context("missing embedded projection store")?;
                        projection::repair_sequences(&pool, terms[0]).await?;
                        directory.load(&pool).await?;
                    }
                    eprintln!("coordinator startup routes_ready");
                    tokio::select! {
                        result=app.run_msg_with_routes(bind,keys,endpoints,terms[0],ingress_keys)=>result?,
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
        let now = tokio::time::Instant::now();
        if batches.due(now) {
            let expired = batches.expired_background(now);
            // A previous Ready can consume the whole batching window.
            // Take one nonblocking pass over commands already present, bounded
            // by the remaining slots. Read traffic cannot extend the deadline.
            if batches.writes.len() < 32 && !commands.is_empty() {
                batches.admit_ready(None, &mut commands, now, &mut nodes, &client)?;
            }
            if let Some(group) = batches.paired_dispatch {
                let count = &mut nodes[group].journal.paired_dispatches;
                *count = count.saturating_add(1);
            }
            for (g, batch) in batches.take_due(now) {
                let deliveries = batch
                    .iter()
                    .filter(|call| matches!(call, Call::Delivery(..)))
                    .count();
                let journal = &mut nodes[g].journal;
                let dispatch = tokio::time::Instant::now();
                for call in &batch {
                    if !matches!(call, Call::Delivery(..)) {
                        if let Some(at) = call.queued_at() {
                            journal
                                .dispatch
                                .record(dispatch.saturating_duration_since(at).as_micros() as u64);
                        }
                    }
                }
                if deliveries == batch.len() {
                    journal.standalone_receipt_batches =
                        journal.standalone_receipt_batches.saturating_add(1);
                } else {
                    if expired & (1 << g) != 0 {
                        journal.queued_receipt_merges =
                            journal.queued_receipt_merges.saturating_add(1);
                    }
                    journal.mixed_receipts =
                        journal.mixed_receipts.saturating_add(deliveries as u64);
                }
                let path = nodes[g].config.path();
                nodes[g].calls(batch, &path, *client.persisted[g].borrow())?;
            }
            continue;
        }
        tokio::select! {
            due=tick.tick()=>{
                if metrics_tx.is_some() { scheduling.observe(due, tokio::time::Instant::now()); }
                count+=1;
                let mut sample=metrics_tx.as_ref().filter(|_|count%10==0).map(|_|metrics::Snapshot::new(&c,&send_budget,&receive_budget,&scheduling));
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
                        node.index_room();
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
                        pages.set_pressure(node.index_guard.band.warning || node.lag.band.warning || node.disk_guard.band.warning);
                        if let Some(sample)=sample.as_mut(){sample.record(node,projection,pages,&client.waits[i]);}
                    }
                }
                if let (Some(tx),Some(sample))=(&metrics_tx,sample){metrics::finish(tx,sample);}
                if service.as_ref().is_some_and(|j|j.is_finished()){
                    service.take().unwrap().await??;
                    return Ok(())
                }
            }
            result=ingress.stopped()=>anyhow::bail!("Msg ingress stopped: {result:?}"),
            Some((group,id))=failures.recv()=>{
                let node=&mut nodes[group];
                node.raw.report_unreachable(id);
            },
            Some(first)=incoming.recv()=>{
                let mut next = Some(first);
                let mut seen = 0u64;
                while let Some((group,m,_permit)) = next.take() {
                    if net::batchable(group,&m) {
                        seen |= 1 << group;
                        next = incoming.next_independent(net::lane(&m), seen);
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
                batches.admit_ready(Some((group,call)), &mut commands, tokio::time::Instant::now(), &mut nodes, &client)?;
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
                    }.validate()?;
                    if group != 0 {
                        assert!(min >= 15 && min >= prior_end && max <= 25);
                        prior_end = max;
                    }
                }
            }
        }
        Ok(())
    }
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
                    ingress: None,
                    routed: false,
                    spare: false,
                })
                .collect(),
        }
    }
    #[test]
    fn bootstrap_refuses_partial_voter_even_after_group_directory_loss() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut c = fixture();
        c.groups = 2;
        c.dir = root.path().join("nested/voter");
        assert!(c.new_voter(false).is_err());
        assert!(c.new_voter(true)?);
        for g in 0..2 {
            c.group = g;
            drop(Disk::open(
                &c.path(),
                &format!("{}/1", c.identity()),
                c.bootstrap(),
            )?);
            if g == 0 {
                assert!(c.new_voter(true).is_err());
            }
        }
        assert!(!c.new_voter(false)?);
        assert!(!c.new_voter(true)?);
        std::fs::remove_file(c.path().with_file_name("owner"))?;
        assert!(c.new_voter(false).is_err());
        assert!(c.new_voter(true).is_err());
        std::fs::remove_dir_all(c.path().parent().unwrap())?;
        assert!(c.new_voter(true).is_err());
        assert!(!c.path().parent().unwrap().exists());
        Ok(())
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
        #[cfg(unix)]
        {
            let moved = path.with_extension("moved");
            std::fs::rename(&path, &moved)?;
            std::os::unix::fs::symlink(&moved, &path)?;
            assert!(archive::publish(c.clone(), 0, 1).is_err());
            std::fs::remove_file(&path)?;
            std::fs::rename(moved, &path)?;
        }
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
        for i in 2..=4 {
            assert_eq!(Entry::decode(stage.raw(i)?.as_slice())?.index, i);
        }
        assert!(stage.raw(1).is_err());
        let first = first.unwrap();
        #[cfg(unix)]
        {
            let moved = first.with_extension("moved");
            std::fs::rename(&first, &moved)?;
            std::os::unix::fs::symlink(&moved, &first)?;
            assert!(archive::recover(c.clone(), 1, 4).is_err());
            std::fs::remove_file(&first)?;
            std::fs::rename(moved, &first)?;
        }
        let mut data = std::fs::read(&first)?;
        *data.last_mut().unwrap() ^= 1;
        std::fs::write(&first, data)?;
        assert!(archive::recover(c.clone(), 1, 4).is_err());
        std::fs::remove_file(first)?;
        assert!(archive::recover(c.clone(), 1, 4).is_err());
        archive::recover(c, 2, 4)?;
        Ok(())
    }
    pub(super) type TestQueue = mpsc::Receiver<(Bytes, net::Transfer)>;
    pub(super) fn voters(group: usize) -> Result<(tempfile::TempDir, Vec<Node>, TestQueue)> {
        voters_in(group, 2)
    }

    fn voters_in(group: usize, groups: usize) -> Result<(tempfile::TempDir, Vec<Node>, TestQueue)> {
        // A real three-voter group with an explicitly scheduled transport.
        let root = tempfile::tempdir()?;
        let (nodes, queue) = voters_at(root.path(), group, groups)?;
        Ok((root, nodes, queue))
    }

    pub(super) fn voters_at(
        root: &std::path::Path,
        group: usize,
        groups: usize,
    ) -> Result<(Vec<Node>, TestQueue)> {
        let (tx, queue) = mpsc::channel::<(Bytes, net::Transfer)>(128);
        let mut nodes = vec![];
        for id in 1..=3 {
            let config = Config {
                node_id: id,
                group,
                groups,
                dir: root.join(id.to_string()),
                ..fixture()
            };
            let disk = Disk::open(
                &config.path(),
                &format!("{}/{id}", config.identity()),
                config.bootstrap(),
            )?;
            let applied = disk.applied;
            let rc = raft::Config {
                applied,
                id,
                ..Default::default()
            };
            nodes.push(Node {
                projection_stats: Default::default(),
                snapshots: Default::default(),
                snapshot_timeouts: 0,
                eager_tail: None,
                journal: Default::default(),
                raw: RawNode::new(&rc, disk, &slog::Logger::root(slog::Discard, slog::o!()))?,
                forward: Default::default(),
                config,
                marker: 0,
                lag: Default::default(),
                disk_guard: Default::default(),
                index_guard: Default::default(),
                archive: None,
                outbound: (1..=3)
                    .map(|v| (v, std::array::from_fn(|_| tx.clone())))
                    .collect(),
                send_budget: net::Limits::new(groups, Some(1..=3)),
                reads: HashMap::new(),
                writes: BTreeMap::new(),
                nonce: 0,
                applied: watch::channel(applied).0,
            });
        }
        Ok((nodes, queue))
    }
    pub(super) fn pump(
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
            let header = usize::from(nodes[0].config.groups > 1);
            let msg = wire::decode(&buf[header..])?;
            if isolated && msg.to == 1 {
                continue;
            }
            nodes[msg.to as usize - 1].raw.step(msg)?;
        }
        bail!("transport failed to drain")
    }

    #[tokio::test]
    async fn quorum_read_replies_finish_while_neighbor_disk_is_locked() -> Result<()> {
        for (group, park_log) in [(0, false), (1, false), (0, true), (1, true)] {
            let (_root, mut voters_read, mut wire) = voters(group)?;
            let (_blocked, mut other, mut traffic) = voters(1 - group)?;
            voters_read[group].raw.campaign()?;
            other[0].raw.campaign()?;
            pump(&mut voters_read, &mut wire, false)?;
            pump(&mut other, &mut traffic, false)?;
            let (tx, rx) = oneshot::channel();
            let path = voters_read[0].config.path();
            voters_read[0].calls(vec![Call::Read(tx)], &path, 1)?;
            voters_read[0].drive()?;
            // Route the actual quorum exchange until only its final response
            // to this voter remains. Group zero leads locally, one remotely.
            let reply = loop {
                let (buf, _) = wire.try_recv()?;
                let msg = wire::decode(&buf[1..])?;
                if msg.to == 1
                    && matches!(
                        msg.get_msg_type(),
                        MessageType::MsgReadIndexResp | MessageType::MsgHeartbeatResponse
                    )
                {
                    break msg;
                }
                let peer = &mut voters_read[msg.to as usize - 1];
                peer.raw.step(msg)?;
                peer.drive()?;
            };
            let reader = &voters_read[0];
            assert!(reader.idle_read_reply(&reply), "{reply:?}");
            for bad in [
                Message {
                    term: reply.term + 1,
                    ..reply.clone()
                },
                Message {
                    from: 77,
                    ..reply.clone()
                },
                Message {
                    reject: true,
                    ..reply.clone()
                },
                Message {
                    index: 2,
                    commit: 2,
                    ..reply.clone()
                },
                Message {
                    context: vec![],
                    entries: vec![],
                    ..reply.clone()
                },
            ] {
                assert!(!reader.idle_read_reply(&bad));
            }
            let lock = other[0].raw.store().pause();
            other[0].raw.propose(vec![], vec![])?;
            let mut local = vec![voters_read.remove(0), other.remove(0)];
            local.sort_unstable_by_key(|n| n.config.group);
            let (send, mut inbox) = net::inbox();
            let budget = net::Limits::new(2, None::<std::iter::Empty<u64>>);
            // Force LOG lookahead to close intake before the read response
            // arrives. The ineligible frame must stay queued with its permit.
            if park_log {
                let permit = budget.reserve(group, 0, net::LOG, 1).unwrap();
                send[net::LOG]
                    .try_send((group, Message::default(), permit))
                    .unwrap();
            }
            let deliver = async {
                let _append = traffic.recv().await.context("no replication")?;
                let permit = budget
                    .reserve(group, 0, net::CONTROL, reply.encoded_len())
                    .unwrap();
                send[net::CONTROL].try_send((group, reply, permit)).unwrap();
                let result = timeout(Duration::from_secs(2), rx).await;
                drop(lock);
                assert_eq!(result??.index, 1);
                Ok::<_, anyhow::Error>(())
            };
            let (drive, delivery) = tokio::join!(drive_groups(&mut local, &mut inbox), deliver);
            delivery?;
            drive?;
            if park_log {
                let (g, msg, _) = inbox.recv().await.unwrap();
                assert_eq!(g, group);
                assert_eq!(msg, Message::default());
            }
            assert_eq!(local[group].journal.overlapping_reads, 1);
            assert_eq!(
                local[group].journal.draining_read_replies,
                u64::from(park_log)
            );
            assert_eq!(local[group].raw.store().applied, 1);
            assert!(local[group].reads.is_empty());
        }
        Ok(())
    }

    #[test]
    fn eager_tail_rejects_gaps_control_entries_and_excess_work() {
        let mut batch: Vec<_> = (1..=33)
            .map(|n| difference::tests::entry(n, n as i64))
            .collect();
        assert!(EagerTail::saved(0, &batch[..32]).is_some());
        assert!(EagerTail::saved(0, &batch).is_none());
        assert!(EagerTail::saved(0, &batch[1..3]).is_none());
        assert!(EagerTail::saved(1, &batch[..2]).is_none());
        batch[1].term += 1;
        assert!(EagerTail::saved(0, &batch[..3]).is_none());
        batch[1].term -= 1;
        batch[1].set_entry_type(EntryType::EntryConfChangeV2);
        assert!(EagerTail::saved(0, &batch[..3]).is_none());
        batch[1].set_entry_type(EntryType::EntryNormal);
        batch[1].data.clear();
        assert!(EagerTail::saved(0, &batch[..3]).is_none());
        batch[1].data.resize(256 * 1024, 0);
        assert!(EagerTail::saved(0, &batch[..3]).is_none());
    }

    #[test]
    fn mixed_append_can_finish_early_only_after_durable_tail() -> Result<()> {
        let (root, mut nodes, mut queue) = voters(0)?;
        nodes[0].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        let before = nodes[0].raw.store().applied;
        let event = difference::tests::entry(before + 1, 1).data;
        let receipt = serde_json::to_vec(&regional::Image::Delivered(
            privchat_internal::timeline::MessageDeliveryReceiptRecord {
                server_message_id: 1,
                channel_id: 7,
                sender_id: 1,
                recipient_user_id: 2,
                ack_session_id: 10,
                delivered_at: 11,
            },
        ))?;
        let (tx, mut response) = oneshot::channel();
        let (ack, mut delivered) = oneshot::channel();
        let budget = pressure::Admission::new(1);
        let a = budget.reserve(0, event.len())?;
        let b = budget.reserve(0, receipt.len())?;
        nodes[0].calls(
            vec![
                Call::Write(event, vec![], tx, a),
                Call::Delivery(receipt, vec![], ack, b),
            ],
            root.path(),
            before,
        )?;
        let mut msg = Message {
            from: 2,
            to: 1,
            term: nodes[0].raw.raft.term,
            index: before + 2,
            ..Default::default()
        };
        msg.set_msg_type(MessageType::MsgAppendResponse);
        let later = tokio::time::Instant::now() + Duration::from_secs(5);
        assert!(nodes[0].append_deadline(&msg, later).is_none());
        nodes[0].drive()?;
        msg.index -= 1;
        assert!(nodes[0].append_deadline(&msg, later).is_none());
        msg.index += 1;
        assert!(nodes[0]
            .append_deadline(&msg, later)
            .is_some_and(|t| t <= tokio::time::Instant::now()));
        assert!(response.try_recv().is_err() && delivered.try_recv().is_err());
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(response.try_recv()??, before + 1);
        assert_eq!(delivered.try_recv()??, before + 2);
        assert!(nodes.iter().all(|n| n.raw.store().applied == before + 2));
        assert!(nodes[0].append_deadline(&msg, later).is_none());
        Ok(())
    }

    #[test]
    fn early_response_requires_stable_local_tail_and_known_peer() -> Result<()> {
        let (_root, mut nodes, mut queue) = voters(1)?;
        nodes[0].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        let leader = &mut nodes[0];
        assert!(!leader.can_finish_append());
        leader.raw.propose(vec![], vec![])?;
        assert!(!leader.can_finish_append());
        leader.drive()?;
        assert!(leader.can_finish_append());
        let mut msg = Message {
            term: leader.raw.raft.term,
            from: 2,
            to: 1,
            index: 2,
            ..Default::default()
        };
        msg.set_msg_type(MessageType::MsgAppendResponse);
        assert!(leader.matches_append_response(&msg));
        let later = tokio::time::Instant::now() + Duration::from_secs(5);
        assert_eq!(leader.append_deadline(&msg, later), Some(later));
        let mut other_lane = msg.clone();
        other_lane.set_msg_type(MessageType::MsgHeartbeatResponse);
        assert!(leader.append_deadline(&other_lane, later).is_none());
        let rejected = Message {
            reject: true,
            ..msg.clone()
        };
        assert!(leader.append_deadline(&rejected, later).is_none());
        for wrong in [
            Message {
                term: msg.term + 1,
                ..msg.clone()
            },
            Message {
                term: msg.term - 1,
                ..msg.clone()
            },
            Message {
                index: 1,
                ..msg.clone()
            },
            Message {
                index: 3,
                ..msg.clone()
            },
            Message {
                to: 2,
                ..msg.clone()
            },
            Message {
                from: 1,
                ..msg.clone()
            },
            Message {
                from: 4,
                ..msg.clone()
            },
        ] {
            assert!(!leader.matches_append_response(&wrong));
        }
        Ok(())
    }

    #[tokio::test]
    async fn finished_leader_commits_while_neighbor_append_is_blocked() -> Result<()> {
        leader_during_neighbor_flush(false).await
    }

    #[tokio::test]
    async fn previous_round_leader_commits_while_neighbor_append_is_blocked() -> Result<()> {
        leader_during_neighbor_flush(true).await
    }

    async fn leader_during_neighbor_flush(previous: bool) -> Result<()> {
        let (_a, mut a, mut qa) = voters(0)?;
        let (_b, mut b, mut qb) = voters(1)?;
        a[0].raw.campaign()?;
        b[0].raw.campaign()?;
        pump(&mut a, &mut qa, false)?;
        pump(&mut b, &mut qb, false)?;
        let lock = a[0].raw.store().pause();
        a[0].raw.propose(vec![], vec![])?;
        if previous {
            b[0].raw
                .propose(vec![], difference::tests::entry(2, 1).data)?;
            b[0].drive()?;
            assert!(b[0].can_finish_append() && b[0].eager_tail.is_some());
            assert!(!b[0].needs_journal());
        } else {
            b[0].raw.propose(vec![], vec![])?;
        }
        let mut local = vec![a.remove(0), b.remove(0)];
        let mut applied = local[1].applied.subscribe();
        let (send, mut inbox) = net::inbox();
        let budget = net::Limits::new(2, None::<std::iter::Empty<u64>>);
        let deliver = async {
            let outcome = timeout(Duration::from_secs(2), async {
                drop(qa.recv().await.context("neighbor never replicated")?);
                let mut ack = None;
                while let Some((buf, _)) = qb.recv().await {
                    let msg = wire::decode(&buf[1..])?;
                    if msg.get_msg_type() == MessageType::MsgAppend && msg.to == 2 {
                        b[0].raw.step(msg)?;
                        b[0].drive()?;
                    } else if msg.get_msg_type() == MessageType::MsgAppendResponse && msg.from == 2
                    {
                        ack = Some(msg);
                        break;
                    }
                }
                let ack = ack.context("no append response")?;
                assert_eq!(ack.index, 2);
                assert_eq!(*applied.borrow(), 1);
                let permit = budget
                    .reserve(1, 0, net::CONTROL, ack.encoded_len())
                    .unwrap();
                send[net::CONTROL].try_send((1, ack, permit)).unwrap();
                applied.wait_for(|n| *n == 2).await?;
                Ok::<_, anyhow::Error>(())
            })
            .await;
            drop(lock);
            outcome?
        };
        let (drive, delivery) = tokio::join!(drive_groups(&mut local, &mut inbox), deliver);
        delivery?;
        drive?;
        assert_eq!(
            local[1].journal.previous_tail_completions,
            u64::from(previous)
        );
        assert_eq!(local[1].journal.overlapping_responses, 1);
        assert_eq!(local[1].raw.store().hard.commit, 2);
        assert_eq!(local[0].raw.store().applied, 1);
        Ok(())
    }
    #[tokio::test]
    async fn parked_append_allows_one_idle_read_probe_before_unlock() -> Result<()> {
        check_idle_probe(1, true).await
    }

    #[tokio::test]
    async fn coordinator_read_probe_during_shard_flush() -> Result<()> {
        check_idle_probe(0, false).await?;
        check_idle_probe(0, true).await
    }

    async fn check_idle_probe(idle: usize, park: bool) -> Result<()> {
        let busy = 1 - idle;
        let (_a, mut a, mut qa) = voters(busy)?;
        let (_b, mut b, mut qb) = voters(idle)?;
        a[0].raw.campaign()?;
        b[1].raw.campaign()?;
        pump(&mut a, &mut qa, false)?;
        pump(&mut b, &mut qb, false)?;
        let lock = a[0].raw.store().pause();
        a[0].raw.propose(vec![], vec![])?;
        let mut local = vec![a.remove(0), b.remove(0)];
        local.sort_by_key(|n| n.config.group);
        let prior = local[idle].raw.store().hard.clone();
        let (send, mut inbox) = net::inbox();
        let budget = net::Limits::new(2, None::<std::iter::Empty<u64>>);
        let mut probe = Message {
            term: local[idle].raw.raft.term,
            from: 2,
            to: 1,
            commit: local[idle].raw.store().applied,
            context: vec![42],
            ..Default::default()
        };
        probe.set_msg_type(MessageType::MsgHeartbeat);
        let mut parked = Message::default();
        parked.set_msg_type(MessageType::MsgAppend);
        if park {
            send[net::LOG]
                .try_send((
                    busy,
                    parked.clone(),
                    budget.reserve(busy, 0, net::LOG, 1).unwrap(),
                ))
                .unwrap();
        }
        let deliver = async {
            let _ = qa.recv().await.context("no replication")?;
            for nonce in [42, 43] {
                let mut msg = probe.clone();
                msg.context = vec![nonce];
                send[net::CONTROL]
                    .try_send((idle, msg, budget.reserve(idle, 0, net::CONTROL, 1).unwrap()))
                    .unwrap();
            }
            let reply = timeout(Duration::from_secs(1), qb.recv()).await;
            drop(lock);
            let (buf, _) = reply?.context("no heartbeat response")?;
            let msg = wire::decode(&buf[1..])?;
            assert_eq!(msg.get_msg_type(), MessageType::MsgHeartbeatResponse);
            assert_eq!(msg.context, [42]);
            Ok::<_, anyhow::Error>(())
        };
        let (drive, delivery) = tokio::join!(drive_groups(&mut local, &mut inbox), deliver);
        drive?;
        delivery?;
        assert_eq!(local[idle].raw.store().applied, probe.commit);
        assert_eq!(local[idle].journal.overlapping_reads, 1);
        assert_eq!(local[idle].journal.draining_read_replies, 0);
        assert_eq!(local[idle].journal.draining_read_probes, u64::from(park));
        assert_eq!(local[idle].raw.store().hard, prior);
        assert_eq!(local[idle].raw.raft.leader_id, 2);
        assert!(qb.try_recv().is_err());
        probe.context = vec![43];
        let mut remaining = Vec::new();
        for _ in 0..(1 + usize::from(park)) {
            remaining.push(
                timeout(Duration::from_secs(1), inbox.recv())
                    .await?
                    .unwrap()
                    .1,
            );
        }
        assert!(remaining.contains(&parked) == park && remaining.contains(&probe));
        Ok(())
    }
    #[test]
    fn follower_commit_requires_exact_durable_tail_and_current_leader() -> Result<()> {
        let (_root, mut nodes, mut wire) = voters(1)?;
        nodes[1].raw.campaign()?;
        pump(&mut nodes, &mut wire, false)?;
        nodes[1].raw.propose(vec![], vec![])?;
        nodes[1].drive()?;
        let mut append = None;
        while let Ok((buf, _)) = wire.try_recv() {
            let msg = wire::decode(&buf[1..])?;
            if msg.to == 1 && msg.get_msg_type() == MessageType::MsgAppend {
                append = Some(msg);
            }
        }
        let follower = &mut nodes[0];
        follower.raw.step(append.context("no append")?)?;
        let term = follower.raw.raft.term;
        let mut msg = Message {
            from: 2,
            to: 1,
            term,
            log_term: term,
            index: 2,
            commit: 2,
            ..Default::default()
        };
        msg.set_msg_type(MessageType::MsgAppend);
        assert!(!follower.matches_pending_commit(&msg));
        follower.drive()?;
        assert!(follower.matches_pending_commit(&msg));
        for other in [
            Message {
                from: 3,
                ..msg.clone()
            },
            Message {
                to: 3,
                ..msg.clone()
            },
            Message {
                term: term - 1,
                ..msg.clone()
            },
            Message {
                term: term + 1,
                ..msg.clone()
            },
            Message {
                log_term: term - 1,
                ..msg.clone()
            },
            Message {
                reject: true,
                ..msg.clone()
            },
            Message {
                index: 1,
                commit: 1,
                ..msg.clone()
            },
            Message {
                index: 3,
                commit: 3,
                ..msg.clone()
            },
            Message {
                commit: 1,
                ..msg.clone()
            },
            Message {
                entries: vec![Entry::default()],
                ..msg.clone()
            },
        ] {
            assert!(!follower.matches_pending_commit(&other));
        }
        follower.raw.step(msg.clone())?;
        follower.drive()?;
        assert!(!follower.matches_pending_commit(&msg));
        Ok(())
    }

    #[tokio::test]
    async fn newly_persisted_follower_applies_commit_while_neighbor_still_blocked() -> Result<()> {
        let (_a, mut a, mut qa) = voters(0)?;
        let (_b, mut b, mut qb) = voters(1)?;
        a[0].raw.campaign()?;
        b[1].raw.campaign()?;
        pump(&mut a, &mut qa, false)?;
        pump(&mut b, &mut qb, false)?;
        let lock = a[0].raw.store().pause();
        a[0].raw.propose(vec![], vec![])?;
        b[1].raw.propose(vec![], vec![])?;
        b[1].drive()?;
        let mut append = None;
        while let Ok((buf, _)) = qb.try_recv() {
            let msg = wire::decode(&buf[1..])?;
            if msg.to == 1 && msg.get_msg_type() == MessageType::MsgAppend {
                append = Some(msg);
            }
        }
        b[0].raw.step(append.context("missing initial append")?)?;
        let mut local = vec![a.remove(0), b.remove(0)];
        let mut applied = local[1].applied.subscribe();
        let (send, mut inbox) = net::inbox();
        let budget = net::Limits::new(2, None::<std::iter::Empty<u64>>);
        let deliver = async {
            let result = timeout(Duration::from_secs(2), async {
                drop(qa.recv().await.context("neighbor stopped")?);
                let (buf, _) = qb.recv().await.context("no follower receipt")?;
                let ack = wire::decode(&buf[1..])?;
                assert_eq!(ack.get_msg_type(), MessageType::MsgAppendResponse);
                assert_eq!(ack.index, 2);
                assert_eq!(*applied.borrow(), 1);
                b[0].raw.step(ack)?;
                b[0].drive()?;
                let mut commit = None;
                while let Ok((buf, _)) = qb.try_recv() {
                    let msg = wire::decode(&buf[1..])?;
                    if msg.to == 1
                        && msg.get_msg_type() == MessageType::MsgAppend
                        && msg.commit == 2
                    {
                        commit = Some(msg);
                    }
                }
                let msg = commit.context("missing commit notice")?;
                assert!(msg.entries.is_empty());
                let permit = budget.reserve(1, 0, net::LOG, msg.encoded_len()).unwrap();
                send[net::LOG].try_send((1, msg, permit)).unwrap();
                applied.wait_for(|n| *n == 2).await?;
                Ok::<_, anyhow::Error>(())
            })
            .await;
            drop(lock);
            result.context("commit waited for unrelated worker")?
        };
        let (drive, delivery) = tokio::join!(drive_groups(&mut local, &mut inbox), deliver);
        delivery?;
        drive?;
        assert_eq!(local[1].journal.overlapping_commits, 1);
        assert_eq!(local[1].raw.store().hard.commit, 2);
        assert_eq!(local[0].raw.store().applied, 1);
        Ok(())
    }

    #[tokio::test]
    async fn follower_persists_during_another_groups_blocked_append() -> Result<()> {
        blocked_neighbor(false, false).await
    }

    #[tokio::test]
    async fn follower_applies_durable_prefix_during_neighbor_flush() -> Result<()> {
        blocked_neighbor(true, false).await
    }

    #[tokio::test]
    async fn previous_round_follower_applies_after_worker_pool_was_full() -> Result<()> {
        blocked_neighbor(true, true).await
    }

    async fn blocked_neighbor(commit_only: bool, saturated: bool) -> Result<()> {
        let groups = if saturated { 8 } else { 2 };
        let (_a, mut a, mut qa) = voters_in(0, groups)?;
        let (_b, mut b, mut qb) = voters_in(1, groups)?;
        a[0].raw.campaign()?;
        b[1].raw.campaign()?;
        pump(&mut a, &mut qa, false)?;
        pump(&mut b, &mut qb, false)?;
        let lock = a[0].raw.store().pause();
        a[0].raw.propose(vec![], vec![])?;
        b[1].raw.propose(vec![], vec![])?;
        b[1].drive()?;
        let mut append = None;
        while let Ok((buf, _)) = qb.try_recv() {
            let msg = wire::decode(&buf[1..])?;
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
            b[1].raw.step(wire::decode(&buf[1..])?)?;
            b[1].drive()?;
            let mut commit = None;
            while let Ok((buf, _)) = qb.try_recv() {
                let msg = wire::decode(&buf[1..])?;
                if msg.to == 1 && msg.get_msg_type() == MessageType::MsgAppend && msg.commit == 2 {
                    commit = Some(msg);
                }
            }
            append = commit.context("missing commit-only append")?;
            assert!(append.entries.is_empty());
        }
        let mut local = vec![a.remove(0), b.remove(0)];
        // Admit no inbound work until at least one other Ready has
        // finished. Group 1 has the prefix from a prior drive, not this one.
        let mut peers = Vec::new();
        for group in 2..groups {
            let (root, mut voters, mut wire) = voters_in(group, groups)?;
            voters[0].raw.campaign()?;
            pump(&mut voters, &mut wire, false)?;
            voters[0].raw.propose(vec![], vec![])?;
            local.push(voters.remove(0));
            peers.push((root, wire));
        }
        let (send, mut inbox) = net::inbox();
        let budget = net::Limits::new(groups, None::<std::iter::Empty<u64>>);
        let deliver = async {
            // The group zero leader has emitted replication traffic and
            // cannot finish its own durable append while the lock is held.
            let (buf, _) = qa.recv().await.context("leader stopped")?;
            assert_eq!(
                wire::decode(&buf[1..])?.get_msg_type(),
                MessageType::MsgAppend
            );
            let mut probe = Message {
                term: append.term,
                from: 2,
                to: 1,
                commit: 1,
                context: vec![42],
                ..Default::default()
            };
            probe.set_msg_type(MessageType::MsgHeartbeat);
            let permit = budget
                .reserve(1, 0, net::CONTROL, probe.encoded_len())
                .unwrap();
            send[net::CONTROL].try_send((1, probe, permit)).unwrap();
            let (buf, _) = timeout(Duration::from_secs(2), qb.recv())
                .await?
                .context("missing quorum heartbeat response")?;
            let reply = wire::decode(&buf[1..])?;
            assert_eq!(reply.get_msg_type(), MessageType::MsgHeartbeatResponse);
            assert_eq!(reply.context, vec![42]);
            let permit = budget
                .reserve(1, 0, net::LOG, append.encoded_len())
                .unwrap();
            send[net::LOG].try_send((1, append, permit)).unwrap();
            let response = timeout(Duration::from_secs(2), qb.recv()).await;
            drop(lock);
            let (buf, _) = response?.context("follower stopped")?;
            let receipt = wire::decode(&buf[1..])?;
            assert_eq!(receipt.get_msg_type(), MessageType::MsgAppendResponse);
            assert!(!receipt.reject);
            assert_eq!((receipt.from, receipt.to, receipt.index), (1, 2, 2));
            Ok::<_, anyhow::Error>(())
        };
        let (drive, delivery) = tokio::join!(drive_groups(&mut local, &mut inbox), deliver);
        delivery?;
        drive?;
        if saturated {
            assert_eq!(local[1].journal.previous_tail_completions, 1);
            assert_eq!(local[1].journal.overlapping_commits, 1);
        }
        assert_eq!(local[1].journal.overlapping_reads, 1);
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
            let msg = wire::decode(&buf[1..])?;
            if msg.to == 2 {
                a[1].raw.step(msg)?;
            }
        }
        assert!(!a[1].raw.raft.raft_log.unstable_entries().is_empty());
        let lock = a[1].raw.store().pause();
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
        let forwarded = wire::decode(&buf[1..])?;
        let (send, mut inbox) = net::inbox();
        let budget = net::Limits::new(2, None::<std::iter::Empty<u64>>);
        let permit = budget
            .reserve(1, 0, net::LOG, forwarded.encoded_len())
            .unwrap();
        let key = b[0].ticket().pack(&[]);
        let mut read = Message {
            from: 1,
            to: 2,
            entries: vec![Entry {
                data: key.clone(),
                ..Default::default()
            }],
            ..Default::default()
        };
        read.set_msg_type(MessageType::MsgReadIndex);
        let control = budget
            .reserve(1, 0, net::CONTROL, read.encoded_len())
            .unwrap();
        send[net::CONTROL].try_send((1, read, control)).unwrap();
        let mut local = vec![a.remove(1), b.remove(1)];
        let observe = async {
            // The bound leader must start quorum confirmation, never answer
            // from its own state. Both remote voters receive the read nonce.
            let mut targets = Vec::new();
            for _ in 0..2 {
                let (buf, _) = timeout(Duration::from_secs(2), qb.recv())
                    .await?
                    .context("missing quorum probe")?;
                let heartbeat = wire::decode(&buf[1..])?;
                assert_eq!(heartbeat.get_msg_type(), MessageType::MsgHeartbeat);
                assert_eq!(heartbeat.context, key);
                targets.push(heartbeat.to);
            }
            targets.sort();
            assert_eq!(targets, [1, 3]);
            send[net::LOG].try_send((1, forwarded, permit)).unwrap();
            let result = timeout(Duration::from_secs(2), qb.recv()).await;
            drop(lock);
            let (buf, _) = result?.context("missing replication")?;
            let replication = wire::decode(&buf[1..])?;
            assert_eq!(replication.get_msg_type(), MessageType::MsgAppend);
            assert_eq!(replication.entries[0].index, base + 1);
            Ok::<_, anyhow::Error>(())
        };
        let (drive, observed) = tokio::join!(drive_groups(&mut local, &mut inbox), observe);
        observed?;
        drive?;
        assert_eq!(local[1].journal.overlapping_reads, 1);
        assert_eq!(local[1].raw.store().last_index()?, base + 1);
        assert_eq!(local[1].raw.store().applied, base);
        assert!(matches!(
            ack.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn completed_append_waits_when_deferred_journal_took_last_slot() -> Result<()> {
        let mut follower = None;
        let mut roots = Vec::new();
        let mut wires = Vec::new();
        let mut local = Vec::new();
        let mut locks = Vec::new();
        // Groups 1..4 launch first. The only unblocked journal (4) finishes
        // its append and its worker is immediately reused by group zero.
        for g in 0..5 {
            let (root, mut voters, mut wire) = voters_in(g, 8)?;
            voters[0].raw.campaign()?;
            pump(&mut voters, &mut wire, false)?;
            let mut n = voters.remove(0);
            n.raw.propose(vec![], vec![])?;
            if g < 4 {
                let db = n.raw.store().pause();
                locks.push(db);
            }
            if g == 4 {
                follower = Some(voters.remove(0));
            }
            roots.push(root);
            wires.push(wire);
            local.push(n);
        }
        let mut pos = local[4].applied.subscribe();
        let (send, mut inbox) = net::inbox();
        let budget = net::Limits::new(8, None::<std::iter::Empty<u64>>);
        let deliver = async {
            // Group zero has emitted its append and is blocked on its disk.
            let ack = timeout(Duration::from_secs(3), async {
                let mut peer = follower.context("missing follower")?;
                drop(wires[0].recv().await.context("no deferred replication")?);
                while let Some((data, _)) = wires[4].recv().await {
                    let msg = wire::decode(&data[1..])?;
                    if msg.to == 2 && msg.get_msg_type() == MessageType::MsgAppend {
                        peer.raw.step(msg)?;
                        peer.drive()?;
                    } else if msg.from == 2 && msg.get_msg_type() == MessageType::MsgAppendResponse
                    {
                        return Ok::<_, anyhow::Error>(msg);
                    }
                }
                bail!("missing follower response")
            })
            .await??;
            let permit = budget
                .reserve(4, 0, net::CONTROL, ack.encoded_len())
                .unwrap();
            send[net::CONTROL].try_send((4, ack, permit)).unwrap();
            let premature = timeout(Duration::from_millis(250), pos.changed()).await;
            drop(locks.pop().unwrap());
            let result = timeout(Duration::from_secs(2), pos.wait_for(|n| *n == 2)).await;
            locks.clear();
            assert!(premature.is_err());
            assert_eq!(*result??, 2);
            Ok::<_, anyhow::Error>(())
        };
        let (drive, observed) = tokio::join!(drive_groups(&mut local, &mut inbox), deliver);
        drive?;
        observed?;
        assert_eq!(local[4].journal.overlapping_responses, 1);
        Ok(())
    }

    #[tokio::test]
    async fn applied_only_round_bounds_workers_and_reuses_a_free_slot() -> Result<()> {
        let mut roots = Vec::new();
        let mut wires = Vec::new();
        let mut local = Vec::new();
        let mut locks = Vec::new();
        for g in 0..8 {
            let (root, mut voters, mut wire) = voters_in(g, 8)?;
            voters[0].raw.campaign()?;
            pump(&mut voters, &mut wire, false)?;
            voters[0].raw.propose(vec![], vec![])?;
            voters[0].drive()?;
            // One follower confirms a durable entry. Leave the leader's
            // resulting commit-only Ready pending for the joint round.
            while voters[0].raw.raft.raft_log.committed < 2 {
                let (buf, _) = wire.try_recv()?;
                let msg = wire::decode(&buf[1..])?;
                let peer = &mut voters[msg.to as usize - 1];
                peer.raw.step(msg)?;
                if peer.config.node_id != 1 {
                    peer.drive()?;
                }
            }
            let n = voters.remove(0);
            assert!(n.raw.raft.raft_log.unstable_entries().is_empty());
            assert_eq!(n.raw.store().applied, 1);
            assert!(n.needs_journal());
            if g >= 4 {
                let db = n.raw.store().pause();
                locks.push(db);
            }
            roots.push(root);
            wires.push(wire);
            local.push(n);
        }
        let mut first = local[0].applied.subscribe();
        let mut last = local[3].applied.subscribe();
        let (_links, mut inbox) = net::inbox();
        let observe = async {
            // All four workers are pinned. No fifth transaction may run
            // inline or on an extra worker. Free one and drain the queue.
            tokio::time::sleep(Duration::from_millis(80)).await;
            let before = (*first.borrow(), *last.borrow());
            drop(locks.pop().unwrap());
            let outcome = timeout(Duration::from_secs(3), async {
                first.wait_for(|n| *n == 2).await?;
                last.wait_for(|n| *n == 2).await?;
                Ok::<_, anyhow::Error>(())
            })
            .await;
            locks.clear();
            assert_eq!(before, (1, 1));
            outcome??;
            Ok::<_, anyhow::Error>(())
        };
        let (drive, observed) = tokio::join!(drive_groups(&mut local, &mut inbox), observe);
        drive?;
        observed?;
        assert_eq!(local.len(), 8);
        for (g, n) in local.iter().enumerate() {
            assert_eq!(n.config.group, g);
            assert_eq!(n.raw.store().applied, 2);
            assert!(!n.needs_journal());
        }
        Ok(())
    }

    #[test]
    fn committed_message_waits_for_coordinator_apply_before_ack() -> Result<()> {
        for group in [0, 1] {
            for fail in [false, true] {
                let (root, mut nodes, mut queue) = voters(group)?;
                let owner = (7, 1);
                nodes[group].raw.campaign()?;
                pump(&mut nodes, &mut queue, false)?;
                if group != 0 {
                    nodes[group].bind_owner(owner)?;
                    pump(&mut nodes, &mut queue, false)?;
                }
                let before = nodes[0].raw.store().applied;
                let mut visible = nodes[0].applied.subscribe();
                let data = difference::tests::entry(before + 1, 1).data;
                let permit = pressure::Admission::new(2).reserve(group, data.len())?;
                let (tx, mut ack) = oneshot::channel();
                nodes[0].calls(
                    vec![Call::Write(data, vec![], tx, permit)],
                    root.path(),
                    before,
                )?;
                // Stop the coordinator after RawNode accepts the quorum commit,
                // before consuming Ready. Continue all earlier replication, even
                // when the coordinator is a follower of the business group.
                for _ in 0..64 {
                    for n in &mut nodes {
                        n.drive()?;
                    }
                    let (frame, _permit) = queue.try_recv()?;
                    let m = wire::decode(&frame[1..])?;
                    let target = &mut nodes[m.to as usize - 1];
                    if m.get_msg_type() == MessageType::MsgPropose {
                        target.receive_shard(m, owner)?;
                    } else {
                        target.raw.step(m)?;
                    }
                    if nodes[0].raw.raft.raft_log.committed > before {
                        break;
                    }
                }
                let coordinator = &mut nodes[0];
                assert_eq!(coordinator.raw.raft.raft_log.committed, before + 1);
                assert_eq!(coordinator.raw.store().applied, before);
                assert!(!visible.has_changed()?);
                assert!(matches!(
                    ack.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
                if fail {
                    coordinator
                        .raw
                        .store()
                        .fault
                        .store(2, std::sync::atomic::Ordering::Release);
                    let error = coordinator.drive().unwrap_err();
                    assert!(format!("{error:#}").contains("fixture journal failure"));
                    assert_eq!(coordinator.raw.store().applied, before);
                    assert!(!visible.has_changed()?);
                    assert!(matches!(
                        ack.try_recv(),
                        Err(oneshot::error::TryRecvError::Empty)
                    ));
                    drop(nodes);
                    assert!(matches!(
                        ack.try_recv(),
                        Err(oneshot::error::TryRecvError::Closed)
                    ));
                } else {
                    coordinator.drive()?;
                    assert_eq!(coordinator.raw.store().applied, before + 1);
                    assert_eq!(*visible.borrow_and_update(), before + 1);
                    assert_eq!(ack.try_recv()??, before + 1);
                    pump(&mut nodes, &mut queue, false)?;
                    assert!(nodes.iter().all(|n| n.raw.store().applied == before + 1));
                }
            }
        }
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
        leaders[1]
            .raw
            .store()
            .fault
            .store(2, std::sync::atomic::Ordering::Release);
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
        assert_eq!(leaders[1].raw.store().last_index()?, 1);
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
            .is::<authority::AdmissionRejected>());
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
            .is::<authority::AdmissionRejected>());
        assert_eq!(nodes[0].forward.queue_refusals, 2);
        assert_eq!(nodes[0].forward.pending.len(), 1);
        // Queue acceptance and a subsequent connectivity error are both
        // insufficient evidence of the original proposal's outcome.
        nodes[0].raw.report_unreachable(2);
        assert!(matches!(
            first.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        nodes[1].receive_shard(wire::decode(&payload[1..])?, owner)?;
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
        assert_eq!(index.try_recv()?.index, before);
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
            assert_eq!(observed.try_recv()?.index, before);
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

    #[tokio::test]
    async fn fully_projected_index_pressure_preserves_reads_and_checkpoint_capacity() -> Result<()>
    {
        let (root, mut nodes, mut queue) = voters_in(0, 1)?;
        nodes[0].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        nodes[0].config.pressure = toml::from_str("wal_index_bytes=2097152")?;
        let data = serde_json::to_vec(&regional::Image::Rejected)?;
        // raft-rs defaults to one entry per frame in this fixture.
        nodes[0].raw.raft.max_msg_size = 1 << 20;
        let mut fill = Message::default();
        fill.set_msg_type(MessageType::MsgPropose);
        fill.from = nodes[0].raw.raft.id;
        fill.set_entries(vec![
            Entry {
                data: data.clone(),
                ..Default::default()
            };
            895 - nodes[0].raw.store().applied as usize
        ]);
        nodes[0].raw.step(fill)?;
        pump(&mut nodes, &mut queue, false)?;
        let budget = pressure::Admission::new(1);
        let write = || -> Result<_> {
            let (tx, rx) = oneshot::channel();
            Ok((
                Call::Write(data.clone(), vec![], tx, budget.reserve(0, data.len())?),
                rx,
            ))
        };
        let (first, mut ok) = write()?;
        let (excess, mut refused) = write()?;
        nodes[0].calls(vec![first, excess], root.path(), 895)?;
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(ok.try_recv()??, 896);
        assert!(refused.try_recv()?.is_err());
        let (read, mut pos) = oneshot::channel();
        let (blocked, mut refused) = write()?;
        nodes[0].calls(vec![blocked, Call::Read(read)], root.path(), 896)?;
        pump(&mut nodes, &mut queue, false)?;
        assert!(nodes[0].index_guard.band.paused);
        assert_eq!(pos.try_recv()?.index, 896);
        assert!(refused.try_recv()?.is_err());
        nodes[0].raw.propose(
            [CHECKPOINT, &896u64.to_be_bytes(), &[42; 32]].concat(),
            vec![],
        )?;
        pump(&mut nodes, &mut queue, false)?;
        assert!(nodes.iter().all(|n| n.raw.store().floor() == 896));
        let (next, mut answer) = write()?;
        nodes[0].calls(vec![next], root.path(), 897)?;
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(answer.try_recv()??, 898);
        assert!(!nodes[0].index_guard.band.paused);
        Ok(())
    }

    #[tokio::test]
    async fn split_series_preserves_first_claim_after_leader_loss() -> Result<()> {
        let (root, mut nodes, mut queue) = voters(0)?;
        nodes[0].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        let base = nodes[0].raw.store().applied;
        // Ask raft-rs itself to split the two entries into distinct frames.
        nodes[0].raw.raft.max_msg_size = 1;
        let budget = pressure::Admission::new(1);
        let first = routes::series_item(101, 1, 71)?;
        let lost = routes::series_item(102, 2, 72)?;
        let mut answers = Vec::new();
        let mut rows = Vec::new();
        for data in [first.clone(), lost.clone()] {
            let permit = budget.reserve(0, data.len())?;
            let (tx, rx) = oneshot::channel();
            rows.push((
                Entry {
                    data,
                    ..Default::default()
                },
                tx,
                permit,
            ));
            answers.push(rx);
        }
        nodes[0].calls(vec![Call::Series(rows)], root.path(), base)?;
        nodes[0].drive()?;
        assert_eq!(nodes[0].raw.store().last_index()?, base + 2);
        while nodes[0].raw.store().applied == base {
            let (data, _) = queue.try_recv()?;
            let msg = wire::decode(&data[1..])?;
            if msg.to == 2 {
                assert_eq!(msg.entries.len(), 1);
                assert_eq!(msg.entries[0].data, first);
                nodes[1].raw.step(msg)?;
                nodes[1].drive()?;
            } else if msg.to == 1 {
                assert_eq!(msg.index, base + 1);
                nodes[0].raw.step(msg)?;
                nodes[0].drive()?;
            }
        }
        // Lose the original coordinator after local apply of the first entry.
        // No second append or commit announcement reaches either peer.
        assert_eq!(nodes[0].raw.store().applied, base + 1);
        assert_eq!(nodes[0].writes.len(), 1);
        nodes[0].writes.clear();
        while queue.try_recv().is_ok() {}
        assert!(routes::series_outcome(answers)
            .await
            .unwrap_err()
            .is::<authority::ProposalUnconfirmed>());
        nodes[1].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(nodes[1].raw.raft.state, StateRole::Leader);
        let timeline = |n: &Node| -> Result<Vec<Vec<u8>>> {
            let handle = disk::view(&n.config.path())?;
            let v = handle.read().unwrap();
            v.timeline[&7]
                .positions
                .values()
                .map(|i| Ok(v.log.entry(*i)?.data))
                .collect()
        };
        for voter in &nodes {
            assert_eq!(timeline(voter)?, vec![first.clone()]);
        }
        // Retry only the claim missing from the new committed prefix. The
        // former leader's speculative ID must not survive reconciliation.
        let retry = routes::series_item(103, 2, 72)?;
        let permit = budget.reserve(0, retry.len())?;
        let (tx, rx) = oneshot::channel();
        let persisted = nodes[1].raw.store().applied;
        nodes[1].calls(
            vec![Call::Write(retry.clone(), vec![], tx, permit)],
            root.path(),
            persisted,
        )?;
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(rx.await??, persisted + 1);
        for voter in &nodes {
            assert_eq!(timeline(voter)?, vec![first.clone(), retry.clone()]);
        }
        Ok(())
    }

    #[test]
    fn channel_batch_admission_is_indivisible_and_keeps_distinct_indexes() -> Result<()> {
        let (root, mut nodes, mut queue) = voters(0)?;
        nodes[0].raw.campaign()?;
        pump(&mut nodes, &mut queue, false)?;
        let base = nodes[0].raw.store().applied;
        let budget = pressure::Admission::new(1);
        for (capacity, cancel, accept) in [(2, false, false), (3, true, false), (3, false, true)] {
            let mut rows = vec![];
            let mut replies = vec![];
            for n in 1..=3 {
                let mut e = difference::tests::entry(base + n, n as i64);
                e.index = 0;
                e.term = 0;
                let permit = budget.reserve(0, e.data.len())?;
                let (tx, rx) = oneshot::channel();
                rows.push((e, tx, permit));
                replies.push(rx);
            }
            if cancel {
                drop(replies.remove(1))
            }
            nodes[0].config.pressure = toml::from_str(&format!("pending_entries={capacity}"))?;
            nodes[0].calls(vec![Call::Series(rows)], root.path(), base)?;
            pump(&mut nodes, &mut queue, false)?;
            for (i, mut rx) in replies.into_iter().enumerate() {
                if accept {
                    assert_eq!(rx.try_recv()??, base + i as u64 + 1);
                } else {
                    assert!(rx
                        .try_recv()?
                        .unwrap_err()
                        .is::<authority::AdmissionRejected>());
                }
            }
            for node in &nodes {
                assert_eq!(
                    node.raw.store().applied,
                    if accept { base + 3 } else { base }
                );
                assert_eq!(node.raw.store().last_index()?, node.raw.store().applied);
            }
        }
        assert_eq!(nodes[0].journal.channel_batches, 1);
        assert_eq!(nodes[0].journal.channel_batch_entries, 3);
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
        assert_eq!(index.try_recv()?.index, base + 2);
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
        let msg = wire::decode(&buf[1..])?;
        assert_eq!(msg.entries.len(), 1);
        nodes[1].receive_shard(msg, owner)?;
        pump(&mut nodes, &mut queue, false)?;
        assert_eq!(ack.try_recv()??, base + 1);
        assert!(nodes[0].forward.pending.is_empty());
        assert!(nodes[0].raw.store().pending_bytes(base)? <= bytes);
        let (next, mut next_ack) = proposal()?;
        nodes[0].calls(vec![next], root.path(), base + 1)?;
        let (buf, _) = queue.try_recv()?;
        nodes[1].receive_shard(wire::decode(&buf[1..])?, owner)?;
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
        let request = wire::decode(&buf[1..])?;
        nodes[1].lag.band.paused = true;
        nodes[1].receive_shard(request.clone(), owner)?;
        let (buf, _) = queue.try_recv()?;
        let refusal = wire::decode(&buf[1..])?;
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
                .is::<authority::AdmissionRejected>());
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
        let retry = wire::decode(&buf[1..])?;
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
        let mut receipt = Message {
            term: nodes[0].raw.raft.term,
            from: 2,
            to: 1,
            index: before + 1,
            ..Default::default()
        };
        receipt.set_msg_type(MessageType::MsgAppendResponse);
        let later = tokio::time::Instant::now() + Duration::from_secs(5);
        assert!(nodes[0]
            .append_deadline(&receipt, later)
            .is_some_and(|when| when <= tokio::time::Instant::now()));
        receipt.term += 1;
        assert!(nodes[0].append_deadline(&receipt, later).is_none());
        assert!(ack.try_recv().is_err());
        // Deliver both appends but hold their receipts. Save the last FULL
        // state of each voter, before any of them learn the new commit index.
        for _ in 0..2 {
            let (buf, _) = queue.try_recv()?;
            let msg = wire::decode(&buf[1..])?;
            assert_eq!(msg.get_msg_type(), MessageType::MsgAppend);
            let n = &mut nodes[msg.to as usize - 1];
            n.raw.step(msg)?;
            n.drive()?;
        }
        for n in &nodes {
            assert_eq!(n.raw.store().hard.commit, before);
            assert_eq!(n.raw.store().last_index()?, before + 1);
            let image = n.config.dir.join("restart/raft.wal");
            std::fs::create_dir_all(image.parent().unwrap())?;
            std::fs::copy(
                n.config.path().with_file_name("owner"),
                image.with_file_name("owner"),
            )?;
            std::fs::copy(n.config.path(), image)?;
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
                &n.config.dir.join("restart/raft.wal"),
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
            let handle = disk::view(&n.config.dir.join("restart/raft.wal"))?;
            let v = handle.read().unwrap();
            let pos = &v.timeline[&7].positions;
            let count = pos.len();
            let (&pts, &idx) = pos.first_key_value().unwrap();
            let raw = v.log.raw(idx)?;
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
            let msg = wire::decode(&buf[1..])?;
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
        let msg = wire::decode(&buf[1..])?;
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

#[test]
fn expired_receipts_merge_queued_writes_without_waiting_or_draining_unbounded_reads() {
    let mut b = Batches::new();
    let start = tokio::time::Instant::now();
    let budget = pressure::Admission::new(2);
    let receipt = |g| {
        Call::Delivery(
            vec![1],
            vec![],
            oneshot::channel().0,
            budget.reserve(g, 1).unwrap(),
        )
    };
    let write = || {
        Call::Write(
            vec![2],
            vec![],
            oneshot::channel().0,
            budget.reserve(0, 1).unwrap(),
        )
    };
    b.push(0, receipt(0), start, 0);
    let deadline = b.deadline;
    b.push(1, receipt(1), start + Duration::from_millis(20), 0);
    assert_eq!(b.expired_background(start), 0);
    let now = deadline + Duration::from_millis(5);
    assert_eq!(b.expired_background(now), 1);
    let (tx, mut rx) = mpsc::channel(64);
    tx.try_send((0, write())).ok().unwrap();
    for _ in 0..30 {
        tx.try_send((1, Call::Read(oneshot::channel().0)))
            .ok()
            .unwrap();
    }
    let readers = b.collect_ready(None, &mut rx, now, |_, _| 0);
    assert_eq!(readers[&1].len(), 29);
    assert_eq!(rx.len(), 1);
    assert_eq!(b.deadline, deadline);
    assert_eq!(b.expired_background(now), 0);
    assert!(b.due(now));
    let batch = b.take();
    assert_eq!(batch.len(), 1);
    assert!(matches!(
        batch[&0][..],
        [Call::Delivery(..), Call::Write(..)]
    ));
    assert_eq!(b.deadline, start + Duration::from_millis(80));
    assert!(!b.due(now));
    assert_eq!(b.expired_background(b.deadline), 2);
    assert_eq!(
        b.collect_ready(None, &mut rx, b.deadline, |_, _| 0)[&1].len(),
        1
    );
    assert_eq!(b.take()[&1].len(), 1);
}

#[test]
fn receipt_deadlines_are_bounded_and_do_not_delay_foreground() {
    let mut b = Batches::new();
    let start = tokio::time::Instant::now();
    let budget = pressure::Admission::new(2);
    let at = |ms| start + Duration::from_millis(ms);
    let receipt = |g| {
        Call::Delivery(
            vec![1],
            vec![],
            oneshot::channel().0,
            budget.reserve(g, 1).unwrap(),
        )
    };
    b.push(0, receipt(0), start, 90000);
    b.push(1, receipt(1), at(1), 90000);
    b.push(0, receipt(0), at(20), 90000);
    assert_eq!(b.deadline, at(60));
    b.push(
        1,
        Call::Write(
            vec![2],
            vec![],
            oneshot::channel().0,
            budget.reserve(1, 1).unwrap(),
        ),
        at(22),
        90000,
    );
    assert_eq!(b.deadline, at(27));
    let first = b.take();
    assert_eq!(first.len(), 1);
    assert!(matches!(
        &first[&1][..],
        [Call::Delivery(..), Call::Write(..)]
    ));
    assert!(!b.due(at(59)));
    assert!(b.due(at(60)));
    assert_eq!(b.take()[&0].len(), 2);
    assert!(b.writes.is_empty());
    drop(first);
    for i in 0..32 {
        b.push(i % 2, receipt(i % 2), at(100 + i as u64), 0);
    }
    assert!(b.due(at(131)));
    assert_eq!(b.take().len(), 2);
    assert!(b.writes.is_empty());
}

#[tokio::test]
async fn shard_read_accepts_only_one_previous_quorum_window() -> Result<()> {
    let (calls, mut queue) = mpsc::channel(8);
    let client = Client {
        leaders: Default::default(),
        waits: (0..2).map(|_| metrics::Waits::default()).collect(),
        paths: vec![],
        readers: byte_budget(),
        hot_pages: vec![],
        routes: vec![],
        budget: pressure::Admission::new(2),
        calls,
        persisted: vec![],
    };
    let next = |queued| match queued {
        Some((1, Call::Read(tx))) => tx,
        _ => panic!("expected shard read"),
    };
    let position = ReadPosition::new(81, 80, 7);
    let (confirmed, last) = tokio::join!(client.read_group(1), async {
        let first = next(queue.recv().await);
        let second = next(queue.recv().await);
        let third = next(queue.recv().await);
        assert!(first.is_closed());
        second.send(position).unwrap();
        third
    });
    assert_eq!(confirmed?, position);
    assert!(last.is_closed());
    let waits = &client.waits[1];
    assert_eq!(waits.late_reads.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(waits.retries.load(std::sync::atomic::Ordering::Relaxed), 2);

    // A dropped earlier attempt cannot cancel the live retry.
    let (confirmed, ()) = tokio::join!(client.read_group(1), async {
        let first = next(queue.recv().await);
        let second = next(queue.recv().await);
        drop(first);
        tokio::task::yield_now().await;
        second.send(position).unwrap();
    });
    assert_eq!(confirmed?, position);
    assert!(queue.try_recv().is_err());

    // A dropped newer attempt must not discard a valid confirmation,
    // even when both channels become ready on the same scheduler turn.
    let (confirmed, ()) = timeout(Duration::from_secs(2), async {
        tokio::join!(client.read_group(1), async {
            let first = next(queue.recv().await);
            let second = next(queue.recv().await);
            drop(second);
            first.send(position).unwrap();
        })
    }).await?;
    assert_eq!(confirmed?, position);
    assert_eq!(waits.late_reads.load(std::sync::atomic::Ordering::Relaxed), 2);
    assert!(queue.try_recv().is_err());

    // A retry refused while the previous attempt hangs must not be
    // polled again after its receiver has already returned an error.
    let (confirmed, ()) = timeout(Duration::from_secs(2), async {
        tokio::join!(client.read_group(1), async {
            let first = next(queue.recv().await);
            drop(next(queue.recv().await));
            let third = next(queue.recv().await);
            assert!(first.is_closed());
            third.send(position).unwrap();
        })
    }).await?;
    assert_eq!(confirmed?, position);

    // Hold all queue permits just as the next window opens. Only a
    // previously admitted read may finish, never a fresh one.
    let (confirmed, ()) = timeout(Duration::from_secs(2), async {
        tokio::join!(client.read_group(1), async {
            let first = next(queue.recv().await);
            let _full = client.calls.reserve_many(8).await.unwrap();
            assert!(client.read_group(1).await.is_err());
            tokio::time::sleep(Duration::from_millis(360)).await;
            first.send(position).unwrap();
        })
    }).await?;
    assert_eq!(confirmed?, position);
    assert!(queue.try_recv().is_err());

    let mut pending = Box::pin(client.read_group(1));
    let (first, second) = tokio::select! {
        _ = &mut pending => panic!("read succeeded without confirmation"),
        pair = async { (next(queue.recv().await), next(queue.recv().await)) } => pair,
    };
    drop(pending);
    assert!(first.is_closed() && second.is_closed());
    assert!(queue.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn delivery_read_pins_route_waits_for_owner_and_coordinator() -> Result<()> {
    let (calls, mut queue) = mpsc::channel(8);
    let (progress, rx) = watch::channel(4);
    let ch = 77;
    let p = channel_partition(ch);
    let client = Client {
        leaders: Default::default(),
        waits: (0..3).map(|_| metrics::Waits::default()).collect(),
        paths: vec![],
        readers: byte_budget(),
        hot_pages: vec![],
        routes: (0..4096)
            .map(|_| tokio::sync::RwLock::new(Some((2, 9))))
            .collect(),
        budget: pressure::Admission::new(3),
        calls,
        persisted: vec![rx.clone(), rx.clone(), rx],
    };
    let pending = client.delivery_barrier(ch);
    tokio::pin!(pending);
    assert!(timeout(Duration::from_millis(10), &mut pending)
        .await
        .is_err());
    let mut seen = Vec::new();
    for _ in 0..2 {
        let (g, Call::Read(tx)) = queue.try_recv()? else {
            panic!()
        };
        seen.push(g);
        tx.send(ReadPosition::new(if g == 0 { 4 } else { 6 }, 6, 1))
            .unwrap();
    }
    seen.sort();
    assert_eq!(seen, [0, 2]);
    assert!(queue.try_recv().is_err());
    assert!(timeout(Duration::from_millis(10), &mut pending)
        .await
        .is_err());
    assert!(client.routes[p].try_write().is_err());
    progress.send_replace(6);
    pending.await?;
    *client.routes[p].write().await = Some((0, 10));
    let (result, ()) = tokio::join!(client.delivery_barrier(ch), async {
        let Some((0, Call::Read(tx))) = queue.recv().await else {
            panic!()
        };
        drop(tx);
    });
    assert!(result.is_err());
    assert!(queue.try_recv().is_err());
    *client.routes[p].write().await = None;
    assert!(client.delivery_barrier(ch).await.is_err());
    assert!(queue.try_recv().is_err());
    Ok(())
}

#[test]
fn adaptive_receipt_wait_is_local_capped_and_expires() {
    let mut b = Batches::new();
    let start = tokio::time::Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let budget = pressure::Admission::new(2);
    let write = || {
        Call::Write(
            vec![2],
            vec![],
            oneshot::channel().0,
            budget.reserve(0, 1).unwrap(),
        )
    };
    let receipt = |g| {
        Call::Delivery(
            vec![1],
            vec![],
            oneshot::channel().0,
            budget.reserve(g, 1).unwrap(),
        )
    };
    for t in [0, 140] {
        b.push(0, write(), at(t), 0);
        b.take();
    }
    b.push(0, receipt(0), at(150), 0);
    assert_eq!(b.deadline, at(390));
    b.push(1, receipt(1), at(155), 0);
    assert_eq!(b.deadline, at(215));
    assert_eq!(b.take()[&1].len(), 1);
    b.push(0, receipt(0), at(220), 0);
    assert_eq!(b.deadline, at(390));
    b.push(0, write(), at(230), 0);
    assert_eq!(b.deadline, at(230));
    assert_eq!(b.take()[&0].len(), 3);
    b.push(0, receipt(0), at(250), 0);
    assert_eq!(b.deadline, at(430));
    b.take();
    b.push(0, receipt(0), at(730), 0);
    assert_eq!(b.deadline, at(790));
}

#[test]
fn paired_receipt_skips_only_the_uncontended_warm_group_wait() {
    let start = tokio::time::Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let budget = pressure::Admission::new(2);
    let write = |g| {
        Call::Write(
            vec![],
            vec![],
            oneshot::channel().0,
            budget.reserve(g, 1).unwrap(),
        )
    };
    let receipt = |g| {
        Call::Delivery(
            vec![],
            vec![],
            oneshot::channel().0,
            budget.reserve(g, 1).unwrap(),
        )
    };
    let mut b = Batches::new();
    b.push(0, write(0), start, 90000);
    b.take();
    // An unrelated receipt does not shorten the next foreground window.
    b.push(1, receipt(1), at(10), 90000);
    b.push(0, write(0), at(20), 90000);
    assert_eq!(b.deadline, at(25));
    assert_eq!(b.take().len(), 1);
    b.push(0, receipt(0), at(30), 90000);
    b.push(0, write(0), at(40), 90000);
    assert!(b.due(at(40)));
    assert_eq!(b.paired_dispatch, Some(0));
    // Still merge an already queued write and remember the contention.
    let (tx, mut rx) = mpsc::channel(1);
    tx.try_send((0, write(0))).ok().unwrap();
    assert!(b
        .collect_ready(None, &mut rx, at(40), |_, _| 90000)
        .is_empty());
    let round = b.take();
    assert_eq!(round.len(), 1);
    assert!(matches!(
        &round[&0][..],
        [Call::Delivery(..), Call::Write(..), Call::Write(..)]
    ));
    assert_eq!(b.deadline, at(70));
    b.push(0, receipt(0), at(45), 90000);
    b.push(0, write(0), at(50), 90000);
    assert_eq!(b.deadline, at(66));
    assert_eq!(b.paired_dispatch, None);
    b.take();
    assert_eq!(b.take()[&1].len(), 1);
    b.push(0, receipt(0), at(560), 90000);
    b.push(0, write(0), at(570), 90000);
    assert_eq!(b.deadline, at(575));
    assert_eq!(b.paired_dispatch, None);
}
