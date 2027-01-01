//! Per-voter native journal. An entry frame is never visible until its
//! terminating state frame. Checkpoint replacement publishes a whole file.
use super::{metrics, FRAME_LIMIT};
use anyhow::{ensure, Context, Result};
use prost::Message as _;
use raft::prelude::*;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
};
use tempfile::NamedTempFile;

// Rebuilding the offset index only needs the two coordinates. Validate the
// same field types as Entry::decode, but skip data and context in place.
fn entry_coordinates(mut data: &[u8]) -> Result<(u64, u64)> {
    use prost::encoding::{check_wire_type, decode_key, decode_varint, skip_field, WireType};
    let (mut index, mut term) = (0, 0);
    while !data.is_empty() {
        let (tag, wire) = decode_key(&mut data)?;
        match tag {
            2 | 3 => {
                check_wire_type(WireType::Varint, wire)?;
                let value = decode_varint(&mut data)?;
                if tag == 2 {
                    term = value;
                } else {
                    index = value;
                }
            }
            _ => {
                match tag {
                    1 | 5 => check_wire_type(WireType::Varint, wire)?,
                    4 | 6 => check_wire_type(WireType::LengthDelimited, wire)?,
                    _ => {}
                }
                skip_field(wire, tag, &mut data, Default::default())?;
            }
        }
    }
    Ok((index, term))
}

#[test]
fn index_scan_matches_full_entry_decoder() {
    let entry = Entry {
        index: u64::MAX,
        term: 10344,
        data: vec![7; 256],
        context: vec![3; 18],
        sync_log: true,
        ..Default::default()
    };
    let raw = entry.encode_to_vec();
    for end in 0..=raw.len() {
        let bytes = &raw[..end];
        assert_eq!(
            entry_coordinates(bytes).ok(),
            Entry::decode(bytes).ok().map(|e| (e.index, e.term))
        );
    }
    for tag in 1..=7 {
        for wire in 0..=7 {
            let bytes = [(tag << 3) | wire, 0];
            assert_eq!(
                entry_coordinates(&bytes).ok(),
                Entry::decode(&bytes[..]).ok().map(|e| (e.index, e.term))
            );
        }
    }
}

// The child exits without running destructors. Only the test thread
// performing the replacement can arm the fault, never a production voter.
#[cfg(test)]
thread_local! {
    pub(super) static BEFORE_PINNED_READ: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    pub(super) static EXTEND_DURING_SCAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static APPEND_FAULT: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
    pub(super) static EXIT_ON_REPLACE: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
}

#[cfg(test)]
fn exit_at(stage: &str) {
    if EXIT_ON_REPLACE.with(|point| point.get() == stage) {
        std::process::exit(83);
    }
}

pub fn validate_transition(old: &HardState, new: &HardState) -> Result<()> {
    ensure!(
        new.term >= old.term && new.commit >= old.commit,
        "hard state regression"
    );
    ensure!(
        old.term < new.term || old.vote == 0 || old.vote == new.vote,
        "vote changed within term"
    );
    Ok(())
}

const MAGIC: &[u8; 8] = b"PCWAL001";
const SEQUENTIAL_BUFFER: usize = 128 * 1024;
const HEADER: usize = 17;
const TAG: usize = 32;
const ENTRY: u8 = 1;
const STATE: u8 = 2;

#[derive(Clone, PartialEq, prost::Message)]
pub struct State {
    #[prost(string, tag = "1")]
    pub identity: String,
    #[prost(message, required, tag = "2")]
    pub hard: HardState,
    #[prost(message, required, tag = "3")]
    pub members: ConfState,
    #[prost(message, required, tag = "4")]
    pub anchor: Snapshot,
    #[prost(uint64, tag = "5")]
    pub applied: u64,
    #[prost(uint64, tag = "6")]
    pub read_floor: u64,
    #[prost(bytes, tag = "7")]
    pub owner: Vec<u8>,
    #[prost(uint64, tag = "8")]
    pub last: u64,
}

#[derive(Clone)]
struct Location {
    offset: u64,
    len: u32,
    term: u64,
    digest: [u8; 32],
    total: u64,
}
// An applied record never changes in place. Retain its descriptor across
// checkpoint rename without holding the mutable index lock during disk I/O.
pub struct Pinned {
    file: Arc<File>,
    row: Location,
}

impl Pinned {
    #[cfg(all(test, unix))]
    pub fn metadata(&self) -> std::io::Result<fs::Metadata> {
        self.file.metadata()
    }
    pub fn len(&self) -> usize {
        self.row.len as usize
    }
    pub fn term(&self) -> u64 {
        self.row.term
    }
    pub fn read(self) -> Result<Vec<u8>> {
        #[cfg(test)]
        if let Some(hook) = BEFORE_PINNED_READ.with(|hook| hook.take()) {
            hook();
        }
        self.row.read(&self.file)
    }
}

// Reserve every payload first. Framing gaps may only use the remaining
// slack, so joining reads never shortens the requested page or exceeds its
// byte limit. A pinned descriptor survives replacement of the active WAL.
pub(crate) fn visit_page(
    records: &[(u64, Pinned)],
    limit: usize,
    mut visit: impl FnMut(Entry) -> Result<()>,
) -> Result<(usize, usize)> {
    visit_frames(records, limit, &mut Vec::new(), true, |entry| {
        ensure!(entry.get_entry_type() == EntryType::EntryNormal, "invalid timeline entry");
        visit(entry)?;
        Ok(true)
    })
}

// A projection can end on a route change or account prerequisite inside a
// physical read. Do not decode, validate or publish any following entry.
pub(crate) fn visit_projection(
    records: &[(u64, Pinned)],
    visit: impl FnMut(Entry) -> Result<bool>,
) -> Result<usize> {
    Ok(visit_frames(records, FRAME_LIMIT, &mut Vec::new(), true, visit)?.0)
}

// Raft and projections can include membership entries. Only the timeline
// wrapper checks for normal entries. The callback returns false to stop.
fn visit_frames(
    mut records: &[(u64, Pinned)],
    limit: usize,
    buffer: &mut Vec<u8>,
    _applied: bool,
    mut visit: impl FnMut(Entry) -> Result<bool>,
) -> Result<(usize, usize)> {
    ensure!(limit <= FRAME_LIMIT && records.len() <= 32, "invalid WAL page limits");
    let mut spare = limit;
    for (_, record) in records {
        spare = spare.checked_sub(record.len()).context("WAL page exceeds budget")?;
    }
    const GAP: usize = TAG + HEADER;
    let mut reads = 0;
    while let Some((_, first)) = records.first() {
        let mut count = 1;
        let mut size = first.len();
        for (_, next) in &records[1..] {
            if spare < GAP || !Arc::ptr_eq(&first.file, &next.file)
                || first.row.offset.checked_add((size + GAP) as u64) != Some(next.row.offset)
            { break; }
            spare -= GAP;
            size += GAP + next.len();
            count += 1;
        }
        #[cfg(test)]
        if _applied {
            if let Some(hook) = BEFORE_PINNED_READ.with(|hook| hook.take()) {
                hook();
            }
        }
        buffer.resize(size, 0);
        read_at(&first.file, buffer, first.row.offset)?;
        reads += 1;
        for (index, record) in &records[..count] {
            let start = (record.row.offset - first.row.offset) as usize;
            let raw = &buffer[start..start + record.len()];
            record.row.verify(raw)?;
            let entry = Entry::decode(raw)?;
            ensure!(entry.index == *index && entry.term == record.term(), "invalid WAL entry");
            if !visit(entry)? {
                return Ok((reads, spare));
            }
        }
        records = &records[count..];
    }
    Ok((reads, spare))
}

pub struct Index {
    file: Arc<File>,
    pub state: State,
    rows: BTreeMap<u64, Location>,
}
// Positional reads keep concurrent projection and compaction readers
// independent of the append cursor and of one another.
pub fn read_at(file: &File, data: &mut [u8], offset: u64) -> Result<()> {
    #[cfg(unix)]
    std::os::unix::fs::FileExt::read_exact_at(file, data, offset)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut n = 0;
        while n < data.len() {
            let count = file.seek_read(
                &mut data[n..],
                offset
                    .checked_add(n as u64)
                    .context("file offset overflow")?,
            )?;
            ensure!(count > 0, "short journal read");
            n += count;
        }
    }
    Ok(())
}

impl Location {
    fn read(&self, file: &File) -> Result<Vec<u8>> {
        let mut data = vec![0; self.len as usize];
        read_at(file, &mut data, self.offset)?;
        self.verify(&data)?;
        Ok(data)
    }
    fn verify(&self, data: &[u8]) -> Result<()> {
        ensure!(Sha256::digest(data)[..] == self.digest, "WAL entry checksum mismatch");
        Ok(())
    }
}

impl Index {
    pub fn floor(&self) -> u64 {
        self.state.anchor.get_metadata().index
    }
    pub fn term(&self, i: u64) -> Result<u64> {
        if i == self.floor() {
            return Ok(self.state.anchor.get_metadata().term);
        }
        Ok(self.rows.get(&i).context("missing WAL term")?.term)
    }
    pub fn pending_bytes(&self, i: u64) -> Result<u64> {
        if i >= self.state.last || self.state.last == self.floor() {
            return Ok(0);
        }
        let end = self
            .rows
            .get(&self.state.last)
            .context("missing WAL tail")?
            .total;
        let base = if i <= self.floor() {
            0
        } else {
            self.rows
                .get(&i)
                .context("missing WAL byte position")?
                .total
        };
        Ok(end.checked_sub(base).context("invalid WAL byte count")?)
    }
    pub fn raw(&self, i: u64) -> Result<Vec<u8>> {
        let row = self.rows.get(&i).context("missing WAL record")?;
        row.read(&self.file)
    }
    pub fn pin(&self, i: u64) -> Result<Pinned> {
        ensure!(i <= self.state.applied, "cannot pin unapplied WAL record");
        Ok(Pinned {
            file: self.file.clone(),
            row: self.rows.get(&i).context("missing WAL record")?.clone(),
        })
    }
    /// Internal Raft reads may include the uncommitted suffix. Never expose
    /// these pins through the applied-only reader used by client queries.
    /// The Raft limit counts encoded entries, excluding WAL framing. Even
    /// a zero limit admits the first record so the follower can progress.
    pub(super) fn visit_range(
        &self,
        low: u64,
        high: u64,
        mut remaining: u64,
        mut visit: impl FnMut(Entry) -> Result<()>,
    ) -> Result<usize> {
        if low >= high {
            return Ok(0);
        }
        if high - low == 1 {
            visit(self.entry(low)?)?;
            return Ok(1);
        }
        let mut rows = self.rows.range(low..high).peekable();
        let mut page = Vec::with_capacity((high - low).min(32) as usize);
        let mut buffer = Vec::new();
        let mut next = low;
        let mut reads = 0;
        while next < high {
            let mut bytes = 0;
            page.clear();
            while next < high && page.len() < 32 {
                let (&index, row) = *rows.peek().context("missing WAL record")?;
                ensure!(index == next, "missing WAL record");
                let len = row.len as usize;
                ensure!(len <= FRAME_LIMIT, "oversize WAL entry");
                if bytes + len > FRAME_LIMIT || (next != low && len as u64 > remaining) {
                    break;
                }
                bytes += len;
                remaining = remaining.saturating_sub(len as u64);
                page.push((index, Pinned { file: self.file.clone(), row: row.clone() }));
                rows.next();
                next += 1;
            }
            if page.is_empty() {
                break;
            }
            reads += visit_frames(&page, FRAME_LIMIT, &mut buffer, false, |entry| {
                visit(entry)?;
                Ok(true)
            })?.0;
        }
        Ok(reads)
    }

    pub fn entry(&self, i: u64) -> Result<Entry> {
        let e = Entry::decode(self.raw(i)?.as_slice())?;
        ensure!(e.index == i && e.term == self.term(i)?, "invalid WAL entry");
        Ok(e)
    }
    pub fn update(&mut self, delta: Delta) -> Result<()> {
        validate_transition(&self.state.hard, &delta.state.hard)?;
        let floor = delta.state.anchor.get_metadata().index;
        if let Some((start, _)) = delta.rows.first() {
            ensure!(
                *start > self.state.hard.commit && *start > floor,
                "replacement of committed WAL prefix"
            );
            if *start <= self.state.last {
                self.rows.split_off(start);
            }
        }
        let mut next = self.rows.last_key_value().map_or(floor, |(n, _)| *n);
        let mut size = self.rows.last_key_value().map_or(0, |(_, r)| r.total);
        let mut term = self
            .rows
            .last_key_value()
            .map_or(delta.state.anchor.get_metadata().term, |(_, r)| r.term);
        for (i, mut row) in delta.rows {
            ensure!(
                next.checked_add(1) == Some(i) && row.term >= term && row.term > 0,
                "noncontiguous WAL"
            );
            next = i;
            term = row.term;
            size = size
                .checked_add(row.len as u64)
                .context("WAL byte overflow")?;
            row.total = size;
            self.rows.insert(i, row);
        }
        let s = &delta.state;
        ensure!(
            s.last == next
                && next < u64::MAX
                && floor <= s.applied
                && s.applied <= s.hard.commit
                && s.hard.commit <= next
                && s.read_floor <= s.applied
                && !s.members.voters.is_empty(),
            "invalid WAL state"
        );
        ensure!(
            s.applied >= self.state.applied && s.read_floor >= self.state.read_floor,
            "regressing WAL state"
        );
        if !self.state.identity.is_empty() {
            ensure!(
                s.identity == self.state.identity && s.anchor == self.state.anchor,
                "unexpected WAL identity or snapshot change"
            );
        }
        self.state = delta.state;
        Ok(())
    }
}

pub struct Delta {
    state: State,
    rows: Vec<(u64, Location)>,
}
#[derive(Default)]
struct Chain {
    pos: u64,
    prev: [u8; 32],
}
impl Chain {
    fn seal(&mut self, header: &[u8], body: &[u8]) -> [u8; 32] {
        self.prev = Sha256::new()
            .chain_update(self.prev)
            .chain_update(self.pos.to_be_bytes())
            .chain_update(header)
            .chain_update(body)
            .finalize()
            .into();
        self.pos += (HEADER + body.len() + TAG) as u64;
        self.prev
    }
    fn header(kind: u8, len: usize) -> Result<[u8; HEADER]> {
        ensure!(len <= FRAME_LIMIT, "oversized WAL frame");
        let n = u32::try_from(len)?;
        let mut h = [0; HEADER];
        h[..8].copy_from_slice(MAGIC);
        h[8] = kind;
        h[9..13].copy_from_slice(&n.to_be_bytes());
        h[13..].copy_from_slice(&(!n).to_be_bytes());
        Ok(h)
    }
    fn frame(&mut self, w: &mut impl Write, kind: u8, body: &[u8]) -> Result<()> {
        let h = Self::header(kind, body.len())?;
        let tag = self.seal(&h, body);
        w.write_all(&h)?;
        w.write_all(body)?;
        w.write_all(&tag)?;
        Ok(())
    }
    // Append directly into the one group write. Checkpoint streaming still
    // uses frame() because retained bodies there are already encoded.
    fn append_frame<'a>(
        &mut self,
        bytes: &'a mut Vec<u8>,
        kind: u8,
        message: &impl prost::Message,
    ) -> Result<&'a [u8]> {
        let base = bytes.len();
        bytes.extend_from_slice(&[0; HEADER]);
        let start = bytes.len();
        message.encode(bytes)?;
        let end = bytes.len();
        let header = Self::header(kind, end - start)?;
        bytes[base..start].copy_from_slice(&header);
        let tag = self.seal(&header, &bytes[start..end]);
        bytes.extend_from_slice(&tag);
        Ok(&bytes[start..end])
    }

    fn append_batch(
        &mut self,
        state: &State,
        entries: &[Entry],
    ) -> Result<(Vec<u8>, Vec<(u64, Location)>)> {
        // Reject an oversize frame before allocating or advancing the chain.
        let capacity = entries
            .iter()
            .map(|e| e.encoded_len())
            .chain(std::iter::once(state.encoded_len()))
            .try_fold(0usize, |total, len| {
                ensure!(len <= FRAME_LIMIT, "oversized WAL frame");
                total
                    .checked_add(HEADER + len + TAG)
                    .context("WAL batch size overflow")
            })?;
        let mut bytes = Vec::with_capacity(capacity);
        let mut rows = Vec::with_capacity(entries.len());
        for entry in entries {
            let offset = self.pos + HEADER as u64;
            let body = self.append_frame(&mut bytes, ENTRY, entry)?;
            rows.push((
                entry.index,
                Location {
                    offset,
                    len: body.len() as u32,
                    term: entry.term,
                    digest: Sha256::digest(body).into(),
                    total: 0,
                },
            ));
        }
        self.append_frame(&mut bytes, STATE, state)?;
        debug_assert_eq!(bytes.len(), capacity);
        Ok((bytes, rows))
    }

    fn entry(&mut self, w: &mut impl Write, data: &[u8], term: u64) -> Result<Location> {
        let offset = self.pos + HEADER as u64;
        self.frame(w, ENTRY, data)?;
        Ok(Location {
            offset,
            len: data.len() as u32,
            term,
            digest: Sha256::digest(data).into(),
            total: 0,
        })
    }
}

// One weak reference per replaced generation, never one per page or
// record. Observing a slow reader must not prolong the file's lifetime.
struct RetiredFile {
    file: std::sync::Weak<File>,
    bytes: u64,
    since: std::time::Instant,
}

#[derive(Default)]
struct Stats {
    retired: Vec<RetiredFile>,
    write: metrics::Flush,
    standalone: metrics::Flush,
    folded: u64,
    sync: metrics::Flush,
    replace: metrics::Flush,
    appended_bytes: u64,
    replaced_bytes: u64,
    recovered_tail: u64,
}

pub struct Wal {
    current: std::sync::Weak<File>,
    stats: Stats,
    path: PathBuf,
    file: File,
    chain: Chain,
    failed: bool,
    deferred: Option<std::time::Instant>,
}
impl Wal {
    pub fn open(
        path: &Path,
        initial: State,
        index_slots: u64,
        new_voter: bool,
    ) -> Result<(Self, Index)> {
        if new_voter {
            ensure!(!path.try_exists()?, "unexpected existing WAL");
            return Self::replace(path, initial, None, &[], None);
        }
        let meta = fs::symlink_metadata(path)?;
        let mut file = super::local_file::open(path, &meta, true)?;
        let end = meta.len();
        let mut index = Index {
            file: Arc::new(file.try_clone()?),
            state: State::default(),
            rows: BTreeMap::new(),
        };
        let mut chain = Chain::default();
        let mut stable = Chain::default();
        let mut rows = Vec::new();
        let mut reader = BufReader::with_capacity(SEQUENTIAL_BUFFER, &file);
        let mut data = Vec::new();
        while end - chain.pos >= HEADER as u64 {
            let mut h = [0; HEADER];
            reader.read_exact(&mut h)?;
            let len = u32::from_be_bytes(h[9..13].try_into()?);
            ensure!(
                &h[..8] == MAGIC
                    && matches!(h[8], ENTRY | STATE)
                    && len == !u32::from_be_bytes(h[13..].try_into()?)
                    && len as usize <= FRAME_LIMIT,
                "bad WAL frame header"
            );
            if end - chain.pos < (HEADER + TAG) as u64 + len as u64 {
                break;
            }
            let offset = chain.pos + HEADER as u64;
            data.resize(len as usize, 0);
            reader.read_exact(&mut data)?;
            let mut tag = [0; TAG];
            reader.read_exact(&mut tag)?;
            ensure!(tag == chain.seal(&h, &data), "WAL checksum mismatch");
            if h[8] == ENTRY {
                ensure!(
                    (rows.len() as u64) < index_slots,
                    "WAL batch exceeds pressure.wal_index_bytes"
                );
                let (index, term) = entry_coordinates(&data)?;
                rows.push((
                    index,
                    Location {
                        offset,
                        len,
                        term,
                        digest: Sha256::digest(&data).into(),
                        total: 0,
                    },
                ));
            } else {
                let state = State::decode(data.as_slice())?;
                ensure!(
                    state.identity == initial.identity,
                    "WAL voter identity mismatch"
                );
                ensure!(
                    state.last.saturating_sub(state.anchor.get_metadata().index) <= index_slots,
                    "WAL history exceeds pressure.wal_index_bytes; increase budget to recover"
                );
                index.update(Delta {
                    state,
                    rows: std::mem::take(&mut rows),
                })?;
                stable = Chain {
                    pos: chain.pos,
                    prev: chain.prev,
                };
            }
        }
        ensure!(stable.pos > 0, "missing complete WAL baseline");
        drop(reader);
        if stable.pos != end {
            #[cfg(test)]
            if EXTEND_DURING_SCAN.with(|flag| flag.replace(false)) {
                fs::OpenOptions::new()
                    .append(true)
                    .open(path)?
                    .write_all(b"changed")?;
            }
            // The scan can take seconds. Never truncate an end we did not inspect.
            Self::verify_path(path, &file, end)?;
            file.set_len(stable.pos)?;
        }
        // A crash after write_all but before sync_all can leave a fully
        // checksummed batch in the OS cache. Re-establish durability before
        // Raft may acknowledge it to peers. Also cover a crash between rename
        // and directory sync during snapshot replacement.
        file.sync_all()?;
        File::open(path.parent().context("missing WAL directory")?)?.sync_all()?;
        Self::verify_path(path, &file, stable.pos)?;
        file.seek(SeekFrom::Start(stable.pos))?;
        Ok((
            Self {
                current: Arc::downgrade(&index.file),
                file,
                stats: Stats {
                    recovered_tail: end - stable.pos,
                    ..Default::default()
                },
                path: path.to_owned(),
                chain: stable,
                failed: false,
                deferred: None,
            },
            index,
        ))
    }

    pub fn publish(&self, gauge: &mut impl FnMut(&str, u64)) {
        self.stats.write.publish("wal_write", gauge);
        self.stats.standalone.publish("apply", gauge);
        gauge("journal_folded_apply_total", self.stats.folded);
        gauge(
            "journal_pending_apply_marker",
            u64::from(self.deferred.is_some()),
        );
        self.stats.sync.publish("wal_sync", gauge);
        self.stats.replace.publish("wal_replace", gauge);
        gauge("journal_wal_file_bytes", self.chain.pos);
        let mut files = 0;
        let mut bytes = 0u64;
        let mut oldest = 0;
        let now = std::time::Instant::now();
        for old in &self.stats.retired {
            if old.file.strong_count() != 0 {
                files += 1;
                bytes = bytes.saturating_add(old.bytes);
                oldest = oldest.max(now.saturating_duration_since(old.since).as_secs());
            }
        }
        gauge("journal_wal_retained_files", files);
        gauge("journal_wal_retained_bytes", bytes);
        gauge("journal_wal_retained_oldest_seconds", oldest);
        gauge(
            "journal_wal_appended_bytes_total",
            self.stats.appended_bytes,
        );
        gauge(
            "journal_wal_replaced_bytes_total",
            self.stats.replaced_bytes,
        );
        gauge(
            "journal_wal_recovered_tail_bytes",
            self.stats.recovered_tail,
        );
    }

    fn check_file(&self) -> Result<()> {
        Self::verify_path(&self.path, &self.file, self.chain.pos)
    }

    fn verify_path(path: &Path, _file: &File, expected: u64) -> Result<()> {
        let live = std::fs::symlink_metadata(path)?;
        ensure!(live.is_file(), "WAL must be a regular file");
        ensure!(live.len() == expected, "unexpected WAL length");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let current = _file.metadata()?;
            ensure!(
                (live.dev(), live.ino()) == (current.dev(), current.ino()),
                "WAL replaced"
            );
        }
        Ok(())
    }

    // Only derivable apply metadata can take this path. Do not buffer bytes
    // or advance the hash chain. Index owns the latest fully validated state.
    pub fn defer_apply(&mut self, state: State) -> Result<Delta> {
        ensure!(!self.failed, "WAL writer poisoned");
        self.failed = true;
        self.check_file()?;
        if self.deferred.is_some() {
            self.stats.folded = self.stats.folded.saturating_add(1);
        } else {
            self.deferred = Some(std::time::Instant::now());
        }
        self.failed = false;
        Ok(Delta {
            state,
            rows: Vec::new(),
        })
    }

    pub fn due(&self, now: std::time::Instant) -> bool {
        self.deferred.is_some_and(|since| {
            now.saturating_duration_since(since) >= std::time::Duration::from_millis(200)
        })
    }

    pub fn append(&mut self, state: State, entries: &[Entry], sync: bool) -> Result<Delta> {
        ensure!(!self.failed, "WAL writer poisoned");
        self.failed = true;
        self.check_file()?;
        let (bytes, rows) = self.chain.append_batch(&state, entries)?;
        let started = std::time::Instant::now();
        #[cfg(test)]
        let fault = APPEND_FAULT.with(|point| point.replace(""));
        #[cfg(test)]
        if fault == "partial" {
            self.file.write_all(&bytes[..bytes.len() - 1])?;
            return Err(std::io::Error::other("injected short WAL write").into());
        }
        self.file.write_all(&bytes)?;
        self.stats
            .write
            .record(started.elapsed().as_micros() as u64);
        self.stats.appended_bytes = self.stats.appended_bytes.saturating_add(bytes.len() as u64);
        if sync {
            let started = std::time::Instant::now();
            #[cfg(test)]
            if fault == "sync" {
                return Err(std::io::Error::other("injected WAL sync failure").into());
            }
            self.file.sync_all()?;
            #[cfg(all(test, unix))]
            if fault == "swap" {
                let old = self.path.with_extension("saved");
                fs::rename(&self.path, &old)?;
                fs::copy(old, &self.path)?;
            }
            self.stats.sync.record(started.elapsed().as_micros() as u64);
            if self.deferred.is_some() {
                self.stats.folded = self.stats.folded.saturating_add(1);
            }
        } else {
            self.stats
                .standalone
                .record(started.elapsed().as_micros() as u64);
        }
        // A slow write or sync can finish on an unlinked descriptor.
        // Never publish that batch to Raft or the projection reader.
        self.check_file()?;
        self.deferred = None;
        self.failed = false;
        Ok(Delta { state, rows })
    }

    fn replace(
        path: &Path,
        state: State,
        old: Option<&Index>,
        entries: &[Entry],
        previous: Option<&Self>,
    ) -> Result<(Self, Index)> {
        let dir = path.parent().context("missing WAL directory")?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        let mut output = BufWriter::with_capacity(SEQUENTIAL_BUFFER, tmp.as_file_mut());
        let mut chain = Chain::default();
        let mut rows = Vec::new();
        let start = state.anchor.get_metadata().index;
        let cutoff = entries.first().map_or(state.last, |e| e.index - 1);
        if let Some(index) = old {
            for i in start + 1..=cutoff {
                rows.push((i, chain.entry(&mut output, &index.raw(i)?, index.term(i)?)?));
            }
        }
        for e in entries.iter().filter(|e| e.index > start) {
            rows.push((
                e.index,
                chain.entry(&mut output, &e.encode_to_vec(), e.term)?,
            ));
        }
        chain.frame(&mut output, STATE, &state.encode_to_vec())?;
        output.flush()?;
        drop(output);
        let mut view = Index {
            file: Arc::new(tmp.as_file().try_clone()?),
            state: State::default(),
            rows: BTreeMap::new(),
        };
        view.update(Delta { state, rows })?;
        tmp.as_file().sync_all()?;
        #[cfg(test)]
        exit_at("synced");
        let file = if let Some(live) = previous {
            // Copying a large retained suffix can take much longer than an
            // append. Recheck the original after syncing the staging file.
            ensure!(live.path == path, "unexpected WAL publication path");
            live.check_file()?;
            tmp.persist(path)
        } else {
            tmp.persist_noclobber(path)
        }
        .map_err(|e| e.error)?;
        #[cfg(test)]
        exit_at("renamed");
        File::open(dir)?.sync_all()?;
        Self::verify_path(path, &file, chain.pos)?;
        #[cfg(test)]
        exit_at("published");
        Ok((
            Self {
                current: Arc::downgrade(&view.file),
                file,
                path: path.to_owned(),
                chain,
                stats: Stats::default(),
                failed: false,
                deferred: None,
            },
            view,
        ))
    }
    pub fn compact(
        &mut self,
        state: State,
        old: Option<&Index>,
        entries: &[Entry],
    ) -> Result<Index> {
        ensure!(!self.failed, "WAL writer poisoned");
        self.failed = true;
        self.check_file()?;
        let started = std::time::Instant::now();
        let (mut writer, index) = Self::replace(&self.path, state, old, entries, Some(self))?;
        writer.stats = std::mem::take(&mut self.stats);
        // A reader can still pin the old index until Disk swaps its view.
        // Track it even when no reader was present at rename time.
        writer
            .stats
            .retired
            .retain(|old| old.file.strong_count() != 0);
        writer.stats.retired.push(RetiredFile {
            file: self.current.clone(),
            bytes: self.chain.pos,
            since: std::time::Instant::now(),
        });
        if self.deferred.is_some() {
            writer.stats.folded = writer.stats.folded.saturating_add(1);
        }
        writer
            .stats
            .replace
            .record(started.elapsed().as_micros() as u64);
        writer.stats.replaced_bytes = writer.stats.replaced_bytes.saturating_add(writer.chain.pos);
        *self = writer;
        Ok(index)
    }
}

#[test]
fn late_wal_appearance_cannot_be_overwritten_by_bootstrap() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("raft.wal");
    let mut initial = State::default();
    initial.members.set_voters(vec![1, 2, 3]);
    fs::write(&path, b"existing")?;
    let result = Wal::replace(&path, initial, None, &[], None);
    let err = result.err().context("replaced live voter")?;
    assert_eq!(
        err.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(path)?, b"existing");
    Ok(())
}

#[cfg(all(test, unix))]
#[test]
fn changed_target_is_preserved_after_checkpoint_copy() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("raft.wal");
    let mut state = State::default();
    state.members.set_voters(vec![1, 2, 3]);
    let (writer, _) = Wal::open(&path, state.clone(), 64, true)?;
    writer.check_file()?;
    // Model a path swap after compact's initial check. Keep the length
    // unchanged so checking only the file size would lose the replacement.
    let other = vec![0x55; fs::metadata(&path)?.len() as usize];
    fs::rename(&path, dir.path().join("old"))?;
    fs::write(&path, &other)?;
    let err = Wal::replace(&path, state, None, &[], Some(&writer))
        .err()
        .context("overwrote changed checkpoint target")?;
    assert!(err.to_string().contains("WAL replaced"), "{err:#}");
    assert_eq!(fs::read(path)?, other);
    assert_eq!(fs::read_dir(dir.path())?.count(), 2);
    Ok(())
}

#[cfg(test)]
mod page_tests {
    use super::*;

    #[test]
    fn append_matches_streaming_checkpoint_frames_and_locations() -> Result<()> {
        let mut stream = Chain::default();
        let mut batch = Chain::default();
        for count in [0usize, 1, 32, 0] {
            let entries: Vec<_> = (0..count)
                .map(|n| Entry {
                    index: 128 + n as u64,
                    term: 7,
                    data: vec![n as u8; n * 1024],
                    context: vec![42; n + 1],
                    ..Default::default()
                })
                .collect();
            let state = State {
                identity: "group-1".into(),
                last: 127 + count as u64,
                ..Default::default()
            };
            let (bytes, rows) = batch.append_batch(&state, &entries)?;
            let mut expected = Vec::new();
            assert_eq!(rows.len(), entries.len());
            for (entry, (index, loc)) in entries.iter().zip(rows) {
                let old = stream.entry(&mut expected, &entry.encode_to_vec(), entry.term)?;
                assert_eq!(index, entry.index);
                assert_eq!(
                    (loc.offset, loc.len, loc.term, loc.digest, loc.total),
                    (old.offset, old.len, old.term, old.digest, old.total)
                );
            }
            stream.frame(&mut expected, STATE, &state.encode_to_vec())?;
            assert_eq!(bytes, expected);
            assert_eq!((batch.pos, batch.prev), (stream.pos, stream.prev));
        }
        let oversized = Entry {
            data: vec![0; FRAME_LIMIT],
            ..Default::default()
        };
        assert!(batch
            .append_batch(&State::default(), &[Entry::default(), oversized])
            .is_err());
        assert_eq!((batch.pos, batch.prev), (stream.pos, stream.prev));
        Ok(())
    }

    fn page() -> Result<Vec<(u64, Pinned)>> {
        let file = Arc::new(tempfile::tempfile()?);
        let mut chain = Chain::default();
        let mut records = vec![];
        for index in 1..=32 {
            let e = Entry {
                index,
                term: 3,
                data: vec![index as u8; 256],
                ..Default::default()
            };
            let row = chain.entry(&mut &*file, &e.encode_to_vec(), e.term)?;
            records.push((index, Pinned { file: file.clone(), row }));
        }
        Ok(records)
    }

    #[test]
    fn projection_coalesces_reads_and_stops_before_a_bad_suffix() -> Result<()> {
        let mut rows = page()?;
        let mut indexes = vec![];
        let reads = visit_projection(&rows, |entry| {
            indexes.push(entry.index);
            Ok(true)
        })?;
        assert_eq!(reads, 1);
        assert_eq!(indexes, (1..=32).collect::<Vec<_>>());
        rows[8].1.row.digest[0] ^= 1;
        indexes.clear();
        assert_eq!(visit_projection(&rows, |entry| {
            indexes.push(entry.index);
            Ok(entry.index != 8)
        })?, 1);
        assert_eq!(indexes, (1..=8).collect::<Vec<_>>());
        assert!(visit_projection(&rows[8..], |_| panic!("accepted corrupt entry")).is_err());
        Ok(())
    }

    #[test]
    fn raft_ranges_batch_replication_without_exposing_unapplied_or_membership_data() -> Result<()> {
        let file = Arc::new(tempfile::tempfile()?);
        let mut chain = Chain::default();
        let mut rows = BTreeMap::new();
        let mut expected = Vec::new();
        for index in 1..=65 {
            let mut e = Entry {
                index, term: 4, data: vec![index as u8; 256], ..Default::default()
            };
            if index == 2 {
                e.set_entry_type(EntryType::EntryConfChangeV2);
            }
            rows.insert(index, chain.entry(&mut &*file, &e.encode_to_vec(), e.term)?);
            expected.push(e);
        }
        let mut log = Index {
            file, rows, state: State { last: 65, applied: 2, ..Default::default() },
        };
        let mut actual = Vec::new();
        let reads = log.visit_range(1, 66, u64::MAX, |e| {
            actual.push(e);
            Ok(())
        })?;
        assert_eq!(reads, 3);
        assert_eq!(actual, expected);
        assert!(log.pin(3).is_err());
        assert!(visit_page(&[(2, log.pin(2)?)], FRAME_LIMIT, |_| Ok(())).is_err());
        let two = expected[..2].iter().map(|e| e.encoded_len() as u64).sum::<u64>();
        for (limit, count) in [(0, 1), (two - 1, 1), (two, 2)] {
            actual.clear();
            log.visit_range(1, 66, limit, |e| {
                actual.push(e);
                Ok(())
            })?;
            assert_eq!(actual, expected[..count]);
        }
        log.rows.get_mut(&34).unwrap().digest[0] ^= 1;
        assert!(log.visit_range(1, 66, u64::MAX, |_| Ok(())).is_err());
        log.rows.remove(&34);
        assert!(log.visit_range(1, 66, u64::MAX, |_| Ok(())).is_err());
        Ok(())
    }

    #[test]
    fn raft_range_splits_large_frames_and_never_skips_the_first() -> Result<()> {
        let file = Arc::new(tempfile::tempfile()?);
        let mut chain = Chain::default();
        let mut rows = BTreeMap::new();
        for index in 1..=2 {
            let e = Entry { index, term: 1, data: vec![7; FRAME_LIMIT / 2], ..Default::default() };
            rows.insert(index, chain.entry(&mut &*file, &e.encode_to_vec(), e.term)?);
        }
        let log = Index { file, rows, state: State { last: 2, ..Default::default() } };
        assert_eq!(log.visit_range(1, 3, u64::MAX, |_| Ok(()))?, 2);
        assert_eq!(log.visit_range(1, 3, 1, |_| Ok(()))?, 1);
        Ok(())
    }

    #[test]
    fn adjacent_page_reads_spend_only_frame_slack() -> Result<()> {
        let rows = page()?;
        let payload = rows.iter().map(|(_, p)| p.len()).sum::<usize>();
        let gap = HEADER + TAG;
        for (budget, expected) in [
            (payload, 32),
            (payload + gap - 1, 32),
            (payload + gap, 31),
            (payload + gap * 31, 1),
        ] {
            let mut indexes = Vec::new();
            let (reads, spare) = visit_page(&rows, budget, |entry| {
                assert_eq!(entry.data, vec![entry.index as u8; 256]);
                indexes.push(entry.index);
                Ok(())
            })?;
            assert_eq!(reads, expected);
            assert_eq!(spare, budget - payload - (32 - reads) * gap);
            assert_eq!(indexes, (1..=32).collect::<Vec<_>>());
        }
        assert!(visit_page(&rows, payload - 1, |_| panic!("over budget")).is_err());
        Ok(())
    }

    #[test]
    fn separate_descriptors_and_skipped_frames_break_runs() -> Result<()> {
        let mut rows = page()?;
        rows.remove(12);
        assert_eq!(visit_page(&rows, FRAME_LIMIT, |_| Ok(()))?.0, 2);
        rows[6] = page()?.remove(6);
        assert_eq!(visit_page(&rows, FRAME_LIMIT, |_| Ok(()))?.0, 4);
        Ok(())
    }

    #[test]
    fn coalesced_page_checks_every_location() -> Result<()> {
        let mut rows = page()?;
        rows[12].0 += 1;
        assert!(visit_page(&rows, FRAME_LIMIT, |_| Ok(())).is_err());
        rows[12].0 -= 1;
        rows[12].1.row.term += 1;
        assert!(visit_page(&rows, FRAME_LIMIT, |_| Ok(())).is_err());
        rows[12].1.row.term -= 1;
        let record = &rows[12].1;
        let mut file = &*record.file;
        file.seek(SeekFrom::Start(record.row.offset))?;
        file.write_all(&[0xff])?;
        let err = visit_page(&rows, FRAME_LIMIT, |_| Ok(())).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"));
        Ok(())
    }
}
