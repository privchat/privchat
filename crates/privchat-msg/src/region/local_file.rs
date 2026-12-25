//! Open a previously inspected local Raft file, never creating it. The
//! directory still needs exclusive administration; this checks the leaf.
use anyhow::{ensure, Result};
use std::{fs, path::Path};

pub(super) fn open(path: &Path, before: &fs::Metadata, writable: bool) -> Result<fs::File> {
    ensure!(before.is_file(), "expected regular Raft file");
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(writable);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A FIFO installed after stat must not stall WAL startup or replay.
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    let opened = file.metadata()?;
    ensure!(
        opened.is_file() && opened.len() == before.len(),
        "Raft file changed type or length before open"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            (before.dev(), before.ino()) == (opened.dev(), opened.ino()),
            "Raft file replaced before open"
        );
    }
    Ok(file)
}

#[cfg(all(test, unix))]
#[test]
fn switched_leaf_is_refused_even_with_identical_bytes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("live");
    let old = dir.path().join("original");
    fs::write(&path, b"data")?;
    let observed = fs::symlink_metadata(&path)?;
    fs::rename(&path, &old)?;
    fs::write(&path, b"data")?;
    for writable in [true, false] {
        assert!(open(&path, &observed, writable).is_err());
    }
    fs::remove_file(&path)?;
    std::os::unix::fs::symlink(&old, &path)?;
    for writable in [true, false] {
        assert!(open(&path, &observed, writable).is_err());
    }
    fs::remove_file(&path)?;
    assert!(std::process::Command::new("mkfifo")
        .arg(&path)
        .status()?
        .success());
    assert!(open(&path, &observed, false).is_err());
    assert_eq!(fs::read(old)?, b"data");
    Ok(())
}
