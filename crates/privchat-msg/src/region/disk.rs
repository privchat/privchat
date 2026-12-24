//! The retained suffix is replayable from a PG-backed Raft checkpoint.
//! Only an ordered leader checkpoint certifies an already durable prefix.
use anyhow::{ensure, Result};
use prost::Message as _;
use raft::{prelude::*, GetEntriesContext, Storage, StorageError};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

pub struct Disk {
    db: Connection,
    pub members: ConfState,
    pub anchor: Snapshot,
    cluster: String,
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
        let existing = path.exists();
        let mut db = Connection::open(path)?;
        if existing {
            let n: i64 = db.query_row("SELECT count(*) FROM state WHERE id=1", [], |r| r.get(0))?;
            ensure!(n == 1, "journal missing identity");
            let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            ensure!(
                version == 0 || version == 1,
                "unrecognized voter journal version"
            );
            if version == 1 {
                let n: i64 =
                    db.query_row("SELECT count(*) FROM raft_meta WHERE id=1", [], |r| {
                        r.get(0)
                    })?;
                ensure!(n == 1, "missing voting configuration");
            }
        }
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            PRAGMA fullfsync=ON; PRAGMA busy_timeout=5000;
            CREATE TABLE IF NOT EXISTS raft_meta(id INTEGER PRIMARY KEY, members BLOB NOT NULL,anchor BLOB NOT NULL);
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
        tx.execute_batch("PRAGMA user_version=1")?;
        let hard = HardState::decode(raw.as_slice())?;
        let cluster = identity
            .rsplit_once('/')
            .map(|v| v.0)
            .unwrap_or(identity)
            .to_string();
        let mut members = ConfState::default();
        members.set_voters(voters);
        tx.execute(
            "INSERT OR IGNORE INTO raft_meta VALUES(1,?,x'')",
            [members.encode_to_vec()],
        )?;
        let (cs, snap): (Vec<u8>, Vec<u8>) =
            tx.query_row("SELECT members,anchor FROM raft_meta WHERE id=1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        let members = ConfState::decode(cs.as_slice())?;
        ensure!(!members.voters.is_empty(), "missing voter set");
        let anchor = Snapshot::decode(snap.as_slice())?;
        let floor = anchor.get_metadata().index;
        if floor != 0 {
            Self::validate_snapshot(&anchor, &cluster)?;
        }
        let (first, last, count): (Option<u64>, Option<u64>, u64) =
            tx.query_row("SELECT min(idx),max(idx),count(*) FROM log", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        let last = last.unwrap_or(floor);
        ensure!(
            first.is_none_or(|v| v == floor + 1)
                && last == floor + count
                && floor <= applied
                && applied <= hard.commit
                && hard.commit <= last,
            "incomplete durable Raft prefix"
        );
        tx.commit()?;
        Ok(Self {
            db,
            anchor,
            cluster,
            members,
            last,
            hard,
            applied,
            _lock: lock,
        })
    }
    fn validate_snapshot(s: &Snapshot, cluster: &str) -> Result<()> {
        let m = s.get_metadata();
        ensure!(
            m.index > 0
                && m.term > 0
                && !m.get_conf_state().voters.is_empty()
                && s.data.len() == cluster.len() + 32
                && s.data.starts_with(cluster.as_bytes()),
            "invalid PostgreSQL checkpoint"
        );
        Ok(())
    }
    pub fn pending_bytes(&self, pos: u64) -> Result<u64> {
        Ok(self.db.query_row(
            "SELECT COALESCE(sum(length(data)),0) FROM log WHERE idx>?",
            [pos],
            |r| r.get(0),
        )?)
    }
    pub fn can_archive(&self, pos: u64) -> Result<bool> {
        if pos <= self.floor() || pos > self.applied || self.applied - pos > 64 {
            return Ok(false);
        }
        let mut stmt = self
            .db
            .prepare("SELECT data FROM log WHERE idx>? AND idx<=?")?;
        let mut rows = stmt.query([pos, self.applied])?;
        while let Some(row) = rows.next()? {
            let data: Vec<u8> = row.get(0)?;
            let e = Entry::decode(data.as_slice())?;
            if e.get_entry_type() != EntryType::EntryNormal
                || e.context.starts_with(super::CHECKPOINT)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
    pub fn floor(&self) -> u64 {
        self.anchor.get_metadata().index
    }
    // Never acknowledge installation before the journal, hard state and
    // membership are durable together. A new leader checks PG before serving.
    pub fn install(&mut self, s: Snapshot, mut hs: HardState) -> Result<()> {
        Self::validate_snapshot(&s, &self.cluster)?;
        let m = s.get_metadata();
        ensure!(
            m.index > self.hard.commit && hs.term >= self.hard.term && hs.term >= m.term,
            "stale snapshot"
        );
        hs.commit = m.index;
        let cs = m.get_conf_state().clone();
        let tx = self.db.transaction()?;
        tx.execute_batch("DELETE FROM log; DELETE FROM timeline; DELETE FROM heads;")?;
        tx.execute(
            "UPDATE raft_meta SET members=?,anchor=? WHERE id=1",
            params![cs.encode_to_vec(), s.encode_to_vec()],
        )?;
        tx.execute(
            "UPDATE state SET hard=?,applied=? WHERE id=1",
            params![hs.encode_to_vec(), m.index],
        )?;
        tx.commit()?;
        self.applied = m.index;
        self.last = m.index;
        self.members = cs;
        self.hard = hs;
        self.anchor = s;
        Ok(())
    }
    #[cfg(test)]
    fn flush(&mut self, entries: &[Entry], hs: Option<HardState>, applied: &[Entry]) -> Result<()> {
        self.save(entries, hs, applied, &std::collections::BTreeMap::new())
    }
    #[cfg(test)]
    fn persist(&mut self, entries: &[Entry], hs: Option<HardState>) -> Result<()> {
        self.flush(entries, hs, &[])
    }
    #[cfg(test)]
    fn apply(&mut self, entries: &[Entry]) -> Result<()> {
        self.flush(&[], None, entries)
    }
    pub fn save(
        &mut self,
        entries: &[Entry],
        hs: Option<HardState>,
        applied: &[Entry],
        configs: &std::collections::BTreeMap<u64, ConfState>,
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
                    e.index == self.last + 1
                        && matches!(
                            e.get_entry_type(),
                            EntryType::EntryNormal | EntryType::EntryConfChangeV2
                        ),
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
            if e.get_entry_type() == EntryType::EntryConfChangeV2 {
                let cs = configs
                    .get(&e.index)
                    .ok_or_else(|| anyhow::anyhow!("missing applied membership"))?;
                self.members = cs.clone();
                tx.execute(
                    "UPDATE raft_meta SET members=? WHERE id=1",
                    [cs.encode_to_vec()],
                )?;
            } else if let Some(cert) = e.context.strip_prefix(super::CHECKPOINT) {
                ensure!(
                    e.data.is_empty() && cert.len() == 40,
                    "invalid checkpoint entry"
                );
                let index = u64::from_be_bytes(cert[..8].try_into()?);
                ensure!(
                    index > 0 && index < e.index && index >= self.anchor.get_metadata().index,
                    "invalid checkpoint range"
                );
                let term = if self.anchor.get_metadata().index == index {
                    self.anchor.get_metadata().term
                } else {
                    tx.query_row("SELECT term FROM log WHERE idx=?", [index], |r| r.get(0))?
                };
                self.anchor = Snapshot {
                    data: [self.cluster.as_bytes(), &cert[8..]].concat(),
                    metadata: Some(SnapshotMetadata {
                        index,
                        term,
                        conf_state: Some(self.members.clone()),
                    }),
                };
                tx.execute(
                    "UPDATE raft_meta SET anchor=? WHERE id=1",
                    [self.anchor.encode_to_vec()],
                )?;
                tx.execute("DELETE FROM log WHERE idx<=?", [index])?;
                tx.execute("DELETE FROM timeline WHERE idx<=?", [index])?;
                tx.execute_batch("DELETE FROM heads; INSERT INTO heads SELECT channel,max(pts) FROM timeline GROUP BY channel;")?;
            } else if !e.data.is_empty() {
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
        Ok(self.floor() + 1)
    }
    fn last_index(&self) -> raft::Result<u64> {
        Ok(self.last)
    }
    fn term(&self, i: u64) -> raft::Result<u64> {
        if i < self.floor() {
            return Err(StorageError::Compacted.into());
        }
        if i == self.floor() {
            return Ok(self.anchor.get_metadata().term);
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
        if low <= self.floor() {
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
    fn snapshot(&self, request: u64, to: u64) -> raft::Result<Snapshot> {
        let cs = self.anchor.get_metadata().get_conf_state();
        if self.floor() > 0
            && self.floor() >= request
            && (cs.voters.contains(&to)
                || cs.learners.contains(&to)
                || cs.voters_outgoing.contains(&to))
        {
            return Ok(self.anchor.clone());
        }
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

    #[test]
    fn missing_membership_must_not_bootstrap_old_voters() {
        let file = Fixture::new();
        file.open().db.execute("DELETE FROM raft_meta", []).unwrap();
        assert!(Disk::open(&file.0, "group/1", vec![1, 2, 3]).is_err());
    }
    #[test]
    fn delayed_checkpoint_retains_concurrent_suffix_and_installs() {
        let file = Fixture::new();
        let mut d = file.open();
        let mut marker = entry(3, 2);
        marker.data.clear();
        marker.context = [super::super::CHECKPOINT, &1u64.to_be_bytes(), &[42; 32]].concat();
        let entries = [entry(1, 1), entry(2, 2), marker];
        let hs = HardState {
            term: 2,
            vote: 1,
            commit: 3,
        };
        d.flush(&entries, Some(hs.clone()), &entries).unwrap();
        drop(d);
        let d = file.open();
        assert_eq!(
            (
                d.first_index().unwrap(),
                d.term(1).unwrap(),
                d.last_index().unwrap()
            ),
            (2, 1, 3)
        );
        assert!(d.snapshot(1, 9).is_err());
        let s = d.snapshot(1, 2).unwrap();
        let target = Fixture::new();
        let mut peer = target.open();
        peer.install(s.clone(), hs.clone()).unwrap();
        assert!(peer.install(s, hs.clone()).is_err());
        peer.flush(&entries[1..], Some(hs), &entries[1..]).unwrap();
        assert_eq!((peer.floor(), peer.applied), (1, 3));
    }
}
