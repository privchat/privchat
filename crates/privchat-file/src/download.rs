//! Object storage access for authorized file records. No database access.
use crate::{config::FileStorageSourceConfig, UploadError};
use opendal::Operator;

pub const SIGNED_URL_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

pub fn node_scope(id: u32, base: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(format!("file_node/{id}/{}", base.trim_end_matches('/'))).into()
}

/// Match the bucket namespace without sharing S3 credentials across services.
pub fn scope(src: &FileStorageSourceConfig) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let fields = (
        src.id,
        &src.storage_type,
        &src.endpoint,
        &src.bucket,
        &src.path_prefix,
        &src.region,
        &src.addressing_style,
    );
    Sha256::digest(serde_json::to_vec(&fields).expect("storage scope")).into()
}

const LOCAL_DIRS: [&str; 6] = [
    "images",
    "videos",
    "audios",
    "files",
    "others",
    "thumbnails",
];

/// Publish the operator only after the local namespace is durable.
pub async fn local_operator(src: &FileStorageSourceConfig) -> Result<Operator, UploadError> {
    if src.storage_type != "local" || src.storage_root.trim().is_empty() {
        return Err(UploadError::Validation(
            "expected a local storage root".into(),
        ));
    }
    let root = std::path::PathBuf::from(src.storage_root.trim());
    let id = src.id;
    tokio::task::spawn_blocking(move || {
        let failure = |e: std::io::Error| UploadError::Internal(format!("local storage {id}: {e}"));
        if !root.try_exists().map_err(failure)? {
            crate::publication::create_dir_all_synced(&root).map_err(failure)?;
        }
        let root = root.canonicalize().map_err(failure)?;
        for dir in LOCAL_DIRS {
            std::fs::create_dir_all(root.join(dir)).map_err(failure)?;
        }
        // A later fsync of images/ alone cannot persist its entry in the root.
        crate::publication::fsync_dir(Some(&root))?;
        let path = root
            .to_str()
            .ok_or_else(|| UploadError::Validation("non-UTF8 storage root".into()))?;
        Operator::new(opendal::services::Fs::default().root(path))
            .map(|builder| builder.finish())
            .map_err(|e| UploadError::Internal(format!("local storage {id}: {e}")))
    })
    .await
    .map_err(|e| UploadError::Internal(format!("storage init interrupted: {e}")))?
}

pub async fn probe(operator: &Operator) -> bool {
    use futures::TryStreamExt as _;
    // A one-entry list exercises actual bucket credentials and the configured prefix.
    // An empty bucket is healthy; a missing bucket or denied listing is not.
    match operator.lister_with("/").limit(1).await {
        Ok(mut entries) => entries.try_next().await.is_ok(),
        Err(_) => false,
    }
}

pub async fn read_object(operator: &Operator, path: &str) -> Result<Vec<u8>, UploadError> {
    operator
        .read(path)
        .await
        .map(|buf| buf.to_vec())
        .map_err(|e| UploadError::Internal(format!("存储读取失败: {e}")))
}

pub fn s3_operator(src: &FileStorageSourceConfig) -> Result<Operator, UploadError> {
    if src.storage_type != "s3" {
        return Err(UploadError::Validation("expected S3 source".into()));
    }
    let endpoint = src
        .endpoint
        .as_deref()
        .ok_or_else(|| UploadError::Internal("S3 存储源缺少 endpoint".to_string()))?
        .trim();
    let bucket = src
        .bucket
        .as_deref()
        .ok_or_else(|| UploadError::Internal("S3 存储源缺少 bucket".to_string()))?
        .trim();
    let access_key_id = src
        .access_key_id
        .as_deref()
        .ok_or_else(|| UploadError::Internal("S3 存储源缺少 access_key_id".to_string()))?
        .trim();
    let secret_access_key = src
        .secret_access_key
        .as_deref()
        .ok_or_else(|| UploadError::Internal("S3 存储源缺少 secret_access_key".to_string()))?
        .trim();
    if endpoint.is_empty()
        || bucket.is_empty()
        || access_key_id.is_empty()
        || secret_access_key.is_empty()
    {
        return Err(UploadError::Internal(
            "S3 存储源 endpoint / bucket / access_key_id / secret_access_key 均不能为空"
                .to_string(),
        ));
    }
    let endpoint_url = if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        endpoint.to_string()
    } else {
        format!("https://{}", endpoint)
    };
    // 🔴 寻址方式与 region 必须与 `s3_backend` 同口径。
    //
    // 这里原来写死 `region("auto")` 且从不开虚拟主机寻址，于是签出来的读地址
    // 是 path-style `{endpoint}/{bucket}/{key}`。腾讯 COS 明确禁止 path-style：
    // 实测同一个对象，虚拟主机寻址 200、path-style 403。上传面（s3_backend）
    // 一直是对的，读取面不是——表现为**东西传上去了、收件人永远只看到
    // 「[图片]」占位**，而链路上没有任何一处报错。
    let region = src
        .region
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or("us-east-1");
    let virtual_hosted = match src
        .addressing_style
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None | Some("path") => false,
        Some("virtual") => true,
        Some(other) => {
            return Err(UploadError::Internal(format!(
                "存储源 id={} addressing_style={other} 非法，只支持 path / virtual",
                src.id
            )))
        }
    };
    let mut builder = opendal::services::S3::default()
        .bucket(bucket)
        .endpoint(&endpoint_url)
        .region(region)
        .access_key_id(access_key_id)
        .secret_access_key(secret_access_key);
    if virtual_hosted {
        builder = builder.enable_virtual_host_style();
    }
    if let Some(ref prefix) = src.path_prefix {
        let p = prefix.trim().trim_end_matches('/');
        if !p.is_empty() {
            builder = builder.root(p);
        }
    }
    let op: Operator = Operator::new(builder)
        .map_err(|e| UploadError::Internal(format!("构建 S3 Operator 失败: {}", e)))?
        .finish();

    Ok(op)
}

/// Direct uploads store a full key. Proxy uploads may already be relative.
pub fn relative_path(prefix: Option<&str>, key: &str) -> String {
    prefix
        .map(|p| p.trim().trim_matches('/'))
        .filter(|p| !p.is_empty())
        .and_then(|p| key.strip_prefix(p)?.strip_prefix('/'))
        .unwrap_or(key)
        .to_owned()
}

pub async fn sign_read(
    source: &FileStorageSourceConfig,
    op: &Operator,
    key: &str,
) -> Result<(String, i64), UploadError> {
    let path = relative_path(source.path_prefix.as_deref(), key);
    if source.storage_type != "s3" || path.split('/').any(|s| matches!(s, "" | "." | "..")) {
        return Err(UploadError::Validation(
            "invalid object source or key".into(),
        ));
    }
    let expires = chrono::Utc::now().timestamp() + SIGNED_URL_TTL.as_secs() as i64;
    let signed = op
        .presign_read(&path, SIGNED_URL_TTL)
        .await
        .map_err(|_| UploadError::Internal("object signing failed".into()))?;
    Ok((signed.uri().to_string(), expires))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn source(style: &str) -> FileStorageSourceConfig {
        serde_json::from_value(serde_json::json!({
            "id":1,"storage_type":"s3","endpoint":"https://objects.example.org",
            "bucket":"media","access_key_id":"fixture","secret_access_key":"fixture-secret",
            "path_prefix":"chat/","addressing_style":style,"region":"us-east-1"
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn authorized_reads_require_the_owner_and_never_fallback_on_signing_failure() {
        use crate::storage::Storage;
        let no_trace = || panic!("local reads must not start remote signing");
        for (style, base) in [
            ("virtual", "https://media.objects.example.org/chat/"),
            ("path", "https://objects.example.org/media/chat/"),
        ] {
            let mut src = source(style);
            for key in ["chat/images/a.png", "images/a.png"] {
                assert_eq!(access_url(&src, key), format!("{base}images/a.png"));
            }
            src.base_url = Some("https://cdn.invalid/".into());
            assert_eq!(
                access_url(&src, "chat/images/a.png"),
                "https://cdn.invalid/chat/images/a.png"
            );
            let storage = Storage::default();
            assert!(authorized_url(&src, "images/a.png", None, None, no_trace)
                .await
                .is_err());
            assert!(
                authorized_url(&src, "images/a.png", None, Some(&storage), no_trace)
                    .await
                    .is_err()
            );
            storage
                .initialize(&[(src.id, src.clone())].into(), src.id, None)
                .await
                .unwrap();
            assert!(
                authorized_url(&src, "../private", None, Some(&storage), no_trace)
                    .await
                    .is_err()
            );
            for key in ["chat/images/a.png", "images/a.png"] {
                let (url, _) = authorized_url(&src, key, None, Some(&storage), no_trace)
                    .await
                    .unwrap();
                assert!(url.starts_with(&format!("{base}images/a.png?")));
            }
        }
    }

    #[tokio::test]
    async fn local_init_reopens_objects_and_rejects_invalid_namespaces() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("nested/store");
        let mut src = source("path");
        src.storage_root = root.display().to_string();
        assert!(local_operator(&src).await.is_err());
        assert!(!root.exists());
        src.storage_type = "local".into();
        let first = local_operator(&src).await.unwrap();
        for dir in LOCAL_DIRS {
            assert!(root.join(dir).is_dir());
        }
        assert!(probe(&first).await);
        assert!(read_object(&first, "images/missing").await.is_err());
        first.write("images/item", "data").await.unwrap();
        let reopened = local_operator(&src).await.unwrap();
        assert_eq!(
            read_object(&reopened, "images/item").await.unwrap(),
            b"data"
        );
        std::fs::remove_dir(root.join("videos")).unwrap();
        std::fs::write(root.join("videos"), b"conflict").unwrap();
        assert!(local_operator(&src).await.is_err());
        assert_eq!(std::fs::read(root.join("videos")).unwrap(), b"conflict");
    }

    #[tokio::test]
    async fn signs_both_key_shapes_and_preserves_similar_directory_names() {
        for (style, base) in [
            ("path", "https://objects.example.org/media/chat/"),
            ("virtual", "https://media.objects.example.org/chat/"),
        ] {
            let src = source(style);
            let op = s3_operator(&src).unwrap();
            for (key, tail) in [
                ("chat/images/a.png", "images/a.png"),
                ("images/a.png", "images/a.png"),
                ("chatty/a.png", "chatty/a.png"),
            ] {
                let before = chrono::Utc::now().timestamp();
                let (url, expires) = sign_read(&src, &op, key).await.unwrap();
                let wire = privchat_internal::file_read::reply(&url, expires).unwrap();
                assert_eq!(
                    privchat_internal::file_read::parse_reply(&wire, before)
                        .unwrap()
                        .0,
                    url
                );
                assert!(url.starts_with(&format!("{base}{tail}?")));
                assert!(url.contains("X-Amz-Expires=900") && url.contains("X-Amz-Signature="));
                assert!((before + 900..=chrono::Utc::now().timestamp() + 900).contains(&expires));
            }
        }
    }

    #[test]
    fn scope_binds_namespace_but_not_credentials() {
        let mut s = source("path");
        let original = scope(&s);
        s.secret_access_key = Some("rotated".into());
        assert_eq!(scope(&s), original);
        s.bucket = Some("other".into());
        assert_ne!(scope(&s), original);
    }

    #[tokio::test]
    async fn refuses_invalid_keys_or_unsupported_sources() {
        let mut src = source("path");
        let op = s3_operator(&src).unwrap();
        for key in ["", "chat/", "chat/../x", "a//b", "/absolute", "./x"] {
            assert!(sign_read(&src, &op, key).await.is_err());
        }
        src.storage_type = "unknown".into();
        assert!(s3_operator(&src).is_err());
        assert!(sign_read(&src, &op, "x").await.is_err());
    }
}

/// URL construction for configured public origins. Never a signing fallback.
pub fn access_url(src: &FileStorageSourceConfig, key: &str) -> String {
    let prefix = src
        .path_prefix
        .as_deref()
        .map(str::trim)
        .map(|p| p.trim_matches('/'))
        .filter(|p| !p.is_empty());
    let path = apply_storage_prefix(prefix, key);
    if let Some(base) = &src.base_url {
        return format!("{}/{path}", base.trim_end_matches('/'));
    }
    if src.storage_type == "s3" {
        if let (Some(endpoint), Some(bucket)) = (&src.endpoint, &src.bucket) {
            let endpoint = endpoint.trim_end_matches('/');
            let (scheme, host) = endpoint.split_once("://").unwrap_or(("https", endpoint));
            return if src.addressing_style.as_deref() == Some("virtual") {
                format!("{scheme}://{bucket}.{host}/{path}")
            } else {
                format!("{scheme}://{host}/{bucket}/{path}")
            };
        }
    }
    format!("/{path}")
}

/// Called only after Logic has authorized the file reference.
pub async fn authorized_url(
    src: &FileStorageSourceConfig,
    key: &str,
    opener: Option<&privchat_internal::file_open::Opener>,
    storage: Option<&crate::storage::Storage>,
    trace: impl FnOnce() -> uuid::Uuid,
) -> Result<(String, i64), UploadError> {
    let unavailable = || UploadError::Internal("download signer unavailable".into());
    if let Some(owner) = opener {
        if owner.remote_read(src.id) {
            let (scope, base) = match src.storage_type.as_str() {
                "file_node" => {
                    let base = src.base_url.as_deref().ok_or_else(unavailable)?;
                    (node_scope(src.id, base), Some(base))
                }
                "s3" => (scope(src), None),
                _ => return Err(unavailable()),
            };
            return owner
                .sign_read(src.id, scope, key, trace(), base)
                .await
                .map_err(|_| unavailable());
        }
        if owner.remote_grants() {
            return Err(unavailable());
        }
    }
    let storage = storage.ok_or_else(unavailable)?;
    if matches!(src.storage_type.as_str(), "local" | "file_node") {
        return Ok((
            access_url(src, key),
            chrono::Utc::now().timestamp() + SIGNED_URL_TTL.as_secs() as i64,
        ));
    }
    storage
        .source(src.id)
        .ok_or_else(unavailable)?
        .sign(key)
        .await
}

/// 补上桶内前缀，得到**桶内完整路径**。用于拼绝对 URL（base_url 指向桶根）。
fn apply_storage_prefix(prefix: Option<&str>, file_path: &str) -> String {
    match prefix {
        Some(p) if !file_path.starts_with(&format!("{p}/")) => {
            format!("{p}/{}", file_path.trim_start_matches('/'))
        }
        _ => file_path.to_string(),
    }
}

#[cfg(test)]
mod storage_prefix_tests {
    use super::apply_storage_prefix;
    use super::relative_path as strip_storage_prefix;

    /// 库里存着两种形状：S3 直传把前缀拼进了 key，代理上传没有。两条读路径都必须
    /// 同时吃下这两种，否则总有一半对象取不到。
    ///
    /// 生产实测（2026-09-09）：给 server 配上 `path_prefix = "chat"` 并把对象搬进
    /// `chat/` 之后，两种形状的行同时存在于同一张表里。
    #[test]
    fn both_stored_shapes_resolve_to_the_same_object() {
        let prefix = Some("chat");
        let bare = "images/95/a7/95a7.webp";
        let prefixed = "chat/images/95/a7/95a7.webp";

        // operator 侧：root 已是 chat，两者都要还原成相对路径
        assert_eq!(strip_storage_prefix(prefix, bare), bare);
        assert_eq!(strip_storage_prefix(prefix, prefixed), bare);

        // URL 侧：base_url 指向桶根，两者都要补成完整路径
        assert_eq!(apply_storage_prefix(prefix, bare), prefixed);
        assert_eq!(apply_storage_prefix(prefix, prefixed), prefixed);
    }

    /// 没配前缀时两个函数都必须是恒等变换——否则未启用前缀的部署会被平白改坏。
    #[test]
    fn without_a_prefix_both_directions_are_identity() {
        let p = "images/95/a7/95a7.webp";
        assert_eq!(strip_storage_prefix(None, p), p);
        assert_eq!(apply_storage_prefix(None, p), p);
    }

    /// 前缀是完整的一段，不能靠字符串前缀误伤同名开头的目录。
    #[test]
    fn a_prefix_matches_whole_segments_only() {
        // `chatty/` 不是 `chat/` 下的东西,补前缀时必须当成没带前缀处理
        assert_eq!(
            apply_storage_prefix(Some("chat"), "chatty/x.png"),
            "chat/chatty/x.png"
        );
    }
}
