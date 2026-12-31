//! Route fencing and acknowledgement of a channel batch submitted as one call.
use crate::{
    admission::{Generation, Pending},
    storage::suffix::Timeline,
    FRAME_LIMIT,
};
use anyhow::{ensure, Context, Result};
use privchat_internal::authority;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::{sync::oneshot, time::timeout};
pub type Route = (usize, i64);
pub type Routes = Vec<RwLock<Option<Route>>>;

/// Created only after validating every entry. Empty senders mean the
/// operation cannot prove message-only scope and needs a global fence.
pub struct ValidatedSeries {
    channel: u64,
    senders: Vec<u64>,
}
impl ValidatedSeries {
    pub fn channel(&self) -> u64 {
        self.channel
    }
    pub fn begin(self, generation: &Generation) -> Pending<'_, Vec<usize>> {
        generation.begin_series(self.channel, &self.senders)
    }
}

pub fn validate(entries: &[Vec<u8>]) -> Result<ValidatedSeries> {
    ensure!(
        (2..=8).contains(&entries.len()),
        "invalid message batch size"
    );
    ensure!(
        entries.iter().map(Vec::len).sum::<usize>() <= FRAME_LIMIT / 2,
        "message batch too large"
    );
    let mut last = None;
    let mut claims = Vec::with_capacity(entries.len());
    let mut senders = Vec::with_capacity(entries.len());
    let mut scoped = true;
    for bytes in entries {
        let Timeline::V1(mut e) = serde_json::from_slice(bytes)? else {
            anyhow::bail!("invalid batch image")
        };
        ensure!(
            e.message.is_some()
                && e.files.is_empty()
                && e.revoke.is_none()
                && e.rename.is_none()
                && e.dedup.is_none(),
            "invalid batch event"
        );
        // The scoped path has already validated the event. Legacy system
        // senders still need full validation even when they cannot be scoped.
        if let Some((_, sender)) = e.message_scope() {
            senders.push(sender);
        } else {
            e.validate()?;
            scoped = false;
        }
        let (channel, pts) = e.position().context("missing batch position")?;
        if let Some((previous, n)) = last {
            ensure!(
                channel == previous && pts.checked_sub(1) == Some(n),
                "nonconsecutive message batch"
            );
        }
        let r = e.registry.as_mut().context("missing batch claim")?;
        let local = r["local_message_id"].as_i64().context("claim")?;
        let id = e.commit["server_msg_id"].as_i64().context("message id")?;
        let sender = r["sender_id"].as_i64().context("sender")?;
        scoped &= r["decision"] == "accepted" && id != 0;
        let serde_json::Value::String(device) = r["device_id"].take() else {
            anyhow::bail!("missing device")
        };
        // At most eight rows. Keep the already decoded device string.
        ensure!(local != 0, "missing claim");
        for (prior_id, prior_sender, prior_local, prior_device) in &claims {
            ensure!(id != *prior_id, "duplicate server message id");
            ensure!(
                sender != *prior_sender || local != *prior_local || device != *prior_device,
                "duplicate batch claim"
            );
        }
        claims.push((id, sender, local, device));
        last = Some((channel, pts));
    }
    if !scoped {
        senders.clear();
    }
    Ok(ValidatedSeries {
        channel: last.context("empty batch")?.0.try_into()?,
        senders,
    })
}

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

#[cfg(test)]
mod validation_tests {
    use super::*;
    use serde_json::json;

    fn item(id: i64, sender: i64, decision: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({"V1":{
            "commit":{"channel_id":41,"pts":id,"id":id,"sender_id":sender,"created_at":1,
                "server_msg_id":id,"canonical_event":"x","local_message_id":id},
            "message":{"channel_id":41,"pts":id,"message_id":id,"sender_id":sender},
            "registry":{"device_id":"unit","decision":decision,"channel_id":41,"pts":id,
                "sender_id":sender,"server_msg_id":id,"local_message_id":id},
            "outbox":{"event_id":id,"channel_id":41,"pts":id,"sender_id":sender,"event_kind":1},
            "files":[], "recipients":[17]
        }}))
        .unwrap()
    }

    #[test]
    fn validated_series_only_scopes_accepted_positive_senders() -> Result<()> {
        let g = Generation::default();
        for n in 2..=8 {
            let rows: Vec<_> = (1..=n).map(|id| item(id, 10 + id, "accepted")).collect();
            let batch = validate(&rows)?;
            assert_eq!(batch.channel(), 41);
            let pending = batch.begin(&g);
            let snapshot = g.snapshot().unwrap();
            assert!(g.valid(snapshot, (42, 99)));
            for sender in 11..=10 + n {
                assert!(!g.valid(snapshot, (42, sender as u64)));
            }
            pending.resolve();
            assert!(g.quiet().is_some());
        }
        for other in [item(2, 0, "accepted"), item(2, 12, "unknown")] {
            let pending = validate(&[item(1, 11, "accepted"), other])?.begin(&g);
            assert!(g.snapshot().is_none());
            pending.resolve();
        }
        assert!(validate(&[item(1, 11, "accepted"), br#""Rejected""#.to_vec()]).is_err());
        assert!(validate(&[item(1, 11, "accepted"), vec![0; FRAME_LIMIT / 2]]).is_err());
        Ok(())
    }
}
