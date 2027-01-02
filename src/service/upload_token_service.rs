//! Host adapters for the Logic upload credential service.
use crate::{error::ServerError, infra::redis::RedisClient};
pub use privchat_logic::file_upload::credentials::*;

impl From<CredentialError> for ServerError {
    fn from(e: CredentialError) -> Self {
        match e {
            CredentialError::InvalidToken => Self::InvalidToken,
            CredentialError::Validation(message) => Self::Validation(message),
            CredentialError::Internal(message) => Self::Internal(message),
        }
    }
}

#[async_trait::async_trait]
impl CredentialStore for RedisClient {
    async fn setex(&self, key: &str, seconds: usize, value: &str) -> Result<(), CredentialError> {
        RedisClient::setex(self, key, seconds, value)
            .await
            .map_err(|_| CredentialError::Internal("upload credential write failed".into()))
    }

    async fn get(&self, key: &str) -> Result<Option<String>, CredentialError> {
        RedisClient::get(self, key)
            .await
            .map_err(|_| CredentialError::Internal("upload credential read failed".into()))
    }
}
