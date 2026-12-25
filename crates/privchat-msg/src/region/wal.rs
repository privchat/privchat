//! Per-voter native journal. An entry frame is never visible until its
//! terminating state frame. Checkpoint replacement publishes a whole file.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};
use tempfile::NamedTempFile;

const MAGIC: &[u8; 8] = b"PCWAL001";
const HEADER: usize = 17;
const TAG: usize = 32;
const ENTRY: u8 = 1;
const STATE: u8 = 2;

#[derive(Clone, PartialEq, prost::Message)]
pub(super) struct State {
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
pub(super) struct Index {
    file: File,
    pub state: State,
    rows: BTreeMap<u64, Location>,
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
        let mut data = vec![0; row.len as usize];
        #[cfg(unix)]
        std::os::unix::fs::FileExt::read_exact_at(&self.file, &mut data, row.offset)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            let mut n = 0;
            while n < data.len() {
                let count = self.file.seek_read(&mut data[n..], row.offset + n as u64)?;
                ensure!(count > 0, "short WAL read");
                n += count;
            }
        }
        ensure!(
            Sha256::digest(&data)[..] == row.digest,
            "WAL entry checksum mismatch"
        );
        Ok(data)
    }
    pub fn entry(&self, i: u64) -> Result<Entry> {
        let e = Entry::decode(self.raw(i)?.as_slice())?;
        ensure!(e.index == i && e.term == self.term(i)?, "invalid WAL entry");
        Ok(e)
    }
    pub fn update(&mut self, delta: Delta) -> Result<()> {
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
                && floor <= s.applied
                && s.applied <= s.hard.commit
                && s.hard.commit <= next
                && s.read_floor <= s.applied
                && !s.members.voters.is_empty(),
            "invalid WAL state"
        );
        ensure!(
            s.hard.term >= self.state.hard.term
                && s.hard.commit >= self.state.hard.commit
                && s.applied >= self.state.applied
                && s.read_floor >= self.state.read_floor,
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

pub(super) struct Delta {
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
    fn frame(&mut self, w: &mut impl Write, kind: u8, body: &[u8]) -> Result<()> {
        ensure!(body.len() <= FRAME_LIMIT, "oversized WAL frame");
        let n = u32::try_from(body.len())?;
        let mut h = [0; HEADER];
        h[..8].copy_from_slice(MAGIC);
        h[8] = kind;
        h[9..13].copy_from_slice(&n.to_be_bytes());
        h[13..].copy_from_slice(&(!n).to_be_bytes());
        let tag = self.seal(&h, body);
        w.write_all(&h)?;
        w.write_all(body)?;
        w.write_all(&tag)?;
        Ok(())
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

pub(super) struct Wal {
    path: PathBuf,
    file: File,
    chain: Chain,
    failed: bool,
}
impl Wal {
    pub fn open(path: &Path, initial: State) -> Result<(Self, Index)> {
        if !path.try_exists()? {
            return Self::replace(path, initial, None, &[]);
        }
        let mut file = fs::OpenOptions::new().read(true).write(true).open(path)?;
        let end = file.metadata()?.len();
        let mut index = Index {
            file: file.try_clone()?,
            state: State::default(),
            rows: BTreeMap::new(),
        };
        let mut chain = Chain::default();
        let mut stable = Chain::default();
        let mut rows = Vec::new();
        while end - chain.pos >= HEADER as u64 {
            let mut h = [0; HEADER];
            file.read_exact(&mut h)?;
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
            let mut data = vec![0; len as usize];
            file.read_exact(&mut data)?;
            let mut tag = [0; TAG];
            file.read_exact(&mut tag)?;
            ensure!(tag == chain.seal(&h, &data), "WAL checksum mismatch");
            if h[8] == ENTRY {
                let e = Entry::decode(data.as_slice())?;
                rows.push((
                    e.index,
                    Location {
                        offset,
                        len,
                        term: e.term,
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
        if stable.pos != end {
            file.set_len(stable.pos)?;
            file.sync_all()?;
        }
        file.seek(SeekFrom::Start(stable.pos))?;
        Ok((
            Self {
                file,
                path: path.to_owned(),
                chain: stable,
                failed: false,
            },
            index,
        ))
    }

    fn check_file(&self) -> Result<()> {
        let live = std::fs::metadata(&self.path)?;
        ensure!(live.len() == self.chain.pos, "unexpected WAL length");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let current = self.file.metadata()?;
            ensure!(
                (live.dev(), live.ino()) == (current.dev(), current.ino()),
                "WAL replaced"
            );
        }
        Ok(())
    }

    pub fn append(&mut self, state: State, entries: &[Entry], sync: bool) -> Result<Delta> {
        ensure!(!self.failed, "WAL writer poisoned");
        self.failed = true;
        self.check_file()?;
        let mut bytes = Vec::new();
        let mut rows = Vec::with_capacity(entries.len());
        for e in entries {
            rows.push((
                e.index,
                self.chain.entry(&mut bytes, &e.encode_to_vec(), e.term)?,
            ));
        }
        self.chain
            .frame(&mut bytes, STATE, &state.encode_to_vec())?;
        self.file.write_all(&bytes)?;
        if sync {
            self.file.sync_all()?;
        }
        self.failed = false;
        Ok(Delta { state, rows })
    }

    fn replace(
        path: &Path,
        state: State,
        old: Option<&Index>,
        entries: &[Entry],
    ) -> Result<(Self, Index)> {
        let dir = path.parent().context("missing WAL directory")?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        let mut chain = Chain::default();
        let mut rows = Vec::new();
        let start = state.anchor.get_metadata().index;
        let cutoff = entries.first().map_or(state.last, |e| e.index - 1);
        if let Some(index) = old {
            for i in start + 1..=cutoff {
                rows.push((i, chain.entry(&mut tmp, &index.raw(i)?, index.term(i)?)?));
            }
        }
        for e in entries.iter().filter(|e| e.index > start) {
            rows.push((e.index, chain.entry(&mut tmp, &e.encode_to_vec(), e.term)?));
        }
        chain.frame(&mut tmp, STATE, &state.encode_to_vec())?;
        let mut view = Index {
            file: tmp.as_file().try_clone()?,
            state: State::default(),
            rows: BTreeMap::new(),
        };
        view.update(Delta { state, rows })?;
        tmp.as_file().sync_all()?;
        let file = tmp.persist(path).map_err(|e| e.error)?;
        File::open(dir)?.sync_all()?;
        Ok((
            Self {
                file,
                path: path.to_owned(),
                chain,
                failed: false,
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
        let (writer, index) = Self::replace(&self.path, state, old, entries)?;
        *self = writer;
        Ok(index)
    }
}
