//! The retained suffix is replayable from a PG-backed Raft checkpoint.
//! Only an ordered leader checkpoint certifies an already durable prefix.
use anyhow::{ensure, Result};
use prost::Message as _;
use raft::{prelude::*, GetEntriesContext, Storage, StorageError};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

use super::shard;

// Keep pressure sampling off the full suffix, even when PG is stalled.
// Marks are disposable, local to the writer connection and never archived.
const BYTE_STRIDE: u64 = 64;
const BYTE_RANGE: &str = "SELECT COALESCE(sum(length(data)),0) FROM log WHERE idx>?1 AND idx<=?2";

fn byte_range(db: &Connection, after: u64, through: u64) -> Result<u64> {
    Ok(db
        .prepare_cached(BYTE_RANGE)?
        .query_row([after, through], |r| r.get(0))?)
}

fn byte_mark(db: &Connection, index: u64) -> Result<u64> {
    Ok(db
        .prepare_cached("SELECT total FROM temp.byte_marks WHERE idx=?")?
        .query_row([index], |r| r.get(0))?)
}

pub struct Disk {
    pub owner: shard::Binding,
    db: Connection,
    pub members: ConfState,
    pub anchor: Snapshot,
    cluster: String,
    last: u64,
    pub hard: HardState,
    pub applied: u64,
    // The applied prefix is immutable. A new election may change hard.term
    // long before the first entry in that term has been applied.
    applied_term: u64,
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
            ensure!(version <= 3, "unrecognized voter journal version");
            if version >= 1 {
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
            CREATE TABLE IF NOT EXISTS head_versions(channel INTEGER PRIMARY KEY,epoch INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS heads(channel INTEGER PRIMARY KEY,pts INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS timeline(channel INTEGER,pts INTEGER,idx INTEGER UNIQUE,PRIMARY KEY(channel,pts));")?;
        let mode: String = db.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        ensure!(
            mode.eq_ignore_ascii_case("wal"),
            "voter requires SQLite WAL"
        );
        let tx = db.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO state(id,identity,hard,applied) VALUES(1,?,x'',0)",
            [identity],
        )?;
        let (saved, raw, applied): (String, Vec<u8>, u64) = tx.query_row(
            "SELECT identity,hard,applied FROM state WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        ensure!(
            identity == saved,
            "refusing different cluster, voter set or node identity on an existing journal"
        );
        let v: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if v < 2 {
            tx.execute_batch("ALTER TABLE state ADD COLUMN coordinator BLOB NOT NULL DEFAULT x'00000000000000000000000000000000'; PRAGMA user_version=2;")?;
        }
        // Older journals did not classify pending authorization changes.
        // Require projection through the entire old prefix on upgrade.
        if v < 3 {
            tx.execute_batch(
                "ALTER TABLE state ADD COLUMN read_floor INTEGER NOT NULL DEFAULT 0;
                UPDATE state SET read_floor=applied;
                PRAGMA user_version=3;",
            )?;
        }
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS timeline_by_channel_index ON timeline(channel,idx,pts)",
        )?;
        let owner = shard::decode(&tx.query_row(
            "SELECT coordinator FROM state WHERE id=1",
            [],
            |r| r.get::<_, Vec<u8>>(0),
        )?)?;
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
        tx.execute_batch(
            "CREATE TEMP TABLE byte_marks(idx INTEGER PRIMARY KEY,total INTEGER NOT NULL)",
        )?;
        if last / BYTE_STRIDE > floor / BYTE_STRIDE {
            tx.execute(
                "INSERT INTO temp.byte_marks
                 SELECT idx,total FROM (
                    SELECT idx,sum(length(data)) OVER (ORDER BY idx ROWS UNBOUNDED PRECEDING) AS total
                    FROM log
                 ) WHERE idx % ?1 = 0",
                [BYTE_STRIDE],
            )?;
        }
        let applied_term = if applied == floor {
            anchor.get_metadata().term
        } else {
            tx.query_row("SELECT term FROM log WHERE idx=?", [applied], |r| r.get(0))?
        };
        tx.commit()?;
        Ok(Self {
            applied_term,
            db,
            owner,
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
                && (s.data.len() == cluster.len() + 32 || s.data.len() == cluster.len() + 48)
                && s.data.starts_with(cluster.as_bytes()),
            "invalid PostgreSQL checkpoint"
        );
        Ok(())
    }
    pub fn pending_bytes(&self, pos: u64) -> Result<u64> {
        let start = pos.max(self.floor());
        if start >= self.last {
            return Ok(0);
        }
        let first = (start / BYTE_STRIDE + 1) * BYTE_STRIDE;
        let last = self.last / BYTE_STRIDE * BYTE_STRIDE;
        if last <= first {
            return byte_range(&self.db, start, self.last);
        }
        // Only differences between retained marks matter. Compaction can
        // remove their common prefix without rewriting any later marks.
        let middle = byte_mark(&self.db, last)?
            .checked_sub(byte_mark(&self.db, first)?)
            .ok_or_else(|| anyhow::anyhow!("regressing Raft byte marks"))?;
        Ok(byte_range(&self.db, start, first)? + middle + byte_range(&self.db, last, self.last)?)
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
                || e.context.starts_with(shard::BIND)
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
        let owner = if s.data.len() == self.cluster.len() + 48 {
            shard::decode(&s.data[self.cluster.len()..self.cluster.len() + 16])?
        } else {
            (0, 0)
        };
        ensure!(
            owner == self.owner || owner.0 > self.owner.0,
            "stale snapshot binding"
        );
        hs.commit = m.index;
        let cs = m.get_conf_state().clone();
        let tx = self.db.transaction()?;
        tx.execute_batch(
            "DELETE FROM log; DELETE FROM temp.byte_marks; DELETE FROM head_versions; DELETE FROM timeline; DELETE FROM heads;",
        )?;
        tx.execute(
            "UPDATE raft_meta SET members=?,anchor=? WHERE id=1",
            params![cs.encode_to_vec(), s.encode_to_vec()],
        )?;
        tx.execute(
            "UPDATE state SET hard=?1,applied=?2,read_floor=?2,coordinator=?3 WHERE id=1",
            params![hs.encode_to_vec(), m.index, shard::encode(owner)],
        )?;
        tx.commit()?;
        self.owner = owner;
        self.applied = m.index;
        self.applied_term = m.term;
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
    // A commit-only Ready may be recovered from a previously FULL-synced
    // log after a fresh quorum confirms the prefix. Never infer commitment
    // from the presence of an entry, even on a previously serving voter.
    pub(super) fn save_ready(
        &mut self,
        must_sync: bool,
        entries: &[Entry],
        hs: Option<HardState>,
        applied: &[Entry],
        configs: &std::collections::BTreeMap<u64, ConfState>,
    ) -> Result<bool> {
        let replayable = !must_sync
            && entries.is_empty()
            && configs.is_empty()
            && hs.as_ref().is_none_or(|h| {
                h.term == self.hard.term && h.vote == self.hard.vote && h.commit <= self.last
            })
            && !applied.is_empty()
            && applied.iter().all(|e| {
                e.index <= self.last
                    && e.get_entry_type() == EntryType::EntryNormal
                    && !e.data.is_empty()
                    && shard::Ticket::unpack(&e.context)
                        .is_ok_and(|(_, ctx)| super::routes::epoch(ctx).is_ok())
            });
        if !replayable {
            self.save(entries, hs, applied, configs)?;
            return Ok(false);
        }
        // Exclusive connection. Keep the cursor and every derived index in
        // one atomic WAL transaction. Restore FULL even on validation errors,
        // and fail the voter before any response if either operation fails.
        self.db.execute_batch("PRAGMA synchronous=NORMAL")?;
        let saved = self.save(entries, hs, applied, configs);
        self.db.execute_batch("PRAGMA synchronous=FULL")?;
        saved?;
        Ok(true)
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
            if e.index <= self.last {
                tx.execute("DELETE FROM log WHERE idx>=?", [e.index])?;
                tx.execute("DELETE FROM temp.byte_marks WHERE idx>=?", [e.index])?;
            }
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
                if e.index % BYTE_STRIDE == 0 {
                    let previous = e.index - BYTE_STRIDE;
                    let base = if previous > self.anchor.get_metadata().index {
                        byte_mark(&tx, previous)?
                    } else {
                        0
                    };
                    let total = base + byte_range(&tx, previous, e.index)?;
                    tx.execute("INSERT INTO temp.byte_marks VALUES(?,?)", [e.index, total])?;
                }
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
        let mut floor = 0;
        for e in applied {
            ensure!(
                e.index == self.applied + 1 && e.index <= self.hard.commit,
                "non-contiguous apply"
            );
            let (ticket, ctx) = shard::Ticket::unpack(&e.context)?;
            if let Some(t) = ticket {
                ensure!(
                    t.owner == self.owner && t.term == e.term,
                    "unfenced shard command"
                );
            }
            // Only ordinary messages, empty Raft no-ops and checkpoints
            // covering a persisted prefix may bypass the SQL read barrier.
            if e.get_entry_type() != EntryType::EntryNormal
                || (e.data.is_empty()
                    && !ctx.is_empty()
                    && !e.context.starts_with(super::CHECKPOINT))
            {
                floor = e.index;
            }
            if let Some(data) = e.context.strip_prefix(shard::BIND) {
                let owner = shard::decode(data)?;
                ensure!(
                    owner.0 > self.owner.0 && owner.1 > 0 && e.data.is_empty(),
                    "stale coordinator"
                );
                tx.execute(
                    "UPDATE state SET coordinator=? WHERE id=1",
                    [shard::encode(owner)],
                )?;
                self.owner = owner;
            } else if e.get_entry_type() == EntryType::EntryConfChangeV2 {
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
                    data: [
                        self.cluster.as_bytes(),
                        &shard::encode(self.owner),
                        &cert[8..],
                    ]
                    .concat(),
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
                tx.execute("DELETE FROM temp.byte_marks WHERE idx<=?", [index])?;
                tx.execute("DELETE FROM timeline WHERE idx<=?", [index])?;
                tx.execute_batch("DELETE FROM heads; DELETE FROM head_versions WHERE channel NOT IN (SELECT channel FROM timeline); INSERT INTO heads SELECT channel,max(pts) FROM timeline GROUP BY channel;")?;
            } else if !e.data.is_empty() {
                let image: privchat::regional::Image = serde_json::from_slice(&e.data)?;
                image.validate()?;
                if !matches!(&image,privchat::regional::Image::V1(event) if event.message.is_some() && event.revoke.is_none() && event.rename.is_none())
                {
                    floor = e.index;
                }
                let Some((id, pts)) = image.position() else {
                    self.applied = e.index;
                    continue;
                };
                let epoch = super::routes::epoch(ctx)?;
                let prev: i64 = tx
                    .query_row(
                        "SELECT epoch FROM head_versions WHERE channel=?",
                        [id],
                        |r| r.get(0),
                    )
                    .optional()?
                    .unwrap_or(0);
                ensure!(epoch >= prev, "partition epoch regressed");
                if epoch > prev {
                    tx.execute(
                        "INSERT OR REPLACE INTO head_versions VALUES(?,?)",
                        params![id, epoch],
                    )?;
                    tx.execute("DELETE FROM heads WHERE channel=?", [id])?;
                }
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
        tx.execute(
            "UPDATE state SET applied=?,read_floor=max(read_floor,?) WHERE id=1",
            [self.applied, floor],
        )?;
        tx.commit()?;
        self.applied_term = applied.last().expect("nonempty applied batch").term;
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
        if i == self.applied {
            return Ok(self.applied_term);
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
    fn only_replayable_apply_can_skip_sync_and_errors_restore_full() -> Result<()> {
        let f = Fixture::new();
        let mut d = f.open();
        let cfg = Default::default();
        let entries = [entry(1, 1), entry(2, 1), entry(3, 1)];
        let mut h = HardState {
            term: 1,
            vote: 1,
            ..Default::default()
        };
        assert!(!d.save_ready(false, &entries, Some(h.clone()), &[], &cfg)?);
        h.commit = 1;
        assert!(!d.save_ready(true, &[], Some(h.clone()), &entries[..1], &cfg)?);
        h.term = 2;
        h.vote = 2;
        h.commit = 2;
        assert!(!d.save_ready(false, &[], Some(h.clone()), &entries[1..2], &cfg)?);
        h.commit = 3;
        d.db.execute_batch("CREATE TEMP TRIGGER fail_apply BEFORE UPDATE OF applied ON state BEGIN SELECT RAISE(ABORT,'injected'); END;")?;
        assert!(d
            .save_ready(false, &[], Some(h), &entries[2..], &cfg)
            .is_err());
        assert_eq!(
            d.db.query_row("PRAGMA synchronous", [], |r| r.get::<_, u64>(0))?,
            2
        );
        drop(d);
        let mut d = f.open();
        assert_eq!(
            (d.hard.term, d.hard.vote, d.hard.commit, d.applied),
            (2, 2, 2, 2)
        );
        let mut h = d.hard.clone();
        h.commit = 3;
        assert!(d.save_ready(false, &[], Some(h), &entries[2..], &cfg)?);
        assert_eq!(
            d.db.query_row("PRAGMA synchronous", [], |r| r.get::<_, u64>(0))?,
            2
        );
        assert_eq!(
            d.db.query_row("PRAGMA fullfsync", [], |r| r.get::<_, u64>(0))?,
            1
        );
        Ok(())
    }

    fn verify_bytes(disk: &Disk) -> Result<()> {
        for pos in [
            0,
            1,
            63,
            64,
            65,
            128,
            129,
            191,
            192,
            255,
            256,
            257,
            disk.floor(),
            disk.last - 1,
            disk.last,
            disk.last + 1,
        ] {
            let expected: u64 = disk.db.query_row(
                "SELECT coalesce(sum(length(data)),0) FROM log WHERE idx>?",
                [pos],
                |r| r.get(0),
            )?;
            assert_eq!(disk.pending_bytes(pos)?, expected, "pending after {pos}");
        }
        Ok(())
    }

    #[test]
    fn byte_marks_track_conflicts_compaction_reopen_and_snapshot() -> Result<()> {
        let file = Fixture::new();
        let mut disk = file.open();
        let mut log: Vec<_> = (1..=512).map(|i| entry(i, 1)).collect();
        disk.persist(&log, None)?;
        verify_bytes(&disk)?;
        // Replace entries on both sides of an exact block boundary with
        // different encoded lengths, dropping the old uncommitted tail.
        log.truncate(126);
        log.extend((127..=395).map(|i| entry(i, 2)));
        log[169].data.clear();
        log[169].context = [super::super::CHECKPOINT, &135u64.to_be_bytes(), &[42; 32]].concat();
        let hs = HardState {
            term: 2,
            vote: 1,
            commit: 395,
        };
        disk.persist(&log[126..], Some(hs.clone()))?;
        verify_bytes(&disk)?;
        disk.apply(&log)?;
        assert_eq!(disk.floor(), 135);
        verify_bytes(&disk)?;
        drop(disk);
        let disk = file.open();
        verify_bytes(&disk)?;

        let target = Fixture::new();
        let mut peer = target.open();
        peer.persist(&(1..=512).map(|i| entry(i, 1)).collect::<Vec<_>>(), None)?;
        peer.install(disk.snapshot(135, 2)?, hs.clone())?;
        assert_eq!(peer.pending_bytes(0)?, 0);
        peer.flush(&log[135..], Some(hs), &log[135..])?;
        verify_bytes(&peer)
    }

    #[test]
    fn pending_byte_scan_is_bounded_by_two_partial_blocks() -> Result<()> {
        use rusqlite::StatementStatus::VmStep;
        let file = Fixture::new();
        let mut disk = file.open();
        let mut entries: Vec<_> = (1..=8191).map(|i| entry(i, 1)).collect();
        for e in &mut entries {
            e.context = vec![1; (e.index % 251) as usize];
        }
        disk.persist(&entries, None)?;
        verify_bytes(&disk)?;
        let steps = |pos| -> Result<i32> {
            disk.db.prepare_cached(BYTE_RANGE)?.reset_status(VmStep);
            let n = disk.pending_bytes(pos)?;
            assert!(n > 0);
            Ok(disk.db.prepare_cached(BYTE_RANGE)?.get_status(VmStep))
        };
        let near = steps(8192 - 256)?;
        let far = steps(0)?;
        assert!(
            near > 0 && far <= near + 10,
            "VM steps near={near} far={far}"
        );
        println!("pending range SQLite VM steps: near={near} far={far}");
        Ok(())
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
        assert_eq!(d.term(d.applied).unwrap(), 1);
        assert_eq!(d.applied_term, 1);
        assert_eq!(d.hard.term, 2);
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
        assert_eq!(peer.applied_term, 1);
        assert!(peer.install(s, hs.clone()).is_err());
        peer.flush(&entries[1..], Some(hs), &entries[1..]).unwrap();
        assert_eq!((peer.floor(), peer.applied), (1, 3));
        assert_eq!(peer.applied_term, 2);
    }
}
