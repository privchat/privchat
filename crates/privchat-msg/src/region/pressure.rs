//! Regional admission limits. ReadIndex remains available under write pressure.
use crate::{
    batching::{Answer, Call},
    forward::{Forward, WriteAnswer},
    log_context::proposal_bytes,
    FRAME_LIMIT,
};
use anyhow::Result;
use privchat_internal::authority;
use raft::prelude::Entry;
use std::collections::BTreeMap;
use std::{collections::VecDeque, time::Instant};

pub use crate::config::{Limits, INDEX_CHARGE};

#[derive(Default)]
pub struct IndexGuard {
    pub band: Band,
    pub retained: u64,
    pub capacity: u64,
}

impl IndexGuard {
    pub fn sample(&mut self, limits: &Limits, groups: usize, retained: u64) -> u64 {
        self.retained = retained;
        self.capacity = Limits::admission(limits.index_slots(groups));
        self.band.update(limits, &[(retained, self.capacity)]);
        if self.band.paused {
            0
        } else {
            self.capacity.saturating_sub(retained)
        }
    }
}

// Recheck space between periodic samples. Every call runs on the same
// coordinator loop after drive() has flushed the preceding local batch.
#[derive(Clone, Default)]
struct Headroom {
    entries: u64,
    bytes: u64,
}

impl Headroom {
    fn new(
        limits: &Limits,
        backlog: Option<(u64, u64)>,
        forwarded: &Forward,
        index_room: u64,
    ) -> Self {
        let Some((entries, bytes)) = backlog else {
            return Self::default();
        };
        // Until applied locally a forwarded command may be absent from
        // this log, or present but uncommitted. Charge it conservatively.
        Self {
            entries: limits
                .pending_entries
                .saturating_sub(entries)
                .min(index_room)
                .saturating_sub(forwarded.len() as u64),
            bytes: limits
                .pending_bytes
                .saturating_sub(bytes)
                .saturating_sub(forwarded.pending_bytes()),
        }
    }

    fn take(&mut self, bytes: u64) -> bool {
        if self.entries == 0 || bytes > self.bytes {
            return false;
        }
        self.entries -= 1;
        self.bytes -= bytes;
        true
    }
}

#[derive(Default)]
pub struct Band {
    pub warning: bool,
    pub paused: bool,
}
impl Band {
    fn update(&mut self, limits: &Limits, ratios: &[(u64, u64)]) {
        // Use exact comparisons even for sub-percent changes or near-u64::MAX budgets.
        let reached = |percent: u8| {
            ratios.iter().any(|&(used, capacity)| {
                u128::from(used) * 100 >= u128::from(capacity) * u128::from(percent)
            })
        };
        let was_paused = self.paused;
        self.paused = reached(100)
            || (was_paused
                && ratios.iter().any(|&(used, capacity)| {
                    u128::from(used) * 100
                        > u128::from(capacity) * u128::from(limits.resume_percent)
                }));
        self.warning = was_paused || reached(limits.warning_percent);
    }
}

#[derive(Default)]
pub struct DiskGuard {
    pub free: Option<u64>,
    pub band: Band,
}
impl DiskGuard {
    pub fn check(&mut self, limits: &Limits, path: &std::path::Path) -> bool {
        self.observe(limits, fs2::available_space(path).ok())
    }
    fn observe(&mut self, limits: &Limits, free: Option<u64>) -> bool {
        self.free = free;
        // Disk pressure rises as remaining space falls. Unknown capacity is unsafe.
        self.band
            .update(limits, &[(limits.min_free_bytes, free.unwrap_or(0))]);
        !self.band.paused
    }
}

// Track observed prefixes, not individual entries. At capacity, combine
// the newest prefixes using the earlier timestamp (conservative estimate).
#[derive(Default)]
pub struct Window {
    pub rejected: u64,
    pub band: Band,
    progress: Option<(u64, Instant)>,
    prefixes: VecDeque<(u64, Instant)>,
}

impl Window {
    pub fn sample(
        &mut self,
        limits: &Limits,
        now: Instant,
        persisted: u64,
        last: u64,
        bytes: u64,
    ) -> (u64, u64, bool) {
        if persisted >= last {
            self.progress = None;
            self.prefixes.clear();
            self.band.update(limits, &[]);
            return (0, 0, false);
        }
        if self.progress.is_none_or(|(index, _)| index != persisted) {
            self.progress = Some((persisted, now));
        }
        while self
            .prefixes
            .front()
            .is_some_and(|(end, _)| *end <= persisted)
        {
            self.prefixes.pop_front();
        }
        // A leader change can truncate the uncommitted tail. Retain the
        // age of surviving positions, but never charge a later append for
        // an index already observed to have disappeared.
        while self.prefixes.back().is_some_and(|(end, _)| *end > last) {
            let (_, observed) = self.prefixes.pop_back().unwrap();
            if self.prefixes.back().is_none_or(|(end, _)| *end < last) {
                self.prefixes.push_back((last, observed));
                break;
            }
        }
        if self.prefixes.back().is_none_or(|(end, _)| *end < last) {
            if self.prefixes.len() >= 1024 {
                self.prefixes.back_mut().unwrap().0 = last;
            } else {
                self.prefixes.push_back((last, now));
            }
        }
        let stalled = now.duration_since(self.progress.unwrap().1).as_secs();
        let age = now
            .duration_since(self.prefixes.front().unwrap().1)
            .as_secs();
        self.band.update(
            limits,
            &[
                (last - persisted, limits.pending_entries),
                (bytes, limits.pending_bytes),
                (stalled, limits.stall_seconds),
                (age, limits.oldest_seconds),
            ],
        );
        (stalled, age, self.band.paused)
    }
}

#[test]
fn truncated_tail_does_not_age_replacement_entries() {
    use std::time::Duration;
    let mut window = Window::default();
    let limits = Limits {
        stall_seconds: 60,
        ..Limits::default()
    };
    let start = Instant::now();
    let mut observe = |seconds, persisted, last| {
        window.sample(
            &limits,
            start + Duration::from_secs(seconds),
            persisted,
            last,
            10,
        )
    };
    assert_eq!(observe(0, 5, 10), (0, 0, false));
    assert_eq!(observe(1, 5, 20), (1, 1, false));
    assert_eq!(observe(2, 5, 30), (2, 2, false));
    assert_eq!(observe(25, 10, 14), (0, 24, false));
    assert_eq!(observe(26, 10, 18), (1, 25, false));
    assert_eq!(observe(32, 14, 18), (0, 6, false));
    assert_eq!(observe(56, 14, 18), (24, 30, true));
}

#[test]
fn slow_projection_progress_does_not_mask_age() {
    use std::time::Duration;
    let mut w = Window::default();
    let limits = Limits::default();
    let now = Instant::now();
    for s in 0..=30 {
        assert_eq!(
            w.sample(&limits, now + Duration::from_secs(s), s, 40 + s, 10),
            (0, s, s >= 30)
        );
    }
    let t = now + Duration::from_secs(31);
    assert_eq!(w.sample(&limits, t, 70, 70, 0), (0, 0, false));
    assert_eq!(w.sample(&limits, t, 70, 71, 1), (0, 0, false));
    assert_eq!(
        w.sample(&limits, t + Duration::from_secs(10), 70, 71, 1),
        (10, 10, true)
    );
    assert!(
        w.sample(&limits, t + Duration::from_secs(11), 71, 72, 64 << 20)
            .2
    );
    assert!(
        w.sample(&limits, t + Duration::from_secs(12), 72, 4168, 1)
            .2
    );
    assert!(toml::from_str::<Limits>("oldest_seconds=0")
        .unwrap()
        .validate()
        .is_err());
}

pub use crate::admission::Admission;

#[test]
fn pressure_recovery_requires_all_dimensions_and_keeps_a_warning_sample() {
    let limits = Limits::default();
    let mut band = Band::default();
    band.update(&limits, &[(80, 100)]);
    assert!(band.warning && !band.paused);
    band.update(&limits, &[(u64::MAX, u64::MAX)]);
    assert!(band.paused);
    band.update(&limits, &[(1, 100), (61, 100)]);
    assert!(band.paused);
    band.update(&limits, &[(60, 100), (2, 100)]);
    assert!(!band.paused && band.warning);
    band.update(&limits, &[(59, 100)]);
    assert!(!band.warning);
    for cfg in [
        "warning_percent=100",
        "resume_percent=80",
        "resume_percent=0",
        "projection_timeout_seconds=0",
        "projection_timeout_seconds=86401",
    ] {
        assert!(toml::from_str::<Limits>(cfg).unwrap().validate().is_err());
    }
}
#[test]
fn disk_guard_stays_closed_on_unknown_space_and_until_reserve_recovers() {
    let limits = Limits {
        min_free_bytes: 600,
        ..Default::default()
    };
    let mut disk = DiskGuard::default();
    assert!(disk.observe(&limits, Some(750)) && disk.band.warning);
    assert!(!disk.observe(&limits, Some(600)));
    assert!(!disk.observe(&limits, Some(999)));
    assert!(disk.observe(&limits, Some(1000)));
    assert!(!disk.observe(&limits, None));
    assert!(!disk.observe(&limits, Some(0)));
    assert!(disk.observe(&limits, Some(u64::MAX)));
}

#[test]
fn retained_index_budget_shares_node_reserve_and_resumes_after_compaction() {
    let limits = Limits {
        wal_index_bytes: 2048 * INDEX_CHARGE,
        ..Default::default()
    };
    assert!(limits.validate_index(2, 512).is_ok());
    assert!(limits.validate_index(2, 600).is_err());
    assert!(limits.validate_index(4, 4).is_err());
    let mut guard = IndexGuard::default();
    assert_eq!(guard.sample(&limits, 2, 895), 1);
    assert!(guard.band.warning);
    assert_eq!(guard.sample(&limits, 2, 896), 0);
    assert!(guard.band.paused);
    assert_eq!(guard.sample(&limits, 2, 538), 0);
    assert_eq!(guard.sample(&limits, 2, 537), 359);
    assert!(guard.band.warning);
    assert_eq!(guard.sample(&limits, 2, 0), 896);
    assert!(!guard.band.warning);
}

/// All readers have arrived before this one quorum request. Check for
/// ambiguous writes once at that boundary, never across different rounds.
pub fn admit_readers<'a>(
    mut readers: Vec<Answer>,
    rounds: usize,
    forward: &Forward,
    mut pending: impl Iterator<Item = &'a WriteAnswer>,
) -> Vec<Answer> {
    if readers.is_empty() || rounds >= 2048 {
        return Vec::new();
    }
    readers.retain(|tx| !tx.is_closed());
    if readers.is_empty() || forward.unresolved() || pending.any(WriteAnswer::is_closed) {
        return Vec::new();
    }
    readers
}

#[test]
fn quorum_round_checks_writers_once_and_rechecks_after_cancellation() {
    use tokio::sync::oneshot;
    let (writers, mut receipts): (Vec<WriteAnswer>, Vec<_>) =
        (0..32).map(|_| oneshot::channel()).unzip();
    let (readers, mut waiting): (Vec<Answer>, Vec<_>) = (0..32).map(|_| oneshot::channel()).unzip();
    waiting.pop();
    let allocation = readers.as_ptr();
    let forward = Forward::default();
    let mut checks = 0;
    let live = admit_readers(
        readers,
        2047,
        &forward,
        writers.iter().inspect(|_| checks += 1),
    );
    assert_eq!(live.len(), 31);
    assert_eq!(live.as_ptr(), allocation);
    assert_eq!(checks, 32);
    receipts.pop();
    assert!(admit_readers(live, 0, &forward, writers.iter()).is_empty());
    assert!(waiting
        .iter_mut()
        .all(|rx| matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Closed))));
    let (tx, _rx) = oneshot::channel();
    assert!(admit_readers(vec![tx], 2048, &forward, std::iter::empty()).is_empty());
}

pub struct AdmissionRound<'a> {
    pub limits: &'a Limits,
    pub routed: bool,
    pub disk_guard: &'a mut DiskGuard,
    pub index_room: u64,
    pub index_warning: bool,
    pub lag: &'a mut Window,
    pub forward: &'a Forward,
    pub writes: &'a BTreeMap<u64, WriteAnswer>,
    pub read_rounds: usize,
}

pub struct Prepared {
    pub readers: Vec<Answer>,
    pub entries: Vec<Entry>,
    pub replies: Vec<WriteAnswer>,
    pub series: u64,
    pub series_entries: u64,
}

impl AdmissionRound<'_> {
    pub fn prepare(
        self,
        calls: Vec<Call>,
        path: &std::path::Path,
        backlog: impl FnOnce() -> Result<Option<(u64, u64)>>,
    ) -> Result<Prepared> {
        let mut readers = Vec::new();
        // Include the current disk sample when sizing this batch. Keep the
        // previous warning for one more batch while recovering from a pause.
        let was_warning = self.disk_guard.band.warning;
        let index_room = self.index_room;
        let writable = index_room > 0
            && !self.lag.band.paused
            && calls
                .iter()
                .any(|c| matches!(c, Call::Write(..) | Call::Delivery(..) | Call::Series(..)))
            && self.disk_guard.check(self.limits, path);
        let mut room = if writable {
            Headroom::new(self.limits, backlog()?, self.forward, index_room)
        } else {
            Headroom::default()
        };
        let write_limit = if !writable {
            0
        } else if self.index_warning
            || self.lag.band.warning
            || was_warning
            || self.disk_guard.band.warning
        {
            8
        } else {
            32
        };
        let reserve = calls.len().min(write_limit);
        let mut entries = Vec::with_capacity(reserve);
        let mut replies: Vec<WriteAnswer> = Vec::with_capacity(reserve);
        let (mut series, mut series_entries) = (0, 0);
        let mut size = 0;
        for c in calls {
            match c {
                Call::Read(tx) => readers.push(tx),
                Call::Series(rows) => {
                    // No row may be dropped independently: all later PTS
                    // depend on the entire prefix. Test a copy of headroom
                    // before changing this Ready's entries or budget.
                    let mut next = room.clone();
                    let bytes: usize = rows.iter().map(|(e, _, _)| e.data.len()).sum();
                    if rows.iter().any(|(_, tx, _)| tx.is_closed())
                        || self.forward.len() + self.writes.len() + entries.len() + rows.len()
                            > write_limit
                        || size + bytes > FRAME_LIMIT / 2
                        || !rows
                            .iter()
                            .all(|(e, _, _)| next.take(proposal_bytes(e, self.routed)))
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
                    series += 1;
                    series_entries += rows.len() as u64;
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
                    if self.forward.len() + self.writes.len() + entries.len() >= write_limit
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
                    if !room.take(proposal_bytes(&entry, self.routed)) {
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
        let readers = admit_readers(
            readers,
            self.read_rounds,
            self.forward,
            self.writes.values().chain(&replies),
        );
        Ok(Prepared {
            readers,
            entries,
            replies,
            series,
            series_entries,
        })
    }
}

#[test]
fn denied_series_preserves_space_for_the_next_write_and_read() -> Result<()> {
    use tokio::sync::oneshot;
    let root = tempfile::tempdir()?;
    let budget = Admission::new(1);
    let mut lag = Window::default();
    let row = || -> Result<_> {
        let (tx, rx) = oneshot::channel();
        let entry = Entry {
            data: vec![1; 16],
            ..Default::default()
        };
        Ok(((entry, tx, budget.reserve(0, 16)?), rx))
    };
    let (a, mut first) = row()?;
    let (b, mut second) = row()?;
    let ((entry, tx, permit), _reply) = row()?;
    let (read, _reader) = oneshot::channel();
    let limits = Limits {
        pending_entries: 3,
        min_free_bytes: 1,
        ..Default::default()
    };
    let prepared = AdmissionRound {
        limits: &limits,
        routed: false,
        disk_guard: &mut DiskGuard::default(),
        index_room: 10,
        index_warning: false,
        lag: &mut lag,
        forward: &Forward::default(),
        writes: &BTreeMap::new(),
        read_rounds: 0,
    }
    .prepare(
        vec![
            Call::Series(vec![a, b]),
            Call::Write(entry.data, entry.context, tx, permit),
            Call::Read(read),
        ],
        root.path(),
        || Ok(Some((2, 8))),
    )?;
    assert_eq!(lag.rejected, 2);
    for rx in [&mut first, &mut second] {
        assert!(rx
            .try_recv()?
            .unwrap_err()
            .is::<authority::AdmissionRejected>());
    }
    assert_eq!((prepared.series, prepared.series_entries), (0, 0));
    assert_eq!(prepared.entries.len(), 1);
    assert_eq!(prepared.replies.len(), 1);
    assert_eq!(prepared.readers.len(), 1);
    Ok(())
}

#[test]
fn paused_writes_never_probe_the_journal_or_block_read_index() -> Result<()> {
    use tokio::sync::oneshot;
    let mut lag = Window::default();
    lag.band.paused = true;
    let (read, _reader) = oneshot::channel();
    let (write, mut reply) = oneshot::channel();
    let prepared = AdmissionRound {
        limits: &Limits::default(),
        routed: true,
        disk_guard: &mut DiskGuard::default(),
        index_room: 10,
        index_warning: false,
        lag: &mut lag,
        forward: &Forward::default(),
        writes: &BTreeMap::new(),
        read_rounds: 0,
    }
    .prepare(
        vec![
            Call::Write(vec![1], vec![], write, Admission::new(1).reserve(0, 1)?),
            Call::Read(read),
        ],
        std::path::Path::new("."),
        || panic!("unexpected WAL probe"),
    )?;
    assert_eq!(prepared.readers.len(), 1);
    assert!(prepared.entries.is_empty());
    assert!(reply
        .try_recv()?
        .unwrap_err()
        .is::<authority::AdmissionRejected>());
    Ok(())
}
