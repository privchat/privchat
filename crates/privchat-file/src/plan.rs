//! Freeze the geometry once, before deduplication. No key material crosses this boundary.
use privchat_internal::{file_open::NewSession, file_upload::FileType};
use privchat_protocol::attachment_crypto as ac;

pub struct FrozenCrypto {
    plaintext_size: u64,
    pub format_version: u8,
    pub encryption_key_id: u8,
    pub chunk_plain_size: u32,
    pub sealed_size: i64,
}

pub struct Reservation {
    pub user: u64,
    pub file: u64,
    pub kind: FileType,
    pub sha256: String,
    pub business_type: String,
    pub filename: Option<String>,
    pub mime_type: String,
    pub transport: String,
}

pub fn freeze_crypto(key: Option<u8>, size: i64) -> Result<FrozenCrypto, String> {
    let encryption_key_id = key.ok_or("服务端未配置附件加密密钥（[[attachment.keys]]）")?;
    if size <= 0 || size as u64 > FileType::max_size_bytes_any() {
        return Err(format!("明文大小超出范围: {size}"));
    }
    let plaintext_size = size as u64;
    let chunk_plain_size = ac::DEFAULT_CHUNK_PLAIN_SIZE;
    let sealed = ac::sealed_len(plaintext_size, chunk_plain_size)?;
    Ok(FrozenCrypto {
        plaintext_size,
        format_version: ac::FORMAT_VERSION,
        encryption_key_id,
        chunk_plain_size,
        sealed_size: i64::try_from(sealed).map_err(|_| "密文大小超出范围")?,
    })
}

impl FrozenCrypto {
    pub fn reserve(&self, r: Reservation) -> NewSession {
        NewSession {
            uploader_id: r.user,
            reserved_file_id: r.file,
            plaintext_sha256: r.sha256,
            plaintext_size: self.plaintext_size,
            format_version: self.format_version,
            encryption_key_id: self.encryption_key_id,
            chunk_plain_size: self.chunk_plain_size,
            total_size: self.sealed_size as u64,
            file_type: r.kind.as_str().to_owned(),
            business_type: r.business_type,
            filename: r
                .filename
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| "file.bin".into()),
            mime_type: if r.mime_type.trim().is_empty() {
                "application/octet-stream".into()
            } else {
                r.mime_type
            },
            transport: r.transport,
            s3: None,
        }
    }
}

use crate::issuance::Issued;
use privchat_protocol::rpc::{
    file::upload::AttachmentKey, FileRequestChunkedUploadTokenResponse,
    FileRequestUploadTokenResponse,
};

impl FrozenCrypto {
    pub fn whole_response(
        &self,
        issued: Issued,
        attachment_key: Option<AttachmentKey>,
        max_size: i64,
    ) -> Result<FileRequestUploadTokenResponse, &'static str> {
        let base = issued.owner_url.ok_or("Missing File upload URL")?;
        Ok(FileRequestUploadTokenResponse {
            token: issued.token,
            upload_url: format!("{}/upload", base.trim_end_matches('/')),
            file_id: String::new(),
            already_exists: false,
            expires_at: Some(issued.expires_at),
            max_size: Some(max_size),
            upload_plan: None,
            attachment_key,
            chunk_plain_size: Some(self.chunk_plain_size),
            total_size: Some(self.sealed_size as u64),
        })
    }

    pub fn chunked_response(
        &self,
        issued: Issued,
        attachment_key: Option<AttachmentKey>,
        upload_url: Option<String>,
        transport: String,
        declared_transports: bool,
    ) -> Result<FileRequestChunkedUploadTokenResponse, &'static str> {
        use crate::chunked_upload::{s3_part_geometry, BASE_UNIT, TRANSPORT_S3_MULTIPART_V1};
        // 只对声明了能力的客户端回协商结果；选为 S3 时另带 part_size/total_parts
        // （RESUMABLE §8.2）。旧客户端的响应不新增字段。
        let is_s3 = transport == TRANSPORT_S3_MULTIPART_V1;
        let (part_size, total_parts) = if is_s3 {
            s3_part_geometry(self.sealed_size as u64)
        } else {
            (0, 0)
        };
        let response = FileRequestChunkedUploadTokenResponse {
            attachment_key,
            // 🔴 客户端按这两项封装与切片：块大小必须原样用（几何是服务端冻结的），
            // total_size 是封装之后真正要传的字节数。
            chunk_plain_size: Some(self.chunk_plain_size),
            total_size: Some(self.sealed_size as u64),
            already_exists: false,
            claim_token: None,
            upload_token: Some(issued.token),
            upload_url: Some(
                issued
                    .owner_url
                    .or(upload_url)
                    .ok_or("missing File upload URL")?,
            ),
            base_unit: Some(BASE_UNIT),
            expires_at: Some(issued.expires_at),
            transport: declared_transports.then_some(transport),
            part_size: is_s3.then_some(part_size),
            total_parts: is_s3.then_some(total_parts),
        };
        Ok(response)
    }
}

#[test]
fn geometry_is_bound_to_the_admitted_size() {
    assert!(freeze_crypto(None, 1).is_err());
    for size in [-1, 0, i64::MAX] {
        assert!(freeze_crypto(Some(1), size).is_err());
    }
    for delta in [-1, 0, 1] {
        let size = i64::from(ac::DEFAULT_CHUNK_PLAIN_SIZE) + delta;
        let plan = freeze_crypto(Some(7), size).unwrap();
        let mut input = plan.reserve(Reservation {
            user: 12,
            file: 34,
            kind: FileType::Image,
            sha256: "a".repeat(64),
            business_type: "chat".into(),
            filename: Some(" ".into()),
            mime_type: String::new(),
            transport: privchat_internal::file_open::WHOLE.into(),
        });
        assert_eq!(
            (
                input.uploader_id,
                input.reserved_file_id,
                input.encryption_key_id
            ),
            (12, 34, 7)
        );
        assert_eq!(input.filename, "file.bin");
        assert_eq!(input.mime_type, "application/octet-stream");
        assert_eq!(input.plaintext_size, size as u64);
        crate::admission::session(&input).unwrap();
        input.total_size += 1;
        assert!(crate::admission::session(&input).is_err());
        input.total_size -= 1;
        input.format_version += 1;
        assert!(crate::admission::session(&input).is_err());
        input.format_version -= 1;
        input.chunk_plain_size = 0;
        assert!(crate::admission::session(&input).is_err());
    }
}
