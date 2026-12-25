//! Native Raft WAL with a rebuildable, process-local timeline index.
use super::{regional, routes, shard, wal, CHECKPOINT};
use anyhow::{ensure, Context, Result};
use prost::Message as _;
use raft::{prelude::*, GetEntriesContext, Storage, StorageError};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, RwLock, Weak},
};

type Shared = Arc<RwLock<View>>;
static OPEN: LazyLock<Mutex<BTreeMap<PathBuf, Weak<RwLock<View>>>>> =
    LazyLock::new(Default::default);
pub(super) fn view(path: &Path) -> Result<Shared> {
    OPEN.lock()
        .unwrap()
        .get(path)
        .and_then(Weak::upgrade)
        .context("Raft journal not open")
}

pub(super) struct View {
    pub log: wal::Index,
    pub timeline: BTreeMap<u64, Channel>,
}
#[derive(Default)]
pub(super) struct Channel {
    pub epoch: i64,
    pub positions: BTreeMap<u64, u64>, // PTS -> log index
}
impl View {
    fn rebuild(log: wal::Index) -> Result<Self> {
        let mut view = Self {
            log,
            timeline: Default::default(),
        };
        for i in view.log.floor() + 1..=view.log.state.applied {
            let entry = view.log.entry(i)?;
            if let Some((channel, pts, epoch)) = position(&entry)? {
                view.add(channel, pts, epoch, i)?;
            }
        }
        Ok(view)
    }
    fn add(&mut self, channel: u64, pts: u64, epoch: i64, index: u64) -> Result<()> {
        let ch = self.timeline.entry(channel).or_default();
        ensure!(epoch >= ch.epoch, "partition epoch regressed");
        if epoch > ch.epoch {
            ch.positions.clear();
            ch.epoch = epoch;
        }
        ensure!(
            ch.positions
                .last_key_value()
                .is_none_or(|(p, _)| p.checked_add(1) == Some(pts)),
            "noncontiguous timeline"
        );
        ch.positions.insert(pts, index);
        Ok(())
    }
}
fn position(entry: &Entry) -> Result<Option<(u64, u64, i64)>> {
    if entry.data.is_empty() || entry.get_entry_type() != EntryType::EntryNormal {
        return Ok(None);
    }
    let image: regional::Image = serde_json::from_slice(&entry.data)?;
    image.validate()?;
    let Some((ch, pts)) = image.position() else {
        return Ok(None);
    };
    Ok(Some((
        ch.try_into()?,
        pts.try_into()?,
        routes::epoch(shard::Ticket::unpack(&entry.context)?.1)?,
    )))
}

struct OwnerLock(std::fs::File);
impl Drop for OwnerLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}
pub struct Disk {
    pub owner: shard::Binding,
    pub members: ConfState,
    pub anchor: Snapshot,
    pub hard: HardState,
    pub applied: u64,
    pub(super) read_floor: u64,
    cluster: String,
    path: PathBuf,
    writer: wal::Wal,
    view: Shared,
    #[cfg(test)]
    pub fault: Arc<std::sync::atomic::AtomicU8>,
    _lock: OwnerLock,
}
impl Drop for Disk {
    fn drop(&mut self) {
        OPEN.lock().unwrap().remove(&self.path);
    }
}
fn error(e: anyhow::Error) -> raft::Error {
    StorageError::Other(e.into()).into()
}
impl Disk {
    pub fn open(path: &Path, identity: &str, voters: Vec<u64>) -> Result<Self> {
        let dir = path.parent().context("missing journal directory")?;
        std::fs::create_dir_all(dir)?;
        for name in [
            "raft.sqlite",
            "raft.sqlite-wal",
            "append.sqlite",
            "append.sqlite-wal",
        ] {
            ensure!(!dir.join(name).try_exists()?,"legacy SQLite Raft directory; preserve the complete voter and restore from a verified native peer");
        }
        let owner = dir.join("owner");
        ensure!(
            path.try_exists()? || !owner.try_exists()?,
            "missing voter journal"
        );
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(owner)?;
        fs2::FileExt::try_lock_exclusive(&lock)?;
        let lock = OwnerLock(lock);
        let mut members = ConfState::default();
        members.set_voters(voters);
        let initial = wal::State {
            identity: identity.into(),
            members,
            owner: shard::encode((0, 0)).to_vec(),
            ..Default::default()
        };
        let (writer, index) = wal::Wal::open(path, initial)?;
        let cluster = identity
            .rsplit_once('/')
            .map_or(identity, |x| x.0)
            .to_owned();
        let s = index.state.clone();
        if index.floor() > 0 {
            Self::validate_snapshot(&s.anchor, &cluster)?;
        }
        let owner = shard::decode(&s.owner)?;
        let view = Arc::new(RwLock::new(View::rebuild(index)?));
        OPEN.lock()
            .unwrap()
            .insert(path.into(), Arc::downgrade(&view));
        Ok(Self {
            owner,
            members: s.members,
            anchor: s.anchor,
            hard: s.hard,
            applied: s.applied,
            read_floor: s.read_floor,
            cluster,
            path: path.into(),
            writer,
            view,
            #[cfg(test)]
            fault: Default::default(),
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
    pub fn floor(&self) -> u64 {
        self.anchor.get_metadata().index
    }
    pub fn pending_bytes(&self, pos: u64) -> Result<u64> {
        self.view.read().unwrap().log.pending_bytes(pos)
    }
    pub fn can_archive(&self, pos: u64) -> Result<bool> {
        if pos <= self.floor() || pos > self.applied || self.applied - pos > 64 {
            return Ok(false);
        }
        let view = self.view.read().unwrap();
        for i in pos + 1..=self.applied {
            let e = view.log.entry(i)?;
            if e.get_entry_type() != EntryType::EntryNormal
                || e.context.starts_with(CHECKPOINT)
                || e.context.starts_with(shard::BIND)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn publish(&mut self, s: wal::State) -> Result<()> {
        self.owner = shard::decode(&s.owner)?;
        self.hard = s.hard;
        self.members = s.members;
        self.anchor = s.anchor;
        self.applied = s.applied;
        self.read_floor = s.read_floor;
        Ok(())
    }
    pub fn install(&mut self, snapshot: Snapshot, mut hs: HardState) -> Result<()> {
        Self::validate_snapshot(&snapshot, &self.cluster)?;
        let m = snapshot.get_metadata();
        ensure!(
            m.index > self.hard.commit && hs.term >= self.hard.term && hs.term >= m.term,
            "stale snapshot"
        );
        let owner = if snapshot.data.len() == self.cluster.len() + 48 {
            shard::decode(&snapshot.data[self.cluster.len()..self.cluster.len() + 16])?
        } else {
            (0, 0)
        };
        ensure!(
            owner == self.owner || owner.0 > self.owner.0,
            "stale snapshot binding"
        );
        hs.commit = m.index;
        let state = wal::State {
            identity: self.view.read().unwrap().log.state.identity.clone(),
            hard: hs,
            members: m.get_conf_state().clone(),
            owner: shard::encode(owner).to_vec(),
            last: m.index,
            applied: m.index,
            read_floor: m.index,
            anchor: snapshot,
        };
        let index = self.writer.compact(state.clone(), None, &[])?;
        *self.view.write().unwrap() = View::rebuild(index)?;
        self.publish(state)
    }
    pub(super) fn save_ready(
        &mut self,
        must_sync: bool,
        entries: &[Entry],
        hs: Option<HardState>,
        applied: &[Entry],
        configs: &BTreeMap<u64, ConfState>,
    ) -> Result<bool> {
        let replayable = !must_sync
            && entries.is_empty()
            && configs.is_empty()
            && hs
                .as_ref()
                .is_none_or(|h| h.term == self.hard.term && h.vote == self.hard.vote)
            && !applied.is_empty()
            && applied.iter().all(|e| {
                e.get_entry_type() == EntryType::EntryNormal
                    && !e.data.is_empty()
                    && shard::Ticket::unpack(&e.context)
                        .is_ok_and(|(_, ctx)| routes::epoch(ctx).is_ok())
            });
        self.commit(entries, hs, applied, configs, !replayable)?;
        Ok(replayable)
    }
    #[cfg(test)]
    pub fn save(
        &mut self,
        entries: &[Entry],
        hs: Option<HardState>,
        applied: &[Entry],
        configs: &BTreeMap<u64, ConfState>,
    ) -> Result<()> {
        self.commit(entries, hs, applied, configs, true)
    }
    fn commit(
        &mut self,
        entries: &[Entry],
        hs: Option<HardState>,
        applied: &[Entry],
        configs: &BTreeMap<u64, ConfState>,
        sync: bool,
    ) -> Result<()> {
        if entries.is_empty() && hs.is_none() && applied.is_empty() {
            return Ok(());
        }
        let view = self.view.read().unwrap();
        #[cfg(test)]
        {
            let start = std::time::Instant::now();
            loop {
                match self.fault.load(std::sync::atomic::Ordering::Acquire) {
                    0 => break,
                    1 if start.elapsed().as_secs() < 5 => {
                        std::thread::sleep(std::time::Duration::from_millis(1))
                    }
                    _ => anyhow::bail!("fixture journal failure"),
                }
            }
        }
        let mut state = view.log.state.clone();
        let start = entries.first().map(|e| e.index);
        if let Some(i) = start {
            ensure!(
                i > self.hard.commit && i <= state.last + 1,
                "invalid suffix replacement"
            );
            state.last = i - 1;
            let mut term = view.log.term(i - 1)?;
            for e in entries {
                ensure!(
                    e.index == state.last + 1
                        && e.term >= term
                        && e.term > 0
                        && matches!(
                            e.get_entry_type(),
                            EntryType::EntryNormal | EntryType::EntryConfChangeV2
                        ),
                    "invalid log entry"
                );
                state.last = e.index;
                term = e.term;
            }
        }
        if let Some(h) = hs {
            ensure!(
                self.hard.term <= h.term && self.hard.commit <= h.commit && h.commit <= state.last,
                "hard state regression"
            );
            ensure!(
                self.hard.term < h.term || self.hard.vote == 0 || self.hard.vote == h.vote,
                "vote changed within term"
            );
            state.hard = h;
        }
        let mut updates = Vec::new();
        let mut heads = BTreeMap::new();
        let mut owner = self.owner;
        for e in applied {
            ensure!(
                e.index == state.applied + 1 && e.index <= state.hard.commit,
                "non-contiguous apply"
            );
            if let Some(first) = start.filter(|first| e.index >= *first) {
                ensure!(
                    entries.get((e.index - first) as usize) == Some(e),
                    "applied entry mismatch"
                );
            } else {
                ensure!(&view.log.entry(e.index)? == e, "applied entry mismatch");
            }
            let (ticket, ctx) = shard::Ticket::unpack(&e.context)?;
            if let Some(t) = ticket {
                ensure!(
                    t.owner == owner && t.term == e.term,
                    "unfenced shard command"
                );
            }
            if e.get_entry_type() != EntryType::EntryNormal
                || (e.data.is_empty() && !ctx.is_empty() && !e.context.starts_with(CHECKPOINT))
            {
                state.read_floor = e.index;
            }
            if let Some(data) = e.context.strip_prefix(shard::BIND) {
                let next = shard::decode(data)?;
                ensure!(
                    next.0 > owner.0 && next.1 > 0 && e.data.is_empty(),
                    "stale coordinator"
                );
                owner = next;
                state.owner = data.to_vec();
            } else if e.get_entry_type() == EntryType::EntryConfChangeV2 {
                state.members = configs
                    .get(&e.index)
                    .context("missing applied membership")?
                    .clone();
                ensure!(!state.members.voters.is_empty(), "empty voter set");
            } else if let Some(cert) = e.context.strip_prefix(CHECKPOINT) {
                ensure!(e.data.is_empty() && cert.len() == 40, "invalid checkpoint");
                let i = u64::from_be_bytes(cert[..8].try_into()?);
                ensure!(
                    i > 0 && i < e.index && i >= state.anchor.get_metadata().index,
                    "invalid checkpoint range"
                );
                let term = match start {
                    Some(first) if i >= first => entries[(i - first) as usize].term,
                    _ => view.log.term(i)?,
                };
                state.anchor = Snapshot {
                    data: [self.cluster.as_bytes(), &state.owner, &cert[8..]].concat(),
                    metadata: Some(SnapshotMetadata {
                        index: i,
                        term,
                        conf_state: Some(state.members.clone()),
                    }),
                };
            } else if !e.data.is_empty() {
                let image: regional::Image = serde_json::from_slice(&e.data)?;
                image.validate()?;
                if !matches!(&image, regional::Image::Delivered(_))
                    && !matches!(&image,regional::Image::V1(ev) if ev.message.is_some() && ev.revoke.is_none() && ev.rename.is_none())
                {
                    state.read_floor = e.index;
                }
                if let Some((id, pts)) = image.position() {
                    let id = u64::try_from(id)?;
                    let pts = u64::try_from(pts)?;
                    let epoch = routes::epoch(ctx)?;
                    let old = heads.get(&id).copied().or_else(|| {
                        view.timeline.get(&id).and_then(|ch| {
                            ch.positions.last_key_value().map(|(p, _)| (ch.epoch, *p))
                        })
                    });
                    ensure!(
                        old.is_none_or(|(version, p)| epoch > version
                            || (epoch == version && p.checked_add(1) == Some(pts))),
                        "conflicting timeline prefix"
                    );
                    heads.insert(id, (epoch, pts));
                    updates.push((id, pts, epoch, e.index));
                }
            }
            state.applied = e.index;
        }
        if state.anchor != self.anchor {
            let index = self
                .writer
                .compact(state.clone(), Some(&view.log), entries)?;
            drop(view);
            *self.view.write().unwrap() = View::rebuild(index)?;
        } else {
            drop(view);
            let delta = self.writer.append(state.clone(), entries, sync)?;
            let mut current = self.view.write().unwrap();
            current.log.update(delta)?;
            for (id, pts, epoch, i) in updates {
                current.add(id, pts, epoch, i)?;
            }
        }
        self.publish(state)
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
        Ok(self.view.read().unwrap().log.state.last)
    }
    fn term(&self, i: u64) -> raft::Result<u64> {
        if i < self.floor() {
            return Err(StorageError::Compacted.into());
        }
        if i > self.last_index()? {
            return Err(StorageError::Unavailable.into());
        }
        self.view.read().unwrap().log.term(i).map_err(error)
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
        if high > self.last_index()? + 1 {
            return Err(StorageError::Unavailable.into());
        }
        let view = self.view.read().unwrap();
        let mut result = Vec::new();
        let mut size = 0;
        let max = limit.into().unwrap_or(u64::MAX);
        for i in low..high {
            let e = view.log.entry(i).map_err(error)?;
            size += e.encoded_len() as u64;
            if !result.is_empty() && size > max {
                break;
            }
            result.push(e);
        }
        Ok(result)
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
pub struct Pause(Arc<std::sync::atomic::AtomicU8>);
#[cfg(test)]
impl Drop for Pause {
    fn drop(&mut self) {
        self.0.store(0, std::sync::atomic::Ordering::Release);
    }
}
#[cfg(test)]
impl Disk {
    pub fn pause(&self) -> Pause {
        self.fault.store(1, std::sync::atomic::Ordering::Release);
        Pause(self.fault.clone())
    }
}

#[cfg(test)]
impl Disk {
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
            Self(path.join("raft.wal"))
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

    fn verify_bytes(disk: &Disk) -> Result<()> {
        let last = disk.last_index()?;
        let mut expected = 0;
        assert_eq!(disk.pending_bytes(last + 1)?, 0);
        let view = disk.view.read().unwrap();
        for i in (disk.floor() + 1..=last).rev() {
            assert_eq!(disk.pending_bytes(i)?, expected);
            expected += view.log.raw(i)?.len() as u64;
        }
        assert_eq!(disk.pending_bytes(0)?, expected);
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

    #[cfg(unix)]
    #[test]
    fn duplicate_descriptor_does_not_delay_owner_handoff() {
        let file = Fixture::new();
        let disk = file.open();
        let inherited = disk._lock.0.try_clone().unwrap();
        assert!(Disk::open(&file.0, "group/1", vec![1, 2, 3]).is_err());
        drop(disk);
        let replacement = file.open();
        drop(inherited);
        assert!(Disk::open(&file.0, "group/1", vec![1, 2, 3]).is_err());
        drop(replacement);
        drop(file.open());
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
        assert!(d.view.read().unwrap().timeline.is_empty());
        drop(d);
        let d = file.open();
        assert_eq!((d.hard.commit, d.applied), (2, 1));
        assert_eq!(d.term(1).unwrap(), 1);
        assert_eq!(d.term(2).unwrap(), 2);
    }
    #[cfg(unix)]
    #[test]
    fn replaced_wal_poisoned_until_reopened() -> Result<()> {
        let f = Fixture::new();
        let mut disk = f.open();
        let original = f.0.with_extension("saved");
        std::fs::rename(&f.0, &original)?;
        std::fs::copy(&original, &f.0)?;
        assert!(disk.persist(&[entry(1, 1)], None).is_err());
        std::fs::rename(&original, &f.0)?;
        assert!(disk.persist(&[entry(1, 1)], None).is_err());
        drop(disk);
        assert_eq!(f.open().last_index()?, 0);
        Ok(())
    }

    #[test]
    fn native_wal_abrupt_tail_and_foreign_directory() -> Result<()> {
        let f = Fixture::new();
        let mut d = f.open();
        let old = std::fs::read(&f.0)?;
        let entries = [entry(1, 1), entry(2, 1)];
        d.flush(
            &entries,
            Some(HardState {
                term: 1,
                vote: 1,
                commit: 2,
            }),
            &entries,
        )?;
        drop(d);
        let all = std::fs::read(&f.0)?;
        for length in old.len()..all.len() {
            std::fs::write(&f.0, &all[..length])?;
            let recovered = f.open();
            assert_eq!(
                (
                    recovered.last_index()?,
                    recovered.hard.commit,
                    recovered.applied
                ),
                (0, 0, 0)
            );
            assert_eq!(std::fs::read(&f.0)?, old);
        }
        for offset in [0, old.len() + 10, old.len() + 20, all.len() - 1] {
            let mut damaged = all.clone();
            damaged[offset] ^= 1;
            std::fs::write(&f.0, &damaged)?;
            assert!(Disk::open(&f.0, "group/1", vec![1, 2, 3]).is_err());
            assert_eq!(std::fs::read(&f.0)?, damaged);
        }
        std::fs::remove_file(&f.0)?;
        assert!(Disk::open(&f.0, "group/1", vec![1, 2, 3]).is_err());
        let other = Fixture::new();
        let legacy = other.0.with_extension("sqlite");
        std::fs::write(&legacy, b"preserve")?;
        assert!(Disk::open(&other.0, "group/1", vec![1, 2, 3]).is_err());
        assert!(!other.0.exists());
        assert_eq!(std::fs::read(legacy)?, b"preserve");
        Ok(())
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
        assert_eq!(peer.term(peer.applied).unwrap(), 1);
        assert!(peer.install(s, hs.clone()).is_err());
        peer.flush(&entries[1..], Some(hs), &entries[1..]).unwrap();
        assert_eq!((peer.floor(), peer.applied), (1, 3));
        assert_eq!(peer.term(peer.applied).unwrap(), 2);
    }
}
