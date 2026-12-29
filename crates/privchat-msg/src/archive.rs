//! Archive only the already projected, immutable prefix. Never block Raft on
//! external storage. A failed publication leaves the local log intact.
use crate::{config::Config, wal, FRAME_LIMIT};
use anyhow::{ensure, Context, Result};
use prost::Message as _;
use raft::prelude::{Entry, Snapshot};
use std::sync::Arc;

pub const CHECKPOINT: &[u8] = b"pg-checkpoint-v1";
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufWriter, Read, Seek, SeekFrom, Write},
};

// A digest checks the bytes we read, not the path that a later
// recovery will open. Recheck the published name before certifying it.
fn check_segment(path: &std::path::Path, file: &fs::File, len: u64) -> Result<()> {
    let named = fs::symlink_metadata(path)?;
    let open = file.metadata()?;
    ensure!(
        named.is_file() && open.is_file() && named.len() == len && open.len() == len,
        "archive segment changed type or length"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            (named.dev(), named.ino()) == (open.dev(), open.ino()),
            "archive segment replaced"
        );
    }
    Ok(())
}

fn open_segment(path: &std::path::Path) -> Result<(fs::File, u64)> {
    let meta = fs::symlink_metadata(path)?;
    let file = super::local_file::open(path, &meta, false)?;
    check_segment(path, &file, meta.len())?;
    Ok((file, meta.len()))
}

/// The caller supplies one already-applied entry at a time, with no lock
/// held across file I/O. Publication is idempotent for identical ranges.
pub fn publish(
    c: &Config,
    floor: u64,
    end: u64,
    mut read: impl FnMut(u64) -> Result<Vec<u8>>,
) -> Result<(u64, Vec<u8>)> {
    let dir = c.archive_dir.as_ref().context("missing archive_dir")?;
    ensure!(floor < end, "empty or reversed archive interval");
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    let mut output = BufWriter::with_capacity(128 << 10, tmp.as_file_mut());
    let mut hash = Sha256::new();
    let mut record = |data: &[u8]| -> Result<()> {
        let size = u32::try_from(data.len())?.to_be_bytes();
        hash.update(size);
        hash.update(data);
        output.write_all(&size)?;
        output.write_all(data)?;
        Ok(())
    };
    record(&serde_json::to_vec(&(
        "privchat-archive-v1",
        c.identity(),
        floor + 1,
        end,
    ))?)?;
    for i in floor + 1..=end {
        let data = read(i)?;
        ensure!(data.len() <= FRAME_LIMIT, "oversized archive entry");
        let e = Entry::decode(data.as_slice())?;
        ensure!(e.index == i && e.term > 0, "bad archive sequence");
        record(&data)?;
    }
    output.flush()?;
    drop(output);
    tmp.as_file().sync_all()?;
    let expected = tmp.as_file().metadata()?.len();
    let digest = hash.finalize();
    let path = dir.join(format!("{digest:x}.raft"));
    // Re-publishing the same range after a crash is idempotent.
    match tmp.persist_noclobber(&path) {
        Ok(_) => (),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    fs::File::open(dir)?.sync_all()?;
    let (file, len) = open_segment(&path)?;
    ensure!(len == expected, "unexpected archive segment length");
    let mut reader = (&file).take(len);
    let mut verify = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        verify.update(&buf[..n]);
    }
    ensure!(
        reader.limit() == 0 && verify.finalize() == digest,
        "archive checksum mismatch"
    );
    check_segment(&path, &file, len)?;
    let mut ctx = CHECKPOINT.to_vec();
    ctx.extend_from_slice(&end.to_be_bytes());
    ctx.extend_from_slice(&digest);
    Ok((floor, ctx))
}

// Stream the hash chain backwards from the snapshot's certified digest. Each
// segment after the first contains the marker for its predecessor. Never feed
// rows into the PG projector before verifying the entire required interval.
// Archive history may span years even when the live WAL is small.
// Stage a fixed-size positional index on disk, not one heap item per row.
// Only verified data is returned. Both files disappear on last close.
const SLOT_BYTES: usize = 8 + 4 + 32;

fn slot(pos: u64, index: u64) -> Result<u64> {
    index
        .checked_sub(pos)
        .and_then(|n| n.checked_sub(1))
        .and_then(|n| n.checked_mul(SLOT_BYTES as u64))
        .context("invalid archive index offset")
}

fn tag(index: u64, offset: u64, data: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(index.to_be_bytes())
        .chain_update(offset.to_be_bytes())
        .chain_update(data)
        .finalize()
        .into()
}

#[derive(Clone)]
pub struct Recovery {
    file: Arc<fs::File>,
    rows: Arc<fs::File>,
    pos: u64,
    pub floor: u64,
}

impl Recovery {
    pub fn raw(&self, i: u64) -> Result<Vec<u8>> {
        ensure!(i > self.pos && i <= self.floor, "missing staged record");
        let mut row = [0; SLOT_BYTES];
        wal::read_at(&self.rows, &mut row, slot(self.pos, i)?)?;
        let offset = u64::from_be_bytes(row[..8].try_into()?);
        let len = u32::from_be_bytes(row[8..12].try_into()?) as usize;
        ensure!(len > 0 && len <= FRAME_LIMIT, "invalid staged record size");
        let mut data = vec![0; len];
        wal::read_at(&self.file, &mut data, offset)?;
        ensure!(
            tag(i, offset, &data)[..] == row[12..],
            "staged record checksum mismatch"
        );
        Ok(data)
    }
}
fn record(reader: &mut impl Read, hash: &mut Sha256) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    reader.read_exact(&mut len)?;
    let size = u32::from_be_bytes(len) as usize;
    ensure!(size <= FRAME_LIMIT, "oversized archive record");
    let mut data = vec![0; size];
    reader.read_exact(&mut data)?;
    hash.update(len);
    hash.update(&data);
    Ok(data)
}
/// Both legacy and owner-bound checkpoints identify one exact Raft group.
pub fn validate_snapshot(s: &Snapshot, cluster: &str) -> Result<()> {
    let m = s.get_metadata();
    ensure!(
        m.index > 0
            && m.index < u64::MAX
            && m.term > 0
            && !m.get_conf_state().voters.is_empty()
            && (s.data.len() == cluster.len() + 32 || s.data.len() == cluster.len() + 48)
            && s.data.starts_with(cluster.as_bytes()),
        "invalid PostgreSQL checkpoint"
    );
    Ok(())
}

pub fn recover(c: &Config, pos: u64, floor: u64, anchor: &Snapshot) -> Result<Recovery> {
    let directory = c
        .archive_dir
        .as_ref()
        .context("recovery requires archive_dir")?;
    ensure!(
        anchor.get_metadata().index == floor && floor > pos,
        "inconsistent recovery floor"
    );
    let identity = c.identity();
    validate_snapshot(anchor, &identity)?;
    let mut digest: [u8; 32] = anchor
        .data
        .strip_prefix(identity.as_bytes())
        .context("archive identity mismatch")?
        .last_chunk::<32>()
        .copied()
        .context("invalid anchor digest")?;
    let mut payload = tempfile::tempfile_in(&c.dir)?;
    let mut index = tempfile::tempfile_in(&c.dir)?;
    let mut file = BufWriter::with_capacity(128 << 10, &mut payload);
    let mut rows = BufWriter::with_capacity(64 << 10, &mut index);
    let mut offset = 0u64;
    let mut end = floor;
    let mut term = anchor.get_metadata().term;
    while end > pos {
        let name = digest
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect::<String>();
        let path = directory.join(format!("{name}.raft"));
        let (segment, len) = open_segment(&path).context("missing recovery segment")?;
        let mut reader = std::io::BufReader::new(&segment);
        let mut hash = Sha256::new();
        let (format, group, first, last): (String, String, u64, u64) =
            serde_json::from_slice(&record(&mut reader, &mut hash)?)?;
        ensure!(
            format == "privchat-archive-v1"
                && group == identity
                && first >= 1
                && first <= end
                && last == end,
            "wrong recovery segment"
        );

        // Segments arrive newest first, entries inside each segment oldest
        // first. One seek per segment allows sequential writes within it.
        rows.seek(SeekFrom::Start(slot(pos, first.max(pos + 1))?))?;
        let mut prev = None;
        let mut first_term = 0;
        let mut current = 0;
        for idx in first..=last {
            let data = record(&mut reader, &mut hash)?;
            let entry = Entry::decode(data.as_slice())?;
            ensure!(
                entry.index == idx && entry.term >= current && entry.term > 0,
                "archive gap or term regression"
            );
            if idx == first {
                first_term = entry.term;
            }
            current = entry.term;
            if let Some(cert) = entry.context.strip_prefix(CHECKPOINT) {
                ensure!(
                    cert.len() == 40
                        && prev.is_none()
                        && u64::from_be_bytes(cert[..8].try_into()?) == first - 1,
                    "invalid preceding checkpoint"
                );
                prev = Some(<[u8; 32]>::try_from(&cert[8..])?);
            }
            if idx > pos {
                file.write_all(&data)?;
                rows.write_all(&offset.to_be_bytes())?;
                rows.write_all(&u32::try_from(data.len())?.to_be_bytes())?;
                rows.write_all(&tag(idx, offset, &data))?;
                offset = offset
                    .checked_add(data.len() as u64)
                    .context("archive staging overflow")?;
            }
        }
        ensure!(
            reader.read(&mut [0])? == 0 && hash.finalize()[..] == digest,
            "corrupt archive segment"
        );
        ensure!(
            current <= term && (end != floor || current == term),
            "incorrect archive term"
        );
        check_segment(&path, &segment, len)?;
        term = first_term;

        end = first - 1;
        if end > pos {
            digest = prev.context("unlinked recovery segment")?;
        }
    }
    file.flush()?;
    rows.flush()?;
    drop(file);
    drop(rows);
    ensure!(
        index.metadata()?.len()
            == (floor - pos)
                .checked_mul(SLOT_BYTES as u64)
                .context("archive index overflow")?
            && payload.metadata()?.len() == offset,
        "incomplete archive staging"
    );
    eprintln!(
        "verified archive group={} through {floor} from {pos}",
        c.group
    );
    Ok(Recovery {
        file: Arc::new(payload),
        rows: Arc::new(index),
        pos,
        floor,
    })
}

#[test]
fn staged_archive_binds_positions_and_rejects_corrupt_lengths() -> Result<()> {
    let mut file = tempfile::tempfile()?;
    let mut index = tempfile::tempfile()?;
    file.write_all(b"record")?;
    for _ in 0..2 {
        index.write_all(&0u64.to_be_bytes())?;
        index.write_all(&6u32.to_be_bytes())?;
        index.write_all(&tag(42, 0, b"record"))?;
    }
    let stage = Recovery {
        file: Arc::new(file),
        rows: Arc::new(index),
        pos: 41,
        floor: 43,
    };
    assert_eq!(stage.raw(42)?, b"record");
    assert!(stage.raw(43).is_err());
    assert!(stage.raw(44).is_err());
    assert!(slot(0, u64::MAX).is_err());
    let mut index = stage.rows.try_clone()?;
    index.seek(SeekFrom::Start(8))?;
    index.write_all(&u32::MAX.to_be_bytes())?;
    assert!(stage
        .raw(42)
        .unwrap_err()
        .to_string()
        .contains("record size"));
    Ok(())
}

#[test]
fn archive_verification_requires_the_original_regular_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("segment.raft");
    assert!(open_segment(dir.path()).is_err());
    fs::write(&path, b"original")?;
    let (file, len) = open_segment(&path)?;
    check_segment(&path, &file, len)?;
    fs::write(&path, b"short")?;
    assert!(check_segment(&path, &file, len).is_err());
    #[cfg(unix)]
    {
        fs::write(&path, b"original")?;
        fs::rename(&path, dir.path().join("old"))?;
        fs::write(&path, b"original")?;
        assert!(check_segment(&path, &file, len).is_err());
    }
    fs::remove_file(&path)?;
    assert!(check_segment(&path, &file, len).is_err());
    Ok(())
}

#[test]
fn snapshot_requires_exact_identity_and_supported_owner_width() -> Result<()> {
    let mut snapshot = Snapshot::default();
    let meta = snapshot.mut_metadata();
    meta.index = 4;
    meta.term = 2;
    meta.mut_conf_state().set_voters(vec![1, 2, 3]);
    for width in [32, 48] {
        snapshot.data = [b"east".as_slice(), &vec![7; width]].concat();
        validate_snapshot(&snapshot, "east")?;
        assert!(validate_snapshot(&snapshot, "west").is_err());
        snapshot.data.push(0);
        assert!(validate_snapshot(&snapshot, "east").is_err());
    }
    Ok(())
}
