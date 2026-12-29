pub use privchat_internal::ingress::*;

// Node-wide, never labelled by session, channel or partition. A dropped
// waiter (including task cancellation) must release capacity and account
// for the unfinished lookup.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use tokio::sync::{Semaphore, SemaphorePermit};

const LIMIT: usize = 256;
static WAITERS: Semaphore = Semaphore::const_new(LIMIT);
static STARTED: AtomicU64 = AtomicU64::new(0);
static SATURATED: AtomicU64 = AtomicU64::new(0);
static CORRECTED: AtomicU64 = AtomicU64::new(0);
static UNAVAILABLE: AtomicU64 = AtomicU64::new(0);
static ABORTED: AtomicU64 = AtomicU64::new(0);

pub(crate) struct RouteWait {
    _permit: SemaphorePermit<'static>,
    outcome: &'static AtomicU64,
}

impl RouteWait {
    pub(crate) fn acquire() -> Option<Self> {
        match WAITERS.try_acquire() {
            Ok(permit) => {
                STARTED.fetch_add(1, Relaxed);
                Some(Self {
                    _permit: permit,
                    outcome: &ABORTED,
                })
            }
            Err(_) => {
                SATURATED.fetch_add(1, Relaxed);
                None
            }
        }
    }

    pub(crate) fn written(mut self, corrected: bool) {
        self.outcome = if corrected { &CORRECTED } else { &UNAVAILABLE };
    }
}

impl Drop for RouteWait {
    fn drop(&mut self) {
        self.outcome.fetch_add(1, Relaxed);
    }
}

pub fn route_wait_metrics() -> [(&'static str, u64); 6] {
    [
        ("active", (LIMIT - WAITERS.available_permits()) as u64),
        ("started_total", STARTED.load(Relaxed)),
        ("saturated_total", SATURATED.load(Relaxed)),
        ("corrected_total", CORRECTED.load(Relaxed)),
        ("unavailable_total", UNAVAILABLE.load(Relaxed)),
        ("aborted_total", ABORTED.load(Relaxed)),
    ]
}

#[test]
fn route_wait_releases_capacity_and_counts_only_confirmed_replies() {
    let before = route_wait_metrics();
    let mut waits: Vec<_> = (0..LIMIT).map(|_| RouteWait::acquire().unwrap()).collect();
    assert!(RouteWait::acquire().is_none());
    assert_eq!(route_wait_metrics()[0].1, LIMIT as u64);
    waits.pop().unwrap().written(true);
    waits.pop().unwrap().written(false);
    drop(waits);
    let after = route_wait_metrics();
    let diff: Vec<_> = after.iter().zip(before).map(|(a, b)| a.1 - b.1).collect();
    assert_eq!(diff, [0, LIMIT as u64, 1, 1, 1, LIMIT as u64 - 2]);
}
