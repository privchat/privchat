//! Bounded journal reads. Pin applied locations and their WAL descriptor
//! under the index lock, then release the lock before payload I/O.
use super::*;

use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// The key identifies an immutable applied prefix, not just a channel.
// Never reuse an authorization decision: the RPC checks membership after
// each quorum read. Keep serialized rows so the storage charge is exact.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PageKey {
    channel: u64,
    epoch: i64,
    from: u64,
    end: u64,
    after: u64,
}
type Page = (u64, Vec<Value>);
// A reader can outlive eviction. Release the byte charge only after the
// last reference drops its payload, even across pressure and recovery.
struct CachedPage {
    data: Box<[u8]>,
    _charge: tokio::sync::OwnedSemaphorePermit,
}

#[derive(Default)]
struct Pages {
    bytes: usize,
    rows: std::collections::VecDeque<(PageKey, Arc<CachedPage>)>,
}
pub(super) struct HotPages {
    limit: usize,
    retained: Arc<tokio::sync::Semaphore>,
    pinned_bypasses: AtomicU64,
    constrained: AtomicBool,
    readers: tokio::sync::Semaphore,
    reader_limit: usize,
    inner: std::sync::Mutex<Pages>,
}
impl HotPages {
    pub(super) fn new(groups: usize) -> Self {
        Self::with_limit(groups, (16usize << 20) / groups)
    }
    fn with_limit(groups: usize, limit: usize) -> Self {
        let reader_limit = 8usize.div_ceil(groups).max(2);
        Self {
            limit,
            retained: Arc::new(tokio::sync::Semaphore::new(limit)),
            pinned_bypasses: AtomicU64::new(0),
            constrained: AtomicBool::new(false),
            readers: tokio::sync::Semaphore::new(reader_limit),
            reader_limit,
            inner: Default::default(),
        }
    }
    // Never block the consensus loop on a page decode or a reader lock.
    pub(super) fn set_pressure(&self, active: bool) {
        self.constrained.store(active, Ordering::Release);
        if active {
            if let Ok(mut pages) = self.inner.try_lock() {
                *pages = Pages::default();
            }
        }
    }
    pub(super) fn usage(&self) -> (usize, Option<usize>) {
        (
            self.reader_limit - self.readers.available_permits(),
            self.inner.try_lock().ok().map(|p| p.bytes),
        )
    }
    pub(super) fn retention(&self) -> (usize, usize, u64) {
        (
            self.limit - self.retained.available_permits(),
            self.limit,
            self.pinned_bypasses.load(Ordering::Relaxed),
        )
    }
    fn reserve(&self) -> Result<tokio::sync::SemaphorePermit<'_>> {
        let n = if self.constrained.load(Ordering::Acquire) {
            self.reader_limit
        } else {
            1
        };
        Ok(self.readers.try_acquire_many(n as u32)?)
    }
    fn load(
        &self,
        key: PageKey,
        read: impl FnOnce() -> Result<Option<Page>>,
    ) -> Result<Option<Page>> {
        let _read = self.reserve()?;
        if self.constrained.load(Ordering::Acquire) {
            return read();
        }
        let hit = self.inner.try_lock().ok().and_then(|cache| {
            cache
                .rows
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, data)| data.clone())
        });
        if let Some(cached) = hit {
            return Ok(Some(serde_json::from_slice(&cached.data)?));
        }
        let page = read()?;
        if let Some(ref p) = page {
            if self.constrained.load(Ordering::Acquire) {
                return Ok(page);
            }
            let data = serde_json::to_vec(p)?.into_boxed_slice();
            if data.len() <= self.limit {
                if let Ok(mut cache) = self.inner.try_lock() {
                    if self.constrained.load(Ordering::Acquire) {
                        *cache = Pages::default();
                        return Ok(page);
                    }
                    if !cache.rows.iter().any(|(k, _)| *k == key) {
                        while cache.bytes + data.len() > self.limit || cache.rows.len() >= 64 {
                            let Some((_, old)) = cache.rows.pop_front() else {
                                break;
                            };
                            cache.bytes -= old.data.len();
                        }
                        // Never wait on another reader or turn a successful WAL
                        // read into a retry just because cache admission failed.
                        let Ok(charge) = self
                            .retained
                            .clone()
                            .try_acquire_many_owned(data.len() as u32)
                        else {
                            self.pinned_bypasses.fetch_add(1, Ordering::Relaxed);
                            return Ok(page);
                        };
                        cache.bytes += data.len();
                        cache.rows.push_back((
                            key,
                            Arc::new(CachedPage {
                                data,
                                _charge: charge,
                            }),
                        ));
                    }
                }
            }
        }
        Ok(page)
    }
}

impl Client {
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

    // Only subscribe to projection progress when admission is contended.
    // Race the permit, never a blocking WAL read. Dropping the losing future
    // releases its waiter without leaving an unaccounted disk job behind.
    async fn journal_or_projection(
        &self,
        targets: impl FnOnce() -> Vec<u64>,
    ) -> Result<Option<tokio::sync::OwnedSemaphorePermit>> {
        if let Ok(permit) = self.readers.clone().try_acquire_owned() {
            return Ok(Some(permit));
        }
        // These speculative watches may lose to the permit. Keep them
        // out of the mandatory barrier's incomplete-wait counters.
        let indexes = targets();
        ensure!(
            indexes.len() == self.persisted.len(),
            "incomplete read vector"
        );
        let projected = async {
            for (mut progress, target) in self.persisted.iter().cloned().zip(indexes) {
                progress.wait_for(|n| *n >= target).await?;
            }
            Ok(None)
        };
        tokio::select! {
            biased;
            ready = projected => ready,
            permit = self.journal_slot() => permit.map(Some),
        }
    }

    pub(super) async fn batch_heads(&self, ids: &[u64]) -> Result<HashMap<u64, u64>> {
        let positions = self.read_positions().await?;
        let from: Vec<u64> = self.persisted.iter().map(|p| *p.borrow()).collect();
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
        self.wait_projection(self.batch_targets(ids, &positions))
            .await?;
        Ok(HashMap::new())
    }

    fn batch_targets(&self, ids: &[u64], positions: &[ReadPosition]) -> Vec<u64> {
        // Pin every requested route while computing the fallback. A route
        // change drains the old owner before publication. Never guess when
        // the partition is frozen or a migration owns its lock.
        let mut guards = BTreeMap::new();
        let mut targets = vec![false; positions.len()];
        let known = ids.len() <= 256
            && ids.iter().all(|&id| {
                if positions.len() == 1 {
                    targets[0] = true;
                    return true;
                }
                let partition = channel_partition(id);
                let guard = guards
                    .entry(partition)
                    .or_insert_with(|| self.routes[partition].try_read().ok());
                let Some((group, _)) = guard.as_deref().copied().flatten() else {
                    return false;
                };
                let Some(target) = targets.get_mut(group) else {
                    return false;
                };
                *target = true;
                true
            });
        drop(guards);
        Self::head_targets(positions, |g| !known || targets[g])
    }

    // A failed journal read changes where we obtain the requested PTS,
    // not which unrelated policy changes must be visible to PostgreSQL.
    fn head_targets(positions: &[ReadPosition], target: impl Fn(usize) -> bool) -> Vec<u64> {
        positions
            .iter()
            .enumerate()
            .map(|(g, p)| if target(g) { p.index } else { p.required })
            .collect()
    }

    async fn read_pending_heads(
        &self,
        ids: &[u64],
        positions: &[ReadPosition],
        from: &[u64],
    ) -> Result<HashMap<u64, u64>> {
        let projected = || self.batch_targets(ids, positions);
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
                    std::collections::btree_map::Entry::Vacant(e) => {
                        e.insert(self.routes[partition].try_read()?)
                    }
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
                let handle = disk::view(&path)?;
                let tx = handle.read().unwrap();
                check_read_prefix(&tx, start, end)?;
                for (channel, epoch) in channels {
                    ensure!(
                        std::time::Instant::now() < deadline,
                        "batch journal deadline"
                    );
                    if let Some((_, target)) = pending_range(&tx, channel, epoch, start, end)? {
                        result.insert(channel, target);
                    }
                }
            }
            Ok(result)
        });
        timeout(Duration::from_millis(250), job).await??
    }

    pub(super) async fn tail(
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
        let from = *self.persisted[group].borrow();
        let end = positions[group].index;
        let others_ready = self
            .persisted
            .iter()
            .zip(&positions)
            .enumerate()
            .all(|(i, (pos, view))| i == group || *pos.borrow() >= view.required);
        if others_ready && from >= end {
            return Ok(None);
        }
        if others_ready && from >= positions[group].required {
            let projected = || Self::head_targets(&positions, |g| g == group);
            let slot = self.journal_or_projection(projected).await;
            if let Ok(None) = slot {
                return Ok(None);
            }
            if let Ok(Some(permit)) = slot {
                let path = self.paths[group].clone();
                let cache = self.hot_pages[group].clone();
                let key = PageKey {
                    channel,
                    epoch,
                    from,
                    end,
                    after,
                };
                let job = tokio::task::spawn_blocking(move || {
                    cache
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
        self.wait_projection(Self::head_targets(&positions, |g| g == group))
            .await?;
        Ok(None)
    }
}

// At ingress only check sender and policy. Under ORDER, channel and claim
// locks the second check also covers the actual channel. A remote group
// can still contain the same sender's claim on a different channel. Check
// every lagging group, never just the currently routed channel owner.
const MAX_WRITE_CHECK: u64 = 64;
const WRITE_CHECK_BYTES: usize = 1 << 20;
// A moving applied tip invalidates a speculative suffix read. Never
// retry an application error or reuse receipts from a discarded read.
#[derive(Debug)]
struct MovingTip;

impl std::fmt::Display for MovingTip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("write prefix changed")
    }
}

impl std::error::Error for MovingTip {}

impl Client {
    pub(super) async fn wait_message(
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
            regional::submit_read_index_reached();
            ensure!(
                positions.len() == self.persisted.len(),
                "incomplete write vector"
            );
            let mut ranges = vec![];
            let mut remaining = MAX_WRITE_CHECK;
            let mut safe = true;
            for (g, p) in positions.iter().enumerate() {
                let from = *self.persisted[g].borrow();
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
                    let paths = self.paths.clone();
                    let pages = self.hot_pages.clone();
                    let check = tokio::task::spawn_blocking(move || -> Result<_> {
                        let mut prefix = None;
                        let mut receipts = Vec::new();
                        let _permit = permit;
                        let mut bytes = WRITE_CHECK_BYTES;
                        for (g, from, end) in ranges {
                            let _reader = pages.get(g).context("missing group")?.reserve()?;
                            let observed = independent_suffix(
                                paths.get(g).context("missing journal")?,
                                from,
                                end,
                                (channel, g == owner, epoch),
                                sender,
                                &mut bytes,
                                &mut receipts,
                            )?;
                            if observed.is_some() {
                                prefix = observed;
                            }
                        }
                        Ok((receipts, prefix))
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
        self.wait_projection(positions.into_iter().map(|p| p.index).collect())
            .await?;
        Ok((authority::SubmitRead::Projected, None))
    }
}

fn independent_suffix(
    path: &std::path::Path,
    from: u64,
    end: u64,
    (channel, owner, epoch): (u64, bool, i64),
    sender: u64,
    bytes: &mut usize,
    receipts: &mut Vec<authority::PendingReceipt>,
) -> Result<Option<(i64, i64)>> {
    let handle = disk::view(path)?;
    let tx = handle.read().unwrap();
    // A write checks the full suffix for conflicting claims, including
    // those from other channels. It must not accept a moving applied tip.
    ensure!(covered_position(&tx, from)? == end, MovingTip);
    ensure!(
        end > from && end - from <= MAX_WRITE_CHECK,
        "invalid write check range"
    );
    let mut records = Vec::with_capacity((end - from) as usize);
    for index in from + 1..=end {
        let record = tx.log.pin(index)?;
        *bytes = bytes
            .checked_sub(record.len())
            .context("write check exceeds byte budget")?;
        records.push((index, record));
    }
    drop(tx);
    let mut seen = from;
    let mut prefix: Option<(i64, i64)> = None;
    for (index, record) in records {
        let term = record.term();
        let raw = record.read()?;
        let entry = Entry::decode(raw.as_slice())?;
        seen += 1;
        ensure!(
            entry.index == seen
                && index == seen
                && entry.term == term
                && entry.get_entry_type() == EntryType::EntryNormal,
            "invalid write suffix"
        );
        if entry.data.is_empty() {
            ensure!(
                entry.context.is_empty() || entry.context.starts_with(super::CHECKPOINT),
                "unknown empty command"
            );
            continue;
        }
        let image: regional::Image = serde_json::from_slice(&entry.data)?;
        if matches!(image, regional::Image::Delivered(_)) {
            image.validate()?;
            continue;
        }
        let (other, author) = routes::message_scope(&image).context("global write dependency")?;
        if other == channel {
            let (_, ctx) = shard::Ticket::unpack(&entry.context)?;
            ensure!(
                owner && routes::epoch(ctx)? == epoch,
                "wrong owner or epoch for write suffix"
            );
            let (_, pts) = image.position().context("missing write position")?;
            ensure!(pts > 0, "invalid channel PTS");
            match &mut prefix {
                Some((_, last)) => {
                    ensure!(
                        last.checked_add(1) == Some(pts),
                        "non-contiguous channel suffix"
                    );
                    *last = pts;
                }
                None => prefix = Some((pts, pts)),
            }
        }
        if author == sender {
            let regional::Image::V1(event) = image else {
                bail!("missing message")
            };
            let r = event.registry.context("missing registry")?;
            let m = event.message.context("missing message")?;
            ensure!(
                r["decision"] == "accepted"
                    && r["channel_type"] == event.commit["channel_type"]
                    && r["local_message_id"] == m["local_message_id"]
                    && event.commit["server_timestamp"] == m["created_at"],
                "inconsistent pending receipt"
            );
            let receipt = authority::PendingReceipt {
                sender,
                channel: other,
                device: r["device_id"]
                    .as_str()
                    .context("missing device")?
                    .to_owned(),
                local: r["local_message_id"].as_i64().context("missing local ID")? as u64,
                id: r["server_msg_id"].as_i64().context("missing server ID")? as u64,
                pts: r["pts"].as_u64().context("missing PTS")?,
                kind: r["channel_type"]
                    .as_u64()
                    .context("missing channel type")?
                    .try_into()?,
                timestamp: event.commit["server_timestamp"]
                    .as_i64()
                    .context("missing timestamp")?,
            };
            ensure!(
                receipt.id != 0
                    && receipt.pts > 0
                    && !receipts
                        .iter()
                        .any(|v| v.device == receipt.device && v.local == receipt.local),
                "invalid or duplicate pending claim"
            );
            receipts.push(receipt);
        }
    }
    ensure!(seen == end, "missing write suffix");
    let tx = handle.read().unwrap();
    ensure!(covered_position(&tx, from)? == end, MovingTip);
    if channel != 0 && owner {
        let indexed = pending_range(&tx, channel, epoch, from, end)?;
        ensure!(
            indexed == prefix.map(|(a, b)| (a as u64, b as u64)),
            "write prefix index disagreement"
        );
    }
    Ok(prefix)
}

fn covered_position(tx: &disk::View, from: u64) -> Result<u64> {
    ensure!(
        tx.log.state.read_floor <= from,
        "authorization barrier not ready"
    );
    ensure!(from >= tx.log.floor(), "read prefix compacted");
    Ok(tx.log.state.applied)
}
fn check_read_prefix(tx: &disk::View, from: u64, end: u64) -> Result<()> {
    ensure!(
        from < end && end <= covered_position(tx, from)?,
        "application barrier not ready"
    );
    Ok(())
}
fn pending_range(
    tx: &disk::View,
    channel: u64,
    epoch: i64,
    from: u64,
    end: u64,
) -> Result<Option<(u64, u64)>> {
    let Some(ch) = tx.timeline.get(&channel) else {
        return Ok(None);
    };
    let (&last, &idx) = ch
        .positions
        .last_key_value()
        .context("missing channel head")?;
    ensure!(idx <= end, "unapplied timeline entry");
    if idx <= from {
        return Ok(None);
    }
    ensure!(ch.epoch == epoch, "journal route changed");
    let mut lo = *ch.positions.first_key_value().unwrap().0;
    let mut hi = last;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if *ch.positions.get(&mid).context("incomplete timeline")? > from {
            hi = mid
        } else {
            lo = mid + 1
        }
    }
    Ok(Some((lo, last)))
}

fn journal(
    path: PathBuf,
    channel: u64,
    epoch: i64,
    from: u64,
    end: u64,
    after: u64,
) -> Result<Option<(u64, Vec<Value>)>> {
    ensure!(from < end, "invalid journal window");
    let handle = disk::view(&path)?;
    let tx = handle.read().unwrap();
    check_read_prefix(&tx, from, end)?;
    let Some((first, target)) = pending_range(&tx, channel, epoch, from, end)? else {
        return Ok(None);
    };
    if after >= target {
        return Ok(Some((target, vec![])));
    }
    let start = first.max(after + 1);
    let mut bytes = 0;
    let mut records = Vec::new();
    for (&pts, &idx) in tx.timeline[&channel]
        .positions
        .range(start..=target)
        .take(32)
    {
        let record = tx.log.pin(idx)?;
        bytes += record.len();
        if bytes > FRAME_LIMIT {
            break;
        }
        records.push((pts, idx, record));
    }
    drop(tx);
    let mut previous = from;
    let mut result = Vec::new();
    for (pts, idx, record) in records {
        let data = record.read()?;
        ensure!(
            pts == start + result.len() as u64 && idx > previous && idx <= end,
            "invalid timeline order"
        );
        let entry = Entry::decode(data.as_slice())?;
        ensure!(
            entry.index == idx && entry.get_entry_type() == EntryType::EntryNormal,
            "invalid timeline entry"
        );
        let (_, ctx) = shard::Ticket::unpack(&entry.context)?;
        ensure!(routes::epoch(ctx)? == epoch, "journal route changed");
        let image: regional::Image = serde_json::from_slice(&entry.data)?;
        image.validate()?;
        ensure!(
            image.position() == Some((channel.try_into()?, pts.try_into()?)),
            "timeline index mismatch"
        );
        let regional::Image::V1(event) = image else {
            bail!("unknown event")
        };
        ensure!(
            event.message.is_some() && event.revoke.is_none() && event.rename.is_none(),
            "non-message change pending"
        );
        result.push(event.commit);
        previous = idx;
    }
    ensure!(!result.is_empty(), "missing journal page");
    Ok(Some((target, result)))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;
    pub(in crate::region) fn entry(index: u64, pts: i64) -> Entry {
        let image = regional::Image::V1(Box::new(privchat_internal::timeline::Event {
            commit: json!({"id":index,"channel_id":7,"pts":pts,"sender_id":1,"created_at":1,"server_msg_id":index,"canonical_event":"x"}),
            message: Some(json!({"channel_id":7,"pts":pts,"sender_id":1,"message_id":index})),
            registry: None,
            dedup: None,
            outbox: json!({"event_id":index,"sender_id":1,"channel_id":7,"pts":pts,"event_kind":1}),
            recipients: vec![2],
            files: vec![],
            revoke: None,
            rename: None,
        }));
        Entry {
            index,
            term: 1,
            data: serde_json::to_vec(&image).unwrap(),
            ..Default::default()
        }
    }
    fn registered_second_entry() -> Result<Entry> {
        let mut e = entry(2, 2);
        let mut image: regional::Image = serde_json::from_slice(&e.data)?;
        let regional::Image::V1(event) = &mut image else {
            unreachable!()
        };
        event.commit["local_message_id"] = json!(9);
        event.commit["server_timestamp"] = json!(1234);
        event.commit["channel_type"] = json!(1);
        event.message.as_mut().unwrap()["created_at"] = json!(1234);
        event.message.as_mut().unwrap()["local_message_id"] = json!(9);
        event.registry = Some(
            json!({"sender_id":1,"channel_id":7,"device_id":"test","channel_type":1,"decision":"accepted","server_msg_id":2,"pts":2,"local_message_id":9}),
        );
        e.data = serde_json::to_vec(&image)?;
        Ok(e)
    }

    #[tokio::test]
    async fn write_suffix_checks_every_group_and_never_reuses_a_policy_read() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("raft.wal");
        let mut disk = Disk::open(&path, "g/1", vec![1, 2, 3])?;
        let e = registered_second_entry()?;
        let batch = [entry(1, 1), e];
        disk.save(
            &batch,
            Some(HardState {
                term: 1,
                commit: 2,
                ..Default::default()
            }),
            &batch,
            &BTreeMap::new(),
        )?;
        let check = |ch, user, n| {
            independent_suffix(
                &path,
                1,
                2,
                (ch, true, 0),
                user,
                &mut { n },
                &mut Vec::new(),
            )
        };
        check(8, 2, WRITE_CHECK_BYTES)?;
        assert_eq!(check(7, 2, WRITE_CHECK_BYTES)?, Some((2, 2)));
        for target in [(7, false, 0), (7, true, 1)] {
            assert!(independent_suffix(
                &path,
                1,
                2,
                target,
                1,
                &mut { WRITE_CHECK_BYTES },
                &mut Vec::new()
            )
            .is_err());
        }
        assert_eq!(check(8, 1, WRITE_CHECK_BYTES)?, None);
        assert!(check(8, 2, 1).is_err());
        let (calls, mut queue) = mpsc::channel(8);
        let (_a, first) = watch::channel(2);
        let (b, second) = watch::channel(1);
        let client = Client {
            leaders: Default::default(),
            waits: (0..2).map(|_| metrics::Waits::default()).collect(),
            paths: vec![PathBuf::new(), path.clone()],
            hot_pages: (0..2).map(|_| Arc::new(HotPages::new(2))).collect(),
            readers: byte_budget(),
            routes: (0..4096)
                .map(|_| tokio::sync::RwLock::new(Some((1, 0))))
                .collect(),
            budget: pressure::Admission::new(2),
            calls,
            persisted: vec![first, second],
        };
        for (channel, sender, blocked) in [
            (0, 2, false),
            (8, 2, false),
            (7, 2, false),
            (7, 1, false),
            (7, 3, true),
            (8, 1, false),
            (0, 1, false),
        ] {
            b.send_replace(1);
            let read = async {
                if channel == 0 {
                    match client.submit_ingress(Some(sender)).await? {
                        authority::SubmitRead::CatchingUp {
                            sender: user,
                            indexes,
                            receipts,
                        } => {
                            if sender == 1 {
                                assert_eq!(receipts.len(), 1);
                                let r = &receipts[0];
                                assert_eq!(
                                    (r.sender, r.local, r.channel, r.id, r.pts, r.timestamp),
                                    (1, 9, 7, 2, 2, 1234)
                                );
                            } else {
                                assert!(receipts.is_empty());
                            }
                            assert_eq!(user, sender);
                            assert_eq!(indexes, [2, 2]);
                            let generation = client.submit_generation().unwrap();
                            assert!(!client.reuse_caught_up(generation, 8, user, &indexes));
                            b.send_replace(2);
                            assert!(!client.reuse_caught_up(generation, 8, user, &[2]));
                            assert!(!client.reuse_caught_up(generation, 8, user, &[3, 2]));
                            assert!(client.reuse_caught_up(generation, 8, user, &indexes));
                            for keys in [Some((8, 1)), Some((7, user)), None] {
                                let start = client.submit_generation().unwrap();
                                client.budget.generation.update(keys, true);
                                assert!(!client.reuse_caught_up(start, 8, user, &indexes));
                                client.budget.generation.update(keys, false);
                                assert!(!client.reuse_caught_up(start, 8, user, &indexes));
                            }
                        }
                        _ => panic!("unexpected ingress view"),
                    }
                } else {
                    let result = client
                        .message_barrier(channel, sender, "test", if channel == 8 { 9 } else { 10 })
                        .await;
                    if channel == 8 && sender == 1 {
                        assert!(result.is_err(), "same namespace claimed on another channel");
                    } else {
                        assert_eq!(result?, (channel == 7 && !blocked).then_some((2, 2)));
                    }
                }
                Ok::<_, anyhow::Error>(())
            };
            tokio::pin!(read);
            let answer = async {
                for _ in 0..2 {
                    let (_, Call::Read(reply)) = queue.recv().await.unwrap() else {
                        panic!()
                    };
                    assert!(reply
                        .send(ReadPosition::new(2, 2, if blocked { 2 } else { 0 }))
                        .is_ok());
                }
            };
            tokio::select! { _=&mut read => panic!("quorum not reached"), _=answer=>() }
            if blocked {
                assert!(timeout(Duration::from_millis(40), &mut read).await.is_err());
                b.send_replace(2);
            }
            timeout(Duration::from_secs(1), &mut read).await??;
        }

        // The first ReadIndex covers only entry 2 while disk has already
        // applied entry 3. The second read must refresh both groups, even
        // though only one group raced. No PostgreSQL progress is needed.
        b.send_replace(1);
        let next = [Entry {
            index: 3,
            term: 1,
            ..Default::default()
        }];
        disk.save(
            &next,
            Some(HardState {
                term: 1,
                commit: 3,
                ..Default::default()
            }),
            &next,
            &BTreeMap::new(),
        )?;
        let answer = async {
            for end in [2, 3] {
                let mut seen = [false; 2];
                for _ in 0..2 {
                    let (group, Call::Read(reply)) = queue.recv().await.unwrap() else {
                        panic!("expected fresh read barrier")
                    };
                    assert!(!seen[group]);
                    seen[group] = true;
                    let index = if group == 1 { end } else { 2 };
                    assert!(reply.send(ReadPosition::new(index, index, 0)).is_ok());
                }
            }
        };
        let (result, ()) = timeout(Duration::from_secs(2), async {
            tokio::join!(client.submit_ingress(Some(2)), answer)
        })
        .await?;
        let authority::SubmitRead::CatchingUp {
            indexes, receipts, ..
        } = result?
        else {
            panic!("expected a fresh suffix")
        };
        assert_eq!(indexes, [2, 3]);
        assert!(receipts.is_empty());
        assert_eq!(*b.borrow(), 1);
        drop(disk);

        assert!(check(8, 2, WRITE_CHECK_BYTES).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn unrelated_lag_requires_applied_permission_prefix_and_full_write_barrier() -> Result<()>
    {
        let (calls, mut queue) = mpsc::channel(8);
        let (_first, first) = watch::channel(9);
        let (second_tx, second) = watch::channel(7);
        let client = Client {
            leaders: Default::default(),
            waits: (0..2).map(|_| metrics::Waits::default()).collect(),
            paths: vec![],
            readers: byte_budget(),
            hot_pages: vec![],
            routes: (0..=channel_partition(7))
                .map(|_| tokio::sync::RwLock::new(Some((0, 0))))
                .collect(),
            budget: pressure::Admission::new(2),
            calls,
            persisted: vec![first, second],
        };
        for (applied, floor, full_barrier, blocked) in [
            (12, 7, false, false),
            (12, 8, false, true),
            (11, 7, false, true),
            (13, 13, false, true),
            (12, 7, true, true),
        ] {
            second_tx.send_replace(7);
            let read = async {
                if full_barrier {
                    client.barrier().await?;
                } else {
                    assert!(client.tail(7, 0).await?.is_none());
                }
                Ok::<_, anyhow::Error>(())
            };
            tokio::pin!(read);
            assert!(futures::poll!(&mut read).is_pending());
            for expected in 0..2 {
                let (group, Call::Read(reply)) = queue.try_recv()? else {
                    panic!("missing quorum request");
                };
                assert_eq!(group, expected);
                reply
                    .send(if group == 0 {
                        ReadPosition::new(9, 9, 9)
                    } else {
                        ReadPosition::new(12, applied, floor)
                    })
                    .unwrap();
            }
            match futures::poll!(&mut read) {
                std::task::Poll::Ready(result) => {
                    assert!(!blocked);
                    result?;
                }
                std::task::Poll::Pending => {
                    assert!(blocked);
                    second_tx.send_replace(12);
                    timeout(Duration::from_secs(1), read).await??;
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn exhausted_readers_wait_for_target_and_policy_but_not_unrelated_messages() -> Result<()>
    {
        let (calls, mut queue) = mpsc::channel(8);
        let (a, first) = watch::channel(8);
        let (b, second) = watch::channel(7);
        let client = Client {
            leaders: Default::default(),
            waits: (0..2).map(|_| metrics::Waits::default()).collect(),
            paths: vec![],
            readers: Arc::new(tokio::sync::Semaphore::new(0)),
            hot_pages: vec![],
            routes: (0..4096)
                .map(|_| tokio::sync::RwLock::new(Some((0, 0))))
                .collect(),
            budget: pressure::Admission::new(2),
            calls,
            persisted: vec![first, second],
        };
        *client.routes[channel_partition(8)].write().await = Some((1, 0));
        *client.routes[channel_partition(9)].write().await = None;
        let _moving = client.routes[channel_partition(10)].write().await;
        for (ids, applied, floor, required) in [
            (vec![], 12, 7, 7),
            (vec![], 12, 8, 8),
            (vec![], 11, 7, 12),
            (vec![7, 7], 12, 7, 7),
            (vec![7], 12, 8, 8),
            (vec![7], 11, 7, 12),
            (vec![7, 8], 12, 7, 12),
            (vec![7, 9], 12, 7, 12),
            (vec![7, 10], 12, 7, 12),
            (vec![7; 257], 12, 7, 12),
        ] {
            a.send_replace(8);
            b.send_replace(7);
            let read = async {
                if ids.is_empty() {
                    assert!(client.tail(7, u64::MAX).await?.is_none());
                } else {
                    assert!(client.batch_heads(&ids).await?.is_empty());
                }
                Ok::<_, anyhow::Error>(())
            };
            tokio::pin!(read);
            assert!(futures::poll!(&mut read).is_pending());
            for pos in [
                ReadPosition::new(9, 9, 0),
                ReadPosition::new(12, applied, floor),
            ] {
                let (_, Call::Read(reply)) = queue.try_recv()? else {
                    panic!("missing quorum read")
                };
                reply.send(pos).unwrap();
            }
            assert!(futures::poll!(&mut read).is_pending());
            a.send_replace(9);
            if required == 7 {
                // Neither a timer tick nor a free reader is needed once the
                // target catches up. Group 1 still has unprojected messages.
                let std::task::Poll::Ready(result) = futures::poll!(&mut read) else {
                    panic!("projected read still waiting for admission");
                };
                result?;
                continue;
            }
            if required > 7 {
                b.send_replace(required - 1);
                assert!(futures::poll!(&mut read).is_pending());
                b.send_replace(required);
            }
            timeout(Duration::from_secs(1), read).await??;
        }
        // Write admission must still wait for claims on the other group.
        for channel in [0, 7] {
            a.send_replace(8);
            b.send_replace(7);
            let write = client.wait_message(channel, 33);
            tokio::pin!(write);
            assert!(futures::poll!(&mut write).is_pending());
            for index in [9, 12] {
                let (_, Call::Read(reply)) = queue.try_recv()? else {
                    panic!("missing write quorum read")
                };
                reply.send(ReadPosition::new(index, index, 0)).unwrap();
            }
            assert!(futures::poll!(&mut write).is_pending());
            a.send_replace(9);
            b.send_replace(11);
            assert!(futures::poll!(&mut write).is_pending());
            b.send_replace(12);
            let std::task::Poll::Ready(result) = futures::poll!(&mut write) else {
                panic!("projected write still waiting for admission");
            };
            assert!(matches!(result?, (authority::SubmitRead::Projected, None)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn batch_heads_reuse_one_view_and_require_consistent_journal_indexes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("raft.wal");
        let mut disk = Disk::open(&path, "g/1", vec![1, 2, 3])?;
        let entries = [entry(1, 99), entry(2, 100)];
        disk.save(
            &entries,
            Some(HardState {
                term: 1,
                commit: 2,
                ..Default::default()
            }),
            &entries,
            &BTreeMap::new(),
        )?;
        let (calls, mut queue) = mpsc::channel(4);
        let (progress, rx) = watch::channel(1);
        let client = Client {
            leaders: Default::default(),
            waits: vec![metrics::Waits::default()],
            paths: vec![path.clone()],
            readers: Arc::new(tokio::sync::Semaphore::new(1)),
            hot_pages: vec![Arc::new(HotPages::new(1))],
            routes: vec![],
            budget: pressure::Admission::new(1),
            calls,
            persisted: vec![rx],
        };
        let position = ReadPosition::new(2, 2, 0);
        for ids in [&[7, 8, 7][..], &[7][..]] {
            let drive = async {
                let Some((0, Call::Read(reply))) = queue.recv().await else {
                    panic!("expected read")
                };
                reply.send(position).unwrap();
            };
            let (result, ()) = timeout(Duration::from_secs(2), async {
                tokio::join!(client.batch_heads(ids), drive)
            })
            .await?;
            let pending = result?;
            assert_eq!(pending, HashMap::from([(7, 100)]));
            assert!(queue.try_recv().is_err());
            assert_eq!(client.readers.available_permits(), 1);
        }
        // A cancelled waiter must not consume the next returned slot.
        let held_reader = client.readers.clone().try_acquire_owned()?;
        {
            let cancelled = client.journal_or_projection(|| vec![2]);
            tokio::pin!(cancelled);
            assert!(futures::poll!(&mut cancelled).is_pending());
        }
        drop(held_reader);
        assert_eq!(client.readers.available_permits(), 1);

        // If a slot opens first, read the suffix without waiting for PG.
        let held_reader = client.readers.clone().try_acquire_owned()?;
        let positions = [position];
        let waiting = client.read_pending_heads(&[7], &positions, &[1]);
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        drop(held_reader);
        assert_eq!(timeout(Duration::from_secs(1), waiting).await??[&7], 100);
        assert_eq!(client.readers.available_permits(), 1);
        let cache = &client.hot_pages[0];
        cache.set_pressure(true);
        let held = cache.reserve()?;
        assert!(client
            .read_pending_heads(&[7], &[position], &[1])
            .await
            .is_err());
        assert_eq!(client.readers.available_permits(), 1);
        drop(held);
        assert_eq!(
            client.read_pending_heads(&[7], &[position], &[1]).await?[&7],
            100
        );
        assert_eq!(cache.usage().0, 0);
        cache.set_pressure(false);
        let handle = disk::view(&path)?;
        handle
            .write()
            .unwrap()
            .timeline
            .get_mut(&7)
            .unwrap()
            .positions
            .insert(101, 3);
        assert!(client
            .read_pending_heads(&[8, 7], &[position], &[1])
            .await
            .is_err());
        handle
            .write()
            .unwrap()
            .timeline
            .get_mut(&7)
            .unwrap()
            .positions
            .remove(&101);
        handle.write().unwrap().log.state.read_floor = 2;
        assert!(client
            .read_pending_heads(&[7], &[position], &[1])
            .await
            .is_err());
        // No stale or partial fallback, even when the apparent remaining
        // suffix is only one entry and most requested IDs are absent.
        let read = client.batch_heads(&[8, 7]);
        tokio::pin!(read);
        assert!(futures::poll!(&mut read).is_pending());
        let (0, Call::Read(reply)) = queue.try_recv()? else {
            panic!("expected read")
        };
        reply.send(ReadPosition::new(2, 2, 2)).unwrap();
        assert!(futures::poll!(&mut read).is_pending());
        progress.send_replace(2);
        assert!(timeout(Duration::from_secs(1), read).await??.is_empty());
        Ok(())
    }

    #[test]
    fn pinned_page_survives_checkpoint_and_write_rechecks_tip() -> Result<()> {
        use std::cell::RefCell;
        use std::rc::Rc;
        let root = tempfile::tempdir()?;
        let mut cfg = super::super::tests::fixture();
        cfg.dir = root.path().into();
        cfg.archive_dir = Some(cfg.dir.join("archive"));
        std::fs::create_dir(cfg.archive_dir.as_ref().unwrap())?;
        let path = cfg.path();
        let disk = Rc::new(RefCell::new(Disk::open(
            &path,
            &format!("{}/1", cfg.identity()),
            cfg.bootstrap(),
        )?));
        let save = |disk: &mut Disk, entries: &[Entry]| {
            disk.save(
                entries,
                Some(HardState {
                    term: 1,
                    vote: 1,
                    commit: entries.last().unwrap().index,
                }),
                entries,
                &BTreeMap::new(),
            )
        };
        save(
            &mut disk.borrow_mut(),
            &[entry(1, 1), registered_second_entry()?],
        )?;
        let checkpoint = Entry {
            index: 3,
            term: 1,
            context: archive::publish(cfg, 0, 1)?.1,
            ..Default::default()
        };
        let before_read = |next: Entry| {
            let disk = disk.clone();
            let view = disk::view(&path).unwrap();
            wal::BEFORE_PINNED_READ.with(|hook| {
                hook.set(Some(Box::new(move || {
                    // Fail immediately instead of deadlocking if a reader still owns the lock.
                    drop(
                        view.try_write()
                            .expect("WAL payload read holds the index lock"),
                    );
                    save(&mut disk.borrow_mut(), &[next]).unwrap();
                })))
            });
        };
        before_read(checkpoint);
        let (head, rows) = journal(path.clone(), 7, 0, 0, 2, 0)?.unwrap();
        assert_eq!(disk.borrow().floor(), 1);
        assert_eq!((head, rows.len()), (2, 2));
        assert_eq!(rows[0]["pts"], 1);
        assert_eq!(rows[1]["pts"], 2);
        assert!(journal(path.clone(), 7, 0, 0, 2, 0).is_err());
        before_read(entry(4, 3));
        let error = independent_suffix(
            &path,
            1,
            3,
            (7, true, 0),
            2,
            &mut { WRITE_CHECK_BYTES },
            &mut vec![],
        )
        .unwrap_err();
        assert!(error.is::<MovingTip>());
        assert!(
            error.to_string().contains("write prefix changed"),
            "{error}"
        );
        assert_eq!(disk.borrow().applied, 4);
        Ok(())
    }

    #[test]
    fn journal_requires_complete_applied_matching_index() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("raft.wal");
        let mut disk = Disk::open(&path, "g/1", vec![1, 2, 3])?;
        let entries = [entry(1, 100), entry(2, 101)];
        disk.save(
            &entries,
            Some(HardState {
                term: 1,
                vote: 1,
                commit: 2,
            }),
            &entries,
            &BTreeMap::new(),
        )?;
        let read = || journal(path.clone(), 7, 0, 0, 2, 0);
        assert_eq!(read()?.unwrap().1.len(), 2);
        disk::view(&path)?
            .write()
            .unwrap()
            .timeline
            .get_mut(&7)
            .unwrap()
            .positions
            .insert(100, 2);
        assert!(read().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn receipt_does_not_hide_unprojected_message_or_clear_policy_fence() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("raft.wal");
        let open = || Disk::open(&path, "g/1", vec![1, 2, 3]);
        let mut disk = open()?;
        let receipt = |index, message| -> Result<Entry> {
            Ok(Entry {
                index,
                term: 1,
                data: serde_json::to_vec(&regional::Image::Delivered(
                    privchat_internal::timeline::MessageDeliveryReceiptRecord {
                        server_message_id: message,
                        channel_id: 7,
                        sender_id: 1,
                        recipient_user_id: 2,
                        ack_session_id: 10,
                        delivered_at: 11,
                    },
                ))?,
                ..Default::default()
            })
        };
        let batch = [entry(1, 1), entry(2, 2), receipt(3, 1)?];
        disk.save(
            &batch,
            Some(HardState {
                term: 1,
                commit: 3,
                ..Default::default()
            }),
            &batch,
            &BTreeMap::new(),
        )?;
        drop(disk);
        let mut disk = open()?;
        assert_eq!(disk.read_floor, 0);
        let (target, page) = journal(path.clone(), 7, 0, 1, 3, 1)?.unwrap();
        assert_eq!((target, page.len()), (2, 1));
        // ReadIndex=2, but a first-delivery receipt applied at 3 before
        // the read transaction began. PostgreSQL is still blocked at 1.
        let (target, page) = journal(path.clone(), 7, 0, 1, 2, 1)?.unwrap();
        assert_eq!((target, page.len()), (2, 1));
        assert_eq!(page[0]["pts"], 2);
        assert!(independent_suffix(
            &path,
            1,
            2,
            (7, true, 0),
            2,
            &mut { WRITE_CHECK_BYTES },
            &mut vec![]
        )
        .is_err());

        let (calls, mut queue) = mpsc::channel(4);
        let (progress, rx) = watch::channel(1);
        let client = Client {
            leaders: Default::default(),
            waits: vec![metrics::Waits::default()],
            paths: vec![path.clone()],
            readers: Arc::new(tokio::sync::Semaphore::new(1)),
            hot_pages: vec![Arc::new(HotPages::new(1))],
            routes: (0..=channel_partition(7))
                .map(|_| tokio::sync::RwLock::new(None))
                .collect(),
            budget: pressure::Admission::new(1),
            calls,
            persisted: vec![rx],
        };
        let pos = ReadPosition::new(2, 2, 0);
        assert_eq!(
            client.read_pending_heads(&[7, 8], &[pos], &[1]).await?,
            HashMap::from([(7, 2)])
        );
        for after in [1, u64::MAX] {
            let read = client.tail(7, after);
            tokio::pin!(read);
            assert!(futures::poll!(&mut read).is_pending());
            let (0, Call::Read(tx)) = queue.try_recv()? else {
                panic!("missing quorum read")
            };
            tx.send(pos).unwrap();
            let tail = timeout(Duration::from_secs(1), read).await??.unwrap();
            assert_eq!(tail.target, 2);
            assert_eq!(tail.commits.len(), usize::from(after == 1));
        }
        // Even a matching hot page cannot stand in for a locally
        // unapplied quorum prefix at the time the read was issued.
        let read = client.tail(7, 1);
        tokio::pin!(read);
        assert!(futures::poll!(&mut read).is_pending());
        let (0, Call::Read(tx)) = queue.try_recv()? else {
            panic!("missing quorum read")
        };
        tx.send(ReadPosition::new(2, 1, 0)).unwrap();
        assert!(timeout(Duration::from_millis(40), &mut read).await.is_err());
        progress.send_replace(2);
        assert!(timeout(Duration::from_secs(1), read).await??.is_none());
        let policy = Entry {
            index: 4,
            term: 1,
            data: serde_json::to_vec(&regional::Image::Mute {
                channel: 7,
                user: 2,
                until: Some(100),
                ts: 1,
            })?,
            ..Default::default()
        };
        let batch = [policy, receipt(5, 2)?, entry(6, 3)];
        disk.save(
            &batch,
            Some(HardState {
                term: 1,
                commit: 6,
                ..Default::default()
            }),
            &batch,
            &BTreeMap::new(),
        )?;
        drop(disk);
        assert_eq!(open()?.read_floor, 4);
        assert!(journal(path.clone(), 7, 0, 1, 2, 1).is_err());
        assert!(journal(path, 7, 0, 3, 6, 2).is_err());
        Ok(())
    }

    #[test]
    fn indexed_pages_reopen_and_fence_unprojected_policy() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("raft.wal");
        let open = || Disk::open(&path, "g/1", vec![1, 2, 3]);
        let mut disk = open()?;
        let entries: Vec<_> = (1..=1040).map(|idx| entry(idx, idx as i64 + 100)).collect();
        let write = |d: &mut Disk, batch: &[Entry]| {
            d.save(
                batch,
                Some(HardState {
                    term: 1,
                    commit: batch.last().unwrap().index,
                    ..Default::default()
                }),
                batch,
                &BTreeMap::new(),
            )
        };
        write(&mut disk, &entries)?;
        drop(disk);
        let mut disk = open()?;
        let mut after = 100;
        let mut pages = 0;
        loop {
            let (target, page) = journal(path.clone(), 7, 0, 0, 1040, after)?.unwrap();
            assert_eq!(target, 1140);
            if page.is_empty() {
                break;
            }
            assert!(page.len() <= 32);
            for row in page {
                after += 1;
                assert_eq!(row["pts"], after);
            }
            pages += 1;
        }
        assert_eq!((after, pages), (1140, 33));
        let policy = Entry {
            index: 1041,
            term: 1,
            data: serde_json::to_vec(&regional::Image::Mute {
                channel: 7,
                user: 2,
                until: Some(100),
                ts: 1,
            })?,
            ..Default::default()
        };
        write(&mut disk, &[policy, entry(1042, 1141)])?;
        drop(disk);
        let reopened = open()?;
        assert_eq!(reopened.read_floor, 1041);
        assert!(journal(path.clone(), 7, 0, 1040, 1042, 1140).is_err());
        let (target, page) = journal(path.clone(), 7, 0, 1041, 1042, 1140)?.unwrap();
        assert_eq!((target, page.len()), (1141, 1));
        Ok(())
    }

    #[test]
    fn rebuild_lost_timeline_excludes_unapplied_entries_and_rejects_bad_history() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("raft.wal");
        let open = || Disk::open(&path, "g/1", vec![1, 2, 3]);
        let entries = [entry(1, 21), entry(2, 22), entry(3, 23)];
        let mut disk = open()?;
        disk.save(
            &entries,
            Some(HardState {
                term: 1,
                commit: 2,
                ..Default::default()
            }),
            &entries[..2],
            &BTreeMap::new(),
        )?;
        drop(disk);
        let recovered = open()?;
        let (pts, page) = journal(path.clone(), 7, 0, 0, 2, 0)?.unwrap();
        assert_eq!((pts, page.len()), (22, 2));
        drop(recovered);
        let mut raw = std::fs::read(&path)?;
        *raw.last_mut().unwrap() ^= 1;
        std::fs::write(&path, raw)?;
        assert!(open().is_err());
        Ok(())
    }

    #[test]
    fn pressure_evicts_cache_and_limits_only_the_affected_group() -> Result<()> {
        let cache = HotPages::new(2);
        let other = HotPages::new(2);
        let key = PageKey {
            channel: 7,
            epoch: 1,
            from: 1,
            end: 5,
            after: 1,
        };
        let read = || Ok(Some((5, vec![json!({"pts":2})])));
        cache.load(key, read)?;
        assert!(cache.usage().1.unwrap() > 0);
        let held = cache.reserve()?;
        cache.set_pressure(true);
        assert_eq!(cache.usage().1, Some(0));
        assert!(cache.reserve().is_err());
        assert!(other.load(key, read)?.is_some());
        drop(held);
        assert!(cache.load(key, read)?.is_some());
        assert_eq!(cache.usage().1, Some(0));
        let scan = cache.reserve()?;
        assert!(cache.reserve().is_err());
        drop(scan);
        cache.set_pressure(false);
        cache.load(key, read)?;
        assert!(cache
            .load(key, || panic!("expected restored cache"))?
            .is_some());
        Ok(())
    }
    #[test]
    fn hot_journal_eviction_survives_checkpoint_and_index_rebuild() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut cfg = super::super::tests::fixture();
        cfg.dir = root.path().into();
        let dir = cfg.dir.join("archive");
        std::fs::create_dir(&dir)?;
        cfg.archive_dir = Some(dir);
        let path = cfg.path();
        let open = || Disk::open(&path, &format!("{}/1", cfg.identity()), cfg.bootstrap());
        let mut disk = open()?;
        let cache = HotPages::new(8);
        let mut batch = Vec::new();
        for i in 1..=96 {
            let mut e = entry(i, i as i64);
            let regional::Image::V1(mut event) = serde_json::from_slice(&e.data)? else {
                unreachable!()
            };
            event.commit["content"] = json!("x".repeat(48 * 1024));
            e.data = serde_json::to_vec(&regional::Image::V1(event))?;
            batch.push(e);
        }
        let save = |disk: &mut Disk, entries: &[Entry]| {
            disk.save(
                entries,
                Some(HardState {
                    term: 1,
                    vote: 1,
                    commit: entries.last().unwrap().index,
                }),
                entries,
                &BTreeMap::new(),
            )
        };
        save(&mut disk, &batch)?;
        drop(batch);
        let read = |from, end, after| {
            let key = PageKey {
                channel: 7,
                epoch: 0,
                from,
                end,
                after,
            };
            cache.load(key, || journal(path.clone(), 7, 0, from, end, after))
        };
        let mut ids = Vec::new();
        for after in [0, 32, 64] {
            let (target, rows) = read(0, 96, after)?.unwrap();
            assert_eq!((target, rows.len()), (96, 32));
            let used = cache.usage().1.unwrap();
            assert!(used > cache.limit / 2 && used <= cache.limit);
            assert_eq!(cache.inner.lock().unwrap().rows.len(), 1);
            for row in rows {
                ids.push(row["server_msg_id"].as_u64().unwrap());
            }
        }
        assert_eq!(ids, (1..=96).collect::<Vec<_>>());
        // The first page has been evicted. A missing index must cause an
        // error, not a full scan or a false empty result.
        drop(disk);

        assert!(read(0, 96, 0).is_err());
        let mut disk = open()?;
        assert_eq!(read(0, 96, 0)?.unwrap().1[0]["pts"], 1);
        assert!(disk.can_archive(48)?);
        let checkpoint = Entry {
            index: 97,
            term: 1,
            context: archive::publish(cfg.clone(), 0, 48)?.1,
            ..Default::default()
        };
        save(&mut disk, &[checkpoint])?;
        assert_eq!(disk.floor(), 48);
        // The old page is still hot. With a new read view the persisted
        // prefix must never reappear in the journal suffix.
        let (target, page) = read(48, 97, 0)?.unwrap();
        assert_eq!(target, 96);
        assert_eq!(page[0]["pts"], 49);
        let mut cursor = 48;
        for row in page {
            cursor += 1;
            assert_eq!(row["pts"], cursor);
        }
        cache.set_pressure(true);
        assert_eq!(cache.usage(), (0, Some(0)));
        for row in read(48, 97, cursor)?.unwrap().1 {
            cursor += 1;
            assert_eq!(row["pts"], cursor);
        }
        assert_eq!(cursor, 96);
        assert!(read(48, 97, cursor)?.unwrap().1.is_empty());
        assert_eq!(cache.usage(), (0, Some(0)));
        drop(disk);

        assert!(read(48, 97, 48).is_err());
        let recovered = open()?;
        assert_eq!(recovered.floor(), 48);
        let (head, first) = read(48, 97, 48)?.unwrap();
        assert_eq!((head, first[0]["pts"].as_u64()), (96, Some(49)));
        Ok(())
    }

    #[test]
    fn evicted_page_stays_charged_until_last_reader_releases_it() -> Result<()> {
        let key = PageKey {
            channel: 7,
            epoch: 1,
            from: 1,
            end: 5,
            after: 1,
        };
        let next = PageKey { channel: 8, ..key };
        let page: Page = (5, vec![json!({"pts": 2})]);
        let limit = serde_json::to_vec(&page)?.len();
        for pressure in [false, true] {
            let cache = HotPages::with_limit(2, limit);
            let read = || Ok(Some(page.clone()));
            cache.load(key, read)?;
            // Exercise the same Arc lifetime as a cache hit decoding outside the mutex.
            let held = cache.inner.lock().unwrap().rows[0].1.clone();
            let second = held.clone();
            if pressure {
                cache.set_pressure(true);
                cache.set_pressure(false);
            }
            assert_eq!(cache.load(next, read)?, Some(page.clone()));
            assert_eq!(cache.usage(), (0, Some(0)));
            assert_eq!(cache.retention(), (limit, limit, 1));
            drop(held);
            assert_eq!(cache.retention(), (limit, limit, 1));
            drop(second);
            assert_eq!(cache.retention(), (0, limit, 1));
            cache.load(next, read)?;
            assert_eq!(
                cache.load(next, || panic!("expected cache hit"))?,
                Some(page.clone())
            );
            assert_eq!(cache.retention(), (limit, limit, 1));
        }
        Ok(())
    }

    #[test]
    fn hot_pages_are_bounded_and_never_cross_views() -> Result<()> {
        let cache = HotPages::with_limit(16, 80);
        let k = PageKey {
            channel: 7,
            epoch: 1,
            from: 1,
            end: 5,
            after: 1,
        };
        let load = || Ok(Some((5, vec![json!({"pts":2})])));
        cache.load(k, load)?;
        assert_eq!(cache.load(k, || panic!("cache missed"))?.unwrap().0, 5);
        for different in [
            PageKey { channel: 8, ..k },
            PageKey { epoch: 2, ..k },
            PageKey { from: 2, ..k },
            PageKey { end: 6, ..k },
            PageKey { after: 2, ..k },
        ] {
            assert!(cache.load(different, || Ok(None))?.is_none());
        }
        for after in 2..100 {
            cache.load(PageKey { after, ..k }, load)?;
        }
        assert!(cache.inner.lock().unwrap().bytes <= 80);
        assert!(cache.load(k, || Ok(None))?.is_none());
        assert!(cache
            .load(k, || Ok(Some((5, vec![json!("x".repeat(81))]))))?
            .is_some());
        assert!(cache.load(k, || Ok(None))?.is_none());
        Ok(())
    }
}
