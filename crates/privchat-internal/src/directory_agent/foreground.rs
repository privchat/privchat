//! Bound a serving Msg's in-flight reads and writes before they reach Logic.
//! Waiters hold no shared transport permit and never reset the caller deadline.
use crate::directory_link::moderation::FOREGROUND_LIMIT;
use anyhow::{ensure, Result};
use tokio::{
    sync::{Semaphore, SemaphorePermit},
    time::{timeout_at, Instant},
};

pub(super) struct Foreground {
    admitted: Semaphore,
    calls: Semaphore,
}

impl Foreground {
    pub(super) fn new() -> Self {
        Self {
            // At most one extra wave of requests can wait locally.
            admitted: Semaphore::new(2 * FOREGROUND_LIMIT),
            calls: Semaphore::new(FOREGROUND_LIMIT),
        }
    }

    pub(super) async fn enter(
        &self,
        deadline: Instant,
    ) -> Result<(SemaphorePermit<'_>, SemaphorePermit<'_>)> {
        let admitted = self.admitted.try_acquire()?;
        let call = timeout_at(deadline, self.calls.acquire()).await??;
        ensure!(Instant::now() < deadline, "Logic queue deadline elapsed");
        Ok((admitted, call))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{future::Future, task::Poll, time::Duration};

    #[tokio::test]
    async fn saturated_foreground_is_bounded_and_cancellation_safe() -> Result<()> {
        let budget = Foreground::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut active = Vec::new();
        let mut waiting = Vec::new();
        for _ in 0..FOREGROUND_LIMIT {
            active.push(budget.enter(deadline).await?);
        }
        for _ in 0..FOREGROUND_LIMIT {
            let mut task = Box::pin(budget.enter(deadline));
            std::future::poll_fn(|cx| {
                assert!(task.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            waiting.push(task);
        }
        assert!(budget.enter(deadline).await.is_err());
        active.pop();
        let first = waiting.remove(0).await?;
        assert_eq!(budget.calls.available_permits(), 0);
        drop((first, active, waiting));
        assert_eq!(budget.calls.available_permits(), FOREGROUND_LIMIT);
        assert_eq!(budget.admitted.available_permits(), 2 * FOREGROUND_LIMIT);
        Ok(())
    }

    #[tokio::test]
    async fn expired_call_never_gets_a_fresh_rpc_budget() -> Result<()> {
        let budget = Foreground::new();
        assert!(budget.enter(Instant::now()).await.is_err());
        let held = budget.calls.acquire_many(FOREGROUND_LIMIT as u32).await?;
        assert!(budget
            .enter(Instant::now() + Duration::from_millis(10))
            .await
            .is_err());
        drop(held);
        assert_eq!(budget.calls.available_permits(), FOREGROUND_LIMIT);
        assert_eq!(budget.admitted.available_permits(), 2 * FOREGROUND_LIMIT);
        Ok(())
    }
}
