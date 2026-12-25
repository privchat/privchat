use super::*;
use std::{collections::VecDeque, time::Instant};

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Limits {
    wal_index_bytes: u64,
    pending_entries: u64,
    pending_bytes: u64,
    pub(super) projection_timeout_seconds: u64,
    stall_seconds: u64,
    oldest_seconds: u64,
    min_free_bytes: u64,
    warning_percent: u8,
    resume_percent: u8,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            wal_index_bytes: 1 << 30,
            pending_entries: 4096,
            pending_bytes: 64 << 20,
            projection_timeout_seconds: 60,
            stall_seconds: 10,
            oldest_seconds: 30,
            min_free_bytes: 512 << 20,
            warning_percent: 80,
            resume_percent: 60,
        }
    }
}

// Charge every retained entry, even if it has no timeline position. The
// charge covers a Location, a one-entry channel tree, and overlap during
// checkpoint replacement. This is an admission unit, not an RSS measurement.
pub(super) const INDEX_CHARGE: u64 = 2048;

impl Limits {
    pub(super) fn index_slots(&self, groups: usize) -> u64 {
        self.wal_index_bytes / INDEX_CHARGE / groups as u64
    }

    pub(super) fn validate_index(&self, groups: usize, checkpoint: u64) -> Result<()> {
        let slots = self.index_slots(groups);
        ensure!(
            slots >= 1024
                && checkpoint <= Self::admission(slots) * self.resume_percent as u64 / 100,
            "wal_index_bytes too small for group count, checkpoint_entries and resume_percent"
        );
        Ok(())
    }

    fn admission(slots: u64) -> u64 {
        // Keep control traffic and archive markers live under business pressure.
        slots - (slots / 8).max(1)
    }
}

#[derive(Default)]
pub(super) struct IndexGuard {
    pub(super) band: Band,
    pub(super) retained: u64,
    pub(super) capacity: u64,
}

impl IndexGuard {
    pub(super) fn sample(&mut self, limits: &Limits, groups: usize, retained: u64) -> u64 {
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

impl Limits {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            (1..=86400).contains(&self.projection_timeout_seconds),
            "projection_timeout_seconds must be between 1 and 86400"
        );
        ensure!(
            self.pending_entries > 0
                && self.pending_bytes > 0
                && self.min_free_bytes > 0
                && self.stall_seconds > 0
                && self.oldest_seconds > 0,
            "all pressure thresholds must be positive"
        );
        ensure!(
            self.resume_percent > 0
                && self.resume_percent < self.warning_percent
                && self.warning_percent < 100,
            "pressure requires 0 < resume_percent < warning_percent < 100"
        );
        Ok(())
    }
}

// Recheck space between periodic samples. Every call runs on the same
// coordinator loop after drive() has flushed the preceding local batch.
#[derive(Clone, Default)]
pub(super) struct Headroom {
    entries: u64,
    bytes: u64,
}

impl Headroom {
    pub(super) fn new(
        limits: &Limits,
        disk: &Disk,
        persisted: u64,
        forwarded: &shard::Forward,
        index_room: u64,
    ) -> Result<Self> {
        let last = disk.last_index()?;
        // The writer is not ready while archive replay is behind its
        // checkpoint or the supplied watermark is inconsistent.
        if persisted < disk.floor() || persisted > disk.applied {
            return Ok(Self::default());
        }
        let mut room = Self {
            entries: limits
                .pending_entries
                .saturating_sub(last - persisted)
                .min(index_room),
            bytes: limits
                .pending_bytes
                .saturating_sub(disk.pending_bytes(persisted)?),
        };
        // Until applied locally a forwarded command may be absent from
        // this log, or present but uncommitted. Charge it conservatively.
        for (_, bytes) in forwarded.pending.values() {
            room.entries = room.entries.saturating_sub(1);
            room.bytes = room.bytes.saturating_sub(*bytes);
        }
        Ok(room)
    }

    pub(super) fn take(&mut self, bytes: u64) -> bool {
        if self.entries == 0 || bytes > self.bytes {
            return false;
        }
        self.entries -= 1;
        self.bytes -= bytes;
        true
    }
}

#[derive(Default)]
pub(super) struct Band {
    pub(super) warning: bool,
    pub(super) paused: bool,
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
pub(super) struct DiskGuard {
    pub(super) free: Option<u64>,
    pub(super) band: Band,
}
impl DiskGuard {
    pub(super) fn check(&mut self, limits: &Limits, path: &std::path::Path) -> bool {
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
pub(super) struct Window {
    pub(super) rejected: u64,
    pub(super) band: Band,
    progress: Option<(u64, Instant)>,
    prefixes: VecDeque<(u64, Instant)>,
}

impl Window {
    pub(super) fn sample(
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

// Hold reservations while queued, and while the submitter awaits the result.
// Acquiring without waiting prevents a busy shard from blocking ReadIndex.
#[derive(Clone)]
pub(super) struct Reservation {
    _permits: Arc<(Permit, Permit, Permit, Permit)>,
    pub(super) queued_at: Option<tokio::time::Instant>,
}
// A dropped or ambiguous proposal leaves its keys busy until retirement.
// Timestamp completions too: an ingress may begin during an earlier proposal
// and finish before its apply receipt. A later zero count alone proves nothing.
#[derive(Default)]
struct Stamp {
    changed: u64,
    active: u64,
}
impl Stamp {
    fn update(&mut self, now: u64, start: bool) {
        self.changed = now;
        self.active = if start {
            self.active.saturating_add(1)
        } else {
            self.active
                .checked_sub(1)
                .expect("unpaired proposal completion")
        };
    }
    fn clean(&self, since: u64) -> bool {
        self.active == 0 && self.changed <= since
    }
}

const STRIPES: usize = 1024;
#[derive(Default)]
struct History {
    all: Stamp,
    global: Stamp,
    keys: Vec<Stamp>,
}

#[derive(Default)]
pub(super) struct Generation(std::sync::Mutex<History>);
impl Generation {
    fn slots((channel, sender): (u64, u64)) -> [usize; 2] {
        // Mix Snowflake IDs before masking. A collision only forces a fresh read.
        use std::hash::{DefaultHasher, Hasher};
        let slot = |id| {
            let mut h = DefaultHasher::new();
            h.write_u64(id);
            h.finish() as usize % STRIPES
        };
        [slot(channel), STRIPES + slot(sender)]
    }
    pub(super) fn quiet(&self) -> Option<u64> {
        let h = self.0.lock().unwrap();
        (h.all.active == 0 && h.all.changed != u64::MAX).then_some(h.all.changed)
    }
    pub(super) fn snapshot(&self) -> Option<u64> {
        let h = self.0.lock().unwrap();
        (h.global.active == 0 && h.all.changed != u64::MAX).then_some(h.all.changed)
    }
    pub(super) fn valid(&self, since: u64, keys: (u64, u64)) -> bool {
        let h = self.0.lock().unwrap();
        since <= h.all.changed
            && h.all.changed != u64::MAX
            && h.global.clean(since)
            && Self::slots(keys)
                .into_iter()
                .all(|i| h.keys.get(i).is_none_or(|s| s.clean(since)))
    }
    pub(super) fn update(&self, keys: Option<(u64, u64)>, start: bool) {
        let mut h = self.0.lock().unwrap();
        let now = h.all.changed.saturating_add(1);
        h.all.update(now, start);
        if let Some(keys) = keys {
            h.keys.resize_with(2 * STRIPES, Stamp::default);
            for slot in Self::slots(keys) {
                h.keys[slot].update(now, start);
            }
        } else {
            h.global.update(now, start);
        }
    }
    pub(super) fn start(&self) {
        self.update(None, true);
    }
    pub(super) fn resolved(&self) {
        self.update(None, false);
    }
}

#[test]
fn quiet_generation_excludes_inflight_and_unknown_handoffs() {
    let g = Generation::default();
    let before = g.quiet().unwrap();
    g.start();
    g.start();
    assert_eq!(g.quiet(), None);
    g.resolved();
    assert_eq!(g.quiet(), None);
    g.resolved();
    assert_ne!(g.quiet().unwrap(), before);
    g.start(); // unknown
    g.start();
    g.resolved();
    assert_eq!(g.quiet(), None);
    let g = Generation::default();
    g.0.lock().unwrap().all.changed = u64::MAX - 1;
    g.start();
    g.resolved();
    assert_eq!(g.quiet(), None);
    assert!(g.snapshot().is_none());
    assert!(!g.valid(u64::MAX - 1, (1, 2)));
}

#[test]
fn scoped_view_fences_claims_across_channels_and_completions_across_ingress() {
    let g = Generation::default();
    let first = g.snapshot().unwrap();
    let key = (41, 11);
    let other = (42, 12);
    g.update(Some(key), true);
    let during = g.snapshot().unwrap();
    assert!(g.quiet().is_none());
    assert!(g.valid(first, other));
    assert!(!g.valid(during, (41, 12)));
    assert!(!g.valid(during, (42, 11)));
    g.update(Some(key), false);
    assert!(!g.valid(during, key));
    assert!(!g.valid(first, (42, 11)));
    assert!(g.valid(during, other));
    let after = g.snapshot().unwrap();
    assert!(g.valid(after, key));
    g.start();
    assert!(g.snapshot().is_none());
    assert!(!g.valid(after, other));
    g.resolved();
    assert!(!g.valid(after, other));
    let now = g.snapshot().unwrap();
    g.update(Some(key), true); // canceled
    g.update(Some(key), true);
    g.update(Some(key), false);
    assert!(!g.valid(g.snapshot().unwrap(), key));
    assert!(g.valid(now, other));
}

pub(super) struct Admission {
    pub(super) generation: Generation,
    node: Budget,
    slots: Budget,
    groups: Vec<(Budget, Budget)>,
    pub(super) receipts: Vec<tokio::sync::Semaphore>,
}
impl Admission {
    pub(super) fn new(count: usize) -> Self {
        let slots = if count == 1 { 224 } else { 64 };
        let bytes = if count == 1 { 64 << 20 } else { 16 << 20 };
        Self {
            node: byte_budget(),
            generation: Generation::default(),
            // Even at the warning limit (8), leave half the per-group
            // write window for foreground work during reconnect bursts.
            receipts: (0..count).map(|_| tokio::sync::Semaphore::new(4)).collect(),
            slots: Arc::new(tokio::sync::Semaphore::new(224)),
            groups: (0..count)
                .map(|_| {
                    (
                        Arc::new(tokio::sync::Semaphore::new(slots)),
                        Arc::new(tokio::sync::Semaphore::new(bytes)),
                    )
                })
                .collect(),
        }
    }
    pub(super) fn reserve(&self, group: usize, len: usize) -> Result<Reservation> {
        let (slots, bytes) = self.groups.get(group).context("unknown proposal group")?;
        let len = u32::try_from(len)?;
        Ok(Reservation {
            queued_at: None,
            _permits: Arc::new((
                self.slots
                    .clone()
                    .try_acquire_owned()
                    .context("node proposal slots exhausted")?,
                slots
                    .clone()
                    .try_acquire_owned()
                    .context("group proposal slots exhausted")?,
                bytes
                    .clone()
                    .try_acquire_many_owned(len)
                    .context("group proposal bytes exhausted")?,
                self.node
                    .clone()
                    .try_acquire_many_owned(len)
                    .context("node proposal bytes exhausted")?,
            )),
        })
    }
}

#[test]
fn proposal_reservations_isolate_groups_and_release_on_cancel() {
    let budget = Admission::new(5);
    let held: Vec<_> = (0..64).map(|_| budget.reserve(0, 1).unwrap()).collect();
    assert!(budget.reserve(0, 1).is_err());
    let queued = held[0].clone();
    drop(held);
    assert!(budget.reserve(0, 16 << 20).is_err());
    drop(queued);
    let full: Vec<_> = (0..4)
        .map(|g| budget.reserve(g, 16 << 20).unwrap())
        .collect();
    assert!(budget.reserve(4, 1).is_err());
    drop(full);
    assert!(budget.reserve(4, 16 << 20).is_ok());
    assert!(budget.reserve(5, 1).is_err());
    let busy: Vec<_> = (0..224)
        .map(|i| budget.reserve(i % 5, 1).unwrap())
        .collect();
    assert!(budget.reserve(4, 1).is_err());
    drop(busy);
    assert!(budget.reserve(4, 1).is_ok());
}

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
