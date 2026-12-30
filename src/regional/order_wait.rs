//! Bounded, process-wide waits before proposing messages. A dropped future is
//! counted separately from a returned error. No session or claim identifiers.
use std::{
    future::Future,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};

#[derive(Default)]
pub(super) struct Wait {
    active: AtomicU64,
    cancelled: AtomicU64,
    failed: AtomicU64,
    longest: AtomicU64,
}

pub(super) static SHARED: Wait = Wait::new();
pub(super) static CHANNEL: Wait = Wait::new();
pub(super) static CLAIM: Wait = Wait::new();
pub(super) static BARRIER: Wait = Wait::new();

struct Pending<'a> {
    wait: &'a Wait,
    start: Instant,
    returned: bool,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.wait.active.fetch_sub(1, Relaxed);
        self.wait
            .longest
            .fetch_max(self.start.elapsed().as_micros() as u64, Relaxed);
        if !self.returned {
            self.wait.cancelled.fetch_add(1, Relaxed);
        }
    }
}

impl Wait {
    const fn new() -> Self {
        Self {
            active: AtomicU64::new(0),
            cancelled: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            longest: AtomicU64::new(0),
        }
    }

    pub(super) async fn measure<T>(&self, work: impl Future<Output = T>) -> T {
        self.active.fetch_add(1, Relaxed);
        let mut pending = Pending {
            wait: self,
            start: Instant::now(),
            returned: false,
        };
        let value = work.await;
        pending.returned = true;
        value
    }

    pub(super) async fn check<T, E>(
        &self,
        work: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let result = self.measure(work).await;
        if result.is_err() {
            self.failed.fetch_add(1, Relaxed);
        }
        result
    }
}

pub fn publish(mut emit: impl FnMut(&str, &str, u64)) {
    for (stage, w) in [
        ("shared", &SHARED),
        ("channel", &CHANNEL),
        ("claims", &CLAIM),
        ("barrier", &BARRIER),
    ] {
        emit(stage, "active", w.active.load(Relaxed));
        emit(stage, "cancelled_total", w.cancelled.load(Relaxed));
        emit(stage, "max_microseconds", w.longest.load(Relaxed));
    }
    emit("barrier", "errors_total", BARRIER.failed.load(Relaxed));
}

// The last metrics snapshot may predate the failed request. Emit only a
// fixed stage token, with no user identifiers, SQL or internal error text.
pub(super) fn report(stage: &'static str) {
    if std::env::var_os("PRIVCHAT_ORDER_FAILURE_TRACE").as_deref()
        == Some(std::ffi::OsStr::new("1"))
    {
        privchat_internal::timing::write(format!("regional_order_failure {stage}"));
    }
}

#[tokio::test]
async fn cancelled_locks_and_failed_barriers_have_distinct_outcomes() {
    let wait = Wait::default();
    let blocked = wait.measure(std::future::pending::<()>());
    let mut pending = Box::pin(blocked);
    tokio::select! {
        biased;
        _=&mut pending=>panic!("unexpected grant"),
        _=tokio::task::yield_now()=>{}
    }
    assert_eq!(wait.active.load(Relaxed), 1);
    drop(pending);
    assert_eq!(wait.active.load(Relaxed), 0);
    assert_eq!(wait.cancelled.load(Relaxed), 1);
    assert_eq!(wait.failed.load(Relaxed), 0);
    assert!(wait
        .check(async { Err::<(), _>("unavailable") })
        .await
        .is_err());
    assert_eq!(wait.check(async { Ok::<_, ()>(42) }).await, Ok(42));
    assert_eq!(wait.active.load(Relaxed), 0);
    assert_eq!(wait.cancelled.load(Relaxed), 1);
    assert_eq!(wait.failed.load(Relaxed), 1);
}
