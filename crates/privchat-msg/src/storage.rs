//! Native Raft WAL with a rebuildable, process-local timeline index.
use super::{log_context as shard, validate_snapshot, wal, CHECKPOINT};

#[path = "journal.rs"]
pub mod journal;
#[path = "suffix.rs"]
pub mod suffix;

/// The business decoder validates the whole image before reporting its effects.
/// Only ordinary sends and delivery receipts may leave the policy floor unchanged.
pub trait Inspect: Send + Sync {
    fn inspect(bytes: &[u8]) -> Result<Effects>;
}

pub struct Effects {
    pub position: Option<(i64, i64)>,
    pub requires_projection: bool,
}

use anyhow::{ensure, Context, Result};
use raft::{prelude::*, GetEntriesContext, Storage, StorageError};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, RwLock, Weak},
};

type Shared = Arc<RwLock<View>>;
static OPEN: LazyLock<Mutex<BTreeMap<PathBuf, Weak<RwLock<View>>>>> =
    LazyLock::new(Default::default);
/// Readers can pin entries while the writer replaces a compacted generation.
#[derive(Clone)]
pub struct Reader(Shared);
impl Reader {
    pub fn read(&self) -> std::sync::LockResult<std::sync::RwLockReadGuard<'_, View>> {
        self.0.read()
    }
    #[cfg(test)]
    pub fn write(&self) -> std::sync::LockResult<std::sync::RwLockWriteGuard<'_, View>> {
        self.0.write()
    }
    #[cfg(test)]
    pub fn try_write(&self) -> std::sync::TryLockResult<std::sync::RwLockWriteGuard<'_, View>> {
        self.0.try_write()
    }
}

impl super::projector::Journal for Reader {
    fn anchor(&self) -> Result<Snapshot> {
        Ok(self
            .read()
            .map_err(|_| anyhow::anyhow!("poisoned Raft journal"))?
            .log
            .state
            .anchor
            .clone())
    }
    fn open(path: &Path) -> Result<Self> {
        view(path)
    }
    fn visit_applied(
        &self,
        first: u64,
        last: u64,
        mut visit: impl FnMut(Entry) -> Result<bool>,
    ) -> Result<()> {
        ensure!(
            first <= last && last - first < 32,
            "invalid projection range"
        );
        if first == last {
            use prost::Message as _;
            let pinned = self
                .read()
                .map_err(|_| anyhow::anyhow!("poisoned Raft journal"))?
                .log
                .pin(first)?;
            let term = pinned.term();
            let entry = Entry::decode(pinned.read()?.as_slice())?;
            ensure!(
                entry.index == first && entry.term == term,
                "invalid WAL entry"
            );
            visit(entry)?;
            return Ok(());
        }
        let mut page = Vec::with_capacity((last - first + 1) as usize);
        {
            let view = self
                .read()
                .map_err(|_| anyhow::anyhow!("poisoned Raft journal"))?;
            let mut available = super::FRAME_LIMIT;
            for index in first..=last {
                let record = view.log.pin(index)?;
                let Some(left) = available.checked_sub(record.len()) else {
                    break;
                };
                available = left;
                page.push((index, record));
            }
        }
        ensure!(!page.is_empty(), "oversize projection record");
        wal::visit_projection(&page, visit)?;
        Ok(())
    }
    fn entry(&self, index: u64) -> Result<Entry> {
        self.read().unwrap().log.entry(index)
    }
    fn term(&self, index: u64, floor: u64) -> Result<u64> {
        let state = self.read().unwrap();
        ensure!(state.log.floor() == floor, "checkpoint position changed");
        state.log.term(index)
    }
}

pub fn view(path: &Path) -> Result<Reader> {
    OPEN.lock()
        .unwrap()
        .get(path)
        .and_then(Weak::upgrade)
        .map(Reader)
        .context("Raft journal not open")
}

pub struct View {
    pub log: wal::Index,
    pub timeline: BTreeMap<u64, Channel>,
}
#[derive(Default)]
pub struct Channel {
    pub epoch: i64,
    pub positions: BTreeMap<u64, u64>, // PTS -> log index
}
impl View {
    fn rebuild<C: Inspect>(log: wal::Index) -> Result<Self> {
        let mut timeline = BTreeMap::new();
        log.visit_range(log.floor() + 1, log.state.applied + 1, u64::MAX, |entry| {
            if let Some((channel, pts, epoch)) = position::<C>(&entry)? {
                Self::add(&mut timeline, channel, pts, epoch, entry.index)?;
            }
            Ok(())
        })?;
        Ok(Self { log, timeline })
    }
    fn add(timeline: &mut BTreeMap<u64, Channel>, channel: u64, pts: u64, epoch: i64, index: u64) -> Result<()> {
        let ch = timeline.entry(channel).or_default();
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
fn position<C: Inspect>(entry: &Entry) -> Result<Option<(u64, u64, i64)>> {
    if entry.data.is_empty() || entry.get_entry_type() != EntryType::EntryNormal {
        return Ok(None);
    }
    let Some((ch, pts)) = C::inspect(&entry.data)?.position else {
        return Ok(None);
    };
    Ok(Some((
        ch.try_into()?,
        pts.try_into()?,
        shard::epoch(shard::Ticket::unpack(&entry.context)?.1)?,
    )))
}

struct OwnerLock(std::fs::File);
impl Drop for OwnerLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}
// Owned by the RawNode writer, never shared with the asynchronous projector.
// Capture under the existing publication guard. Same-length replacements
// can change the tail term without changing either index.
struct PublishedTerms {
    applied: u64,
    applied_term: u64,
    last: u64,
    last_term: u64,
}

impl PublishedTerms {
    fn read(log: &wal::Index) -> Result<Self> {
        let applied_term = log.term(log.state.applied)?;
        let last = log.state.last;
        let last_term = if last == log.state.applied {
            applied_term
        } else {
            log.term(last)?
        };
        Ok(Self {
            applied: log.state.applied,
            applied_term,
            last,
            last_term,
        })
    }
}

pub struct Disk<C: Inspect> {
    terms: PublishedTerms,
    decoder: std::marker::PhantomData<C>,
    pub owner: shard::Binding,
    pub members: ConfState,
    pub anchor: Snapshot,
    pub hard: HardState,
    pub applied: u64,
    pub read_floor: u64,
    cluster: String,
    path: PathBuf,
    writer: wal::Wal,
    index_slots: u64,
    view: Shared,
    #[cfg(test)]
    pub fault: Arc<std::sync::atomic::AtomicU8>,
    _lock: OwnerLock,
    #[cfg(unix)]
    _directory_lock: OwnerLock,
}
impl<C: Inspect> Drop for Disk<C> {
    fn drop(&mut self) {
        OPEN.lock().unwrap().remove(&self.path);
    }
}
fn error(e: anyhow::Error) -> raft::Error {
    StorageError::Other(e.into()).into()
}
// Publish each newly created directory entry before creating its children.
// A sync of the WAL's own directory alone cannot persist its parent link.
fn prepare_directory(dir: &Path) -> Result<()> {
    let mut missing = Vec::new();
    for path in dir.ancestors() {
        if path.as_os_str().is_empty() || path.try_exists()? {
            break;
        }
        missing.push(path);
    }
    for path in missing.into_iter().rev() {
        std::fs::create_dir_all(path)?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

impl<C: Inspect> Disk<C> {
    #[cfg(test)]
    pub fn open(path: &Path, identity: &str, voters: Vec<u64>) -> Result<Self> {
        Self::open_bounded(
            path,
            identity,
            voters,
            super::config::Limits::default().index_slots(1),
            !path.try_exists()?,
        )
    }

    pub fn open_bounded(
        path: &Path,
        identity: &str,
        voters: Vec<u64>,
        index_slots: u64,
        new_voter: bool,
    ) -> Result<Self> {
        let dir = path.parent().context("missing journal directory")?;
        if new_voter {
            prepare_directory(dir)?;
        }
        for name in [
            "raft.sqlite",
            "raft.sqlite-wal",
            "append.sqlite",
            "append.sqlite-wal",
        ] {
            ensure!(!dir.join(name).try_exists()?,"legacy SQLite Raft directory; preserve the complete voter and restore from a verified native peer");
        }
        let owner = dir.join("owner");
        ensure!(path.try_exists()? != new_voter, "missing voter journal");
        // An owner file can be unlinked and recreated while its inode is
        // locked. Keep the directory locked for the whole writer lifetime
        // too. Retain the file lock for compatibility with older voters.
        #[cfg(unix)]
        let directory_lock = {
            let file = std::fs::File::open(dir)?;
            fs2::FileExt::try_lock_exclusive(&file)?;
            OwnerLock(file)
        };
        let mut options = std::fs::OpenOptions::new();
        options.create_new(new_voter).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let lock = options.open(owner).context("open voter owner file")?;
        ensure!(lock.metadata()?.is_file(), "invalid voter owner file");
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
        let (writer, index) = wal::Wal::open(path, initial, index_slots, new_voter)?;
        let cluster = identity
            .rsplit_once('/')
            .map_or(identity, |x| x.0)
            .to_owned();
        let s = index.state.clone();
        if index.floor() > 0 {
            validate_snapshot(&s.anchor, &cluster)?;
        }
        let owner = shard::decode(&s.owner)?;
        let terms = PublishedTerms::read(&index)?;
        let view = Arc::new(RwLock::new(View::rebuild::<C>(index)?));
        OPEN.lock()
            .unwrap()
            .insert(path.into(), Arc::downgrade(&view));
        Ok(Self {
            terms,
            decoder: std::marker::PhantomData,
            owner,
            members: s.members,
            anchor: s.anchor,
            hard: s.hard,
            applied: s.applied,
            read_floor: s.read_floor,
            cluster,
            path: path.into(),
            writer,
            index_slots,
            view,
            #[cfg(test)]
            fault: Default::default(),
            _lock: lock,
            #[cfg(unix)]
            _directory_lock: directory_lock,
        })
    }
    pub fn floor(&self) -> u64 {
        self.anchor.get_metadata().index
    }
    pub fn publish_wal(&self, gauge: &mut impl FnMut(&str, u64)) {
        self.writer.publish(gauge);
    }
    pub fn marker_due(&self) -> bool {
        self.writer.due(std::time::Instant::now())
    }
    pub fn flush_marker(&mut self, now: std::time::Instant) -> Result<()> {
        if self.writer.due(now) {
            let state = self.view.read().unwrap().log.state.clone();
            self.writer.append(state, &[], false)?;
        }
        Ok(())
    }
    /// One index read for both admission limits. A projector behind the
    /// checkpoint or ahead of apply cannot certify any write capacity.
    pub fn projection_backlog(&self, persisted: u64) -> Result<Option<(u64, u64)>> {
        if persisted < self.floor() || persisted > self.applied {
            return Ok(None);
        }
        let (last, bytes) = self.pending_tail(persisted)?;
        let entries = last.checked_sub(persisted).context("projection beyond WAL tail")?;
        Ok(Some((entries, bytes)))
    }

    /// Monitoring can observe remote progress outside the local apply window.
    /// Unlike admission it must report the local tail even during catch-up.
    pub fn pending_tail(&self, pos: u64) -> Result<(u64, u64)> {
        let view = self.view.read().unwrap();
        Ok((view.log.state.last, view.log.pending_bytes(pos)?))
    }

    pub fn pending_bytes(&self, pos: u64) -> Result<u64> {
        Ok(self.pending_tail(pos)?.1)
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
    fn publish(&mut self, s: wal::State, terms: PublishedTerms) -> Result<()> {
        ensure!(
            terms.applied == s.applied && terms.last == s.last,
            "WAL coordinates changed during publication"
        );
        self.owner = shard::decode(&s.owner)?;
        self.terms = terms;
        self.hard = s.hard;
        self.members = s.members;
        self.anchor = s.anchor;
        self.applied = s.applied;
        self.read_floor = s.read_floor;
        Ok(())
    }
    pub fn install(&mut self, snapshot: Snapshot, mut hs: HardState) -> Result<()> {
        validate_snapshot(&snapshot, &self.cluster)?;
        let m = snapshot.get_metadata();
        ensure!(
            m.index > self.hard.commit && hs.term >= m.term,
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
        wal::validate_transition(&self.hard, &hs)?;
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
        let terms = PublishedTerms::read(&index)?;
        *self.view.write().unwrap() = View::rebuild::<C>(index)?;
        self.publish(state, terms)
    }
    pub fn save_ready(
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
            && applied.iter().all(shard::ordinary_entry);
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
                    e.index < u64::MAX
                        && e.index == state.last + 1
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
            wal::validate_transition(&self.hard, &h)?;
            ensure!(h.commit <= state.last, "commit beyond log");
            state.hard = h;
        }
        let mut updates = Vec::new();
        let mut heads = BTreeMap::new();
        let mut owner = self.owner;
        // Check the already durable portion as one bounded range. Anything
        // in the replacement suffix must instead match this Ready batch.
        let durable = applied.iter().take_while(|e| start.is_none_or(|first| e.index < first)).count();
        if durable > 0 {
            let low = state.applied + 1;
            let high = low.checked_add(durable as u64).context("applied range overflow")?;
            ensure!(high - 1 <= state.hard.commit, "non-contiguous apply");
            view.log.visit_range(low, high, u64::MAX, |stored| {
                ensure!(applied[(stored.index - low) as usize] == stored, "applied entry mismatch");
                Ok(())
            })?;
        }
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
                let effects = C::inspect(&e.data)?;
                if effects.requires_projection {
                    state.read_floor = e.index;
                }
                if let Some((id, pts)) = effects.position {
                    let id = u64::try_from(id)?;
                    let pts = u64::try_from(pts)?;
                    let epoch = shard::epoch(ctx)?;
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
        ensure!(
            state.last.saturating_sub(state.anchor.get_metadata().index) <= self.index_slots,
            "WAL index reserve exhausted; increase pressure.wal_index_bytes before recovery"
        );
        let terms = if state.anchor != self.anchor {
            let index = self
                .writer
                .compact(state.clone(), Some(&view.log), entries)?;
            drop(view);
            let terms = PublishedTerms::read(&index)?;
            *self.view.write().unwrap() = View::rebuild::<C>(index)?;
            terms
        } else {
            drop(view);
            let delta = if sync {
                self.writer.append(state.clone(), entries, true)?
            } else {
                ensure!(entries.is_empty(), "cannot defer Raft entries");
                self.writer.defer_apply(state.clone())?
            };
            let mut current = self.view.write().unwrap();
            current.log.update(delta)?;
            for (id, pts, epoch, i) in updates {
                View::add(&mut current.timeline, id, pts, epoch, i)?;
            }
            PublishedTerms::read(&current.log)?
        };
        self.publish(state, terms)
    }
}
impl<C: Inspect> Storage for Disk<C> {
    fn initial_state(&self) -> raft::Result<RaftState> {
        Ok(RaftState::new(self.hard.clone(), self.members.clone()))
    }
    fn first_index(&self) -> raft::Result<u64> {
        Ok(self.floor() + 1)
    }
    fn last_index(&self) -> raft::Result<u64> {
        Ok(self.terms.last)
    }
    fn term(&self, i: u64) -> raft::Result<u64> {
        if i < self.floor() {
            return Err(StorageError::Compacted.into());
        }
        if i == self.terms.applied {
            return Ok(self.terms.applied_term);
        }
        if i == self.terms.last {
            return Ok(self.terms.last_term);
        }
        if i > self.terms.last {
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
        view.log.visit_range(low, high, limit.into().unwrap_or(u64::MAX), |entry| {
            result.push(entry);
            Ok(())
        }).map_err(error)?;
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
impl<C: Inspect> Disk<C> {
    #[cfg(unix)]
    pub fn test_owner_descriptor(&self) -> std::io::Result<std::fs::File> {
        self._lock.0.try_clone()
    }

    pub(crate) fn test_view(&self) -> &Shared {
        &self.view
    }
    pub(crate) fn test_writer(&mut self) -> &mut wal::Wal {
        &mut self.writer
    }
    pub fn pause(&self) -> Pause {
        self.fault.store(1, std::sync::atomic::Ordering::Release);
        Pause(self.fault.clone())
    }
}
