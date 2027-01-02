//! Embedded ingress owns staging until it can hand Logic a verified object.
use super::{object_path, FileType, Operator, StagedObject};
use crate::{
    attachment_verify::{FrozenIdentity, VerifyError},
    chunked_upload::ChunkedSession,
    staging::{self, Stream},
    Result, UploadError,
};

pub struct StreamingUpload {
    file_id: u64,
    source_id: u32,
    file_type: FileType,
    stream: Stream,
}

#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    #[error(transparent)]
    Upload(#[from] UploadError),
    #[error(transparent)]
    Verify(#[from] VerifyError),
}

impl StreamingUpload {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn open(
        op: Operator,
        source_id: u32,
        file_id: u64,
        uid: u64,
        session: &str,
        signed_type: Option<FileType>,
        mime: &str,
        token_limit: i64,
    ) -> Result<Self> {
        let (file_type, limit) = staging::upload_limits(signed_type, mime, token_limit);
        Ok(Self {
            file_id,
            source_id,
            file_type,
            stream: Stream::open(op, uid, session, limit).await?,
        })
    }

    pub fn written(&self) -> u64 {
        self.stream.written()
    }

    pub async fn write_chunk(&mut self, chunk: bytes::Bytes) -> Result<()> {
        self.stream.write_chunk(chunk).await
    }

    pub async fn abort(self) {
        self.stream.abort().await;
    }

    pub async fn verify(
        self,
        declared: Option<i64>,
        filename: &str,
        frozen: &FrozenIdentity,
        site_key: &[u8],
    ) -> std::result::Result<StagedObject, PrepareError> {
        let staged = self.stream.finish(declared).await?;
        let stored_sha256 = staged.verify(frozen, site_key).await?;
        Ok(StagedObject {
            file_id: self.file_id,
            file_path: object_path(&stored_sha256, &self.file_type, filename),
            staging_path: staged.path,
            source_id: self.source_id,
            file_type: self.file_type,
            written: staged.written,
            stored_sha256,
        })
    }
}

impl StagedObject {
    // Failed chunk verification keeps the original session for retry or expiry.
    pub(crate) async fn verify_chunked(
        op: &Operator,
        source_id: u32,
        session: &ChunkedSession,
        written: u64,
        digest: &str,
        site_key: &[u8],
    ) -> std::result::Result<(Self, [u8; 32]), PrepareError> {
        let manifest = session.manifest();
        let file_type = FileType::from_str(&manifest.file_type).unwrap_or(FileType::File);
        let (staging_path, verified) = session.verify_assembled(op, site_key, written, digest).await?;
        let stored_sha256 = verified.sealed_sha256;
        let file_path = object_path(&stored_sha256, &file_type, &manifest.filename);
        session.begin_publication().await?;
        Ok((
            Self {
                file_id: manifest.reserved_file_id,
                file_path,
                staging_path,
                source_id,
                file_type,
                written,
                stored_sha256,
            },
            session.callback_digest()?,
        ))
    }

    pub fn file_id(&self) -> u64 {
        self.file_id
    }
    pub fn source_id(&self) -> u32 {
        self.source_id
    }
    pub fn file_type(&self) -> &FileType {
        &self.file_type
    }
    pub fn written(&self) -> u64 {
        self.written
    }
    pub fn file_path(&self) -> &str {
        &self.file_path
    }
    pub fn stored_sha256(&self) -> &str {
        &self.stored_sha256
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use privchat_protocol::attachment_crypto as ac;
    use sha2::{Digest, Sha256};

    #[tokio::test]
    async fn whole_object_requires_frozen_identity_and_preserves_reservation() {
        let root = tempfile::tempdir().unwrap();
        let fs = opendal::services::Fs::default().root(root.path().to_str().unwrap());
        let op = Operator::new(fs).unwrap().finish();
        let plain = b"verified bytes";
        let chunk = ac::MIN_CHUNK_PLAIN_SIZE;
        let key = [9u8; 32];
        let sealed = ac::encrypt_attachment_with_chunk_size(plain, &key, 1, chunk).unwrap();
        let digest = hex::encode(Sha256::digest(&sealed));
        let mut frozen = FrozenIdentity {
            plaintext_sha256: "00".repeat(32),
            plaintext_size: plain.len() as u64,
            sealed_size: sealed.len() as u64,
            format_version: ac::FORMAT_VERSION,
            encryption_key_id: 1,
            chunk_plain_size: chunk,
        };
        let stage = || {
            StreamingUpload::open(
                op.clone(),
                7,
                42,
                5,
                "session",
                Some(FileType::Image),
                "application/octet-stream",
                sealed.len() as i64,
            )
        };
        let mut first = stage().await.unwrap();
        first.write_chunk(sealed.clone().into()).await.unwrap();
        assert!(matches!(
            first.verify(None, "pic.jpg", &frozen, &key).await,
            Err(PrepareError::Verify(VerifyError::Validation(_)))
        ));
        assert!(!op.exists("tmp/uploads/5/session/body.part").await.unwrap());

        frozen.plaintext_sha256 = hex::encode(Sha256::digest(plain));
        let mut retry = stage().await.unwrap();
        retry.write_chunk(sealed.clone().into()).await.unwrap();
        let object = retry.verify(None, "pic.jpg", &frozen, &key).await.unwrap();
        assert_eq!((object.file_id(), object.source_id()), (42, 7));
        assert_eq!(object.written(), sealed.len() as u64);
        assert_eq!(object.stored_sha256(), digest);
        assert_eq!(
            object.file_path(),
            object_path(&digest, &FileType::Image, "pic.jpg")
        );
        assert!(!op.exists(object.file_path()).await.unwrap());
    }
}
