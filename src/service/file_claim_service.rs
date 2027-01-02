//! Bind a request to its metadata authority once for replay and creation.
use crate::{
    error::{Result, ServerError},
    model::file_upload::FileMetadata,
    service::{FileService, UploadTokenService},
};
pub use privchat_logic::file_upload::claim::claim_key_hash;
use privchat_logic::file_upload::claim::{self, ClaimError};
use std::sync::Arc;

impl From<ClaimError> for ServerError {
    fn from(e: ClaimError) -> Self {
        match e {
            ClaimError::Validation(message) => Self::Validation(message),
            ClaimError::Forbidden(message) => Self::Forbidden(message),
            ClaimError::NotFound(message) => Self::NotFound(message),
            ClaimError::Placement(e) => e.into(),
        }
    }
}

pub async fn claim_existing_file(
    file_service: &Arc<FileService>,
    token_service: &Arc<UploadTokenService>,
    user_id: u64,
    token_str: &str,
    request_sha256: &str,
) -> Result<FileMetadata> {
    let trace = crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4);
    let authority = file_service.authority(trace)?;
    Ok(claim::claim_existing_file(
        &authority,
        token_service,
        user_id,
        token_str,
        request_sha256,
    )
    .await?)
}
