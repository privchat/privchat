//! Preflight before deduplication, allocation or storage access.
use privchat_internal::file_upload::FileType;

pub use privchat_internal::file_upload::MAX_FILENAME_BYTES;

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum Rejection {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("文件名过长（最多 {MAX_FILENAME_BYTES} 字节）")]
    Filename,
    #[error("文件大小超过限制（最大 {0} MB）")]
    TooLarge(i64),
}

fn filename(name: Option<&str>) -> Result<(), Rejection> {
    if name.is_some_and(|s| s.len() > MAX_FILENAME_BYTES) {
        return Err(Rejection::Filename);
    }
    Ok(())
}

fn limit(kind: &FileType, size: i64) -> Result<i64, Rejection> {
    let max = kind.max_size_bytes() as i64;
    if size > max {
        return Err(Rejection::TooLarge(max / 1024 / 1024));
    }
    Ok(max)
}

fn digest(raw: &str, message: &'static str) -> Result<String, Rejection> {
    let raw = raw.trim();
    if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Rejection::Invalid(message));
    }
    Ok(raw.to_ascii_lowercase())
}

pub fn whole(
    kind: &FileType,
    size: i64,
    name: Option<&str>,
    hash: Option<&str>,
) -> Result<(i64, Option<String>), Rejection> {
    if size <= 0 {
        return Err(Rejection::Invalid("file_size 必须大于 0"));
    }
    filename(name)?;
    Ok((
        limit(kind, size)?,
        hash.map(|h| digest(h, "sha256 必须是 64 位十六进制（SHA-256）"))
            .transpose()?,
    ))
}

pub fn chunked(
    kind: &FileType,
    size: i64,
    name: Option<&str>,
    hash: &str,
    business: &str,
) -> Result<(i64, String), Rejection> {
    if size <= 0 {
        return Err(Rejection::Invalid("plaintext_size 必须大于 0"));
    }
    let max = limit(kind, size)?;
    let hash = digest(hash, "plaintext_sha256 必须是 64 位十六进制（SHA-256）")?;
    if business.trim().is_empty() {
        return Err(Rejection::Invalid("business_type 不能为空"));
    }
    filename(name)?;
    Ok((max, hash))
}

#[test]
fn admission_boundaries() {
    let kind = FileType::Image;
    let max = kind.max_size_bytes() as i64;
    let hash = format!(" {} ", "AB".repeat(32));
    let name = "名".repeat(85);
    assert_eq!(whole(&kind, max, Some(&name), None).unwrap(), (max, None));
    assert_eq!(
        chunked(&kind, max, None, &hash, "chat").unwrap(),
        (max, "ab".repeat(32))
    );
    assert_eq!(
        whole(&kind, 1, None, Some(&hash)).unwrap().1,
        Some("ab".repeat(32))
    );
    assert_eq!(
        whole(&kind, 1, Some(&(name + "x")), None),
        Err(Rejection::Filename)
    );
    assert!(matches!(
        chunked(&kind, max + 1, None, "", ""),
        Err(Rejection::TooLarge(_))
    ));
    assert!(whole(&kind, 0, None, None).is_err());
    assert!(chunked(&kind, 1, None, &hash, " ").is_err());
    assert!(chunked(&kind, 1, None, &"z".repeat(64), "chat").is_err());
}

/// Recheck frozen fields on the storage owner before reserving an ID or opening an MPU.
pub fn session(input: &privchat_internal::file_open::NewSession) -> Result<(), Rejection> {
    let kind =
        FileType::from_str(&input.file_type).ok_or(Rejection::Invalid("invalid file type"))?;
    let size = i64::try_from(input.plaintext_size)
        .map_err(|_| Rejection::Invalid("invalid plaintext size"))?;
    use privchat_protocol::attachment_crypto as ac;
    if input.format_version != ac::FORMAT_VERSION
        || ac::sealed_len(input.plaintext_size, input.chunk_plain_size).ok() != Some(input.total_size)
    {
        return Err(Rejection::Invalid("invalid attachment geometry"));
    }
    let name = Some(input.filename.as_str());
    let hash = input.plaintext_sha256.as_str();
    if input.transport == privchat_internal::file_open::WHOLE {
        whole(&kind, size, name, Some(hash))?;
    } else {
        chunked(&kind, size, name, hash, &input.business_type)?;
    }
    Ok(())
}
