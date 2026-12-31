//! ReadIndex confirmation, bounded retries and projection fences.
use crate::{batching::Call, metrics::Waits, routing::ReadPosition};
use anyhow::{bail, ensure, Context, Result};
use std::{sync::atomic::Ordering::Relaxed, time::Duration};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::timeout,
};
pub async fn wait_committed_projection(
    positions: &[watch::Receiver<u64>],
    group: usize,
    index: u64,
) -> Result<()> {
    ensure!(index > 0, "missing committed index");
    let pos = positions.get(group).context("unknown projection group")?;
    if *pos.borrow() >= index {
        return Ok(());
    }
    let mut pos = pos.clone();
    timeout(Duration::from_secs(6), pos.wait_for(|n| *n >= index))
        .await
        .context("committed projection timed out")?
        .context("projector stopped")?;
    Ok(())
}
#[tokio::test]
async fn committed_projection_uses_only_original_group_and_exact_index() -> Result<()> {
    let (_other, rx0) = watch::channel(999);
    let (tx, rx1) = watch::channel(4);
    let slots = [rx0, rx1];
    let pending = wait_committed_projection(&slots, 1, 6);
    tokio::pin!(pending);
    assert!(timeout(Duration::from_millis(5), &mut pending)
        .await
        .is_err());
    tx.send_replace(5);
    assert!(timeout(Duration::from_millis(5), &mut pending)
        .await
        .is_err());
    tx.send_replace(6);
    pending.await?;
    drop(tx);
    assert!(wait_committed_projection(&slots, 1, 7).await.is_err());
    assert!(wait_committed_projection(&slots, 2, 7).await.is_err());
    assert!(wait_committed_projection(&slots, 0, 0).await.is_err());
    Ok(())
}
pub struct Reads<'a> {
    pub calls: &'a mpsc::Sender<(usize, Call)>,
    pub waits: &'a [Waits],
    pub persisted: &'a [watch::Receiver<u64>],
}

impl Reads<'_> {
    pub async fn read_group(&self, group: usize) -> Result<ReadPosition> {
        ensure!(group < self.waits.len(), "unknown read group");
        let mut previous: Option<oneshot::Receiver<ReadPosition>> = None;
        let mut retry = false;
        loop {
            let (tx, rx) = oneshot::channel();
            if let Err(error) = self.calls.try_send((group, Call::Read(tx))) {
                // Full admission is not a reason to invalidate a quorum round
                // already admitted for this read. Never queue another attempt
                // under pressure, and fail closed if the authority stopped.
                if let (mpsc::error::TrySendError::Full(_), Some(old)) = (error, previous.take()) {
                    if let Ok(Ok(position)) = timeout(Duration::from_millis(300), old).await {
                        self.waits[group]
                            .late_reads
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        return Ok(position);
                    }
                }
                anyhow::bail!("read queue unavailable");
            }
            if retry {
                self.waits[group]
                    .retries
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if group == 0 {
                return self.coordinator_read(rx).await;
            }
            // Both nonces belong to this invocation and were issued after
            // its barrier began. A retry does not invalidate an earlier
            // quorum confirmation. Bound overlap to one prior window and
            // prefer the newer response when both are already available.
            let mut current = rx;
            let mut refused = false;
            let read = async {
                if let Some(mut old) = previous.take() {
                    // A refused retry does not cancel the prior quorum round.
                    // Keep its receiver alive only until this window expires.
                    let late = tokio::select! {
                        biased;
                        result = &mut current => match result {
                            Ok(position) => return Ok(position),
                            Err(_) => {
                                refused = true;
                                old.await
                            }
                        },
                        result = &mut old => match result {
                            Ok(position) => Ok(position),
                            Err(_) => return (&mut current).await,
                        }
                    };
                    if late.is_ok() {
                        self.waits[group]
                            .late_reads
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    return late;
                }
                (&mut current).await
            };
            match timeout(Duration::from_millis(300), read).await {
                Ok(Ok(index)) => return Ok(index),
                Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(50)).await,
                Err(_) if refused => (),
                Err(_) => previous = Some(current),
            }
            retry = true;
        }
    }

    async fn single_position(&self, waits: &Waits) -> Result<ReadPosition> {
        let read = waits.read.measure(self.read_group(0));
        let result = timeout(Duration::from_secs(6), read).await;
        if result.is_err() && std::env::var_os("PRIVCHAT_LOOKUP_FAILURES").is_some() {
            eprintln!("msg_quorum_timeout 0");
        }
        result.context("quorum read timed out")?
    }
    pub async fn read_indexes(&self) -> Result<Vec<u64>> {
        Ok(self
            .read_positions()
            .await?
            .into_iter()
            .map(|p| p.index)
            .collect())
    }

    pub async fn read_positions(&self) -> Result<Vec<ReadPosition>> {
        // One future per group (at most 16). No detached retries on timeout.
        // try_join_all preserves group order even when replies arrive reversed.
        use std::sync::atomic::{AtomicU16, Ordering::Relaxed};
        ensure!(
            (1..=16).contains(&self.waits.len()),
            "invalid read group count"
        );
        // A single group needs no join set or confirmation bitmap.
        if let [waits] = self.waits {
            return Ok(vec![self.single_position(waits).await?]);
        }
        let confirmed = AtomicU16::new(0);
        let reads = self.waits.iter().enumerate().map(|(group, waits)| {
            let confirmed = &confirmed;
            async move {
                let position = waits.read.measure(self.read_group(group)).await?;
                confirmed.fetch_or(1 << group, Relaxed);
                Ok(position)
            }
        });
        let result = timeout(Duration::from_secs(6), futures::future::try_join_all(reads)).await;
        if result.is_err() && std::env::var_os("PRIVCHAT_LOOKUP_FAILURES").is_some() {
            let mask = confirmed.load(Relaxed);
            for group in 0..self.waits.len() {
                if mask & (1 << group) == 0 {
                    eprintln!("msg_quorum_timeout {group}");
                }
            }
        }
        result.context("quorum read timed out")?
    }

    pub async fn wait_projection(&self, indexes: Vec<u64>) -> Result<()> {
        self.wait_prefixes(&indexes).await
    }

    async fn wait_prefixes(&self, indexes: &[u64]) -> Result<()> {
        ensure!(
            (1..=16).contains(&indexes.len())
                && indexes.len() == self.persisted.len()
                && indexes.len() == self.waits.len(),
            "incomplete read vector"
        );
        let mut positions = self
            .persisted
            .iter()
            .zip(indexes.iter().copied())
            .enumerate()
            .map(|(group, (pos, idx))| {
                self.waits[group].projection.measure(async move {
                    if *pos.borrow() < idx {
                        let mut progress = pos.clone();
                        progress.wait_for(|n| *n >= idx).await?;
                    }
                    Ok(())
                })
            });
        let result = timeout(Duration::from_secs(6), async {
            if indexes.len() == 1 {
                return positions.next().context("missing projection group")?.await;
            }
            futures::future::try_join_all(positions).await?;
            Ok(())
        })
        .await;
        if result.is_err() && std::env::var_os("PRIVCHAT_LOOKUP_FAILURES").is_some() {
            for (group, (pos, target)) in self.persisted.iter().zip(indexes).enumerate() {
                if *pos.borrow() < *target {
                    eprintln!("msg_projection_timeout {group}");
                }
            }
        }
        result.context("read barrier timed out")??;
        Ok(())
    }

    // Never retry an explicit refusal. The caller owns the overall deadline.
    async fn coordinator_read(
        &self,
        mut first: oneshot::Receiver<ReadPosition>,
    ) -> Result<ReadPosition> {
        if let Ok(result) = timeout(Duration::from_millis(750), &mut first).await {
            return Ok(result?);
        }
        // Do not queue behind a full reactor. The existing round remains
        // valid until cancellation, explicit refusal or the parent deadline.
        let (tx, second) = oneshot::channel();
        match self.calls.try_send((0, Call::Read(tx))) {
            Err(mpsc::error::TrySendError::Full(_)) => return Ok(first.await?),
            Err(mpsc::error::TrySendError::Closed(_)) => bail!("coordinator stopped"),
            Ok(()) => {}
        }
        let waits = &self.waits[0];
        waits.retries.fetch_add(1, Relaxed);
        // Each receiver belongs to an independent ReadIndex nonce issued
        // during this call. A closed channel must not spin or restart a read.
        tokio::select! {
            biased;
            original = first => {
                let position = original?;
                waits.late_reads.fetch_add(1, Relaxed);
                Ok(position)
            }
            repeated = second => Ok(repeated?),
        }
    }
}

#[tokio::test]
async fn single_group_requires_fresh_quorum_and_exact_projection() -> Result<()> {
    let (calls, mut queue) = mpsc::channel(2);
    let (progress, pos) = watch::channel(3);
    let waits = [Waits::default()];
    let persisted = [pos];
    let view = Reads {
        calls: &calls,
        waits: &waits,
        persisted: &persisted,
    };
    assert!(view.read_group(1).await.is_err());
    assert!(queue.try_recv().is_err());
    for target in [3, 4] {
        let read = view.read_positions();
        tokio::pin!(read);
        assert!(futures::poll!(&mut read).is_pending());
        let (0, Call::Read(reply)) = queue.try_recv()? else {
            panic!("expected coordinator read")
        };
        let confirmed = ReadPosition::new(target, target, target);
        reply.send(confirmed).unwrap();
        assert_eq!(read.await?, vec![confirmed]);
        let wait = view.wait_projection(vec![target]);
        tokio::pin!(wait);
        if target == 4 {
            assert!(futures::poll!(&mut wait).is_pending());
            progress.send_replace(target);
        }
        wait.await?;
    }
    assert!(view.wait_projection(vec![]).await.is_err());
    drop(progress);
    view.wait_projection(vec![4]).await?;
    assert!(view.wait_projection(vec![5]).await.is_err());
    Ok(())
}

impl Reads<'_> {
    pub async fn barrier(&self, reached: impl FnOnce()) -> Result<()> {
        timeout(Duration::from_secs(6), async {
            if let [waits] = self.waits {
                let position = self.single_position(waits).await?;
                reached();
                return self.wait_prefixes(&[position.index]).await;
            }
            let indexes = self.read_indexes().await?;
            reached();
            self.wait_projection(indexes).await
        })
        .await
        .context("read barrier timed out")?
    }
    pub async fn receipt_policy(&self) -> Result<()> {
        timeout(Duration::from_secs(6), async {
            if let [waits] = self.waits {
                let position = self.single_position(waits).await?;
                return self.wait_prefixes(&[position.required]).await;
            }
            let positions = self.read_positions().await?;
            self.wait_projection(positions.into_iter().map(|p| p.required).collect())
                .await
        })
        .await
        .context("receipt policy barrier timed out")?
    }
    pub async fn delivery_barrier(
        &self,
        channel: u64,
        routes: &crate::series::Routes,
        reached: impl FnOnce(),
    ) -> Result<()> {
        ensure!(
            (1..=i64::MAX as u64).contains(&channel),
            "invalid dispatch channel"
        );
        if self.persisted.len() == 1 {
            return self.barrier(reached).await;
        }
        // The dispatch and its immutable direct peer pair have already been
        // projected. Only the channel group can order competing receipts.
        // Pin that route through ReadIndex and projection. A later migration
        // drains the old prefix, and submit independently resolves its epoch.
        timeout(Duration::from_secs(6), async {
            let route = crate::series::route_guard(
                routes
                    .get(crate::config::channel_partition(channel))
                    .context("missing delivery partition")?,
                crate::series::ROUTE_WAIT,
            )
            .await?;
            let (group, _) = route.context("directory not ready")?;
            ensure!(group < self.persisted.len(), "invalid delivery group");
            let wait = |g: usize| async move {
                let index = self.waits[g].read.measure(self.read_group(g)).await?.index;
                self.waits[g]
                    .projection
                    .measure(wait_committed_projection(self.persisted, g, index))
                    .await
            };
            if group == 0 {
                wait(0).await?;
            } else {
                tokio::try_join!(wait(0), wait(group))?;
            }
            drop(route);
            Ok(())
        })
        .await
        .context("delivery barrier timed out")?
    }
}

#[tokio::test]
async fn single_group_policy_and_full_barrier_use_distinct_prefixes() -> Result<()> {
    let (calls, mut queue) = mpsc::channel(2);
    let (progress, rx) = watch::channel(4);
    let reads = Reads {
        calls: &calls,
        waits: &[Waits::default()],
        persisted: &[rx],
    };
    let respond = |call| {
        let (0, Call::Read(reply)) = call else {
            panic!("expected coordinator read")
        };
        assert!(reply
            .send(ReadPosition {
                index: 9,
                required: 4
            })
            .is_ok());
    };
    let (policy, ()) = tokio::join!(reads.receipt_policy(), async {
        respond(queue.recv().await.unwrap())
    });
    policy?;
    let (notify, observed) = oneshot::channel();
    let mut full = Box::pin(reads.barrier(|| notify.send(()).unwrap()));
    tokio::select! {
        result = &mut full => panic!("full barrier finished before projection: {result:?}"),
        () = async { respond(queue.recv().await.unwrap()); observed.await.unwrap(); } => {}
    }
    assert!(futures::poll!(&mut full).is_pending());
    progress.send_replace(9);
    full.await
}
