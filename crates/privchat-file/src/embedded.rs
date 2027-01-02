//! Embedded whole and chunked uploads share one physical publication step.
use crate::{config::FileStorageSourceConfig, publication, Result, UploadError};
use opendal::Operator;
use privchat_internal::file_upload::FileType;

#[path = "embedded_upload.rs"]
mod upload;
pub use upload::{PrepareError, StreamingUpload};

/// 已经落盘并**校验通过**的一份字节，等着被发布 + 落库。
pub struct StagedObject {
    file_id: u64,
    /// 校验通过后要发布到的正式路径（按内容摘要生成，重试恒定）。
    file_path: String,
    /// 字节现在在哪（会话临时对象）。
    staging_path: String,
    source_id: u32,
    file_type: FileType,
    written: u64,
    /// 服务端自己算出来的权威摘要。
    stored_sha256: String,
}

impl StagedObject {
    /// Logic owns placement and commits only after this operation succeeds.
    pub(crate) async fn finish(
        self,
        op: &Operator,
        source: &FileStorageSourceConfig,
        duplicate: bool,
    ) -> Result<()> {
        if source.id != self.source_id {
            return Err(UploadError::Validation("upload source mismatch".into()));
        }
        let root = match source.storage_type.as_str() {
            "local" => Some(source.storage_root.trim()),
            "s3" => None,
            _ => {
                return Err(UploadError::Validation(
                    "expected embedded upload source".into(),
                ))
            }
        };
        if duplicate {
            return publication::discard_staging(op, &self.staging_path).await;
        }
        publication::publish_verified(
            op,
            root,
            &self.staging_path,
            &self.file_path,
            self.written,
            &self.stored_sha256,
        )
        .await
    }
}

/// 对象存储里的正式路径：`<类型>/<hash 前 2>/<hash 3-4>/<hash>.<ext>`。
///
/// 🔴 用内容摘要而不是 file_id 命名。此前是 `images/<file_id>.<ext>`，file_id
/// 连续递增、桶又是公共读，任何人顺着数下去就能把全部附件拉走——服务端下发的
/// URL 签不签名都拦不住，因为攻击者根本不需要那条 URL。摘要猜不出来。
///
/// 两级前缀分片是对象存储的常规做法：同一前缀下键太多会成为热点分区。
///
/// ⚠️ 这里的 hash 是**密文**摘要，而每次上传用随机 CEK/nonce，所以同一份明文
/// 由不同人发会得到不同路径、各存一份。想真正只存一份得按明文寻址，那要改成
/// 收敛加密——代价是任何人猜中明文就能验证"系统里有没有这份文件"，对私密通信
/// 不划算。跨用户去重不在本次范围内（2026-08-31 拍板）。
pub fn object_path(content_sha256: &str, file_type: &FileType, filename: &str) -> String {
    let extension = filename.split('.').last().unwrap_or("bin");
    let subdir = match file_type {
        FileType::Image => "images",
        FileType::Video => "videos",
        FileType::Voice => "voices",
        FileType::File => "files",
        FileType::Other => "others",
    };
    let hash = content_sha256.to_ascii_lowercase();
    // 摘要不合法就退回按类型平铺：宁可少一层分片，也不要拼出 `images//.jpg`
    // 这种路径——那会让不同文件互相覆盖。
    if hash.len() < 4 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        tracing::warn!("内容摘要不合法，正式路径退回不分片形态");
        return format!("{}/{}.{}", subdir, hash, extension);
    }
    format!(
        "{}/{}/{}/{}.{}",
        subdir,
        &hash[0..2],
        &hash[2..4],
        hash,
        extension
    )
}

#[cfg(test)]
mod object_path_tests {
    use super::object_path;
    use super::FileType;

    fn path(hash: &str, t: FileType, name: &str) -> String {
        object_path(hash, &t, name)
    }

    const H: &str = "0bca076d514246b741d08a99b6a2d2ba6d62ae5848dbfa389ce86291c7cc0139";

    /// 路径按内容摘要分两级前缀。file_id 连续可枚举，摘要不能。
    #[test]
    fn objects_are_addressed_by_content_digest() {
        assert_eq!(
            path(H, FileType::Image, "a.jpg"),
            format!("images/0b/ca/{H}.jpg")
        );
    }

    #[test]
    fn each_file_type_gets_its_own_prefix() {
        for (t, dir) in [
            (FileType::Image, "images"),
            (FileType::Video, "videos"),
            (FileType::Voice, "voices"),
            (FileType::File, "files"),
            (FileType::Other, "others"),
        ] {
            assert!(path(H, t, "a.bin").starts_with(&format!("{dir}/0b/ca/")));
        }
    }

    /// 摘要非法时必须退回可用形态，而不是拼出 `images//.jpg`——
    /// 那种路径会让不同文件互相覆盖。
    #[test]
    fn a_malformed_digest_never_produces_a_colliding_path() {
        for bad in ["", "xy", "not-a-hash", "0b"] {
            let p = path(bad, FileType::Image, "a.jpg");
            assert!(!p.contains("//"), "路径不得出现空段: {p}");
            assert!(p.starts_with("images/"), "{p}");
        }
    }

    /// 摘要大小写不敏感，但落盘一律小写：同一份内容不能因为大小写产生两个对象。
    #[test]
    fn digest_case_does_not_split_the_object() {
        assert_eq!(
            path(&H.to_uppercase(), FileType::Image, "a.jpg"),
            path(H, FileType::Image, "a.jpg")
        );
    }
}

#[cfg(test)]
mod storage_layout_tests {
    use super::object_path;
    use super::FileType;

    const H: &str = "73bf505e1efcddffe25fd73cfc4e48bed6cfbd989e801577b7482c508298d434";

    /// 内置存储与对象存储**共用同一条 `file_path`**：本地源把它挂在 `storage_root`
    /// 下、S3 源把它挂在桶前缀下，所以哈希目录形式对两者同时生效。磁盘上落成
    /// `storage_root/images/73/bf/<hash>.png`——既不可枚举，也不会让单个目录堆
    /// 几十万个文件。
    #[test]
    fn the_path_is_relative_so_both_backends_can_mount_it() {
        let p = object_path(H, &FileType::Image, "a.png");
        assert!(
            !p.starts_with('/'),
            "必须是相对路径，否则挂不到存储根下: {p}"
        );
        assert!(!p.contains(".."), "不得含上跳段: {p}");
        assert_eq!(p, format!("images/73/bf/{H}.png"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[tokio::test]
    async fn duplicate_disposes_only_staging_and_conflicts_preserve_both_objects() {
        let dir = tempfile::tempdir().unwrap();
        let src: FileStorageSourceConfig = serde_json::from_value(serde_json::json!({
            "id": 3, "storage_type": "local", "storage_root": dir.path()
        }))
        .unwrap();
        let op = crate::download::local_operator(&src).await.unwrap();
        let target = "files/existing.bin";
        let tmp = "tmp/uploads/42/session/body.part";
        let staged = |path: &str, source_id| StagedObject {
            file_id: 42,
            file_path: target.into(),
            staging_path: path.into(),
            source_id,
            file_type: FileType::File,
            written: 3,
            stored_sha256: hex::encode(Sha256::digest(b"new")),
        };
        op.write(target, "old").await.unwrap();
        op.write(tmp, "new").await.unwrap();
        for key in [
            target,
            "tmp/uploads/../../files/existing.bin",
            "/tmp/uploads/42/session/body.part",
        ] {
            assert!(staged(key, 3).finish(&op, &src, true).await.is_err());
        }
        assert!(staged(tmp, 4).finish(&op, &src, true).await.is_err());
        assert!(staged(tmp, 3).finish(&op, &src, false).await.is_err());
        assert_eq!(op.read(tmp).await.unwrap().to_vec(), b"new");
        staged(tmp, 3).finish(&op, &src, true).await.unwrap();
        assert!(!op.exists(tmp).await.unwrap());
        assert_eq!(op.read(target).await.unwrap().to_vec(), b"old");
    }
}
