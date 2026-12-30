//! Opt-in encrypted downloads for the private volume assigned to this File.
use super::*;
use hmac::{Hmac, Mac};
use privchat_file::download::{node_scope, SIGNED_URL_TTL};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

pub struct Origin {
    source: u32,
    base: String,
    secret: [u8; 32],
    root: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ticket {
    expires: i64,
    sig: String,
}

fn object(key: &str) -> bool {
    let mut parts = key.split('/');
    if !matches!(
        parts.next(),
        Some("images" | "voices" | "videos" | "others" | "files")
    ) {
        return false;
    }
    let (Some(a), Some(b), Some(name), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let Some((hash, id)) = name.strip_suffix(".bin").and_then(|n| n.split_once('-')) else {
        return false;
    };
    hash.len() == 64
        && hash
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        && a == &hash[..2]
        && b == &hash[2..4]
        && id
            .parse::<i64>()
            .is_ok_and(|n| n > 0 && n.to_string() == id)
}

impl Origin {
    pub fn new(source: u32, base: &str, root: PathBuf, secret: [u8; 32]) -> Result<Self> {
        let url = reqwest::Url::parse(base)?;
        ensure!(
            cfg!(unix)
                && url.path().trim_end_matches('/') == "/files"
                && url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "private downloads require Unix and an HTTPS /files origin"
        );
        Ok(Self {
            source,
            base: base.trim_end_matches('/').into(),
            secret,
            root,
        })
    }
    pub fn scope(&self, source: u32) -> Option<[u8; 32]> {
        (source == self.source).then(|| node_scope(source, &self.base))
    }
    fn mac(&self, key: &str, expires: i64) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.secret).expect("fixed key");
        mac.update(b"PC/file/origin/1");
        mac.update(&node_scope(self.source, &self.base));
        mac.update(&expires.to_be_bytes());
        mac.update(key.as_bytes());
        mac
    }
    pub fn sign(&self, key: &str, now: i64) -> Result<(String, i64)> {
        ensure!(object(key), "invalid finalized object");
        let expires = now + SIGNED_URL_TTL.as_secs() as i64;
        let sig = hex::encode(self.mac(key, expires).finalize().into_bytes());
        Ok((
            format!("{}/{key}?expires={expires}&sig={sig}", self.base),
            expires,
        ))
    }
    fn allows(&self, key: &str, t: &Ticket, now: i64) -> bool {
        let mut bytes = [0; 32];
        object(key)
            && t.expires > now
            && t.expires <= now + 930
            && hex::decode_to_slice(&t.sig, &mut bytes).is_ok()
            && self.mac(key, t.expires).verify_slice(&bytes).is_ok()
    }
}

// Walk relative to opened directories. A replaced component cannot redirect
// the final open through a symlink into the staging or credential tree.
#[cfg(unix)]
fn open(root: &std::path::Path, key: &str) -> Result<std::fs::File> {
    use rustix::fs::{openat, Mode, OFlags};
    ensure!(object(key), "invalid object");
    let common = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mut fd = rustix::fs::open(root, common | OFlags::DIRECTORY, Mode::empty())?;
    let mut parts = key.split('/').peekable();
    while let Some(part) = parts.next() {
        let flags = if parts.peek().is_some() {
            common | OFlags::DIRECTORY
        } else {
            common
        };
        fd = openat(&fd, part, flags, Mode::empty())?;
    }
    let file = std::fs::File::from(fd);
    ensure!(file.metadata()?.is_file(), "invalid volume entry");
    Ok(file)
}
#[cfg(not(unix))]
fn open(_: &std::path::Path, _: &str) -> Result<std::fs::File> {
    anyhow::bail!("unsupported volume")
}

fn interval(range: &str, size: u64) -> Option<(u64, u64)> {
    let (first, last) = range.strip_prefix("bytes=")?.split_once('-')?;
    let number = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    let end = size.checked_sub(1)?;
    let (lo, hi) = if first.is_empty() {
        (size.saturating_sub(number(last)?), end)
    } else {
        (
            number(first)?,
            if last.is_empty() {
                end
            } else {
                number(last)?.min(end)
            },
        )
    };
    (lo <= hi).then_some((lo, hi))
}

pub async fn serve(
    State(service): State<Service>,
    axum::extract::Path(key): axum::extract::Path<String>,
    Query(ticket): Query<Ticket>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let worker = service.worker.clone().ok_or(StatusCode::NOT_FOUND)?;
    let origin = worker.origin.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    if !origin.allows(&key, &ticket, chrono::Utc::now().timestamp()) {
        return Err(StatusCode::FORBIDDEN);
    }
    let permit = service
        .downloads
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let root = origin.root.clone();
    let file = tokio::task::spawn_blocking(move || open(&root, &key))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let mut file = tokio::fs::File::from_std(file);
    let size = file
        .metadata()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .len();
    let mut response = axum::http::Response::builder()
        .header("content-type", "application/octet-stream")
        .header("cache-control", "private, no-store")
        .header("accept-ranges", "bytes")
        .header("x-content-type-options", "nosniff");
    let mut len = size;
    if let Some(raw) = headers.get("range") {
        let Some((lo, hi)) = raw
            .to_str()
            .ok()
            .and_then(|r| interval(r, size))
            .filter(|_| headers.get_all("range").iter().count() == 1)
        else {
            return response
                .status(416)
                .header("content-range", format!("bytes */{size}"))
                .body(Body::empty())
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR);
        };
        file.seek(std::io::SeekFrom::Start(lo))
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        len = hi - lo + 1;
        response = response
            .status(206)
            .header("content-range", format!("bytes {lo}-{hi}/{size}"));
    }
    // Keep the permit until the client drains or drops the body.
    let stream = tokio_util::io::ReaderStream::with_capacity(file.take(len), 64 * 1024);
    let stream = futures::StreamExt::map(stream, move |chunk| {
        let _held = &permit;
        chunk
    });
    response
        .header("content-length", len)
        .body(Body::from_stream(stream))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    fn key() -> String {
        format!("images/aa/aa/{}-1.bin", "a".repeat(64))
    }
    #[test]
    fn ticket_binds_volume_object_and_time() -> Result<()> {
        let o = Origin::new(16, "https://one.invalid/files", PathBuf::new(), [7; 32])?;
        let other = Origin::new(17, &o.base, PathBuf::new(), [7; 32])?;
        let k = key();
        let (url, expires) = o.sign(&k, 100)?;
        let t = Ticket {
            expires,
            sig: url.split_once("&sig=").unwrap().1.to_owned(),
        };
        assert!(o.allows(&k, &t, 100));
        assert!(!other.allows(&k, &t, 100));
        assert!(!o.allows(&k, &t, expires));
        assert!(!o.allows(&k.replace("-1", "-2"), &t, 100));
        for bad in [
            "tmp/uploads/x",
            "../site.key",
            &k.replace("/aa/", "/ab/"),
            &k.replace("-1", "-0"),
        ] {
            assert!(o.sign(bad, 100).is_err());
        }
        let wire = privchat_internal::file_read::reply(&url, expires)?;
        let parse = privchat_internal::file_read::parse_node_reply;
        assert!(parse(&wire, 100, &o.base, &k).is_ok());
        assert!(parse(&wire, 100, "https://other.invalid/files", &k).is_err());
        assert!(parse(&wire, 100, &o.base, &k.replace("-1", "-2")).is_err());
        assert!(parse(&wire, expires, &o.base, &k).is_err());
        Ok(())
    }
    #[test]
    fn no_symlinks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let k = key();
        let path = dir.path().join(&k);
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(dir.path().join("secret"), "private")?;
        std::os::unix::fs::symlink(dir.path().join("secret"), &path)?;
        assert!(open(dir.path(), &k).is_err());
        std::fs::remove_file(&path)?;
        std::fs::write(&path, "regular")?;
        open(dir.path(), &k)?;
        std::fs::rename(dir.path().join("images"), dir.path().join("other"))?;
        std::os::unix::fs::symlink(dir.path().join("other"), dir.path().join("images"))?;
        assert!(open(dir.path(), &k).is_err());
        Ok(())
    }
    #[test]
    fn byte_ranges() {
        for (s, r) in [
            ("bytes=2-5", Some((2, 5))),
            ("bytes=-2", Some((8, 9))),
            ("bytes=8-", Some((8, 9))),
            ("bytes=3-22", Some((3, 9))),
            ("bytes=1-2,4-5", None),
            ("bytes=10-", None),
            ("bytes=-0", None),
            ("bytes=3-1", None),
        ] {
            assert_eq!(interval(s, 10), r);
        }
        assert_eq!(interval("bytes=0-", 0), None);
    }
}
