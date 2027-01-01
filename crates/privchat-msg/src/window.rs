//! Bounded journal reads. Pin applied locations and their WAL descriptor
//! under the index lock, then release the lock before payload I/O.
use super::{kernel, storage};
use anyhow::{ensure, Context, Result};
use kernel::{
    admission::Budget,
    config::channel_partition,
    hot_pages::{HotPages, PageKey, PageReader},
    quorum::Reads,
    routing::{batch_targets, head_targets, ReadPosition},
    series::{route_guard, Route, Routes, ROUTE_WAIT},
};
use privchat_internal::authority;
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::time::timeout;

pub struct Window<'a> {
    pub reads: Reads<'a>,
    pub readers: &'a Budget,
    pub paths: &'a [PathBuf],
    pub hot_pages: &'a [Arc<HotPages>],
    pub routes: &'a Routes,
    pub reached: fn(),
}

impl Window<'_> {
    async fn read_route(
        &self,
        partition: usize,
    ) -> Result<tokio::sync::RwLockReadGuard<'_, Option<Route>>> {
        route_guard(
            self.routes.get(partition).context("missing partition")?,
            ROUTE_WAIT,
        )
        .await
    }

    async fn read_positions(&self) -> Result<Vec<ReadPosition>> {
        let groups = self.reads.persisted.len();
        ensure!(
            groups == self.paths.len()
                && groups == self.hot_pages.len()
                && groups == self.reads.waits.len(),
            "incomplete journal group vector"
        );
        self.reads.read_positions().await
    }

    // A transient collision must not turn into a six-second PostgreSQL
    // wait for data that is already available in the applied WAL. The
    // ingress limit bounds callers and the same eight permits bound jobs.
    async fn journal_slot(&self) -> Result<tokio::sync::OwnedSemaphorePermit> {
        Ok(timeout(
            Duration::from_millis(40),
            self.readers.clone().acquire_owned(),
        )
        .await
        .context("journal reader busy")??)
    }

    async fn wait_read_targets(&self, indexes: Vec<u64>) -> Result<()> {
        ensure!(
            indexes.len() == self.reads.persisted.len(),
            "incomplete read vector"
        );
        for (mut progress, target) in self.reads.persisted.iter().cloned().zip(indexes) {
            progress.wait_for(|n| *n >= target).await?;
        }
        Ok(())
    }

    // Only subscribe to projection progress when admission is contended.
    // Race the permit, never a blocking WAL read. Dropping the losing future
    // releases its waiter without leaving an unaccounted disk job behind.
    pub(super) async fn journal_or_projection(
        &self,
        targets: impl FnOnce() -> Vec<u64>,
    ) -> Result<Option<tokio::sync::OwnedSemaphorePermit>> {
        if let Ok(permit) = self.readers.clone().try_acquire_owned() {
            return Ok(Some(permit));
        }
        // These speculative watches may lose to the permit. Keep them
        // out of the mandatory barrier's incomplete-wait counters.
        let projected = self.wait_read_targets(targets());
        tokio::select! {
            biased;
            ready = projected => ready.map(|()| None),
            permit = self.journal_slot() => permit.map(Some),
        }
    }

    pub async fn batch_heads(&self, ids: &[u64]) -> Result<HashMap<u64, u64>> {
        let positions = self.read_positions().await?;
        let from: Vec<u64> = self.reads.persisted.iter().map(|p| *p.borrow()).collect();
        ensure!(positions.len() == from.len(), "incomplete read vector");
        if positions.iter().zip(&from).all(|(p, n)| *n >= p.index) {
            return Ok(HashMap::new());
        }
        // One reservation covers the whole batch. Unknown policy, large
        // requests, a moving partition or any inconsistent snapshot must
        // fall back as a unit. Never return a partial list of pending heads.
        if ids.len() <= 256 && positions.iter().zip(&from).all(|(p, n)| *n >= p.required) {
            if let Ok(heads) = self.read_pending_heads(ids, &positions, &from).await {
                return Ok(heads);
            }
        }
        self.reads
            .wait_projection(batch_targets(self.routes, ids, &positions))
            .await?;
        Ok(HashMap::new())
    }

    pub(super) async fn read_pending_heads(
        &self,
        ids: &[u64],
        positions: &[ReadPosition],
        from: &[u64],
    ) -> Result<HashMap<u64, u64>> {
        if let [id] = ids {
            return self.single_head(*id, positions, from).await;
        }
        let projected = || batch_targets(self.routes, ids, positions);
        let Some(permit) = self.journal_or_projection(projected).await? else {
            return Ok(HashMap::new());
        };
        let mut locked = BTreeMap::new();
        let mut groups = BTreeMap::new();
        for &id in ids {
            let (group, epoch) = if positions.len() == 1 {
                (0, 0)
            } else {
                let partition = channel_partition(id);
                let guard = match locked.entry(partition) {
                    std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::btree_map::Entry::Vacant(e) => e.insert(
                        self.routes
                            .get(partition)
                            .context("missing partition")?
                            .try_read()?,
                    ),
                };
                (**guard).context("missing batch route")?
            };
            let end = positions.get(group).context("invalid batch group")?.index;
            if from[group] < end {
                let entry = groups.entry(group).or_insert_with(|| {
                    (
                        self.paths[group].clone(),
                        self.hot_pages[group].clone(),
                        from[group],
                        end,
                        BTreeMap::new(),
                    )
                });
                entry.4.insert(id, epoch);
            }
        }
        if groups.is_empty() {
            return Ok(HashMap::new());
        }
        // Never mix partial inline answers with a worker snapshot.
        if (2..=INLINE_HEAD_LIMIT).contains(&ids.len()) && groups.len() == 1 {
            let (_, (path, pages, start, end, channels)) = groups.first_key_value().unwrap();
            let _group_slot = pages.reserve()?;
            if let HeadProbe::Ready(heads) = try_heads(path, channels, *start, *end)? {
                return Ok(heads);
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(250);
        let job = tokio::task::spawn_blocking(move || -> Result<_> {
            let _permit = permit;
            let mut result = HashMap::new();
            for (_, (path, pages, start, end, channels)) in groups {
                // Charge only the group being read. The blocking worker owns
                // both limits, even if the requesting future times out.
                let _group_slot = pages.reserve()?;
                ensure!(
                    std::time::Instant::now() < deadline,
                    "batch journal deadline"
                );
                let handle = storage::view(&path)?;
                let tx = handle.read().unwrap();
                check_read_prefix(&tx, start, end)?;
                for (channel, epoch) in channels {
                    ensure!(
                        std::time::Instant::now() < deadline,
                        "batch journal deadline"
                    );
                    if let Some(target) = pending_head(&tx, channel, epoch, start, end)? {
                        result.insert(channel, target);
                    }
                }
            }
            Ok(result)
        });
        timeout(Duration::from_millis(250), job).await??
    }

    // The quorum vector and every policy floor were checked by batch_heads.
    // Pin the route through admission and the index read. A busy group must
    // not consume global capacity while other groups can still make progress.
    async fn single_head(
        &self,
        id: u64,
        positions: &[ReadPosition],
        from: &[u64],
    ) -> Result<HashMap<u64, u64>> {
        let route = if positions.len() == 1 {
            None
        } else {
            Some(self.routes.get(channel_partition(id)).context("missing partition")?.try_read()?)
        };
        let (group, epoch) = match &route {
            Some(owner) => (**owner).context("missing batch route")?,
            None => (0, 0),
        };
        let end = positions.get(group).context("invalid batch group")?.index;
        let start = from[group];
        if start >= end {
            return Ok(HashMap::new());
        }
        let targets = || head_targets(positions, |g| g == group);
        let Some((permit, reader)) = self.group_admission(group, targets).await? else {
            return Ok(HashMap::new());
        };
        reader.check_pressure()?;
        let head = match try_head(&self.paths[group], id, epoch, start, end)? {
            HeadProbe::Ready(head) => head,
            HeadProbe::Busy => {
                let path = self.paths[group].clone();
                let deadline = std::time::Instant::now() + Duration::from_millis(250);
                let job = tokio::task::spawn_blocking(move || -> Result<_> {
                    let _permit = permit;
                    let group_slot = reader;
                    let handle = storage::view(&path)?;
                    let tx = handle.read().unwrap();
                    ensure!(std::time::Instant::now() < deadline, "head journal deadline");
                    group_slot.check_pressure()?;
                    check_read_prefix(&tx, start, end)?;
                    pending_head(&tx, id, epoch, start, end)
                });
                let result = timeout(Duration::from_millis(250), job).await??;
                result?
            }
        };
        Ok(head.into_iter().map(|pts| (id, pts)).collect())
    }

    async fn group_admission(
        &self,
        group: usize,
        targets: impl FnOnce() -> Vec<u64>,
    ) -> Result<Option<(tokio::sync::OwnedSemaphorePermit, PageReader)>> {
        let cache = &self.hot_pages[group];
        if let Some(reader) = cache.try_reader() {
            if let Ok(permit) = self.readers.clone().try_acquire_owned() {
                return Ok(Some((permit, reader)));
            }
        }
        let projected = self.wait_read_targets(targets());
        let admitted = async {
            // Never consume global capacity while blocked on a hot group.
            let reader = cache.reader().await?;
            let permit = self.readers.clone().acquire_owned().await?;
            Ok(Some((permit, reader)))
        };
        tokio::select! {
            biased;
            ready = projected => ready.map(|()| None),
            pair = timeout(Duration::from_millis(40), admitted) => pair.context("group reader busy")?,
        }
    }

    pub async fn tail(
        &self,
        channel: u64,
        after: u64,
    ) -> Result<Option<authority::DifferenceTail>> {
        let positions = self.read_positions().await?;
        let route = self.read_route(channel_partition(channel)).await?;
        let (group, epoch) = if positions.len() == 1 {
            (0, 0)
        } else {
            route.context("missing route")?
        };
        ensure!(group < positions.len(), "invalid journal owner");
        let from = *self.reads.persisted[group].borrow();
        let end = positions[group].index;
        let others_ready = self
            .reads
            .persisted
            .iter()
            .zip(&positions)
            .enumerate()
            .all(|(i, (pos, view))| i == group || *pos.borrow() >= view.required);
        if others_ready && from >= end {
            return Ok(None);
        }
        if others_ready && from >= positions[group].required {
            let projected = || head_targets(&positions, |g| g == group);
            let slot = self.group_admission(group, projected).await;
            if let Ok(None) = slot {
                return Ok(None);
            }
            if let Ok(Some((permit, reader))) = slot {
                let path = self.paths[group].clone();
                let key = PageKey {
                    channel,
                    epoch,
                    from,
                    end,
                    after,
                };
                let job = tokio::task::spawn_blocking(move || {
                    reader
                        .load(key, || journal(path, channel, epoch, from, end, after))
                        .map(|page| {
                            page.map(|(target, commits)| authority::DifferenceTail {
                                target,
                                commits,
                                reservation: permit,
                            })
                        })
                });
                match timeout(Duration::from_millis(250), job).await {
                    Ok(Ok(Ok(rows))) => return Ok(rows),
                    Ok(Ok(Err(e))) => eprintln!("journal read waiting for projection group={group} range={from}..{end}: {e}"),
                    _ => eprintln!("journal reader unavailable group={group}"),
                }
            }
        }
        drop(route);
        self.reads
            .wait_projection(head_targets(&positions, |g| g == group))
            .await?;
        Ok(None)
    }
}

// At ingress only check sender and policy. Under ORDER, channel and claim
// locks the second check also covers the actual channel. A remote group
// can still contain the same sender's claim on a different channel. Check
// every lagging group, never just the currently routed channel owner.
use storage::journal::{check_read_prefix, pending_head, try_head, try_heads, HeadProbe, INLINE_HEAD_LIMIT};
use storage::suffix::{check_writes, journal, MovingTip, MAX_WRITE_CHECK, WRITE_CHECK_BYTES};

impl Window<'_> {
    pub async fn wait_message(
        &self,
        channel: u64,
        sender: u64,
    ) -> Result<(authority::SubmitRead, Option<(i64, i64)>)> {
        // Concurrent appends can advance the log between ReadIndex and
        // the final pin check. Refresh every group, route and policy floor
        // under the original six-second RPC deadline. No write is retried.
        let mut retries = 3;
        let until = tokio::time::Instant::now() + Duration::from_millis(250);
        let positions = loop {
            let positions = self.read_positions().await?;
            (self.reached)();
            ensure!(
                positions.len() == self.reads.persisted.len(),
                "incomplete write vector"
            );
            let mut ranges = vec![];
            let mut remaining = MAX_WRITE_CHECK;
            let mut safe = true;
            for (g, p) in positions.iter().enumerate() {
                let from = *self.reads.persisted[g].borrow();
                if from >= p.index {
                    continue;
                }
                if from < p.required || p.index - from > remaining {
                    safe = false;
                    break;
                }
                remaining -= p.index - from;
                ranges.push((g, from, p.index));
            }
            if safe && ranges.is_empty() {
                return Ok((authority::SubmitRead::Projected, None));
            }
            if safe {
                // A sender claim may be pending on any group. Unlike a
                // head lookup, require the full vector before skipping WAL.
                let projected = || positions.iter().map(|p| p.index).collect();
                let slot = self.journal_or_projection(projected).await;
                if let Ok(None) = slot {
                    return Ok((authority::SubmitRead::Projected, None));
                }
                if let Ok(Some(permit)) = slot {
                    let route = if channel != 0 && positions.len() > 1 {
                        Some(self.read_route(channel_partition(channel)).await?)
                    } else {
                        None
                    };
                    let (owner, epoch) = match &route {
                        Some(guard) => (**guard).context("missing write route")?,
                        None => (0, 0),
                    };
                    ensure!(owner < positions.len(), "invalid write owner");
                    // Clone only the lagging groups after admission succeeds.
                    // A worker may outlive its caller and must own the handles.
                    let ranges: Vec<_> = ranges
                        .into_iter()
                        .map(|(g, from, end)| {
                            (
                                g,
                                from,
                                end,
                                self.paths[g].clone(),
                                self.hot_pages[g].clone(),
                            )
                        })
                        .collect();
                    let check = tokio::task::spawn_blocking(move || -> Result<_> {
                        let _permit = permit;
                        let mut guards = Vec::with_capacity(ranges.len());
                        let mut groups = Vec::with_capacity(ranges.len());
                        for (g, from, end, path, pages) in &ranges {
                            guards.push(pages.reserve()?);
                            groups.push((path.as_path(), *from, *end, *g == owner));
                        }
                        check_writes(&groups, channel, epoch, sender, WRITE_CHECK_BYTES)
                    });
                    let checked = timeout(Duration::from_millis(250), check).await;
                    if let Ok(Ok(Err(e))) = &checked {
                        let busy = matches!(
                            e.downcast_ref::<tokio::sync::TryAcquireError>(),
                            Some(tokio::sync::TryAcquireError::NoPermits)
                        );
                        if (busy || e.is::<MovingTip>())
                            && retries > 0
                            && tokio::time::Instant::now() < until
                        {
                            if busy {
                                tokio::time::sleep(Duration::from_millis(2)).await;
                            }
                            retries -= 1;
                            continue;
                        }
                    }
                    if let Ok(Ok(Ok((receipts, prefix)))) = checked {
                        if channel == 0 {
                            return Ok((
                                authority::SubmitRead::CatchingUp {
                                    sender,
                                    receipts,
                                    indexes: positions.iter().map(|p| p.index).collect(),
                                },
                                None,
                            ));
                        }
                        return Ok((authority::SubmitRead::Tail(receipts), prefix));
                    }
                }
            }
            break positions;
        };
        self.reads
            .wait_projection(positions.into_iter().map(|p| p.index).collect())
            .await?;
        Ok((authority::SubmitRead::Projected, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernel::{batching::Call, metrics::Waits};
    use tokio::sync::{mpsc, watch, Semaphore};

    #[tokio::test]
    async fn queued_tail_preserves_other_groups_and_releases_cancelled_admission() -> Result<()> {
        let (calls, _queue) = mpsc::channel(2);
        let (a, first) = watch::channel(2);
        let (_b, second) = watch::channel(3);
        let window = Window {
            reads: Reads {
                calls: &calls,
                waits: &[Waits::default(), Waits::default()],
                persisted: &[first, second],
            },
            readers: &Arc::new(Semaphore::new(1)),
            paths: &[PathBuf::new(), PathBuf::new()],
            hot_pages: &[Arc::new(HotPages::new(2)), Arc::new(HotPages::new(2))],
            routes: &vec![],
            reached: || {},
        };
        let cache = &window.hot_pages[0];
        let mut held = (0..4).map(|_| cache.reserve()).collect::<Result<Vec<_>>>()?;
        let mut read = Box::pin(window.group_admission(0, || vec![6, 3]));
        assert!(futures::poll!(&mut read).is_pending());
        assert_eq!(window.readers.available_permits(), 1);
        let other = window.group_admission(1, || panic!("fast admission")).await?;
        assert!(other.is_some());
        drop(other);
        held.pop();
        let admitted = read.await?.unwrap();
        assert_eq!(cache.usage().0, 4);
        drop(admitted);
        drop(held);
        let global = window.readers.clone().acquire_owned().await?;
        let mut cancelled = Box::pin(window.group_admission(0, || vec![6, 3]));
        assert!(futures::poll!(&mut cancelled).is_pending());
        assert_eq!(cache.usage().0, 1);
        drop(cancelled);
        assert_eq!(cache.usage().0, 0);
        let mut projected = Box::pin(window.group_admission(0, || vec![6, 3]));
        assert!(futures::poll!(&mut projected).is_pending());
        a.send_replace(6);
        assert!(projected.await?.is_none());
        assert_eq!(cache.usage().0, 0);
        drop(global);
        assert_eq!(window.readers.available_permits(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn sender_claims_must_wait_for_every_lagging_group_under_contention() -> Result<()> {
        let (calls, mut queue) = mpsc::channel(2);
        let (a, first) = watch::channel(2);
        let (b, second) = watch::channel(3);
        let window = Window {
            reads: Reads {
                calls: &calls,
                waits: &[Waits::default(), Waits::default()],
                persisted: &[first, second],
            },
            readers: &Arc::new(Semaphore::new(0)),
            paths: &[PathBuf::new(), PathBuf::new()],
            hot_pages: &[Arc::new(HotPages::new(2)), Arc::new(HotPages::new(2))],
            routes: &vec![],
            reached: || {},
        };
        let mut read = Box::pin(window.wait_message(0, 12));
        assert!(futures::poll!(&mut read).is_pending());
        for _ in 0..2 {
            let (g, Call::Read(reply)) = queue.try_recv()? else {
                panic!("expected read")
            };
            reply.send(ReadPosition::new(6, 6, 2 + g as u64)).unwrap();
        }
        assert!(futures::poll!(&mut read).is_pending());
        b.send_replace(6);
        assert!(futures::poll!(&mut read).is_pending());
        a.send_replace(6);
        assert!(matches!(
            read.await?,
            (authority::SubmitRead::Projected, None)
        ));
        Ok(())
    }
}
