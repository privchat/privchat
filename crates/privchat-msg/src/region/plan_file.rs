//! Local operator plans are published by atomic rename. Read exactly one
//! bounded version, even if a writer races the metadata check.
use anyhow::{ensure, Result};
use std::{
    fs,
    io::{ErrorKind, Read},
    path::Path,
};

const LIMIT: u64 = 4096;

pub(super) fn read(path: &Path) -> Result<Option<String>> {
    let before = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        before.is_file() && before.len() <= LIMIT,
        "expected regular plan file <= 4096 bytes"
    );
    let file = super::local_file::open(path, &before, false)?;
    let mut text = String::new();
    (&file).take(LIMIT + 1).read_to_string(&mut text)?;
    let after = fs::symlink_metadata(path)?;
    ensure!(
        after.is_file() && after.len() == before.len() && text.len() as u64 == before.len(),
        "plan changed during read"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            (after.dev(), after.ino()) == (before.dev(), before.ino()),
            "plan replaced"
        );
    }
    Ok(Some(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_size_and_type() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("plan");
        assert!(read(&path)?.is_none());
        assert!(read(dir.path()).is_err());
        fs::write(&path, [b'x'; LIMIT as usize])?;
        assert_eq!(read(&path)?.unwrap().len(), LIMIT as usize);
        fs::write(&path, [b'x'; LIMIT as usize + 1])?;
        assert!(read(&path).is_err());
        fs::write(&path, [0xff])?;
        assert!(read(&path).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn plan_rejects_links_and_pipes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("plan");
        let target = dir.path().join("target");
        std::os::unix::fs::symlink(&target, &path)?;
        assert!(read(&path).is_err());
        fs::write(&target, "from = [1,2,3]")?;
        assert!(read(&path).is_err());
        let fifo = dir.path().join("fifo");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()?
            .success());
        assert!(read(&fifo).is_err());
        Ok(())
    }
}
