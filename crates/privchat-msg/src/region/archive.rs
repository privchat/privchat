//! Archive only the already projected, immutable prefix. Never block Raft on
//! external storage. A failed publication leaves the local log intact.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
};
pub(super) type Job = tokio::task::JoinHandle<Result<(u64, Vec<u8>)>>;

pub(super) fn publish(c: Config, floor: u64, end: u64) -> Result<(u64, Vec<u8>)> {
    let dir = c.archive_dir.as_ref().context("missing archive_dir")?;
    let db = rusqlite::Connection::open_with_flags(
        c.path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    // Finish each SQLite read before touching remote storage. A slow archive
    // must not pin a WAL reader for the duration of an entire segment.
    let mut stmt = db.prepare("SELECT data FROM log WHERE idx=?")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    let mut hash = Sha256::new();
    let mut record = |data: &[u8]| -> Result<()> {
        let size = u32::try_from(data.len())?.to_be_bytes();
        hash.update(size);
        hash.update(data);
        tmp.write_all(&size)?;
        tmp.write_all(data)?;
        Ok(())
    };
    record(&serde_json::to_vec(&(
        "privchat-archive-v1",
        c.identity(),
        floor + 1,
        end,
    ))?)?;
    for i in floor + 1..=end {
        let data: Vec<u8> = stmt
            .query_row([i], |r| r.get(0))
            .context("missing archive row")?;
        let e = Entry::decode(data.as_slice())?;
        ensure!(e.index == i && e.term > 0, "bad archive sequence");
        record(&data)?;
    }
    tmp.as_file().sync_all()?;
    let digest = hash.finalize();
    let path = dir.join(format!("{digest:x}.raft"));
    // Re-publishing the same range after a crash is idempotent.
    match tmp.persist_noclobber(&path) {
        Ok(_) => (),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    fs::File::open(dir)?.sync_all()?;
    let mut reader = fs::File::open(path)?;
    let mut verify = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        verify.update(&buf[..n]);
    }
    ensure!(verify.finalize() == digest, "archive checksum mismatch");
    let mut ctx = CHECKPOINT.to_vec();
    ctx.extend_from_slice(&end.to_be_bytes());
    ctx.extend_from_slice(&digest);
    Ok((floor, ctx))
}

// Stream the hash chain backwards from the snapshot's certified digest. Each
// segment after the first contains the marker for its predecessor. Never feed
// rows into the PG projector before verifying the entire required interval.
pub(super) struct Recovery {
    pub file: tempfile::NamedTempFile,
    pub floor: u64,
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
pub(super) fn recover(c: Config, pos: u64, floor: u64) -> Result<Recovery> {
    let directory = c
        .archive_dir
        .as_ref()
        .context("recovery requires archive_dir")?;
    let db = rusqlite::Connection::open_with_flags(
        c.path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let anchor: Vec<u8> =
        db.query_row("SELECT anchor FROM raft_meta WHERE id=1", [], |r| r.get(0))?;
    let anchor = Snapshot::decode(anchor.as_slice())?;
    ensure!(
        anchor.get_metadata().index == floor && floor > pos,
        "inconsistent recovery floor"
    );
    let identity = c.identity();
    let mut digest: [u8; 32] = anchor
        .data
        .strip_prefix(identity.as_bytes())
        .context("archive identity mismatch")?
        .last_chunk::<32>()
        .copied()
        .context("invalid anchor digest")?;
    let file = tempfile::NamedTempFile::new_in(&c.dir)?;
    let mut stage = rusqlite::Connection::open(file.path())?;
    stage.execute_batch("CREATE TABLE log(idx INTEGER PRIMARY KEY,data BLOB NOT NULL)")?;
    let mut end = floor;
    let mut term = anchor.get_metadata().term;
    while end > pos {
        let name = digest
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect::<String>();
        let mut reader = std::io::BufReader::new(
            fs::File::open(directory.join(format!("{name}.raft")))
                .context("missing recovery segment")?,
        );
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
        let tx = stage.transaction()?;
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
                tx.execute("INSERT INTO log VALUES(?,?)", rusqlite::params![idx, data])?;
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
        term = first_term;
        tx.commit()?;
        end = first - 1;
        if end > pos {
            digest = prev.context("unlinked recovery segment")?;
        }
    }
    eprintln!(
        "verified archive group={} through {floor} from {pos}",
        c.group
    );
    Ok(Recovery { file, floor })
}
