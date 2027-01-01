//! A busy runtime can delay the renewal task past expiry. Check the deadline
//! where a link is actually used, independently of the cleanup task.
use privchat_internal::LEASE_SECS;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

const TTL_MS: u64 = LEASE_SECS * 1000;

pub(super) struct Deadline {
    start: Instant,
    until: AtomicU64,
}

impl Deadline {
    pub(super) fn new(sent: Instant) -> Self {
        Self {
            start: sent,
            until: AtomicU64::new(TTL_MS),
        }
    }

    fn ticks(&self, time: Instant) -> u64 {
        time.saturating_duration_since(self.start).as_millis() as u64
    }

    pub(super) fn live(&self) -> bool {
        self.ticks(Instant::now()) < self.until.load(Ordering::Acquire)
    }

    // Zero is terminal, including when a heartbeat is already in flight.
    pub(super) fn retire(&self) {
        self.until.store(0, Ordering::Release);
    }

    // A single renewal loop owns updates. Measure from send, never from
    // receipt, so an arbitrarily late response cannot revive a dead lease.
    pub(super) fn renew(&self, sent: Instant, now: Instant) -> bool {
        let old = self.until.load(Ordering::Acquire);
        let next = self.ticks(sent) + TTL_MS;
        if sent > now || self.ticks(now) >= old || next <= old {
            return false;
        }
        self.until
            .compare_exchange(old, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

#[test]
fn delayed_heartbeat_does_not_extend_or_revive_expired_lease() {
    use std::time::Duration;
    let base = Instant::now();
    let at = |ms| base + Duration::from_millis(ms);
    let lease = Deadline::new(base);
    assert!(lease.renew(at(10000), at(14999)));
    assert!(!lease.renew(at(9999), at(15000)));
    assert!(!lease.renew(at(25000), at(40000)));
    assert!(!lease.renew(at(40001), at(40002)));
    assert_eq!(lease.until.load(Ordering::Acquire), 40000);
    assert!(!Deadline::new(base - Duration::from_secs(LEASE_SECS)).live());
}

#[test]
fn retirement_wins_over_a_concurrent_heartbeat() {
    use std::time::Duration;
    let start = Instant::now();
    let deadline = Deadline::new(start);
    let sent = start + Duration::from_millis(1);
    std::thread::scope(|s| {
        s.spawn(|| deadline.retire());
        deadline.renew(sent, sent);
    });
    assert!(!deadline.live());
    assert!(!deadline.renew(sent, sent));
    assert_eq!(deadline.until.load(Ordering::Acquire), 0);
}
