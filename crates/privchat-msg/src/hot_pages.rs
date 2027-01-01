//! Per-group bounded WAL page cache. No SQL or business image dependencies.
use anyhow::Result;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

// The key identifies an immutable applied prefix, not just a channel.
// Never reuse an authorization decision: the RPC checks membership after
// each quorum read. Keep serialized rows so the storage charge is exact.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PageKey {
    pub channel: u64,
    pub epoch: i64,
    pub from: u64,
    pub end: u64,
    pub after: u64,
}
pub type Page = (u64, Vec<Value>);
// A reader can outlive eviction. Release the byte charge only after the
// last reference drops its payload, even across pressure and recovery.
struct CachedPage {
    data: Box<[u8]>,
    _charge: tokio::sync::OwnedSemaphorePermit,
}

#[derive(Default)]
struct Pages {
    // At most one entry per active reader and reader_limit signal handles
    // per entry, even if followers repeatedly time out on a stalled disk.
    loading: Vec<(PageKey, Vec<std::sync::mpsc::Sender<()>>)>,
    bytes: usize,
    rows: std::collections::VecDeque<(PageKey, Arc<CachedPage>)>,
}
impl Pages {
    fn evict(&mut self) {
        self.rows.clear();
        self.bytes = 0;
        for (_, waiters) in &mut self.loading {
            waiters.clear();
        }
    }
    fn hit(&self, key: PageKey) -> Option<Arc<CachedPage>> {
        self.rows
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.clone())
    }
}

// The disk job holds this guard through cache publication. Dropping senders
// wakes every follower, including on an error, a cache bypass or unwind.
struct Loading<'a>(&'a HotPages, PageKey);
impl Drop for Loading<'_> {
    fn drop(&mut self) {
        if let Ok(mut pages) = self.0.inner.lock() {
            pages.loading.retain(|(key, _)| *key != self.1);
        }
    }
}

/// Admission moves into the blocking task, including after caller cancellation.
pub struct PageReader {
    cache: Arc<HotPages>,
    permit: tokio::sync::OwnedSemaphorePermit,
}

impl PageReader {
    pub fn check_pressure(&self) -> Result<()> {
        anyhow::ensure!(
            self.permit.num_permits() >= self.cache.reader_charge() as usize,
            "group pressure changed before journal read"
        );
        Ok(())
    }

    pub fn load(
        self,
        key: PageKey,
        read: impl FnOnce() -> Result<Option<Page>>,
    ) -> Result<Option<Page>> {
        self.check_pressure()?;
        self.cache
            .load_admitted(key, std::time::Duration::from_millis(10), read)
    }
}

pub struct HotPages {
    limit: usize,
    retained: Arc<tokio::sync::Semaphore>,
    pinned_bypasses: AtomicU64,
    constrained: AtomicBool,
    readers: Arc<tokio::sync::Semaphore>,
    reader_limit: usize,
    inner: std::sync::Mutex<Pages>,
}
impl HotPages {
    pub fn new(groups: usize) -> Self {
        Self::with_limit(groups, (16usize << 20) / groups)
    }
    fn with_limit(groups: usize, limit: usize) -> Self {
        let reader_limit = 8usize.div_ceil(groups).max(2);
        Self {
            limit,
            retained: Arc::new(tokio::sync::Semaphore::new(limit)),
            pinned_bypasses: AtomicU64::new(0),
            constrained: AtomicBool::new(false),
            readers: Arc::new(tokio::sync::Semaphore::new(reader_limit)),
            reader_limit,
            inner: Default::default(),
        }
    }
    // Never block the consensus loop on a page decode or a reader lock.
    pub fn set_pressure(&self, active: bool) {
        self.constrained.store(active, Ordering::Release);
        if active {
            if let Ok(mut pages) = self.inner.try_lock() {
                pages.evict();
            }
        }
    }
    pub fn resident_pages(&self) -> Option<usize> {
        self.inner.try_lock().ok().map(|p| p.rows.len())
    }
    pub fn usage(&self) -> (usize, Option<usize>) {
        (
            self.reader_limit - self.readers.available_permits(),
            self.inner.try_lock().ok().map(|p| p.bytes),
        )
    }
    pub fn retention(&self) -> (usize, usize, u64) {
        (
            self.limit - self.retained.available_permits(),
            self.limit,
            self.pinned_bypasses.load(Ordering::Relaxed),
        )
    }
    fn reader_charge(&self) -> u32 {
        if self.constrained.load(Ordering::Acquire) {
            self.reader_limit as u32
        } else {
            1
        }
    }
    pub fn reserve(&self) -> Result<tokio::sync::SemaphorePermit<'_>> {
        Ok(self.readers.try_acquire_many(self.reader_charge())?)
    }
    pub fn try_reader(self: &Arc<Self>) -> Option<PageReader> {
        let permit = self
            .readers
            .clone()
            .try_acquire_many_owned(self.reader_charge())
            .ok()?;
        Some(PageReader {
            cache: self.clone(),
            permit,
        })
    }
    pub async fn reader(self: &Arc<Self>) -> Result<PageReader> {
        let mut permit = self
            .readers
            .clone()
            .acquire_many_owned(self.reader_charge())
            .await?;
        if permit.num_permits() < self.reader_charge() as usize {
            // Pressure rose while queued. Release before acquiring exclusive access.
            drop(permit);
            permit = self
                .readers
                .clone()
                .acquire_many_owned(self.reader_limit as u32)
                .await?;
        }
        Ok(PageReader {
            cache: self.clone(),
            permit,
        })
    }
    /// Call on a blocking worker after a quorum barrier, never on the Raft loop.
    pub fn load(
        &self,
        key: PageKey,
        read: impl FnOnce() -> Result<Option<Page>>,
    ) -> Result<Option<Page>> {
        self.load_bounded(key, std::time::Duration::from_millis(10), read)
    }

    fn load_bounded(
        &self,
        key: PageKey,
        wait_limit: std::time::Duration,
        read: impl FnOnce() -> Result<Option<Page>>,
    ) -> Result<Option<Page>> {
        let _read = self.reserve()?;
        self.load_admitted(key, wait_limit, read)
    }

    fn load_admitted(
        &self,
        key: PageKey,
        wait_limit: std::time::Duration,
        read: impl FnOnce() -> Result<Option<Page>>,
    ) -> Result<Option<Page>> {
        if self.constrained.load(Ordering::Acquire) {
            return read();
        }
        let mut loading = None;
        let mut wait = None;
        let hit = if let Ok(mut cache) = self.inner.lock() {
            if self.constrained.load(Ordering::Acquire) {
                drop(cache);
                return read();
            }
            let hit = cache.hit(key);
            if hit.is_none() {
                if let Some((_, waiters)) = cache.loading.iter_mut().find(|(k, _)| *k == key) {
                    if waiters.len() < self.reader_limit {
                        let (tx, rx) = std::sync::mpsc::channel();
                        waiters.push(tx);
                        wait = Some(rx);
                    }
                } else {
                    cache.loading.push((key, Vec::new()));
                    loading = Some(Loading(self, key));
                }
            }
            hit
        } else {
            None
        };
        if let Some(cached) = hit {
            return Ok(Some(serde_json::from_slice(&cached.data)?));
        }
        if let Some(rx) = wait {
            let _ = rx.recv_timeout(wait_limit);
            if !self.constrained.load(Ordering::Acquire) {
                let cached = self.inner.lock().ok().and_then(|cache| cache.hit(key));
                if let Some(cached) = cached {
                    return Ok(Some(serde_json::from_slice(&cached.data)?));
                }
            }
        }
        // Followers that need an independent read never compete with the
        // original job to encode and publish another copy of the same page.
        if loading.is_none() {
            return read();
        }
        let page = read()?;
        if let Some(ref p) = page {
            if self.constrained.load(Ordering::Acquire) {
                return Ok(page);
            }
            let data = serde_json::to_vec(p)?.into_boxed_slice();
            if data.len() <= self.limit {
                if let Ok(mut cache) = self.inner.lock() {
                    if self.constrained.load(Ordering::Acquire) {
                        cache.evict();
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[tokio::test]
    async fn pressure_change_requires_exclusive_tail_slot() -> Result<()> {
        let cache = Arc::new(HotPages::new(2));
        let admitted = cache.try_reader().unwrap();
        cache.set_pressure(true);
        assert!(admitted.load(key(), || panic!("stale admission")).is_err());
        assert_eq!(cache.usage().0, 0);
        let exclusive = cache.reader().await?;
        assert!(cache.try_reader().is_none());
        assert!(exclusive.load(key(), || Ok(None))?.is_none());
        assert_eq!(cache.usage().0, 0);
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

    fn key() -> PageKey {
        PageKey {
            channel: 1,
            epoch: 1,
            from: 0,
            end: 3,
            after: 0,
        }
    }

    #[test]
    fn overlap_reuses_only_a_successfully_published_page() {
        let cache = HotPages::new(1);
        for success in [false, true] {
            std::thread::scope(|scope| {
                let mut follower = None;
                let first = cache.load(key(), || {
                    follower = Some(scope.spawn(|| {
                        // Exercise publication independently of OS scheduling.
                        cache.load_bounded(key(), std::time::Duration::from_secs(3), || {
                            Ok(Some((3, vec![json!("independent")])))
                        })
                    }));
                    let start = std::time::Instant::now();
                    while cache.inner.lock().unwrap().loading[0].1.is_empty() {
                        assert!(start.elapsed().as_secs() < 2);
                        std::thread::yield_now();
                    }
                    if !success {
                        anyhow::bail!("unavailable")
                    }
                    Ok(Some((3, vec![json!("shared")])))
                });
                assert_eq!(first.is_ok(), success);
                let second = follower.unwrap().join().unwrap().unwrap().unwrap();
                assert_eq!(second.1[0], if success { "shared" } else { "independent" });
                assert!(cache.inner.lock().unwrap().loading.is_empty());
            });
        }
    }

    #[test]
    fn stalled_loader_has_bounded_waiters_and_never_blocks_another_key() -> Result<()> {
        let cache = HotPages::new(1);
        let other = PageKey { epoch: 2, ..key() };
        cache.load(key(), || {
            let read = || Ok(Some((3, vec![json!(3)])));
            cache.load(other, read)?;
            assert!(cache
                .load(other, || panic!("unrelated key missed"))?
                .is_some());
            // Nested read cannot wait for the outer job to return.
            for _ in 0..cache.reader_limit + 2 {
                assert_eq!(cache.load(key(), read)?, read()?);
            }
            assert_eq!(
                cache.inner.lock().unwrap().loading[0].1.len(),
                cache.reader_limit
            );
            cache.set_pressure(true);
            assert!(cache.inner.lock().unwrap().loading[0].1.is_empty());
            read()
        })?;
        assert_eq!(cache.usage(), (0, Some(0)));
        assert_eq!(cache.retention().0, 0);
        Ok(())
    }
}
