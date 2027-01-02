//! Turn one frozen upload reservation into one session on its storage owner.
use crate::{
    chunked_upload::{
        new_session_ids, ChunkedSession, NewSession, SessionIds, TRANSPORT_S3_MULTIPART_V1,
    },
    embedded::object_path,
    multipart::S3DirectUploadWiring,
    UploadError,
};
use privchat_internal::{
    file_open::{Opened, Opener},
    file_upload::FileType,
};
use std::{future::Future, path::Path};
use uuid::Uuid;

pub struct Issued {
    pub upload_id: String,
    pub token: String,
    pub expires_at: i64,
    pub owner_url: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Local(#[from] UploadError),
    #[error("{0}")]
    Unavailable(&'static str),
}

pub async fn local(
    root: &Path,
    wiring: Option<&S3DirectUploadWiring>,
    input: NewSession,
) -> Result<Issued, Error> {
    let (upload_id, token, expires_at) = if input.transport == TRANSPORT_S3_MULTIPART_V1 {
        let wiring = wiring.ok_or(Error::Unavailable("S3 upload owner unavailable"))?;
        let kind = FileType::from_str(&input.file_type)
            .ok_or_else(|| UploadError::Validation("Invalid file type".into()))?;
        let path = object_path(&input.plaintext_sha256, &kind, &input.filename);
        wiring
            .issue(root, &path, input)
            .await
            .map_err(UploadError::Internal)?
    } else {
        let (session, token, expiry) = ChunkedSession::create(root, input)?;
        (session.upload_id().to_owned(), token, expiry)
    };
    Ok(Issued {
        upload_id,
        token,
        expires_at,
        owner_url: None,
    })
}

/// The embedded grant callback is used only when File has private staging
/// but Logic still runs in the caller. No callback runs on remote failure.
pub async fn delegated<F: Future<Output = anyhow::Result<Opened>>>(
    owner: &Opener,
    shared_root: Option<&Path>,
    input: NewSession,
    trace: Uuid,
    grant: impl FnOnce(SessionIds, NewSession) -> F,
) -> Result<Issued, Error> {
    let private = owner.completion_cluster.is_some();
    if private == shared_root.is_some()
        || (!private && owner.remote_grants())
        || (input.transport == TRANSPORT_S3_MULTIPART_V1 && owner.direct_source().is_none())
    {
        return Err(Error::Unavailable("File session ownership mismatch"));
    }
    let reservation = input.reserved_file_id;
    let ids = new_session_ids();
    let upload_id = ids.upload_id.clone();
    let opened = if private && !owner.remote_grants() {
        grant(ids, input).await
    } else {
        owner.create(ids, input, trace).await
    }
    .map_err(|_| {
        tracing::warn!(traceId=%trace.simple(), "File session open unavailable");
        Error::Unavailable("File session open unavailable")
    })?;
    if let Some(root) = shared_root {
        verify_shared(
            root,
            &opened.token,
            &upload_id,
            reservation,
            opened.expiry,
            &opened.node,
        )?;
    }
    Ok(Issued {
        upload_id,
        token: opened.token,
        expires_at: opened.expiry,
        owner_url: opened.upload_url,
    })
}

fn verify_shared(
    root: &Path,
    token: &str,
    upload: &str,
    reservation: u64,
    expiry: i64,
    owner: &str,
) -> Result<(), Error> {
    let session = ChunkedSession::open(root, token)
        .map_err(|_| Error::Unavailable("File staging volume mismatch"))?;
    let manifest = session.manifest();
    if session.upload_id() != upload
        || manifest.reserved_file_id != reservation
        || manifest.expires_at != expiry
        || manifest.file_node.as_deref() != Some(owner)
    {
        return Err(Error::Unavailable("File reservation mismatch"));
    }
    Ok(())
}

#[test]
fn shared_grant_requires_the_exact_volume_and_session() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let wrong = tempfile::tempdir()?;
    let input = NewSession {
        plaintext_sha256: "c".repeat(64),
        plaintext_size: 1,
        format_version: 1,
        encryption_key_id: 1,
        chunk_plain_size: 1024 * 1024,
        uploader_id: 7,
        total_size: 168,
        file_type: "file".into(),
        business_type: "message".into(),
        filename: "file.bin".into(),
        mime_type: "application/octet-stream".into(),
        reserved_file_id: 42,
        transport: crate::chunked_upload::TRANSPORT_PROXY_OFFSET_V1.into(),
        s3: None,
    };
    let (session, token, expiry) = ChunkedSession::create_for_owner(
        root.path(),
        new_session_ids(),
        input,
        Some("file-1".into()),
    )?;
    let id = session.upload_id();
    verify_shared(root.path(), &token, id, 42, expiry, "file-1")?;
    assert!(verify_shared(wrong.path(), &token, id, 42, expiry, "file-1").is_err());
    assert!(verify_shared(root.path(), &token, "other", 42, expiry, "file-1").is_err());
    assert!(verify_shared(root.path(), &token, id, 43, expiry, "file-1").is_err());
    assert!(verify_shared(root.path(), &token, id, 42, expiry + 1, "file-1").is_err());
    assert!(verify_shared(root.path(), &token, id, 42, expiry, "file-2").is_err());
    Ok(())
}
