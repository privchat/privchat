//! Adapt File verification failures to the existing HTTP error contract.
use crate::error::{Result, ServerError};
use privchat_file::attachment_verify::{self, VerifyError};
pub use privchat_file::attachment_verify::{FrozenIdentity, VerifiedAttachment, REJECTION};

impl From<VerifyError> for ServerError {
    fn from(value: VerifyError) -> Self {
        match value {
            VerifyError::Validation(message) => Self::Validation(message),
            VerifyError::ServiceUnavailable(message) => Self::ServiceUnavailable(message),
        }
    }
}

pub async fn verify_attachment<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    observed_size: u64,
    frozen: &FrozenIdentity,
    site_key: &[u8],
) -> Result<VerifiedAttachment> {
    Ok(attachment_verify::verify_attachment(reader, observed_size, frozen, site_key).await?)
}
