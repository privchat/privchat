//! Bounded journal reads. A SQLite read transaction pins the same index and
//! payload snapshot even when a checkpoint concurrently trims the prefix.
use super::*;
use rusqlite::{params, OptionalExtension};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};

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
#[derive(Default)]
struct Pages {
    bytes: usize,
    rows: std::collections::VecDeque<(PageKey, Arc<[u8]>)>,
}
pub(super) struct HotPages {
    limit: usize,
    constrained: AtomicBool,
    readers: tokio::sync::Semaphore,
    reader_limit: usize,
    inner: std::sync::Mutex<Pages>,
}
impl HotPages {
    pub(super) fn new(groups: usize) -> Self {
        let reader_limit = 8usize.div_ceil(groups).max(2);
        Self {
            limit: (16usize << 20) / groups,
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
        if let Some(data) = hit {
            return Ok(Some(serde_json::from_slice(&data)?));
        }
        let page = read()?;
        if let Some(ref p) = page {
            let data: Arc<[u8]> = serde_json::to_vec(p)?.into();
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
                            cache.bytes -= old.len();
                        }
                        cache.bytes += data.len();
                        cache.rows.push_back((key, data));
                    }
                }
            }
        }
        Ok(page)
    }
}

impl Client {
    pub(super) async fn tail(
        &self,
        channel: u64,
        after: u64,
    ) -> Result<Option<regional::DifferenceTail>> {
        let indexes = self.read_indexes().await?;
        let route = self.read_route(channel_partition(channel)).await?;
        let (group, epoch) = if indexes.len() == 1 {
            (0, 0)
        } else {
            route.context("missing route")?
        };
        let from = *self.persisted[group].borrow();
        let end = indexes[group];
        let others_ready = self
            .persisted
            .iter()
            .zip(&indexes)
            .enumerate()
            .all(|(i, (pos, idx))| i == group || *pos.borrow() >= *idx);
        if others_ready && from >= end {
            return Ok(None);
        }
        if others_ready {
            if let Ok(permit) = self.readers.clone().try_acquire_owned() {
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
                            page.map(|(target, commits)| regional::DifferenceTail {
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
        self.wait_projection(indexes).await?;
        Ok(None)
    }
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
    let mut db =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_millis(25))?;
    let tx = db.transaction()?;
    let (applied, floor): (u64, u64) =
        tx.query_row("SELECT applied,read_floor FROM state WHERE id=1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    ensure!(
        applied == end && floor <= from,
        "application or authorization barrier not ready"
    );
    // A reverse lookup by log index verifies that the independent PTS head
    // still agrees with the timeline. Neither lookup scans the backlog.
    let head: Option<u64> = tx
        .query_row("SELECT pts FROM heads WHERE channel=?", [channel], |r| {
            r.get(0)
        })
        .optional()?;
    let latest:Option<(u64,u64)>=tx.query_row("SELECT idx,pts FROM timeline INDEXED BY timeline_by_channel_index WHERE channel=? ORDER BY idx DESC LIMIT 1",
        [channel],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    ensure!(head == latest.map(|(_, pts)| pts), "timeline head mismatch");
    let Some((position, target)) = latest else {
        return Ok(None);
    };
    ensure!(position <= end, "unapplied timeline entry");
    if position <= from {
        return Ok(None);
    }
    let version: i64 = tx
        .query_row(
            "SELECT epoch FROM head_versions WHERE channel=?",
            [channel],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);
    ensure!(version == epoch, "journal route changed");
    let first:u64=tx.query_row("SELECT pts FROM timeline INDEXED BY timeline_by_channel_index WHERE channel=? AND idx>? ORDER BY idx LIMIT 1",
        params![channel,from],|r|r.get(0))?;
    ensure!(first > 0 && first <= target, "invalid timeline range");
    if after >= target {
        return Ok(Some((target, vec![])));
    }
    let start = first.max(after + 1);
    let mut stmt = tx.prepare(
        "SELECT t.pts,t.idx,l.data FROM timeline t LEFT JOIN log l ON l.idx=t.idx
        WHERE t.channel=? AND t.pts>=? AND t.pts<=? ORDER BY t.pts LIMIT 32",
    )?;
    let mut rows = stmt.query(params![channel, start, target])?;
    let mut bytes = 0;
    let mut previous = from;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let data = row.get_ref(2)?.as_blob()?;
        bytes += data.len();
        if bytes > FRAME_LIMIT {
            break;
        }
        let pts = row.get::<_, u64>(0)?;
        let idx = row.get::<_, u64>(1)?;
        ensure!(
            pts == start + result.len() as u64 && idx > previous && idx <= end,
            "invalid timeline order"
        );
        let entry = Entry::decode(data)?;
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
        let image = regional::Image::V1(Box::new(regional::Event {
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
    #[test]
    fn journal_requires_complete_applied_matching_index() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let db = rusqlite::Connection::open(file.path())?;
        db.execute_batch(
            "CREATE TABLE state(id INTEGER PRIMARY KEY,applied INTEGER,read_floor INTEGER);
            CREATE TABLE heads(channel INTEGER PRIMARY KEY,pts INTEGER); INSERT INTO heads VALUES(7,100);
            CREATE TABLE head_versions(channel INTEGER PRIMARY KEY,epoch INTEGER);
            INSERT INTO state VALUES(1,11,0);
            CREATE TABLE log(idx INTEGER PRIMARY KEY,data BLOB);
            CREATE TABLE timeline(channel INTEGER,pts INTEGER,idx INTEGER UNIQUE);
            CREATE INDEX timeline_by_channel_index ON timeline(channel,idx,pts); INSERT INTO timeline VALUES(7,99,10),(7,100,11);",
        )?;
        for e in [entry(10, 99), entry(11, 100)] {
            db.execute(
                "INSERT INTO log VALUES(?,?)",
                rusqlite::params![e.index, e.encode_to_vec()],
            )?;
        }
        let read = |ch, epoch, end| journal(file.path().to_owned(), ch, epoch, 9, end, 0);
        let (_, values) = read(7, 0, 11)?.unwrap();
        assert_eq!(values[0]["pts"], 99);
        assert_eq!(values[1]["pts"], 100);
        assert!(read(8, 0, 11)?.is_none());
        assert!(read(7, 1, 11).is_err());
        assert!(read(7, 0, 12).is_err());
        db.execute("UPDATE timeline SET pts=101 WHERE idx=11", [])?;
        assert!(read(7, 0, 11).is_err());
        db.execute(
            "UPDATE log SET data=? WHERE idx=11",
            [entry(11, 101).encode_to_vec()],
        )?;
        assert!(read(7, 0, 11).is_err());
        db.execute("UPDATE heads SET pts=101", [])?;
        assert!(read(7, 0, 11).is_err());
        db.execute("DELETE FROM log WHERE idx=10", [])?;
        assert!(read(7, 0, 11).is_err());
        Ok(())
    }

    #[test]
    fn indexed_pages_reopen_and_fence_unprojected_policy() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("raft.sqlite");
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
        let _disk = open()?;
        assert!(journal(path.clone(), 7, 0, 1040, 1042, 1140).is_err());
        let (target, page) = journal(path.clone(), 7, 0, 1041, 1042, 1140)?.unwrap();
        assert_eq!((target, page.len()), (1141, 1));
        Ok(())
    }

    #[test]
    fn upgrade_requires_projection_through_legacy_prefix() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("raft.sqlite");
        let open = || Disk::open(&path, "g/1", vec![1, 2, 3]);
        let batch = [entry(1, 1)];
        open()?.save(
            &batch,
            Some(HardState {
                term: 1,
                commit: 1,
                ..Default::default()
            }),
            &batch,
            &BTreeMap::new(),
        )?;
        rusqlite::Connection::open(&path)?.execute_batch(
            "ALTER TABLE state DROP COLUMN read_floor;
            DROP INDEX timeline_by_channel_index; PRAGMA user_version=2;",
        )?;
        let disk = open()?;
        assert_eq!(disk.applied, 1);
        assert!(journal(path.clone(), 7, 0, 0, 1, 0).is_err());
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
        rusqlite::Connection::open(&path)?.execute_batch("DROP INDEX timeline_by_channel_index")?;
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
        Ok(())
    }

    #[test]
    fn hot_pages_are_bounded_and_never_cross_views() -> Result<()> {
        let mut cache = HotPages::new(16);
        cache.limit = 80;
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
