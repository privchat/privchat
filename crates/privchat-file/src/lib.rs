//! Physical multipart operations and final object verification.
pub mod final_object_probe;
pub mod numbered_parts;

pub mod chunked_upload;
pub mod maintenance;
pub mod upload_session;

#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    #[error("Internal error: {0}")]
    Internal(String),
    #[error("Validation error: {0}")]
    Validation(String),
}

type Result<T> = std::result::Result<T, UploadError>;
pub mod config;
pub mod catalog;
pub mod download;
pub mod s3_backend;
pub mod proxy;
pub mod publication;
pub mod embedded;
pub mod attachment_verify;
pub mod multipart;
pub mod s3_control;
pub mod s3_complete;
pub mod staging;
pub mod storage;

pub mod admission;
pub mod preflight;
pub mod issuance;
pub mod plan;
