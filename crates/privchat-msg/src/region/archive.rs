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
