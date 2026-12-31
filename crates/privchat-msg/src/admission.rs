//! Bounded proposal admission and optimistic read validation.
use anyhow::{Context, Result};
use std::sync::Arc;
type Permit = tokio::sync::OwnedSemaphorePermit;
pub type Budget = Arc<tokio::sync::Semaphore>;
pub fn byte_budget() -> Budget {
    Arc::new(tokio::sync::Semaphore::new(64 * 1024 * 1024))
}

// Hold reservations while queued, and while the submitter awaits the result.
// Acquiring without waiting prevents a busy shard from blocking ReadIndex.
#[derive(Clone)]
pub struct Reservation {
    _permits: Arc<(Permit, Permit, Permit, Permit)>,
    pub queued_at: Option<tokio::time::Instant>,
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
struct History {
    all: Stamp,
    global: Stamp,
    keys: Box<[Stamp]>,
}
impl Default for History {
    fn default() -> Self {
        // Allocate once per coordinator, outside the first proposal's lock.
        Self {
            all: Stamp::default(),
            global: Stamp::default(),
            keys: (0..2 * STRIPES).map(|_| Stamp::default()).collect(),
        }
    }
}

#[derive(Default)]
pub struct Generation(std::sync::Mutex<History>);
/// Only a definitive outcome can release this fence. Dropping an ambiguous
/// proposal intentionally keeps its stripes busy until the coordinator retires.
#[must_use]
pub struct Pending<'a, S = [usize; 2]> {
    generation: &'a Generation,
    slots: Option<S>,
}
impl<S: AsRef<[usize]>> Pending<'_, S> {
    pub fn resolve(self) {
        self.generation
            .update(self.slots.as_ref().map(AsRef::as_ref), false);
    }
}
impl Generation {
    fn slot(id: u64) -> usize {
        use std::hash::{DefaultHasher, Hasher};
        let mut h = DefaultHasher::new();
        h.write_u64(id);
        h.finish() as usize % STRIPES
    }
    fn slots((channel, sender): (u64, u64)) -> [usize; 2] {
        [Self::slot(channel), STRIPES + Self::slot(sender)]
    }
    pub fn quiet(&self) -> Option<u64> {
        let h = self.0.lock().unwrap();
        (h.all.active == 0 && h.all.changed != u64::MAX).then_some(h.all.changed)
    }
    pub fn snapshot(&self) -> Option<u64> {
        let h = self.0.lock().unwrap();
        (h.global.active == 0 && h.all.changed != u64::MAX).then_some(h.all.changed)
    }
    pub fn valid(&self, since: u64, keys: (u64, u64)) -> bool {
        let slots = Self::slots(keys);
        let h = self.0.lock().unwrap();
        since <= h.all.changed
            && h.all.changed != u64::MAX
            && h.global.clean(since)
            && slots.into_iter().all(|i| h.keys[i].clean(since))
    }
    pub fn begin(&self, keys: Option<(u64, u64)>) -> Pending<'_> {
        let slots = keys.map(Self::slots);
        self.update(slots.as_ref().map(AsRef::as_ref), true);
        Pending {
            generation: self,
            slots,
        }
    }
    /// Mark the entire batch under one lock before handing it to Raft.
    /// Duplicated senders and stripe collisions share one mark per batch.
    pub(crate) fn begin_series(&self, channel: u64, senders: &[u64]) -> Pending<'_, Vec<usize>> {
        let slots = if channel == 0 || senders.is_empty() || senders.contains(&0) {
            None
        } else {
            let mut slots = Vec::with_capacity(senders.len() + 1);
            slots.push(Self::slot(channel));
            for &sender in senders {
                let slot = STRIPES + Self::slot(sender);
                if !slots.contains(&slot) {
                    slots.push(slot);
                }
            }
            Some(slots)
        };
        self.update(slots.as_deref(), true);
        Pending {
            generation: self,
            slots,
        }
    }
    fn update(&self, slots: Option<&[usize]>, start: bool) {
        let mut h = self.0.lock().unwrap();
        let now = h.all.changed.saturating_add(1);
        h.all.update(now, start);
        if let Some(slots) = slots {
            for &slot in slots {
                h.keys[slot].update(now, start);
            }
        } else {
            h.global.update(now, start);
        }
    }
}

#[test]
fn quiet_generation_excludes_inflight_and_unknown_handoffs() {
    let g = Generation::default();
    let before = g.quiet().unwrap();
    let first = g.begin(None);
    let pending = g.begin(None);
    assert_eq!(g.quiet(), None);
    first.resolve();
    assert_eq!(g.quiet(), None);
    pending.resolve();
    assert_ne!(g.quiet().unwrap(), before);
    let _ = g.begin(None); // unknown
    let pending = g.begin(None);
    pending.resolve();
    assert_eq!(g.quiet(), None);
    let g = Generation::default();
    g.0.lock().unwrap().all.changed = u64::MAX - 1;
    let pending = g.begin(None);
    pending.resolve();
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
    let pending = g.begin(Some(key));
    let during = g.snapshot().unwrap();
    assert!(g.quiet().is_none());
    assert!(g.valid(first, other));
    assert!(!g.valid(during, (41, 12)));
    assert!(!g.valid(during, (42, 11)));
    pending.resolve();
    assert!(!g.valid(during, key));
    assert!(!g.valid(first, (42, 11)));
    assert!(g.valid(during, other));
    let after = g.snapshot().unwrap();
    assert!(g.valid(after, key));
    let pending = g.begin(None);
    assert!(g.snapshot().is_none());
    assert!(!g.valid(after, other));
    pending.resolve();
    assert!(!g.valid(after, other));
    let now = g.snapshot().unwrap();
    let _ = g.begin(Some(key)); // canceled
    let pending = g.begin(Some(key));
    pending.resolve();
    assert!(!g.valid(g.snapshot().unwrap(), key));
    assert!(g.valid(now, other));
}

pub struct Admission {
    pub generation: Generation,
    node: Budget,
    slots: Budget,
    groups: Vec<(Budget, Budget)>,
    pub receipts: Vec<tokio::sync::Semaphore>,
}
impl Admission {
    pub fn new(count: usize) -> Self {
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
    pub fn reserve(&self, group: usize, len: usize) -> Result<Reservation> {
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
fn concurrent_channels_keep_sender_fenced_through_last_completion() {
    let generation = Generation::default();
    let barrier = std::sync::Barrier::new(9);
    let before = generation.snapshot().unwrap();
    std::thread::scope(|scope| {
        for channel in 1..=8 {
            let g = &generation;
            let b = &barrier;
            scope.spawn(move || {
                let pending = g.begin(Some((channel, 11)));
                b.wait();
                b.wait();
                pending.resolve();
            });
        }
        barrier.wait();
        let during = generation.snapshot().unwrap();
        let valid = generation.valid(during, (99, 11));
        barrier.wait();
        assert!(!valid);
    });
    assert!(!generation.valid(before, (99, 11)));
    let after = generation.quiet().unwrap();
    assert_eq!(after - before, 16);
    assert!(generation.valid(after, (99, 11)));
}

#[test]
fn batch_fences_all_senders_and_survives_overlapping_stripes() {
    let g = Generation::default();
    let before = g.snapshot().unwrap();
    let collision = (100..)
        .find(|&n| Generation::slot(n) == Generation::slot(11))
        .unwrap();
    let first = g.begin_series(41, &[11, 12, 11, collision]);
    let during = g.snapshot().unwrap();
    assert!(g.quiet().is_none());
    assert!(g.valid(before, (42, 13)));
    for key in [(41, 13), (42, 11), (42, 12), (42, collision)] {
        assert!(!g.valid(before, key));
        assert!(!g.valid(during, key));
    }
    let second = g.begin(Some((43, collision)));
    first.resolve();
    let after = g.snapshot().unwrap();
    assert!(!g.valid(after, (42, 11)));
    assert!(!g.valid(during, (42, 12)));
    assert!(g.valid(after, (42, 12)));
    assert!(g.valid(after, (41, 13)));
    second.resolve();
    assert!(g.valid(g.quiet().unwrap(), (42, 11)));
    let _ = g.begin_series(41, &[11, 12]); // lost receipt
    g.begin_series(41, &[11, 12]).resolve();
    let now = g.snapshot().unwrap();
    assert!(g.quiet().is_none());
    assert!(!g.valid(now, (42, 11)));
    assert!(!g.valid(now, (42, 12)));
    assert!(!g.valid(now, (41, 13)));
    assert!(g.valid(now, (42, 13)));
    let global = g.begin(None);
    assert!(g.snapshot().is_none());
    assert!(!g.valid(now, (42, 13)));
    global.resolve();
    assert!(!g.valid(now, (42, 13)));
}
