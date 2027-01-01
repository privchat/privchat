//! Bounded admission windows shared by Raft groups within one region.
use crate::{admission as pressure, routing::ReadPosition};
use raft::prelude::Entry;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
pub type Answer = oneshot::Sender<ReadPosition>;
// Err is reserved for admission failures before handoff to Raft. Losing
// the sender after handoff must remain an unknown outcome.
use crate::forward::WriteAnswer;
pub enum Call {
    Read(Answer),
    Write(Vec<u8>, Vec<u8>, WriteAnswer, pressure::Reservation),
    Delivery(Vec<u8>, Vec<u8>, WriteAnswer, pressure::Reservation),
    Series(Vec<(Entry, WriteAnswer, pressure::Reservation)>),
}
impl Call {
    pub fn queued_at(&self) -> Option<tokio::time::Instant> {
        match self {
            Self::Write(_, _, _, p) | Self::Delivery(_, _, _, p) => p.queued_at,
            Self::Series(rows) => rows.first().and_then(|(_, _, p)| p.queued_at),
            Self::Read(_) => None,
        }
    }
}
// Group IDs are already bounded by the 16-bit admission masks. Visit
// occupied slots in ascending order without allocating a tree per round.
pub struct GroupBatches<T> {
    // Write-only admission rounds need no reader vectors.
    slots: Option<[Vec<T>; 16]>,
    occupied: u16,
}

impl<T> GroupBatches<T> {
    fn new() -> Self {
        Self {
            slots: None,
            occupied: 0,
        }
    }

    fn push(&mut self, group: usize, item: T) {
        self.slots.get_or_insert_with(|| [const { Vec::new() }; 16])[group].push(item);
        self.occupied |= 1 << group;
    }

    #[cfg(test)]
    fn rows(&self, group: usize) -> &[T] {
        &self.slots.as_ref().unwrap()[group]
    }

    pub fn is_empty(&self) -> bool {
        self.occupied == 0
    }
}

impl<T> Iterator for GroupBatches<T> {
    type Item = (usize, Vec<T>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.occupied == 0 {
            return None;
        }
        let group = self.occupied.trailing_zeros() as usize;
        self.occupied &= self.occupied - 1;
        Some((
            group,
            std::mem::take(&mut self.slots.as_mut().expect("occupied group has slots")[group]),
        ))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.occupied.count_ones() as usize;
        (n, Some(n))
    }
}

impl<T> ExactSizeIterator for GroupBatches<T> {}
// A single bounded window across groups. The deadline belongs to the
// first write and cannot be extended by new arrivals or read traffic.
pub struct Batches {
    writes: Vec<(usize, Call)>,
    deadline: tokio::time::Instant,
    shared: [Option<tokio::time::Instant>; 16],
    receipts: [Option<tokio::time::Instant>; 16],
    foreground: u16,
    multiple_writers: u16,
    paired_dispatch: Option<usize>,
    cadence: [Option<(tokio::time::Instant, Duration)>; 16],
}
impl Batches {
    pub fn deadline(&self) -> tokio::time::Instant {
        self.deadline
    }
    pub fn paired_dispatch(&self) -> Option<usize> {
        self.paired_dispatch
    }
    pub fn is_empty(&self) -> bool {
        self.writes.is_empty()
    }
    pub fn is_full(&self) -> bool {
        self.writes.len() == 32
    }

    pub fn new() -> Self {
        Self {
            writes: Vec::with_capacity(32),
            deadline: tokio::time::Instant::now(),
            shared: [None; 16],
            receipts: [None; 16],
            foreground: 0,
            multiple_writers: 0,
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
                // A long flush justifies waiting for a partner, not another
                // full flush window after pairing. Allow a third foreground
                // call one cold window, then drain already queued work only.
                // Receipts and other groups cannot satisfy this threshold.
                let remaining = if self.multiple_writers & bit == 0 {
                    Duration::from_millis(5)
                } else {
                    Duration::ZERO
                };
                self.multiple_writers |= bit;
                self.deadline = self.deadline.min(cutoff(remaining));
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
    pub fn expired_background(&self, now: tokio::time::Instant) -> u16 {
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

    pub fn collect_ready(
        &mut self,
        first: Option<(usize, Call)>,
        commands: &mut mpsc::Receiver<(usize, Call)>,
        now: tokio::time::Instant,
        mut recent_flush: impl FnMut(usize, &Call) -> u64,
    ) -> GroupBatches<Answer> {
        let mut readers = GroupBatches::new();
        let available = 32 - self.writes.len();
        for (g, call) in first
            .into_iter()
            .chain(std::iter::from_fn(|| commands.try_recv().ok()))
            .take(available)
        {
            match call {
                Call::Read(tx) => readers.push(g, tx),
                _ => {
                    let us = recent_flush(g, &call);
                    self.push(g, call, now, us);
                }
            }
        }
        readers
    }

    pub fn due(&self, now: tokio::time::Instant) -> bool {
        self.writes.len() == 32 || (!self.writes.is_empty() && now >= self.deadline)
    }
    #[cfg(test)]
    fn take(&mut self) -> GroupBatches<Call> {
        self.take_due(self.deadline)
    }

    // A disk round can outlast several staggered receipt deadlines. Dispatch
    // every group due at the same admission snapshot, preserving future slots.
    pub fn take_due(&mut self, now: tokio::time::Instant) -> GroupBatches<Call> {
        let mut batches = GroupBatches::new();
        self.paired_dispatch = None;
        self.multiple_writers = 0;
        let mut ready = std::mem::take(&mut self.foreground);
        for (g, limit) in self.receipts.iter_mut().enumerate() {
            if self.writes.len() == 32 || ready & (1 << g) != 0 || limit.is_some_and(|t| t <= now) {
                ready |= 1 << g;
                *limit = None;
            }
        }
        // Keep future receipts in the existing allocation, in arrival order.
        for (group, call) in self
            .writes
            .extract_if(.., |(group, _)| ready & (1 << *group) != 0)
        {
            batches.push(group, call);
        }
        if let Some(next) = self.receipts.iter().flatten().min() {
            self.deadline = *next;
        }
        batches
    }
}

#[test]
fn interleaved_receipts_keep_fifo_across_partial_dispatch() {
    let now = tokio::time::Instant::now();
    let budget = pressure::Admission::new(2);
    let mut batches = Batches::new();
    for (id, group) in [0, 1, 0, 1].into_iter().enumerate() {
        let call = Call::Delivery(
            vec![id as u8],
            vec![],
            oneshot::channel().0,
            budget.reserve(group, 1).unwrap(),
        );
        batches.push(group, call, now + Duration::from_millis(id as u64), 0);
    }
    for (group, ids) in [(0, [0, 2]), (1, [1, 3])] {
        let due = batches.take_due(now + Duration::from_millis(60 + group as u64));
        assert_eq!(due.len(), 1);
        let actual: Vec<_> = due
            .rows(group)
            .iter()
            .map(|call| match call {
                Call::Delivery(bytes, ..) => bytes[0],
                _ => panic!("unexpected call"),
            })
            .collect();
        assert_eq!(actual, ids);
    }
    assert!(batches.is_empty());
}

#[test]
fn stalled_round_dispatches_all_due_receipts_without_flushing_future_groups() {
    let start = tokio::time::Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let budget = pressure::Admission::new(4);
    let mut b = Batches::new();
    for (group, ms) in [(0, 0), (1, 5), (2, 6), (1, 7), (3, 8)] {
        let call = Call::Delivery(
            vec![],
            vec![],
            oneshot::channel().0,
            budget.reserve(group, 1).unwrap(),
        );
        b.push(group, call, at(ms), 0);
    }
    assert_eq!(b.deadline, at(60));
    assert_eq!(b.expired_background(at(65)), 0b0011);
    let ready = b.take_due(at(65));
    assert_eq!(ready.len(), 2);
    assert_eq!(ready.rows(0).len(), 1);
    assert_eq!(ready.rows(1).len(), 2);
    assert_eq!(b.deadline, at(66));
    assert!(!b.due(at(65)));
    let next = b.take_due(at(80));
    assert_eq!(next.len(), 2);
    assert_eq!(next.rows(2).len(), 1);
    assert_eq!(next.rows(3).len(), 1);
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
    assert_eq!(b.take().rows(0).len(), 1);
    assert_eq!(b.deadline, at(60));
    b.push(1, call(1, 35, false), at(58), 0);
    assert!(b.due(at(58)));
    assert_eq!(b.take().rows(1).len(), 2);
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
    assert!(round.into_iter().all(|(_, group)| group.len() == 8));
    let next = start + Duration::from_secs(1);
    b.push(0, write(0), next, 0);
    assert_eq!(b.deadline, next + Duration::from_millis(5));
}

#[test]
fn contended_writes_shorten_the_wait_without_losing_queued_work() {
    let mut b = Batches::new();
    let start = tokio::time::Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let budget = pressure::Admission::new(2);
    let write = |group, id| {
        Call::Write(
            vec![id],
            Vec::new(),
            oneshot::channel().0,
            budget.reserve(group, 1).unwrap(),
        )
    };
    b.push(0, write(0, 1), start, 90_000);
    b.push(0, write(0, 2), start, 90_000);
    assert_eq!(b.deadline(), at(5));
    b.take();

    b.push(0, write(0, 3), at(10), 90_000);
    b.push(1, write(1, 4), at(11), 90_000);
    assert_eq!(b.deadline(), at(26));
    b.push(0, write(0, 5), at(12), 90_000);
    assert_eq!(b.deadline(), at(17));
    assert!(!b.due(at(13)));
    b.push(0, write(0, 6), at(14), 90_000);
    assert!(b.due(at(14)));

    let (tx, mut rx) = mpsc::channel(1);
    tx.try_send((0, write(0, 7))).ok().unwrap();
    b.collect_ready(None, &mut rx, at(14), |_, _| 90_000);
    let round = b.take_due(at(14));
    let ids: Vec<_> = round
        .rows(0)
        .iter()
        .map(|call| match call {
            Call::Write(data, ..) => data[0],
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(ids, [3, 5, 6, 7]);
    assert_eq!(round.rows(1).len(), 1);

    // Reset the per-round mask, and charge queue time against the new cap.
    b.push(0, write(0, 8), at(20), 90_000);
    let mut permit = budget.reserve(0, 1).unwrap();
    permit.queued_at = Some(at(21));
    b.push(
        0,
        Call::Write(vec![9], Vec::new(), oneshot::channel().0, permit),
        at(24),
        90_000,
    );
    assert_eq!(b.deadline(), at(26));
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
    assert_eq!(batches.rows(0).len(), 1);
    let values: Vec<_> = batches
        .rows(1)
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
    assert_eq!(readers.rows(1).len(), 29);
    assert_eq!(rx.len(), 1);
    assert_eq!(b.deadline, deadline);
    assert_eq!(b.expired_background(now), 0);
    assert!(b.due(now));
    let batch = b.take();
    assert_eq!(batch.len(), 1);
    assert!(matches!(
        batch.rows(0)[..],
        [Call::Delivery(..), Call::Write(..)]
    ));
    assert_eq!(b.deadline, start + Duration::from_millis(80));
    assert!(!b.due(now));
    assert_eq!(b.expired_background(b.deadline), 2);
    assert_eq!(
        b.collect_ready(None, &mut rx, b.deadline, |_, _| 0)
            .rows(1)
            .len(),
        1
    );
    assert_eq!(b.take().rows(1).len(), 1);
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
        &first.rows(1)[..],
        [Call::Delivery(..), Call::Write(..)]
    ));
    assert!(!b.due(at(59)));
    assert!(b.due(at(60)));
    assert_eq!(b.take().rows(0).len(), 2);
    assert!(b.writes.is_empty());
    drop(first);
    for i in 0..32 {
        b.push(i % 2, receipt(i % 2), at(100 + i as u64), 0);
    }
    assert!(b.due(at(131)));
    assert_eq!(b.take().len(), 2);
    assert!(b.writes.is_empty());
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
    assert_eq!(b.take().rows(1).len(), 1);
    b.push(0, receipt(0), at(220), 0);
    assert_eq!(b.deadline, at(390));
    b.push(0, write(), at(230), 0);
    assert_eq!(b.deadline, at(230));
    assert_eq!(b.take().rows(0).len(), 3);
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
        &round.rows(0)[..],
        [Call::Delivery(..), Call::Write(..), Call::Write(..)]
    ));
    assert_eq!(b.deadline, at(70));
    b.push(0, receipt(0), at(45), 90000);
    b.push(0, write(0), at(50), 90000);
    assert_eq!(b.deadline, at(66));
    assert_eq!(b.paired_dispatch, None);
    b.take();
    assert_eq!(b.take().rows(1).len(), 1);
    b.push(0, receipt(0), at(560), 90000);
    b.push(0, write(0), at(570), 90000);
    assert_eq!(b.deadline, at(575));
    assert_eq!(b.paired_dispatch, None);
}

#[test]
fn group_batches_preserve_group_order_and_fifo_for_every_mask() {
    for mask in 0..=u16::MAX {
        let mut batches = GroupBatches::new();
        for g in (0..16).rev().filter(|g| mask & (1 << g) != 0) {
            batches.push(g, g);
            batches.push(g, g + 16);
        }
        assert_eq!(batches.len(), mask.count_ones() as usize);
        for g in (0..16).filter(|g| mask & (1 << g) != 0) {
            let (id, rows) = batches.next().unwrap();
            assert_eq!(id, g);
            assert_eq!(rows, [g, g + 16]);
        }
        assert!(batches.is_empty() && batches.next().is_none());
    }
}
