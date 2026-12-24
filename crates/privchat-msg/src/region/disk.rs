//! The durable Raft log doubles as the replay source. Never truncate a committed
//! prefix merely because the local projection caught up.
use anyhow::{ensure, Result};
use prost::Message as _;
use raft::{prelude::*, GetEntriesContext, Storage, StorageError};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

pub struct Disk {
    db: Connection,
    members: ConfState,
    last: u64,
    pub hard: HardState,
    pub applied: u64,
    _lock: std::fs::File,
}

fn error(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> raft::Error {
    StorageError::Other(e.into()).into()
}

impl Disk {
    pub fn open(path: &Path, identity: &str, voters: Vec<u64>) -> Result<Self> {
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("owner"))?;
        fs2::FileExt::try_lock_exclusive(&lock)?;
        let mut db = Connection::open(path)?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            PRAGMA fullfsync=ON; PRAGMA busy_timeout=5000;
            CREATE TABLE IF NOT EXISTS state(id INTEGER PRIMARY KEY,identity TEXT NOT NULL, hard BLOB NOT NULL, applied INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS log(idx INTEGER PRIMARY KEY,term INTEGER NOT NULL, data BLOB NOT NULL);
            CREATE TABLE IF NOT EXISTS heads(channel INTEGER PRIMARY KEY,pts INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS timeline(channel INTEGER,pts INTEGER,idx INTEGER UNIQUE,PRIMARY KEY(channel,pts));")?;
        let tx = db.transaction()?;
        tx.execute("INSERT OR IGNORE INTO state VALUES(1,?,x'',0)", [identity])?;
        let (saved, raw, applied): (String, Vec<u8>, u64) = tx.query_row(
            "SELECT identity,hard,applied FROM state WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        ensure!(
            identity == saved,
            "refusing different cluster, voter set or node identity on an existing journal"
        );
        let hard = HardState::decode(raw.as_slice())?;
        let (last, count): (u64, u64) =
            tx.query_row("SELECT coalesce(max(idx),0),count(*) FROM log", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        ensure!(
            last == count && applied <= hard.commit && hard.commit <= last,
            "incomplete durable Raft prefix"
        );
        tx.commit()?;
        let mut members = ConfState::default();
        members.set_voters(voters);
        Ok(Self {
            db,
            members,
            last,
            hard,
            applied,
            _lock: lock,
        })
    }
    #[cfg(test)]
    fn persist(&mut self, entries: &[Entry], hs: Option<HardState>) -> Result<()> {
        self.flush(entries, hs, &[])
    }
    #[cfg(test)]
    fn apply(&mut self, entries: &[Entry]) -> Result<()> {
        self.flush(&[], None, entries)
    }
    pub fn flush(
        &mut self,
        entries: &[Entry],
        hs: Option<HardState>,
        applied: &[Entry],
    ) -> Result<()> {
        if entries.is_empty() && hs.is_none() && applied.is_empty() {
            return Ok(());
        }
        let tx = self.db.transaction()?;
        if let Some(e) = entries.first() {
            ensure!(
                e.index > self.hard.commit && e.index <= self.last + 1,
                "invalid suffix replacement"
            );
            tx.execute("DELETE FROM log WHERE idx>=?", [e.index])?;
            self.last = e.index - 1;
            for e in entries {
                ensure!(
                    e.index == self.last + 1 && e.get_entry_type() == EntryType::EntryNormal,
                    "invalid log entry"
                );
                tx.execute(
                    "INSERT INTO log VALUES(?,?,?)",
                    params![e.index, e.term, e.encode_to_vec()],
                )?;
                self.last = e.index;
            }
        }
        if let Some(h) = hs {
            ensure!(
                self.hard.commit <= h.commit && h.commit <= self.last && self.hard.term <= h.term,
                "hard state regression"
            );
            tx.execute("UPDATE state SET hard=? WHERE id=1", [h.encode_to_vec()])?;
            self.hard = h;
        }
        if applied.is_empty() {
            tx.commit()?;
            return Ok(());
        }
        for e in applied {
            ensure!(
                e.index == self.applied + 1 && e.index <= self.hard.commit,
                "non-contiguous apply"
            );
            if !e.data.is_empty() {
                let image: privchat::regional::Image = serde_json::from_slice(&e.data)?;
                image.validate()?;
                let Some((id, pts)) = image.position() else {
                    self.applied = e.index;
                    continue;
                };
                let last: Option<i64> = tx
                    .query_row("SELECT pts FROM heads WHERE channel=?", [id], |r| r.get(0))
                    .optional()?;
                ensure!(
                    last.is_none_or(|n| n + 1 == pts),
                    "conflicting timeline prefix at index {}",
                    e.index
                );
                tx.execute(
                    "INSERT INTO timeline VALUES(?,?,?)",
                    params![id, pts, e.index],
                )?;
                tx.execute("INSERT OR REPLACE INTO heads VALUES(?,?)", params![id, pts])?;
            }
            self.applied = e.index;
        }
        tx.execute("UPDATE state SET applied=? WHERE id=1", [self.applied])?;
        tx.commit()?;
        Ok(())
    }
}

impl Storage for Disk {
    fn initial_state(&self) -> raft::Result<RaftState> {
        Ok(RaftState::new(self.hard.clone(), self.members.clone()))
    }
    fn first_index(&self) -> raft::Result<u64> {
        Ok(1)
    }
    fn last_index(&self) -> raft::Result<u64> {
        Ok(self.last)
    }
    fn term(&self, i: u64) -> raft::Result<u64> {
        if i == 0 {
            return Ok(0);
        }
        if i > self.last {
            return Err(StorageError::Unavailable.into());
        }
        self.db
            .query_row("SELECT term FROM log WHERE idx=?", [i], |r| r.get(0))
            .map_err(error)
    }
    fn entries(
        &self,
        low: u64,
        high: u64,
        limit: impl Into<Option<u64>>,
        _: GetEntriesContext,
    ) -> raft::Result<Vec<Entry>> {
        if low < 1 {
            return Err(StorageError::Compacted.into());
        }
        if high > self.last + 1 {
            return Err(StorageError::Unavailable.into());
        }
        let limit = limit.into().unwrap_or(u64::MAX);
        let mut stmt = self
            .db
            .prepare_cached("SELECT data FROM log WHERE idx>=? AND idx<? ORDER BY idx")
            .map_err(error)?;
        let mut rows = stmt.query(params![low, high]).map_err(error)?;
        let mut out = Vec::new();
        let mut size = 0;
        while let Some(row) = rows.next().map_err(error)? {
            let raw: Vec<u8> = row.get(0).map_err(error)?;
            size += raw.len() as u64;
            if !out.is_empty() && size > limit {
                break;
            }
            out.push(Entry::decode(raw.as_slice()).map_err(error)?);
        }
        Ok(out)
    }
    fn snapshot(&self, _: u64, _: u64) -> raft::Result<Snapshot> {
        Err(StorageError::SnapshotTemporarilyUnavailable.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use privchat::regional::Image;
    use std::path::PathBuf;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "privchat-raft-{}-{:?}-{}",
                std::process::id(),
                std::thread::current().id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path.join("raft.sqlite"))
        }
        fn open(&self) -> Disk {
            Disk::open(&self.0, "group/1", vec![1, 2, 3]).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
        }
    }
    fn entry(index: u64, term: u64) -> Entry {
        Entry {
            index,
            term,
            data: serde_json::to_vec(&Image::Rejected).unwrap(),
            ..Default::default()
        }
    }

    #[test]
    fn committed_before_apply_recovers_without_pts() {
        let file = Fixture::new();
        {
            let mut disk = file.open();
            assert!(Disk::open(&file.0, "group/1", vec![1, 2, 3]).is_err());
            disk.persist(
                &[entry(1, 1), entry(2, 1)],
                Some(HardState {
                    term: 1,
                    vote: 1,
                    commit: 1,
                }),
            )
            .unwrap();
            assert!(disk.apply(&[entry(2, 1)]).is_err());
        }
        assert!(Disk::open(&file.0, "other/1", vec![1, 2, 3]).is_err());
        let mut d = file.open();
        assert_eq!((d.hard.vote, d.hard.commit, d.applied), (1, 1, 0));
        let committed = d
            .entries(1, 2, None, GetEntriesContext::empty(false))
            .unwrap();
        d.apply(&committed).unwrap();
        assert!(d.persist(&[entry(1, 2)], None).is_err());
        d.persist(
            &[entry(2, 2)],
            Some(HardState {
                term: 2,
                vote: 2,
                commit: 2,
            }),
        )
        .unwrap();
        assert_eq!(d.term(2).unwrap(), 2);
        assert_eq!(
            d.db.query_row("SELECT count(*) FROM timeline", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(d);
        let d = file.open();
        assert_eq!((d.hard.commit, d.applied), (2, 1));
        assert_eq!(
            d.entries(1, 3, Some(0), GetEntriesContext::empty(false))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn missing_committed_prefix_fails_closed() {
        let file = Fixture::new();
        let mut disk = file.open();
        disk.persist(
            &[entry(1, 1)],
            Some(HardState {
                term: 1,
                vote: 1,
                commit: 1,
            }),
        )
        .unwrap();
        disk.db.execute("DELETE FROM log WHERE idx=1", []).unwrap();
        drop(disk);
        assert!(Disk::open(&file.0, "group/1", vec![1, 2, 3]).is_err());
    }
}
