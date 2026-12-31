use super::*;
use std::{collections::VecDeque, time::Instant};

pub(super) use privchat_msg::config::{Limits, INDEX_CHARGE};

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

pub(super) use privchat_msg::admission::{Admission, Reservation};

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
