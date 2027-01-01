//! Read applied prefixes and verify projection receipts independently of SQL.
use crate::{archive, config::Config, log_context as shard, FRAME_LIMIT};
use anyhow::{ensure, Context, Result};
use privchat_internal::ports::{
    FenceLost, ProjectionBatch, ProjectionSource, ProjectionTarget, RouteWrite,
};
use prost::Message as _;
use raft::prelude::{Entry, EntryType};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{sync::watch, time::timeout};

pub trait Journal: Sized {
    fn anchor(&self) -> Result<raft::prelude::Snapshot>;
    fn open(path: &Path) -> Result<Self>;
    /// Visit an inclusive applied prefix until the callback returns false
    /// or a bounded page is full. Never hold a journal lock in the callback.
    fn visit_applied(
        &self,
        first: u64,
        last: u64,
        visit: impl FnMut(Entry) -> Result<bool>,
    ) -> Result<()>;
    fn entry(&self, index: u64) -> Result<Entry>;
    fn term(&self, index: u64, floor: u64) -> Result<u64>;
}

pub trait Decode: 'static {
    type Journal: Journal;
    type Image: Send + 'static;
    fn noop() -> Self::Image;
    fn decode(bytes: Vec<u8>) -> Result<Self::Image>;
    fn boundary(image: &Self::Image) -> bool;
    fn route(config: &Config, ctx: &[u8], image: &Self::Image) -> Result<RouteWrite>;
}

#[derive(Default)]
pub struct Stats {
    failures: AtomicU64,
    deadlines: AtomicU64,
    consecutive: AtomicU64,
}

impl Stats {
    pub fn snapshot(&self) -> (u64, u64, u64) {
        (
            self.failures.load(Ordering::Relaxed),
            self.deadlines.load(Ordering::Relaxed),
            self.consecutive.load(Ordering::Relaxed),
        )
    }
}

// A worker owns exactly one PostgreSQL slot and serializes its transactions.
// Keep both possible outcomes of the last COMMIT until the durable row is
// observed again. Neither a later batch nor a partial prefix is a receipt.
#[derive(Default)]
struct CommitProof {
    confirmed: (u64, i64),
    attempted: Option<(u64, i64)>,
}

impl CommitProof {
    fn check(&mut self, published: u64, durable: (u64, i64)) -> Result<()> {
        if published != self.confirmed.0 {
            let next = self
                .attempted
                .filter(|id| id.0 == published)
                .ok_or(FenceLost("unrecognized published cursor"))?;
            self.confirmed = next;
            self.attempted = None;
        }
        if durable.0 == published {
            ensure!(
                durable == self.confirmed,
                FenceLost("published log term changed")
            );
            // The previous COMMIT either succeeded and was already published,
            // or rolled back. No unacknowledged advance remains.
            self.attempted = None;
        } else {
            ensure!(
                self.attempted == Some(durable),
                FenceLost("unexpected durable log ID")
            );
        }
        Ok(())
    }
}

pub struct Reader<D: Decode> {
    marker: std::marker::PhantomData<fn() -> D>,
    proof: CommitProof,
    path: PathBuf,
    slot: Arc<tokio::sync::Semaphore>,
}
impl<D: Decode> Reader<D> {
    pub fn new(path: PathBuf) -> Self {
        Self {
            marker: std::marker::PhantomData,
            path,
            slot: Arc::new(tokio::sync::Semaphore::new(1)),
            proof: CommitProof::default(),
        }
    }
    pub async fn read(
        &self,
        archive: Option<archive::Recovery>,
        from: u64,
        end: u64,
    ) -> Result<ProjectionBatch<D::Image>> {
        self.run(move |path| batch::<D>(path, archive, from, end))
            .await
    }

    async fn run(
        &self,
        read: impl FnOnce(PathBuf) -> Result<ProjectionBatch<D::Image>> + Send + 'static,
    ) -> Result<ProjectionBatch<D::Image>> {
        // Cancelling the projection future cannot interrupt a blocking disk read.
        // Keep the permit in the job itself, including time queued in Tokio.
        // Do not wait for an earlier job while holding the PG cursor row lock.
        let permit = self
            .slot
            .clone()
            .try_acquire_owned()
            .context("previous projection read still running")?;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            read(path)
        })
        .await?
    }
}
fn batch<D: Decode>(
    path: PathBuf,
    archive: Option<archive::Recovery>,
    from: u64,
    end: u64,
) -> Result<ProjectionBatch<D::Image>> {
    ensure!(from < end, "missing committed suffix");
    let last = end.min(from.saturating_add(32));
    let mut result = Vec::with_capacity((last - from) as usize);
    let mut last_term = 0;
    let mut accept = |e: Entry| -> Result<bool> {
        ensure!(e.index == from + result.len() as u64 + 1, "projection gap");
        ensure!(e.term > 0, "missing log term");
        last_term = i64::try_from(e.term)?;
        let (_, ctx) = shard::Ticket::unpack(&e.context)?;
        result.push((
            ctx.to_vec(),
            if e.data.is_empty() || e.get_entry_type() == EntryType::EntryConfChangeV2 {
                D::noop()
            } else {
                D::decode(e.data)?
            },
        ));
        // A move or account may unblock another group. Publish the
        // prerequisite before considering any subsequent dependencies.
        Ok(!ctx.starts_with(shard::MOVE)
            && !result.last().is_some_and(|(_, image)| D::boundary(image)))
    };
    if let Some(stage) = archive {
        let mut bytes = 0;
        for i in from + 1..=last {
            let data = stage.raw(i)?;
            bytes += data.len();
            if !accept(Entry::decode(data.as_slice())?)? || bytes >= FRAME_LIMIT {
                break;
            }
        }
    } else {
        D::Journal::open(&path)?.visit_applied(from + 1, last, accept)?;
    }
    ensure!(!result.is_empty(), "missing committed suffix");
    Ok(ProjectionBatch {
        entries: result,
        last_term,
    })
}

enum Receipt {
    Fresh,
    Observed(u64),
    Prepared((u64, i64)),
    Attempted(u64),
}

struct Prefix<'a, D: Decode> {
    receipt: Receipt,
    reader: &'a mut Reader<D>,
    config: &'a Config,
    published: u64,
    end: u64,
    recovery: Option<&'a archive::Recovery>,
    single: bool,
}

impl<D: Decode> ProjectionSource for Prefix<'_, D> {
    type Image = D::Image;
    async fn read_prefix(
        &mut self,
        (from, log_term): (u64, i64),
    ) -> Result<Option<ProjectionBatch<D::Image>>> {
        ensure!(
            matches!(self.receipt, Receipt::Fresh),
            FenceLost("duplicate projection read")
        );
        let (published, end, single, recovery) =
            (self.published, self.end, self.single, self.recovery);
        let reader = &mut self.reader;
        ensure!(from <= end, FenceLost("cursor ahead of local application"));
        ensure!(from >= published, FenceLost("projection cursor regressed"));
        reader.proof.check(published, (from, log_term))?;
        // COMMIT may have reached PostgreSQL even if its response never reached us.
        // Publish that durable prefix independently of the next batch: its first
        // dependency may itself be waiting for this group's published progress.
        if from > published || from == end {
            self.receipt = Receipt::Observed(from);
            return Ok(None);
        }
        let end = if single { from + 1 } else { end };
        let (archive, end) = match recovery {
            Some(stage) if from < stage.floor => (Some(stage.clone()), end.min(stage.floor)),
            _ => (None, end),
        };

        let batch = reader.read(archive, from, end).await?;
        let index = from
            .checked_add(batch.entries.len() as u64)
            .context("projection index overflow")?;
        self.receipt = Receipt::Prepared((index, batch.last_term));
        Ok(Some(batch))
    }

    fn route(&self, ctx: &[u8], image: &D::Image) -> Result<RouteWrite> {
        D::route(self.config, ctx, image)
    }

    fn attempting(&mut self, next: (u64, i64)) -> Result<()> {
        ensure!(
            matches!(self.receipt, Receipt::Prepared(expected) if expected == next),
            FenceLost("unexpected projection commit ID")
        );
        self.receipt = Receipt::Attempted(next.0);
        self.reader.proof.attempted = Some(next);
        Ok(())
    }
}

pub async fn project<D: Decode>(
    reader: &mut Reader<D>,
    pool: &impl ProjectionTarget<D::Image>,
    c: &Config,
    term: i64,
    published: u64,
    end: u64,
    recovery: Option<&archive::Recovery>,
    single: bool,
) -> Result<u64> {
    let deadline = Duration::from_secs(c.pressure.projection_timeout_seconds);

    let mut source = Prefix {
        receipt: Receipt::Fresh,
        reader,
        config: c,
        published,
        end,
        recovery,
        single,
    };
    let next = pool
        .project(c.identity(), c.group, term, deadline, &mut source)
        .await?;
    ensure!(
        matches!(source.receipt, Receipt::Observed(i) | Receipt::Attempted(i) if i == next),
        FenceLost("unverified projection receipt")
    );
    Ok(next)
}
// The first leader has already applied election no-ops and group bindings.
// Any other applied entry requires the original PostgreSQL baseline. The
// journal alone cannot reconstruct business rows outside the Raft image.
pub fn verify_initial_prefix<J: Journal>(path: PathBuf, group: usize, end: u64) -> Result<()> {
    let view = J::open(&path)?;
    let mut seen = 0;
    for idx in 1..=end {
        let entry = view.entry(idx)?;
        ensure!(
            idx == seen + 1 && entry.index == idx,
            "incomplete bootstrap prefix"
        );
        let binding = group != 0
            && entry
                .context
                .strip_prefix(shard::BIND)
                .and_then(|bytes| shard::decode(bytes).ok())
                .is_some_and(|(term, id)| term > 0 && id > 0);
        ensure!(
            entry.entry_type == EntryType::EntryNormal as i32
                && entry.data.is_empty()
                && (entry.context.is_empty() || binding),
            "missing PostgreSQL baseline for existing Raft history in group {group}"
        );
        seen = idx;
    }
    ensure!(seen == end, "incomplete bootstrap prefix");
    Ok(())
}

// The cursor term fences a PG writer, not a Raft entry. Validate the
// log ID separately before accepting an existing database prefix.
pub fn log_term<J: Journal>(path: PathBuf, index: u64, floor: u64) -> Result<i64> {
    let term = J::open(&path)?.term(index, floor)?;
    ensure!(term > 0, "missing log term at persisted index");
    Ok(i64::try_from(term)?)
}
// Dephase groups after a shared outage. The first failure may be a
// transient cross-group dependency, so do not charge the full outage delay.
fn retry_delay(group: usize, prior_failures: u64) -> Duration {
    let skew = (group % 16) as u64;
    let ms = (25 + skew) << prior_failures.min(5);
    Duration::from_millis(ms.min(500 + skew))
}

pub async fn run_projector<D: Decode>(
    pool: impl ProjectionTarget<D::Image>,
    c: Config,
    term: i64,
    mut rx: watch::Receiver<u64>,
    persisted: watch::Sender<u64>,
    initial_log_term: i64,
    mut recovery: Option<archive::Recovery>,
    stats: Arc<Stats>,
) {
    let mut reader = Reader::<D>::new(c.path());
    reader.proof.confirmed = (*persisted.borrow(), initial_log_term);
    let mut single = false;
    loop {
        let end = *rx.borrow_and_update();
        let published = *persisted.borrow();
        if end <= published {
            // Recheck even an idle shard. Use the normal fenced transaction:
            // when caught up it only reads the cursor and rolls back.
            match timeout(Duration::from_secs(5), rx.changed()).await {
                Ok(Err(_)) => break,
                Ok(Ok(())) => continue,
                Err(_) => {}
            }
        }
        match project(
            &mut reader,
            &pool,
            &c,
            term,
            published,
            end,
            recovery.as_ref(),
            single,
        )
        .await
        {
            Ok(next) => {
                if recovery.as_ref().is_some_and(|r| next >= r.floor) {
                    recovery = None;
                }
                if single {
                    stats.consecutive.store(0, Ordering::Relaxed);
                }
                persisted.send_replace(next);
                single = false;
            }
            Err(e) => {
                if rx.has_changed().is_err() {
                    break;
                }
                stats.failures.fetch_add(1, Ordering::Relaxed);
                let prior = stats.consecutive.fetch_add(1, Ordering::Relaxed);
                if e.is::<FenceLost>() {
                    eprintln!("projection fenced group={} term={term}: {e}", c.group);
                    return;
                }
                if e.is::<tokio::time::error::Elapsed>() {
                    stats.deadlines.fetch_add(1, Ordering::Relaxed);
                }
                // A later entry may depend on another group which needs the
                // beginning of this batch. Retry just the head, never skip it.
                eprintln!("raft projection failed: group={} published={published} end={end} single={single}: {e:#}",c.group);
                single = true;
                tokio::time::sleep(retry_delay(c.group, prior)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct TestDecoder;
    impl Decode for TestDecoder {
        type Journal = crate::storage::Reader;
        type Image = Vec<u8>;
        fn noop() -> Self::Image {
            vec![]
        }
        fn decode(bytes: Vec<u8>) -> Result<Self::Image> {
            Ok(bytes)
        }
        fn boundary(_: &Self::Image) -> bool {
            false
        }
        fn route(_: &Config, _: &[u8], _: &Self::Image) -> Result<RouteWrite> {
            Ok(RouteWrite::None)
        }
    }
    #[tokio::test]
    async fn cancelled_projection_cannot_queue_more_blocking_reads() -> Result<()> {
        let reader = Arc::new(Reader::<TestDecoder>::new(PathBuf::new()));
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, stalled) = std::sync::mpsc::channel();
        let worker = reader.clone();
        let task = tokio::spawn(async move {
            worker
                .run(move |_| {
                    entered.send(()).unwrap();
                    stalled.recv_timeout(Duration::from_secs(5))?;
                    anyhow::bail!("old result must be discarded")
                })
                .await
        });
        timeout(Duration::from_secs(2), started).await??;
        task.abort();
        assert!(matches!(task.await, Err(e) if e.is_cancelled()));
        for _ in 0..32 {
            let result = reader.run(|_| panic!("overlapping disk read")).await;
            assert!(matches!(result, Err(e) if e.to_string().contains("still running")));
        }
        let empty = |_| {
            Ok(ProjectionBatch {
                entries: vec![],
                last_term: 42,
            })
        };
        let independent = Reader::<TestDecoder>::new(PathBuf::new());
        assert_eq!(independent.run(empty).await?.last_term, 42);
        release.send(())?;
        drop(timeout(Duration::from_secs(2), reader.slot.acquire()).await??);
        assert_eq!(reader.run(empty).await?.last_term, 42);
        Ok(())
    }

    #[test]
    fn uncertain_commit_only_accepts_the_confirmed_or_attempted_log_id() -> Result<()> {
        let mut proof = CommitProof {
            confirmed: (9, 3),
            attempted: Some((14, 5)),
        };
        for wrong in [(9, 4), (11, 5), (14, 6), (15, 5)] {
            assert!(proof.check(9, wrong).unwrap_err().is::<FenceLost>());
        }
        proof.check(9, (9, 3))?;
        assert!(proof.check(9, (14, 5)).unwrap_err().is::<FenceLost>());
        proof.attempted = Some((10, 4));
        proof.check(9, (10, 4))?;
        proof.check(10, (10, 4))?;
        assert!(proof.check(10, (10, 3)).unwrap_err().is::<FenceLost>());
        assert!(proof.check(11, (11, 4)).unwrap_err().is::<FenceLost>());
        Ok(())
    }

    #[test]
    fn projector_backoff_is_bounded_and_staggered() {
        for group in 0..16 {
            let delays = [0, 1, 2, 3, 4, 5, 6, u64::MAX].map(|n| retry_delay(group, n).as_millis());
            assert!(delays.windows(2).all(|pair| pair[0] <= pair[1]));
            assert_eq!(delays[0], 25 + group as u128);
            assert_eq!(delays[5], 500 + group as u128);
            assert_eq!(delays[7], delays[5]);
        }
    }
    // Exercise a faulty sink at the same boundary used by the embedded Logic
    // transaction. No database driver or live server is involved.
    #[derive(Clone, Copy)]
    enum Fault {
        SkipRead,
        SkipCommit,
        WrongTerm,
        Interior,
        Ahead,
        Duplicate,
        Lost,
        Recover,
        Good,
    }

    impl ProjectionTarget<Vec<u8>> for Fault {
        async fn project<S: ProjectionSource<Image = Vec<u8>>>(
            &self,
            _: String,
            _: usize,
            _: i64,
            _: Duration,
            source: &mut S,
        ) -> Result<u64> {
            if matches!(self, Fault::SkipRead) {
                return Ok(4);
            }
            if matches!(self, Fault::Recover) {
                assert!(source.read_prefix((4, 5)).await?.is_none());
                return Ok(4);
            }
            let batch = source.read_prefix((0, 0)).await?.unwrap();
            assert_eq!((batch.entries.len(), batch.last_term), (4, 5));
            match self {
                Fault::SkipCommit => return Ok(4),
                Fault::Interior => source.attempting((3, 5))?,
                Fault::WrongTerm => source.attempting((4, 6))?,
                _ => source.attempting((4, 5))?,
            }
            match self {
                Fault::Ahead => return Ok(5),
                Fault::Duplicate => source.attempting((4, 5))?,
                Fault::Lost => anyhow::bail!("lost receipt"),
                _ => (),
            }
            Ok(4)
        }
    }

    impl crate::storage::Inspect for TestDecoder {
        fn inspect(_: &[u8]) -> Result<crate::storage::Effects> {
            Ok(crate::storage::Effects {
                position: None,
                requires_projection: true,
            })
        }
    }

    fn fixture(dir: &Path) -> Result<(Config, crate::storage::Disk<TestDecoder>)> {
        let mut config: Config = serde_json::from_str(
            r#"{"node_id":1,"cluster":"test","region":"east","dir":"","peers":[]}"#,
        )?;
        config.dir = dir.into();
        std::fs::write(
            config.path(),
            include_bytes!("../tests/fixtures/5afe47f-wal.bin"),
        )?;
        std::fs::write(dir.join("owner"), [])?;
        let disk = crate::storage::Disk::open_bounded(
            &config.path(),
            "group/1",
            vec![1, 2, 3],
            1024,
            false,
        )?;
        Ok((config, disk))
    }

    #[test]
    fn applied_page_releases_index_before_decoding_and_rejects_speculation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (config, _disk) = fixture(dir.path())?;
        let reader = crate::storage::Reader::open(&config.path())?;
        let mut indexes = vec![];
        reader.visit_applied(1, 4, |e| {
            assert!(reader.try_write().is_ok());
            indexes.push(e.index);
            Ok(e.index < 2)
        })?;
        assert_eq!(indexes, [1, 2]);
        let applied = reader.read().unwrap().log.state.applied;
        assert!(reader
            .visit_applied(applied, applied + 1, |_| panic!("unapplied suffix"))
            .is_err());
        assert!(reader
            .visit_applied(1, 33, |_| panic!("unbounded range"))
            .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn receipt_must_match_the_prepared_batch_before_publication() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (config, _disk) = fixture(dir.path())?;
        for fault in [
            Fault::SkipRead,
            Fault::SkipCommit,
            Fault::WrongTerm,
            Fault::Interior,
            Fault::Ahead,
            Fault::Duplicate,
        ] {
            let mut reader = Reader::<TestDecoder>::new(config.path());
            let error = project(&mut reader, &fault, &config, 7, 0, 4, None, false)
                .await
                .unwrap_err();
            assert!(error.is::<FenceLost>(), "{error:#}");
        }
        let mut reader = Reader::<TestDecoder>::new(config.path());
        assert_eq!(
            project(&mut reader, &Fault::Good, &config, 7, 0, 4, None, false).await?,
            4
        );
        let mut reader = Reader::<TestDecoder>::new(config.path());
        let error = project(&mut reader, &Fault::Lost, &config, 7, 0, 4, None, false)
            .await
            .unwrap_err();
        assert!(!error.is::<FenceLost>());
        assert_eq!(
            project(&mut reader, &Fault::Recover, &config, 7, 0, 4, None, false).await?,
            4
        );
        Ok(())
    }

    #[tokio::test]
    async fn worker_fences_before_publishing_an_unverified_receipt() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (config, _disk) = fixture(dir.path())?;
        let (_keep_alive, rx) = watch::channel(4);
        let (published, cursor) = watch::channel(0);
        let stats = Arc::new(Stats::default());
        timeout(
            Duration::from_secs(5),
            run_projector::<TestDecoder>(
                Fault::Ahead,
                config,
                7,
                rx,
                published,
                0,
                None,
                stats.clone(),
            ),
        )
        .await?;
        assert_eq!(*cursor.borrow(), 0);
        assert_eq!(stats.snapshot(), (1, 0, 1));
        Ok(())
    }
}
