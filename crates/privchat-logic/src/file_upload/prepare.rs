//! Decide credential purpose or reserve an upload after File admission.
//! A successful digest lookup never creates ownership or a physical session.
use super::{
    authority::Authority,
    credentials::{CredentialError, UploadIdentity, UploadTokenPurpose, UploadTokenService},
};
use crate::placement::PlacementError;
use privchat_internal::file_upload::{UploadAdmission, UploadMode, UploadReservation};
use serde_json::{json, Value};

pub enum Prepared {
    Credential {
        token: String,
        expires_at: i64,
        already_exists: bool,
        upload_url: Option<String>,
    },
    Reservation {
        reservation: UploadReservation,
        upload_url: Option<String>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("缺少配置: file_api_base_url，拒绝签发上传 token")]
    MissingEndpoint,
    #[error(transparent)]
    Placement(#[from] PlacementError),
    #[error(transparent)]
    Credential(#[from] CredentialError),
}

fn now() -> Result<u64, CredentialError> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| CredentialError::Internal("invalid server clock".into()))
}

pub async fn prepare(
    authority: &Authority<'_>,
    tokens: &UploadTokenService,
    private: bool,
    base: Option<&str>,
    user: u64,
    request: UploadAdmission,
) -> Result<Prepared, Error> {
    if user == 0 || user > i64::MAX as u64 {
        return Err(Error::Invalid("无效的上传用户"));
    }
    let whole = matches!(request.mode, UploadMode::Whole);
    let force = matches!(request.mode, UploadMode::Chunked { force_upload: true });
    let digest = request.plaintext_sha256.as_deref();
    enum Decision {
        Claim,
        WholeUpload,
        Reserve(u64),
    }
    let decision = match digest {
        Some(raw) => {
            let mut bytes = [0; 32];
            hex::decode_to_slice(raw, &mut bytes).map_err(|_| Error::Invalid("无效的明文摘要"))?;
            if whole && !private {
                if authority.exists(bytes).await? {
                    Decision::Claim
                } else {
                    Decision::WholeUpload
                }
            } else {
                match authority.reserve(bytes, force).await? {
                    Some(file) => Decision::Reserve(file),
                    None => Decision::Claim,
                }
            }
        }
        None if whole && !private => Decision::WholeUpload,
        None => return Err(Error::Invalid("缺少明文摘要")),
    };
    let already_exists = matches!(decision, Decision::Claim);
    // Independent File supplies the endpoint on a miss. Chunked hits need only a claim.
    let upload_url =
        if (whole && (already_exists || !private)) || (!whole && !already_exists && !private) {
            let base = base
                .map(str::trim)
                .map(|s| s.trim_end_matches('/'))
                .filter(|s| !s.is_empty())
                .ok_or(Error::MissingEndpoint)?;
            Some(format!(
                "{base}/{}",
                if whole { "files/upload" } else { "files" }
            ))
        } else {
            None
        };
    if let Decision::Reserve(file) = decision {
        let sha256 = request
            .plaintext_sha256
            .ok_or(Error::Invalid("缺少明文摘要"))?;
        let mime_type = request.mime_type;
        return Ok(Prepared::Reservation {
            upload_url,
            reservation: UploadReservation {
                user,
                file,
                sha256,
                kind: request.kind,
                filename: request.filename,
                business_type: request.business_type,
                mime_type,
                transport: request.transport.into(),
            },
        });
    }
    let purpose = if already_exists {
        UploadTokenPurpose::ClaimExisting
    } else {
        UploadTokenPurpose::Upload
    };
    let (token, _, expires_at) = tokens
        .issue(
            now()?,
            user,
            request.kind,
            request.max_size,
            request.business_type,
            request.filename,
            UploadIdentity {
                plaintext_sha256: request.plaintext_sha256,
                plaintext_size: Some(request.plaintext_size),
                declared_size: Some(request.sealed_size),
                mime_type: Some(request.mime_type),
                format_version: Some(request.format_version),
                encryption_key_id: Some(request.encryption_key_id),
                chunk_plain_size: Some(request.chunk_plain_size),
            },
            purpose,
            None,
        )
        .await?;
    Ok(Prepared::Credential {
        token,
        expires_at,
        already_exists,
        upload_url,
    })
}

/// Read-only validation for both signed and stored credentials. A store outage
/// must not be reported to the client as a permanently invalid credential.
pub async fn validate(tokens: &UploadTokenService, raw: &str) -> Result<Value, CredentialError> {
    match tokens.validate_any(now()?, raw).await {
        Ok(info) => Ok(
            json!({"valid":true,"user_id":info.user_id,"file_type":info.file_type.as_str(),
            "max_size":info.max_size,"business_type":info.business_type}),
        ),
        Err(e @ CredentialError::Internal(_)) => Err(e),
        Err(e) => Ok(json!({"valid":false,"reason":e.to_string()})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_upload::credentials::CredentialStore;
    struct Offline;
    #[async_trait::async_trait]
    impl CredentialStore for Offline {
        async fn setex(&self, _: &str, _: usize, _: &str) -> Result<(), CredentialError> {
            panic!("validation must not write to the credential store")
        }
        async fn get(&self, _: &str) -> Result<Option<String>, CredentialError> {
            Err(CredentialError::Internal("offline".into()))
        }
    }

    #[tokio::test]
    async fn invalid_token_and_store_outage_are_distinct() {
        let tokens = UploadTokenService::with_store(std::sync::Arc::new(Offline));
        assert_eq!(validate(&tokens, "bad").await.unwrap()["valid"], false);
        let uuid = uuid::Uuid::new_v4().to_string();
        assert!(matches!(
            validate(&tokens, &uuid).await,
            Err(CredentialError::Internal(_))
        ));
    }
}
