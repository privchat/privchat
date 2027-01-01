//! The durable outbox owns the backlog. Never create a task to wait for capacity.
use super::WORKER_IDLE_DELAY;
use std::{future::Future, sync::Arc, time::Duration};
use tokio::sync::{Notify, Semaphore};

const LIMIT: usize = 8;
const MIN_IDLE: Duration = Duration::from_millis(10);

pub(super) struct Admission {
    slots: Arc<Semaphore>,
    backlog: Notify,
}

impl Default for Admission {
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(LIMIT)),
            backlog: Notify::new(),
        }
    }
}

impl Admission {
    pub(super) fn submit<F: Future<Output = ()> + Send + 'static>(
        &self,
        build: impl FnOnce() -> F,
    ) {
        let Ok(permit) = self.slots.clone().try_acquire_owned() else {
            self.backlog.notify_one();
            return;
        };
        let work = build();
        crate::context::spawn_traced(async move {
            let _permit = permit;
            work.await;
        });
    }

    pub(super) async fn wait_after_empty(&self) {
        let start = tokio::time::Instant::now();
        if tokio::time::timeout(WORKER_IDLE_DELAY, self.backlog.notified())
            .await
            .is_ok()
        {
            // A Raft ACK can precede projection. Limit empty scans even if
            // immediate admission stays saturated across many submissions.
            tokio::time::sleep_until(start + MIN_IDLE).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn saturation_bounds_spawn_and_coalesces_backlog() {
        let admission = Admission::default();
        let mut senders = Vec::new();
        for _ in 0..LIMIT {
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            senders.push(tx);
            admission.submit(|| async move {
                let _ = rx.await;
            });
        }
        for _ in 0..10_000 {
            admission.submit(|| -> std::future::Ready<()> { panic!("built excess job") });
        }
        assert_eq!(admission.slots.available_permits(), 0);
        let mut signal = Box::pin(admission.backlog.notified());
        assert!(futures::poll!(&mut signal).is_ready());
        let mut duplicate = Box::pin(admission.backlog.notified());
        assert!(futures::poll!(&mut duplicate).is_pending());
        drop(duplicate);
        drop(senders);
        let all = tokio::time::timeout(
            Duration::from_secs(2),
            admission.slots.acquire_many(LIMIT as u32),
        )
        .await
        .unwrap()
        .unwrap();
        drop(all);
        let trace = uuid::Uuid::new_v4();
        let (tx, rx) = tokio::sync::oneshot::channel();
        crate::context::scope_request(trace, 1, async {
            admission.submit(|| async move {
                tx.send(crate::context::current_trace_id()).unwrap();
            });
        })
        .await;
        assert_eq!(rx.await.unwrap(), Some(trace));
    }

    #[tokio::test]
    async fn empty_polls_keep_a_minimum_delay_and_periodic_retry() {
        let admission = Admission::default();
        for _ in 0..100 {
            admission.backlog.notify_one();
        }
        for minimum in [MIN_IDLE, WORKER_IDLE_DELAY] {
            let start = tokio::time::Instant::now();
            tokio::time::timeout(Duration::from_secs(2), admission.wait_after_empty())
                .await
                .unwrap();
            assert!(start.elapsed() >= minimum);
        }
    }

    #[test]
    fn runtime_cancellation_releases_admission() {
        let admission = Admission::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            admission.submit(std::future::pending::<()>);
        });
        assert_eq!(admission.slots.available_permits(), LIMIT - 1);
        drop(runtime);
        assert_eq!(admission.slots.available_permits(), LIMIT);
    }
}
