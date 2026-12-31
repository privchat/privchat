//! Bound waiting as well as execution. Delivery checks must not occupy all
//! four planner connections or crowd out channel policy checks on a burst.
use anyhow::Result;
use privchat_internal::directory_link::moderation::{Query, FOREGROUND_LIMIT};
use tokio::sync::{Semaphore, SemaphorePermit};

pub(super) struct Admission {
    active: Semaphore,
    delivery: Semaphore,
    delivery_budget: Semaphore,
    foreground_budget: Semaphore,
}

impl Admission {
    pub(super) fn new() -> Self {
        Self {
            active: Semaphore::new(8),
            delivery: Semaphore::new(3),
            delivery_budget: Semaphore::new(8),
            foreground_budget: Semaphore::new(FOREGROUND_LIMIT),
        }
    }

    // The caller's existing 400ms deadline covers the full wait, lease
    // verification and SQL. Acquire the narrower gate first. Cancellation
    // drops every permit, even between the two awaits.
    pub(super) async fn enter(
        &self,
        query: &Query<'_>,
    ) -> Result<(
        SemaphorePermit<'_>,
        Option<SemaphorePermit<'_>>,
        SemaphorePermit<'_>,
    )> {
        let (budget, delivery) = match query {
            Query::Delivery(_) | Query::Notices(_) => {
                let budget = self.delivery_budget.try_acquire()?;
                (budget, Some(self.delivery.acquire().await?))
            }
            _ => (self.foreground_budget.try_acquire()?, None),
        };
        let active = self.active.acquire().await?;
        Ok((budget, delivery, active))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{future::Future, task::Poll};

    #[tokio::test]
    async fn moderation_delivery_cannot_starve_policy_or_leak_waiters() -> Result<()> {
        let gate = Admission::new();
        let notice = Query::Notices(&[]);
        let policy = Query::Channel(1, Some(2));
        let mut work = Vec::new();
        for _ in 0..3 {
            work.push(gate.enter(&notice).await?);
        }
        {
            let mut waiting = std::pin::pin!(gate.enter(&notice));
            assert!(matches!(
                std::future::poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx))).await,
                Poll::Pending
            ));
            for _ in 0..5 {
                work.push(gate.enter(&policy).await?);
            }
            assert_eq!(gate.active.available_permits(), 0);
            assert_eq!(gate.delivery_budget.available_permits(), 4);
        }
        assert_eq!(gate.delivery_budget.available_permits(), 5);
        drop(work);
        assert_eq!(gate.active.available_permits(), 8);
        assert_eq!(gate.delivery.available_permits(), 3);
        assert_eq!(gate.delivery_budget.available_permits(), 8);
        assert_eq!(gate.foreground_budget.available_permits(), 16);
        Ok(())
    }

    #[tokio::test]
    async fn moderation_overload_is_bounded_before_sql() -> Result<()> {
        let gate = Admission::new();
        let held = gate.delivery_budget.acquire_many(8).await?;
        assert!(gate.enter(&Query::Notices(&[])).await.is_err());
        drop(held);
        let held = gate.foreground_budget.acquire_many(16).await?;
        assert!(gate.enter(&Query::Channel(1, None)).await.is_err());
        drop(held);
        assert_eq!(gate.active.available_permits(), 8);
        Ok(())
    }
}
