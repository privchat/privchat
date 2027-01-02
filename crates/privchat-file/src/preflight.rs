//! Resolve upload policy before any digest lookup, credential issue or allocation.
use crate::{
    admission::{self, Rejection},
    chunked_upload::{select_transport, whole_file_allowed, S3DirectGate, TransportSelectError},
    plan::{freeze_crypto, FrozenCrypto},
};
use privchat_internal::file_upload::{FileType, UploadAdmission, UploadMode};
use privchat_protocol::rpc::{FileRequestChunkedUploadTokenRequest, FileRequestUploadTokenRequest};

pub struct Policy {
    pub s3: S3DirectGate,
    pub key_id: Option<u8>,
}

pub struct Plan<T> {
    pub admission: UploadAdmission,
    pub frozen: FrozenCrypto,
    pub transport: T,
}

pub struct Chunked {
    pub selected: &'static str,
    pub declared: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Rejected(#[from] Rejection),
    #[error("无效的文件类型: {0}")]
    InvalidType(String),
    #[error("{0}")]
    Crypto(String),
}

impl From<TransportSelectError> for Error {
    fn from(e: TransportSelectError) -> Self {
        Rejection::Invalid(match e {
            TransportSelectError::ServerS3Only => {
                "不支持该上传模式：服务端已配置 S3 直传，客户端必须声明 s3_multipart_v1"
            }
            TransportSelectError::SetMissingProxy => {
                "supported_upload_transports 必须包含 proxy_offset_v1"
            }
        })
        .into()
    }
}

struct Checked {
    kind: FileType,
    max_size: i64,
    filename: Option<String>,
    business_type: String,
    mime_type: String,
    size: i64,
    digest: Option<String>,
    mode: UploadMode,
    transport: &'static str,
}

impl Policy {
    pub fn whole(&self, q: FileRequestUploadTokenRequest) -> Result<Plan<()>, Error> {
        let kind = FileType::from_str(&q.file_type).ok_or(Error::InvalidType(q.file_type))?;
        whole_file_allowed(&self.s3)?;
        let (max_size, digest) = admission::whole(
            &kind,
            q.plaintext_size,
            q.filename.as_deref(),
            q.plaintext_sha256.as_deref(),
        )?;
        self.freeze(
            Checked {
                kind,
                max_size,
                filename: q.filename,
                business_type: q.business_type,
                mime_type: q.mime_type,
                size: q.plaintext_size,
                digest,
                mode: UploadMode::Whole,
                transport: privchat_internal::file_open::WHOLE,
            },
            (),
        )
    }

    pub fn chunked(&self, q: FileRequestChunkedUploadTokenRequest) -> Result<Plan<Chunked>, Error> {
        let kind = FileType::from_str(&q.file_type).ok_or(Error::InvalidType(q.file_type))?;
        let (max_size, digest) = admission::chunked(
            &kind,
            q.plaintext_size,
            q.filename.as_deref(),
            &q.plaintext_sha256,
            &q.business_type,
        )?;
        let transport = Chunked {
            selected: select_transport(q.supported_upload_transports.as_deref(), &self.s3)?,
            declared: q.supported_upload_transports.is_some(),
        };
        self.freeze(
            Checked {
                kind,
                max_size,
                filename: q.filename,
                business_type: q.business_type,
                mime_type: q.mime_type,
                size: q.plaintext_size,
                digest: Some(digest),
                transport: transport.selected,
                mode: UploadMode::Chunked {
                    force_upload: q.force_upload,
                },
            },
            transport,
        )
    }

    fn freeze<T>(&self, input: Checked, transport: T) -> Result<Plan<T>, Error> {
        let frozen = freeze_crypto(self.key_id, input.size).map_err(Error::Crypto)?;
        let admission = UploadAdmission {
            kind: input.kind,
            max_size: input.max_size,
            filename: input.filename,
            business_type: input.business_type,
            mime_type: input.mime_type,
            plaintext_size: input.size,
            plaintext_sha256: input.digest,
            sealed_size: frozen.sealed_size,
            format_version: frozen.format_version,
            encryption_key_id: frozen.encryption_key_id,
            chunk_plain_size: frozen.chunk_plain_size,
            mode: input.mode,
            transport: input.transport,
        };
        Ok(Plan {
            admission,
            frozen,
            transport,
        })
    }
}
