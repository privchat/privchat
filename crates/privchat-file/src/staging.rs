//! Whole-object writes stay under the session directory until verification.
use crate::{Result, UploadError};
use opendal::Operator;
use sha2::{Digest, Sha256};

pub struct Stream {
    op: Operator,
    path: String,
    writer: opendal::Writer,
    digest: Sha256,
    written: u64,
    limit: u64,
    failed: bool,
}

pub struct Staged {
    op: Operator,
    pub path: String,
    pub written: u64,
    sha256: String,
}

use crate::attachment_verify::{verify_staged_object, FrozenIdentity, VerifyError};

impl Staged {
    pub async fn verify(
        &self,
        identity: &FrozenIdentity,
        key: &[u8],
    ) -> std::result::Result<String, VerifyError> {
        let result = verify_staged_object(
            &self.op,
            &self.path,
            identity,
            key,
            self.written,
            &self.sha256,
        )
        .await;
        let error = match result {
            Ok(v) => return Ok(v.sealed_sha256),
            Err(e) => e,
        };
        if let Err(e) = self.op.delete(&self.path).await {
            tracing::warn!(path=%self.path,error=%e,"清理校验失败的临时对象失败");
        }
        Err(error)
    }
}

impl Stream {
    pub async fn open(op: Operator, uid: u64, session: &str, limit: u64) -> Result<Self> {
        if session.is_empty()
            || matches!(session, "." | "..")
            || session.contains(['/', '\\', '\0'])
        {
            return Err(UploadError::Validation("无效上传会话".into()));
        }
        let path = format!("tmp/uploads/{uid}/{session}/body.part");
        let writer = op
            .writer(&path)
            .await
            .map_err(|e| UploadError::Internal(format!("打开存储 writer 失败: {e}")))?;
        Ok(Self {
            op,
            path,
            writer,
            digest: Sha256::new(),
            written: 0,
            limit,
            failed: false,
        })
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    pub async fn write_chunk(&mut self, chunk: bytes::Bytes) -> Result<()> {
        if self.failed {
            return Err(UploadError::Internal("上传流已失效".into()));
        }
        self.failed = true;
        let next = self
            .written
            .checked_add(chunk.len() as u64)
            .filter(|n| *n <= self.limit)
            .ok_or_else(|| {
                UploadError::Validation(format!("文件大小超过限制: {} bytes", self.limit))
            })?;
        self.digest.update(&chunk);
        self.writer
            .write(chunk)
            .await
            .map_err(|e| UploadError::Internal(format!("存储写入失败: {e}")))?;
        self.written = next;
        self.failed = false;
        Ok(())
    }

    async fn cleanup(&mut self) {
        if let Err(e) = self.op.delete(&self.path).await {
            tracing::warn!(path=%self.path,error=%e,"清理临时对象失败");
        }
    }

    pub async fn abort(mut self) {
        if self.writer.abort().await.is_err() {
            let _ = self.writer.close().await;
        }
        self.cleanup().await;
    }

    pub async fn finish(mut self, declared: Option<i64>) -> Result<Staged> {
        if self.failed {
            self.abort().await;
            return Err(UploadError::Internal("上传流已失效".into()));
        }
        if let Some(size) = declared {
            if u64::try_from(size) != Ok(self.written) {
                let actual = self.written;
                self.abort().await;
                return Err(UploadError::Validation(format!(
                    "上传字节数与 prepare 阶段声明的不一致：声明 {size}，实际 {actual}"
                )));
            }
        }
        if let Err(e) = self.writer.close().await {
            self.abort().await;
            return Err(UploadError::Internal(format!("存储写入收尾失败: {e}")));
        }
        Ok(Staged {
            op: self.op,
            path: self.path,
            written: self.written,
            sha256: hex::encode(self.digest.finalize()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, Operator) {
        let dir = tempfile::tempdir().unwrap();
        let fs = opendal::services::Fs::default().root(dir.path().to_str().unwrap());
        (dir, Operator::new(fs).unwrap().finish())
    }

    #[tokio::test]
    async fn invalid_object_is_removed_before_publication() {
        let (_dir, op) = fixture();
        let mut stream = Stream::open(op.clone(), 1, "test", 3).await.unwrap();
        stream.write_chunk("abc".into()).await.unwrap();
        let staged = stream.finish(None).await.unwrap();
        let frozen = FrozenIdentity {
            plaintext_sha256: "00".repeat(32),
            plaintext_size: 1,
            sealed_size: 3,
            format_version: 1,
            encryption_key_id: 1,
            chunk_plain_size: 65536,
        };
        assert!(staged.verify(&frozen, &[0; 32]).await.is_err());
        assert!(!op.exists(&staged.path).await.unwrap());
    }

    #[tokio::test]
    async fn chunks_are_hashed_and_staged_in_order() {
        let (_dir, op) = fixture();
        let mut stream = Stream::open(op, 1, "test", 3).await.unwrap();
        stream.write_chunk("a".into()).await.unwrap();
        stream.write_chunk("bc".into()).await.unwrap();
        let staged = stream.finish(Some(3)).await.unwrap();
        assert_eq!(staged.written, 3);
        assert_eq!(staged.sha256, hex::encode(Sha256::digest(b"abc")));
        assert_eq!(staged.op.read(&staged.path).await.unwrap().to_vec(), b"abc");
    }

    #[tokio::test]
    async fn rejected_retry_only_cleans_staging() {
        let (_dir, op) = fixture();
        op.write("published", "original").await.unwrap();
        for attempt in 0..3 {
            let mut stream = Stream::open(op.clone(), 1, "test", 3).await.unwrap();
            stream.write_chunk("abc".into()).await.unwrap();
            match attempt {
                0 => stream.abort().await,
                1 => assert!(matches!(
                    stream.finish(Some(2)).await,
                    Err(UploadError::Validation(_))
                )),
                _ => {
                    assert!(matches!(
                        stream.write_chunk("d".into()).await,
                        Err(UploadError::Validation(_))
                    ));
                    assert_eq!(stream.written(), 3);
                    assert!(stream.finish(None).await.is_err());
                }
            }
            assert!(!op.exists("tmp/uploads/1/test/body.part").await.unwrap());
            assert_eq!(op.read("published").await.unwrap().to_vec(), b"original");
        }
    }

    #[tokio::test]
    async fn session_is_one_path_component() {
        let (_dir, op) = fixture();
        for id in ["", "..", ".", "../other", "a\\b", "a\0b"] {
            assert!(matches!(
                Stream::open(op.clone(), 1, id, 1).await,
                Err(UploadError::Validation(_))
            ));
        }
    }
}

use privchat_internal::file_upload::FileType;

/// The signed kind takes precedence over the MIME of the encrypted body.
/// Audio alone does not identify a voice message.
pub fn upload_limits(signed: Option<FileType>, mime: &str, token_max: i64) -> (FileType, u64) {
    let kind = signed.unwrap_or_else(|| {
        if mime.starts_with("image/") {
            FileType::Image
        } else if mime.starts_with("video/") {
            FileType::Video
        } else {
            FileType::File
        }
    });
    let limit = (token_max.max(0) as u64).min(kind.max_size_bytes());
    (kind, limit)
}

#[test]
fn signed_kind_and_both_limits_apply_before_streaming() {
    let (kind, limit) = upload_limits(Some(FileType::Image), "application/octet-stream", i64::MAX);
    assert!(matches!(kind, FileType::Image));
    assert_eq!(limit, FileType::Image.max_size_bytes());
    assert!(matches!(
        upload_limits(None, "audio/aac", 32),
        (FileType::File, 32)
    ));
    assert!(matches!(
        upload_limits(None, "video/mp4", -1),
        (FileType::Video, 0)
    ));
}
