//! Per-request metadata authority. Remote failures must not reach embedded storage.
use super::{FileMetadata, FileUploadRepository, PlacementError, Result};
use privchat_internal::{
    directory_link::{claim::Claim, issuance::Request},
    file_access::Access,
    file_open::Opener,
};
use uuid::Uuid;

pub enum Authority<'a> {
    Embedded(&'a FileUploadRepository),
    Linked(&'a Opener, Uuid),
}

fn unavailable() -> PlacementError {
    PlacementError::ServiceUnavailable("File issuance unavailable".into())
}

impl Authority<'_> {
    /// None is a confirmed digest hit. A failed lookup must never trigger a local allocation.
    pub(super) async fn reserve(&self, digest: [u8; 32], force: bool) -> Result<Option<u64>> {
        let value = match self {
            Self::Embedded(repo) => super::reserve_upload(&repo.pool, digest, force)
                .await
                .map_err(|e| PlacementError::Database(e.to_string()))?,
            Self::Linked(owner, trace) => owner
                .issue_file(Request::Reserve { digest, force }, *trace)
                .await
                .map_err(|_| unavailable())?,
        };
        match value {
            0 if !force => Ok(None),
            id if id > 0 => Ok(Some(id as u64)),
            _ => Err(unavailable()),
        }
    }

    pub async fn exists(&self, digest: [u8; 32]) -> Result<bool> {
        match self {
            Self::Embedded(repo) => repo
                .object_exists(digest)
                .await
                .map_err(|e| PlacementError::Database(e.to_string())),
            Self::Linked(owner, trace) => {
                match owner.issue_file(Request::Exists(digest), *trace).await {
                    Ok(0) => Ok(false),
                    Ok(1) => Ok(true),
                    _ => Err(unavailable()),
                }
            }
        }
    }

    pub async fn claim(&self, query: &Claim) -> Result<Option<FileMetadata>> {
        match self {
            Self::Embedded(repo) => repo.claim(query).await,
            Self::Linked(owner, trace) => owner
                .claim_file(query, *trace)
                .await
                .map_err(|_| PlacementError::ServiceUnavailable("File claim unavailable".into())),
        }
    }

    pub async fn matches_callback(
        &self,
        user: i64,
        file: i64,
        digest: [u8; 32],
    ) -> anyhow::Result<bool> {
        match self {
            Self::Embedded(repo) => Ok(repo.matches_callback(user, file, &digest).await?),
            Self::Linked(owner, trace) => {
                let request = Request::Callback { user, file, digest };
                match owner.issue_file(request, *trace).await? {
                    0 => Ok(false),
                    1 => Ok(true),
                    _ => anyhow::bail!("invalid callback reply"),
                }
            }
        }
    }

    pub async fn download(&self, user: u64, file: u64) -> anyhow::Result<Access> {
        match self {
            Self::Embedded(repo) => repo.download_access(user, file).await,
            Self::Linked(owner, trace) => owner.download_access(user, file, *trace).await,
        }
    }
}
