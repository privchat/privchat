//! Bounded proposal admission and per-partition ownership through confirmation.
use crate::{
    admission::Admission,
    batching::Call,
    config::channel_partition,
    log_context::DATA,
    metrics::Waits,
    series::{route_guard, series_outcome, Routes, ROUTE_WAIT},
    FRAME_LIMIT,
};
use anyhow::{ensure, Context, Result};
use privchat_internal::authority;
use raft::prelude::Entry;
use std::time::Duration;
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

pub struct Proposals<'a> {
    pub budget: &'a Admission,
    pub waits: &'a [Waits],
    pub calls: &'a mpsc::Sender<(usize, Call)>,
    pub routes: &'a Routes,
}
impl Proposals<'_> {
    pub async fn enqueue(
        &self,
        group: usize,
        data: Vec<u8>,
        context: Vec<u8>,
        delivery: bool,
    ) -> Result<u64> {
        self.enqueue_scoped(group, data, context, delivery, None)
            .await
    }
    async fn enqueue_scoped(
        &self,
        group: usize,
        data: Vec<u8>,
        context: Vec<u8>,
        delivery: bool,
        keys: Option<(u64, u64)>,
    ) -> Result<u64> {
        ensure!(group < self.waits.len(), "unknown proposal group");
        let (tx, rx) = oneshot::channel();
        let permit = self
            .budget
            .reserve(group, data.len() + context.len())
            .context(authority::AdmissionRejected("proposal budget"))?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        // Bound waiters with the existing byte and slot reservations. Only
        // background work waits here. Keep the original end-to-end deadline.
        // Single-group writes carry the canonical tagged Image directly.
        // Use its tag only to impose an extra limit, never to bypass the
        // normal write generation, batching, or validation of an opaque entry.
        let single_receipt =
            self.waits.len() == 1 && context.is_empty() && data.starts_with(br#"{"Delivered":"#);
        let _delivery_slot =
            if delivery || single_receipt {
                Some(
                    self.waits[group]
                        .receipt_admission
                        .measure(async {
                            Ok(tokio::time::timeout_at(
                                deadline,
                                self.budget.receipts[group].acquire(),
                            )
                            .await
                            .context(authority::AdmissionRejected("receipt backlog"))??)
                        })
                        .await?,
                )
            } else {
                None
            };
        let slot = self
            .calls
            .try_reserve()
            .map_err(|_| authority::AdmissionRejected("proposal queue unavailable"))?;
        // Only the multi-group route for Image::Delivered sets delivery.
        // Its projection inserts a receipt and cannot affect authorization,
        // claims, PTS or ownership. Never exempt a generic/system write.
        let pending = (!delivery).then(|| self.budget.generation.begin(keys));
        let mut queued = permit.clone();
        queued.queued_at = Some(tokio::time::Instant::now());
        slot.send((
            group,
            if delivery {
                Call::Delivery(data, context, tx, queued)
            } else {
                Call::Write(data, context, tx, queued)
            },
        ));
        let lane = if delivery {
            &self.waits[group].delivery
        } else {
            &self.waits[group].proposal
        };
        let result = lane
            .measure(async {
                tokio::time::timeout_at(deadline, rx)
                    .await
                    .context(authority::ProposalUnconfirmed)?
                    .context(authority::ProposalUnconfirmed)?
            })
            .await;
        if result.is_ok()
            || result
                .as_ref()
                .is_err_and(|e| e.is::<authority::AdmissionRejected>())
        {
            if let Some(pending) = pending {
                pending.resolve();
            }
        }
        result
    }
    pub async fn route_series(&self, entries: Vec<Vec<u8>>) -> Result<()> {
        let batch = crate::series::validate(&entries)?;
        let channel = batch.channel();
        let guard = if self.waits.len() == 1 {
            None
        } else {
            Some(
                route_guard(
                    self.routes
                        .get(channel_partition(channel))
                        .context("unknown partition")?,
                    ROUTE_WAIT,
                )
                .await?,
            )
        };
        let (group, context) = match &guard {
            None => (0, vec![]),
            Some(lock) => {
                let (g, epoch) = (**lock).context("directory not ready")?;
                (g, [DATA, &epoch.to_be_bytes()].concat())
            }
        };
        ensure!(group < self.waits.len(), "unknown proposal group");
        let mut rows = Vec::with_capacity(entries.len());
        let mut answers = Vec::with_capacity(entries.len());
        let mut permits = Vec::with_capacity(entries.len());
        for data in entries {
            let permit = self
                .budget
                .reserve(group, data.len() + context.len())
                .context(authority::AdmissionRejected("channel batch queue budget"))?;
            let (tx, rx) = oneshot::channel();
            rows.push((
                Entry {
                    data,
                    context: context.clone(),
                    ..Default::default()
                },
                tx,
                permit.clone(),
            ));
            answers.push(rx);
            permits.push(permit);
        }
        let slot = self
            .calls
            .try_reserve()
            .map_err(|_| authority::AdmissionRejected("channel batch queue unavailable"))?;
        let pending = batch.begin(&self.budget.generation);
        let queued_at = tokio::time::Instant::now();
        for (_, _, permit) in &mut rows {
            permit.queued_at = Some(queued_at);
        }
        slot.send((group, Call::Series(rows)));
        let result = self.waits[group]
            .proposal
            .measure(async {
                timeout(Duration::from_secs(6), series_outcome(answers))
                    .await
                    .context(authority::ProposalUnconfirmed)?
            })
            .await;
        if result.is_ok()
            || result
                .as_ref()
                .is_err_and(|e| e.is::<authority::AdmissionRejected>())
        {
            pending.resolve();
        }
        drop(permits);
        drop(guard);
        result
    }
    pub async fn route_message(
        &self,
        proposal: authority::MessageProposal,
    ) -> Result<(usize, u64)> {
        let (channel, sender, bytes) = proposal.into_parts();
        ensure!(
            bytes.len() <= FRAME_LIMIT / 2,
            "event exceeds regional entry budget"
        );
        let keys = sender.map(|sender| (channel, sender));
        if self.waits.len() == 1 {
            let index = self.enqueue_scoped(0, bytes, vec![], false, keys).await?;
            return Ok((0, index));
        }
        self.route_partition(channel_partition(channel), bytes, false, keys)
            .await
    }

    pub async fn route_partition(
        &self,
        p: usize,
        bytes: Vec<u8>,
        delivery: bool,
        keys: Option<(u64, u64)>,
    ) -> Result<(usize, u64)> {
        let lock =
            route_guard(self.routes.get(p).context("unknown partition")?, ROUTE_WAIT).await?;
        let (group, version) = lock.context("directory not ready")?;
        let index = self
            .enqueue_scoped(
                group,
                bytes,
                [DATA, &version.to_be_bytes()].concat(),
                delivery,
                keys,
            )
            .await?;
        drop(lock);
        Ok((group, index))
    }
}

#[tokio::test]
async fn concurrent_partitions_release_only_confirmed_write_fences() -> Result<()> {
    let budget = Admission::new(2);
    let waits = [Waits::default(), Waits::default()];
    let (calls, mut queue) = mpsc::channel(2);
    let routes = vec![
        tokio::sync::RwLock::new(Some((0, 7))),
        tokio::sync::RwLock::new(Some((1, 8))),
    ];
    let proposals = Proposals {
        budget: &budget,
        waits: &waits,
        calls: &calls,
        routes: &routes,
    };
    let mut first = Box::pin(proposals.route_partition(0, vec![1], false, Some((10, 11))));
    let mut second = Box::pin(proposals.route_partition(1, vec![2], false, Some((20, 21))));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut second).is_pending());
    let (0, Call::Write(_, a, lost, _)) = queue.try_recv()? else {
        panic!("missing first")
    };
    let (1, Call::Write(_, b, confirmed, _)) = queue.try_recv()? else {
        panic!("missing second")
    };
    assert_eq!(a, [DATA, &7i64.to_be_bytes()].concat());
    assert_eq!(b, [DATA, &8i64.to_be_bytes()].concat());
    assert!(routes.iter().all(|lock| lock.try_write().is_err()));
    confirmed.send(Ok(42)).unwrap();
    assert_eq!(second.await?, (1, 42));
    assert!(routes[1].try_write().is_ok());
    assert!(routes[0].try_write().is_err());
    drop(lost);
    assert!(first
        .await
        .unwrap_err()
        .is::<authority::ProposalUnconfirmed>());
    assert!(budget.generation.quiet().is_none());
    let stamp = budget.generation.snapshot().unwrap();
    assert!(!budget.generation.valid(stamp, (10, 11)));
    assert!(budget.generation.valid(stamp, (20, 21)));
    Ok(())
}
