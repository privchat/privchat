//! Stream a single multipart object into the locked, node-owned staging directory.
use super::{ChunkedSession, Error};
use axum_extra::extract::Multipart;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::time::{timeout, Duration};

fn invalid() -> Error {
    Error(400, 10100, "Invalid whole upload".into())
}

pub(super) async fn receive(
    session: &ChunkedSession,
    mut form: Multipart,
) -> Result<(Option<String>, String), Error> {
    let expected = session.manifest().total_size;
    let mut digest = Sha256::new();
    let mut received = 0;
    let mut business = None;
    let mut seen = false;
    let mut fields = 0;
    // Never let a cancelled async write target the next request's inode.
    let path = session.assembled_path();
    match std::fs::remove_file(&path) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(_) => return Err(Error::storage()),
    }
    let mut file =
        tokio::fs::File::from_std(std::fs::File::create_new(path).map_err(|_| Error::storage())?);
    let timed_out = |_| Error(408, 10100, "Upload timed out".into());
    let idle = Duration::from_secs(60);
    while let Some(mut part) = timeout(idle, form.next_field())
        .await
        .map_err(timed_out)?
        .map_err(|_| invalid())?
    {
        fields += 1;
        if fields > 32 {
            return Err(invalid());
        }
        let name = part.name().unwrap_or("").to_owned();
        let data = name == "file";
        if data && seen || name == "business_id" && business.is_some() {
            return Err(invalid());
        }
        seen |= data;
        let mut small = Vec::new();
        while let Some(bytes) = timeout(idle, part.chunk())
            .await
            .map_err(timed_out)?
            .map_err(|_| invalid())?
        {
            if data {
                received += bytes.len() as u64;
                if received > expected {
                    return Err(invalid());
                }
                digest.update(&bytes);
                file.write_all(&bytes).await.map_err(|_| Error::storage())?;
            } else {
                if small.len() + bytes.len() > 2048 {
                    return Err(invalid());
                }
                small.extend_from_slice(&bytes);
            }
        }
        if name == "business_id" {
            let id = String::from_utf8(small).map_err(|_| invalid())?;
            if id.contains('\0') {
                return Err(invalid());
            }
            business = Some(id);
        }
    }
    if !seen || received != expected {
        return Err(invalid());
    }
    file.flush().await.map_err(|_| Error::storage())?;
    Ok((business, hex::encode(digest.finalize())))
}
