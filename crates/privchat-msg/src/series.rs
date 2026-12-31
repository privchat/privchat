//! Route fencing and acknowledgement of a channel batch submitted as one call.
use anyhow::Result;
use privchat_internal::authority;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::{sync::oneshot, time::timeout};
pub type Route = (usize, i64);
pub type Routes = Vec<RwLock<Option<Route>>>;

pub const ROUTE_WAIT: Duration = Duration::from_secs(2);

pub async fn route_guard(
    lock: &RwLock<Option<Route>>,
    limit: Duration,
) -> Result<tokio::sync::RwLockReadGuard<'_, Option<Route>>> {
    Ok(timeout(limit, lock.read())
        .await
        .map_err(|_| authority::AdmissionRejected("partition frozen"))?)
}

/// All proposals are already queued. Each oneshot retains its answer, even
/// when a later index completes first. Drain every receiver before releasing
/// route and admission guards, without allocating a second result vector.
pub async fn series_outcome(answers: Vec<oneshot::Receiver<Result<u64>>>) -> Result<()> {
    let mut consecutive = answers.len() >= 2;
    let mut refused = consecutive;
    let mut last: Option<u64> = None;
    for rx in answers {
        match rx.await {
            Ok(Ok(index)) => {
                refused = false;
                consecutive &= index != 0 && last.is_none_or(|n| n.checked_add(1) == Some(index));
                last = Some(index);
            }
            Ok(Err(e)) if e.is::<authority::AdmissionRejected>() => consecutive = false,
            _ => {
                refused = false;
                consecutive = false;
            }
        }
    }
    if refused {
        return Err(authority::AdmissionRejected("entire channel batch refused").into());
    }
    if !consecutive {
        return Err(authority::ProposalUnconfirmed.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn frozen_partition_times_out_without_reopening_old_route() -> Result<()> {
        let lock = RwLock::new(Some((2, 7)));
        let mut owner = lock.write().await;
        *owner = None;
        let err = route_guard(&lock, Duration::from_millis(10))
            .await
            .unwrap_err();
        assert!(err.is::<authority::AdmissionRejected>());
        assert_eq!(*owner, None);
        *owner = Some((3, 8));
        drop(owner);
        assert_eq!(*route_guard(&lock, ROUTE_WAIT).await?, Some((3, 8)));
        Ok(())
    }

    #[tokio::test]
    async fn partial_series_never_reports_definite_rejection_or_success() {
        let reject = || Err(authority::AdmissionRejected("fixture pressure").into());
        for (first, last) in [
            (Some(Ok(10)), Some(reject())),
            (Some(reject()), Some(Ok(11))),
            (None, Some(reject())),
            (Some(reject()), None),
            (Some(Ok(0)), Some(Ok(1))),
            (Some(Ok(u64::MAX)), Some(Ok(1))),
            (Some(Ok(10)), Some(Ok(10))),
            (Some(reject()), Some(Err(anyhow::anyhow!("unknown")))),
        ] {
            let (a, x) = oneshot::channel();
            let (b, y) = oneshot::channel();
            let mut pending = Box::pin(series_outcome(vec![x, y]));
            if let Some(answer) = first {
                a.send(answer).unwrap();
            } else {
                drop(a);
            }
            assert!(futures::poll!(&mut pending).is_pending());
            if let Some(answer) = last {
                b.send(answer).unwrap();
            } else {
                drop(b);
            }
            assert!(pending
                .await
                .unwrap_err()
                .is::<authority::ProposalUnconfirmed>());
        }
    }

    #[tokio::test]
    async fn reverse_completion_uses_proposal_order() {
        for n in 2..=8 {
            let (mut senders, answers): (Vec<_>, Vec<_>) =
                (0..n).map(|_| oneshot::channel()).unzip();
            let mut pending = Box::pin(series_outcome(answers));
            for i in (1..=n).rev() {
                assert!(futures::poll!(&mut pending).is_pending());
                senders.pop().unwrap().send(Ok(i)).unwrap();
            }
            pending.await.unwrap();
        }
    }
    #[tokio::test]
    async fn only_a_complete_refusal_is_retryable() {
        for n in 0..=8 {
            let answers = (0..n)
                .map(|_| {
                    let (tx, rx) = oneshot::channel();
                    tx.send(Err(authority::AdmissionRejected("pressure").into()))
                        .unwrap();
                    rx
                })
                .collect();
            let err = series_outcome(answers).await.unwrap_err();
            assert_eq!(err.is::<authority::AdmissionRejected>(), n >= 2);
            assert_eq!(err.is::<authority::ProposalUnconfirmed>(), n < 2);
        }
    }

    #[test]
    fn later_replies_do_not_wake_a_batch_waiting_for_its_first_index() {
        use std::{
            future::Future,
            sync::{
                atomic::{AtomicUsize, Ordering::Relaxed},
                Arc,
            },
            task::{Context, Wake, Waker},
        };
        #[derive(Default)]
        struct Counter(AtomicUsize);
        impl Wake for Counter {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Relaxed);
            }
        }
        let counter = Arc::new(Counter::default());
        let waker = Waker::from(counter.clone());
        let mut cx = Context::from_waker(&waker);
        let (mut tx, rx): (Vec<_>, Vec<_>) = (0..8).map(|_| oneshot::channel()).unzip();
        let mut batch = Box::pin(series_outcome(rx));
        assert!(batch.as_mut().poll(&mut cx).is_pending());
        for index in (2..=8).rev() {
            tx.pop().unwrap().send(Ok(index)).unwrap();
        }
        assert_eq!(counter.0.load(Relaxed), 0);
        tx.pop().unwrap().send(Ok(1)).unwrap();
        assert_eq!(counter.0.load(Relaxed), 1);
        assert!(matches!(
            batch.as_mut().poll(&mut cx),
            std::task::Poll::Ready(Ok(()))
        ));
    }
}
