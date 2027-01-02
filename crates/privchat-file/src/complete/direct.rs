//! Owner-scoped multipart HTTP operations. The reservation is reconstructed from
//! the locked manifest, never from HTTP parameters.
use super::*;
use privchat_file::{
    multipart::S3DirectUploadWiring,
    s3_complete::{self, Publication, Receipt},
    s3_control::{self, Locked, PartUrlRequest},
};
use privchat_internal::{directory::Token, directory_link::publish::Outcome};
use privchat_protocol::ErrorCode;

pub fn is_s3(s: &ChunkedSession) -> bool {
    s.manifest().transport == privchat_internal::file_open::S3
}

struct Owner<'a> {
    service: &'a Service,
    worker: &'a Worker,
    wiring: &'a S3DirectUploadWiring,
    logic: &'a PublicationClient,
    query: Reservation,
    grant: Token,
    trace: uuid::Uuid,
    business_id: Option<String>,
}

impl<'a> Owner<'a> {
    async fn acquire(
        service: &'a Service,
        session: ChunkedSession,
    ) -> Result<(Self, Locked), Error> {
        let locked = Locked::acquire(session, Duration::from_secs(2)).await?;
        let session = locked.session();
        let m = session.manifest();
        let worker = service.worker.as_deref().ok_or_else(Error::unavailable)?;
        let wiring = worker.direct.as_deref().ok_or_else(Error::unavailable)?;
        let query = reservation(session, wiring.source_id)?;
        let path = query.path(None).map_err(|_| Error::storage())?;
        if m.file_node.as_deref() != Some(service.node.as_str())
            || m.storage_source_id != Some(wiring.source_id)
            || m.bucket.as_ref() != Some(&wiring.bucket)
            || m.final_key.as_ref() != Some(&wiring.object_key(&path))
            || !worker.accepts(wiring.source_id, m.encryption_key_id, &m.transport)
        {
            return Err(Error::unavailable());
        }
        let grant = service
            .lease
            .projection_grant()
            .map_err(|_| Error::unavailable())?;
        let logic = service
            .publication
            .as_deref()
            .ok_or_else(Error::unavailable)?;
        Ok((
            Self {
                service,
                worker,
                wiring,
                logic,
                query,
                grant,
                trace: uuid::Uuid::new_v4(),
                business_id: None,
            },
            locked,
        ))
    }

    fn active(&self) -> Result<(), Error> {
        let view = &self.service.lease;
        if !view.locally_ready() || view.projection_grant().ok() != Some(self.grant) {
            return Err(Error::unavailable());
        }
        Ok(())
    }

    async fn publish(&self, commit: Option<&Commit>) -> Result<Option<Receipt<Outcome>>, Error> {
        self.active()?;
        let result = self
            .logic
            .publish(&self.service.lease, &self.query, commit, self.trace)
            .await
            .map_err(|_| Error::unavailable())?;
        self.active()?;
        Ok(result.map(|value| Receipt {
            file_id: self.query.input.reserved_file_id,
            // Cleanup compares the physical key including the local prefix.
            // A winner on another source never owns this MPU's object.
            path: if value.source == self.wiring.source_id {
                self.wiring.object_key(&value.path)
            } else {
                String::new()
            },
            value,
        }))
    }

    async fn published(&self, session: &ChunkedSession) -> Result<bool, Error> {
        let marker = session
            .completed_file_id_async()
            .await
            .map_err(|_| Error::storage())?;
        let published = self.publish(None).await?.is_some();
        if marker.is_some_and(|id| !published || id != self.query.input.reserved_file_id) {
            return Err(Error::unavailable());
        }
        Ok(published)
    }

    async fn require_pending(&self, session: &ChunkedSession) -> Result<(), Error> {
        if self.published(session).await? {
            return Err(Error(
                409,
                ErrorCode::UploadSessionCompleted.code(),
                "Upload completed".into(),
            ));
        }
        if session
            .publication_started()
            .map_err(|_| Error::storage())?
        {
            return Err(busy());
        }
        Ok(())
    }
}

fn busy() -> Error {
    Error(
        409,
        ErrorCode::UploadSessionBusy.code(),
        "Retry complete".into(),
    )
}

#[async_trait::async_trait]
impl Publication for Owner<'_> {
    type Value = Outcome;
    type Failure = Error;
    fn source_matches(&self, session: &ChunkedSession, bucket: &str) -> bool {
        self.active().is_ok()
            && bucket == self.wiring.bucket
            && session.manifest().storage_source_id == Some(self.wiring.source_id)
    }
    fn site_key(&self, id: u8) -> Option<Vec<u8>> {
        self.worker.keys.get(&id).cloned()
    }
    async fn lookup(&self, _: &ChunkedSession, id: u64) -> Result<Option<Receipt<Outcome>>, Error> {
        if id != self.query.input.reserved_file_id {
            return Err(Error::storage());
        }
        self.publish(None).await
    }
    async fn record(
        &self,
        session: &ChunkedSession,
        hash: String,
    ) -> Result<Receipt<Outcome>, Error> {
        let mut sealed = [0; 32];
        hex::decode_to_slice(hash, &mut sealed).map_err(|_| Error::storage())?;
        self.active()?;
        session
            .begin_publication()
            .await
            .map_err(|_| Error::storage())?;
        let commit = Commit {
            sealed,
            business_id: self.business_id.clone(),
        };
        let receipt = self
            .publish(Some(&commit))
            .await?
            .ok_or_else(Error::unavailable)?;
        if receipt.value.sealed != sealed {
            return Err(Error::unavailable());
        }
        Ok(receipt)
    }
}

pub async fn sign(
    State(s): State<Service>,
    headers: HeaderMap,
    Json(body): Json<PartUrlRequest>,
) -> Result<Json<serde_json::Value>, Error> {
    let (owner, locked) = Owner::acquire(&s, s.open(headers).await?).await?;
    owner.require_pending(locked.session()).await?;
    let data =
        s3_control::part_urls_locked(locked, Some(owner.wiring.backend.as_ref()), body).await?;
    owner.active()?;
    Ok(Json(json!({"code":0,"message":"OK","data":data})))
}

pub async fn status(
    s: &Service,
    session: ChunkedSession,
) -> Result<Json<serde_json::Value>, Error> {
    let (owner, locked) = Owner::acquire(s, session).await?;
    let data = if owner.published(locked.session()).await? {
        let total = owner.query.input.total_size;
        proxy::ChunkedStatusResponse {
            received: vec![privchat_file::chunked_upload::Range {
                offset: 0,
                length: total,
            }],
            missing: vec![],
            received_bytes: total,
            total_size: total,
            completed: true,
        }
    } else {
        s3_control::status_locked(
            &locked,
            Some(owner.wiring.backend.as_ref()),
            Some(owner.wiring.probe.as_ref()),
        )
        .await?
    };
    owner.active()?;
    Ok(Json(json!({"code":0,"message":"OK","data":data})))
}

pub async fn abort(s: &Service, session: ChunkedSession) -> Result<(), Error> {
    let (owner, locked) = Owner::acquire(s, session).await?;
    owner.require_pending(locked.session()).await?;
    let (_, _, reference) =
        s3_control::s3_reference_of(locked.session().manifest()).map_err(|_| Error::storage())?;
    if owner
        .wiring
        .probe
        .head(&reference)
        .await
        .map_err(|_| Error::unavailable())?
        .is_some()
    {
        return Err(busy());
    }
    owner.active()?;
    s3_control::abort_after_publication_check(locked, owner.wiring.backend.as_ref()).await?;
    Ok(())
}

pub async fn finish(
    s: &Service,
    session: ChunkedSession,
    extra: Extra,
) -> Result<Json<serde_json::Value>, Error> {
    use s3_complete::Error as E;
    if extra
        .business_id
        .as_ref()
        .is_some_and(|id| id.len() > 2048 || id.contains('\0'))
    {
        return Err(Error(400, 10100, "Invalid business ID".into()));
    }
    let (mut owner, locked) = Owner::acquire(s, session).await?;
    owner.business_id = extra.business_id;
    let receipt = s3_complete::complete(
        &locked,
        &owner,
        Some(&owner.wiring.backend),
        Some(&owner.wiring.probe),
    )
    .await
    .map_err(|e| match e {
        E::Publication(e) => e,
        E::Coded(c, status, message) => Error(status, c.code(), message),
        E::ServiceUnavailable(_) => Error::unavailable(),
        E::Storage(_) | E::Internal(_) => Error::storage(),
    })?;
    owner.active()?;
    response(owner.worker, locked.session().manifest(), &receipt.value)
}

pub async fn sweep(
    root: &std::path::Path,
    node: &str,
    wiring: &S3DirectUploadWiring,
    logic: &PublicationClient,
    view: &View,
    active: &(dyn Fn() -> bool + Sync),
) -> Result<()> {
    use privchat_file::chunked_upload::ExpiredS3;
    let mut entries = tokio::fs::read_dir(chunked_root(root)).await?;
    while let Some(entry) = entries.next_entry().await? {
        if !active() {
            break;
        }
        let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let volume = root.to_owned();
        let owner = node.to_owned();
        let locked =
            tokio::task::spawn_blocking(move || ExpiredS3::acquire(&volume, &id, &owner)).await?;
        let expired = match locked {
            Ok(Some(v)) => v,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(error=%e,"retaining unreadable File session");
                continue;
            }
        };
        let session = expired.session();
        let m = session.manifest();
        let Ok(q) = reservation(session, wiring.source_id) else {
            continue;
        };
        let Ok(path) = q.path(None) else { continue };
        if m.storage_source_id != Some(wiring.source_id)
            || m.bucket.as_ref() != Some(&wiring.bucket)
            || m.final_key.as_ref() != Some(&wiring.object_key(&path))
            || !active()
        {
            continue;
        }
        let trace = uuid::Uuid::new_v4();
        let Ok(decision) = logic.retire_s3(view, &q, m.expires_at, trace).await else {
            tracing::warn!(traceId=%trace.simple(),"File retained S3 session pending retirement approval");
            continue;
        };
        if !matches!(expired.retire(wiring, decision, active).await, Ok(true)) {
            tracing::warn!(traceId=%trace.simple(),"File retained S3 session pending cleanup");
        }
    }
    Ok(())
}
