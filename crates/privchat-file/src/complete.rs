//! Opt-in completion of sessions assigned by the trusted opener.
use super::*;
pub(super) mod direct;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use privchat_file::{
    attachment_verify::{verify_staged_object, FrozenIdentity, VerifyError},
    chunked_upload::{AssembleError, NewSession, TRANSPORT_PROXY_OFFSET_V1},
    publication::{publish_object, verify_object, PublishOutcome},
};
use privchat_internal::directory_link::publish::{Commit, Reservation};
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    source: u32,
    direct_source: Option<u32>,
    direct_ca: Option<PathBuf>,
    storage_root: PathBuf,
    download_key: Option<PathBuf>,
    base_urls: HashMap<u32, String>,
    keys: HashMap<u8, PathBuf>,
}
pub struct Worker {
    pub(super) direct: Option<Arc<privchat_file::multipart::S3DirectUploadWiring>>,
    pub(super) origin: Option<super::origin::Origin>,
    source: u32,
    root: String,
    op: opendal::Operator,
    bases: HashMap<u32, String>,
    keys: HashMap<u8, Vec<u8>>,
}
impl Worker {
    pub(super) fn accepts(&self, source: u32, key_id: u8, mode: &str) -> bool {
        self.keys.contains_key(&key_id) && if mode == privchat_internal::file_open::S3 {
            self.direct.as_ref().is_some_and(|w| w.source_id == source)
        } else {
            self.source == source && privchat_internal::file_open::proxy_mode(mode)
        }
    }
}
impl Config {
    pub fn open(self, session_root: &std::path::Path, sources: &[privchat_file::config::FileStorageSourceConfig]) -> Result<Worker> {
        let root = self.storage_root.canonicalize()?;
        ensure!(
            root.join("tmp/uploads").canonicalize()? == session_root,
            "wrong publication volume"
        );
        let root = root.to_str().context("invalid storage root")?.to_owned();
        let op = opendal::Operator::new(opendal::services::Fs::default().root(&root))?.finish();
        ensure!(
            self.base_urls.contains_key(&self.source) && !self.keys.is_empty(),
            "missing publication settings"
        );
        for base in self.base_urls.values() {
            let url = reqwest::Url::parse(base)?;
            ensure!(
                url.scheme() == "https"
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "invalid public base"
            );
        }
        let mut keys = HashMap::new();
        for (id, path) in self.keys {
            let key = privchat_internal::directory_agent::private_key(&path)?;
            let key = URL_SAFE_NO_PAD.decode(key.trim())?;
            ensure!(key.len() == 32, "invalid attachment key");
            keys.insert(id, key);
        }
        let origin = if let Some(path) = self.download_key {
            let raw = privchat_internal::directory_agent::private_key(&path)?;
            let secret = URL_SAFE_NO_PAD.decode(raw.trim())?;
            ensure!(
                secret.len() == 32 && !keys.values().any(|k| *k == secret),
                "invalid or reused download key"
            );
            Some(super::origin::Origin::new(
                self.source,
                &self.base_urls[&self.source],
                PathBuf::from(&root),
                secret
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("invalid download key"))?,
            )?)
        } else {
            None
        };
        ensure!(self.direct_ca.is_none() || self.direct_source.is_some(), "direct_ca requires direct_source");
        let direct = self.direct_source.map(|id| -> Result<_> {
            let src = sources.iter().find(|s| s.id == id).context("missing S3 read source")?;
            ensure!(id != self.source && id <= i32::MAX as u32 && self.base_urls.contains_key(&id)
                && sources.iter().filter(|s| s.id == id).count() == 1
                && src.endpoint.as_deref().is_some_and(|s| s.trim().starts_with("https://")),
                "invalid S3 publication source");
            let ca = self.direct_ca.as_ref().map(|path| -> Result<_> {
                Ok(reqwest::Certificate::from_pem(&std::fs::read(path)?)?)
            }).transpose()?;
            Ok(Arc::new(privchat_file::multipart::S3DirectUploadWiring::with_ca(src, ca)?))
        }).transpose()?;
        Ok(Worker {
            direct,
            origin,
            source: self.source,
            root,
            op,
            bases: self.base_urls,
            keys,
        })
    }
}
#[derive(Default, Deserialize)]
pub struct Extra {
    business_id: Option<String>,
}

pub async fn complete(
    State(s): State<Service>,
    headers: HeaderMap,
    extra: Option<Json<Extra>>,
) -> Result<Json<serde_json::Value>, Error> {
    run(s, headers, extra, false, None)
        .await?
        .ok_or_else(Error::unavailable)
}

pub async fn replay(s: Service, headers: HeaderMap) -> Result<bool, Error> {
    Ok(run(s, headers, None, true, None).await?.is_some())
}

pub async fn upload(
    State(s): State<Service>,
    headers: HeaderMap,
    form: axum_extra::extract::Multipart,
) -> Result<Json<serde_json::Value>, Error> {
    run(s, headers, None, false, Some(form))
        .await?
        .ok_or_else(Error::unavailable)
}

async fn run(
    s: Service,
    headers: HeaderMap,
    extra: Option<Json<Extra>>,
    replay_only: bool,
    form: Option<axum_extra::extract::Multipart>,
) -> Result<Option<Json<serde_json::Value>>, Error> {
    let worker = s.worker.as_ref().ok_or_else(Error::unavailable)?;
    let logic = s.publication.as_ref().ok_or_else(Error::unavailable)?;
    let session = s.open(headers.clone()).await?;
    if direct::is_s3(&session) {
        if form.is_some() || replay_only {
            return Err(Error(400, 20616, "Wrong upload mode".into()));
        }
        return direct::finish(&s, session, extra.map(|v| v.0).unwrap_or_default()).await.map(Some);
    }
    let _lock = session
        .lock(Duration::from_secs(1))
        .await
        .map_err(|_| Error::storage())?
        .ok_or_else(|| Error(409, 20612, "Upload busy".into()))?;
    // Reopen after locking so a queued abort or expiry cannot be missed.
    let session = s.open(headers).await?;
    let m = session.manifest();
    if m.file_node.as_deref() != Some(s.node.as_str()) || m.publication_guard != Some(1) {
        return Err(Error::unavailable());
    }
    let expected = if form.is_some() {
        privchat_internal::file_open::WHOLE
    } else {
        TRANSPORT_PROXY_OFFSET_V1
    };
    if m.transport != expected {
        return Err(Error(400, 20616, "Wrong upload mode".into()));
    }
    let query = reservation(&session, worker.source)?;
    let trace = uuid::Uuid::new_v4();
    let marker = session
        .completed_file_id_async()
        .await
        .map_err(|_| Error::storage())?;
    if marker.is_some_and(|id| id != m.reserved_file_id) {
        return Err(Error::storage());
    }
    let receipt = match logic
        .publish(&s.lease, &query, None, trace)
        .await
        .map_err(|_| Error::unavailable())?
    {
        Some(receipt) => receipt,
        None if marker.is_some() => return Err(Error::unavailable()),
        None if replay_only => return Ok(None),
        None => {
            let mut business_id = extra.map(|v| v.0).unwrap_or_default().business_id;
            if business_id
                .as_ref()
                .is_some_and(|id| id.len() > 2048 || id.contains('\0'))
            {
                return Err(Error(400, 10100, "Invalid business ID".into()));
            }
            let key = worker
                .keys
                .get(&m.encryption_key_id)
                .ok_or_else(Error::unavailable)?;
            let (size, assembled) = if let Some(form) = form {
                let (business, hash) = whole::receive(&session, form).await?;
                business_id = business;
                (m.total_size, hash)
            } else {
                let (_, size, assembled) = session.assemble_async().await.map_err(|e| match e {
                    AssembleError::Missing(_) => Error(409, 20615, "Missing ranges".into()),
                    AssembleError::Overlap => Error(409, 20610, "Overlapping ranges".into()),
                    AssembleError::Io(_) => Error::storage(),
                })?;
                (size, assembled)
            };
            let staging = format!(
                "tmp/uploads/chunked/{}/body.complete.tmp",
                session.upload_id()
            );
            let frozen = FrozenIdentity {
                plaintext_sha256: m.plaintext_sha256.clone(),
                plaintext_size: m.plaintext_size,
                sealed_size: m.total_size,
                format_version: m.format_version,
                encryption_key_id: m.encryption_key_id,
                chunk_plain_size: m.chunk_plain_size,
            };
            let verified = verify_staged_object(&worker.op, &staging, &frozen, key)
                .await
                .map_err(|e| match e {
                    VerifyError::Validation(_) => {
                        Error(422, 20618, "Attachment verification failed".into())
                    }
                    VerifyError::ServiceUnavailable(_) => Error::unavailable(),
                })?;
            if size != m.total_size
                || verified.sealed_sha256 != assembled
                || !s.lease.locally_ready()
            {
                return Err(Error::unavailable());
            }
            let mut sealed = [0; 32];
            hex::decode_to_slice(&verified.sealed_sha256, &mut sealed)
                .map_err(|_| Error::storage())?;
            let path = query.path(Some(&sealed)).map_err(|_| Error::storage())?;
            session
                .begin_publication()
                .await
                .map_err(|_| Error::storage())?;
            let result = publish_object(&worker.op, Some(&worker.root), &staging, &path)
                .await
                .map_err(|_| Error::storage())?;
            if result == PublishOutcome::AlreadyPresent
                && !verify_object(&worker.op, &path, size, &verified.sealed_sha256)
                    .await
                    .map_err(|_| Error::storage())?
            {
                return Err(Error::storage());
            }
            let commit = Commit {
                sealed,
                business_id,
            };
            logic
                .publish(&s.lease, &query, Some(&commit), trace)
                .await
                .map_err(|_| Error::unavailable())?
                .ok_or_else(Error::unavailable)?
        }
    };
    if marker.is_none() {
        let redundant = query.path(Some(&receipt.sealed)).map_err(|_| Error::storage())?;
        if redundant != receipt.path {
            worker
                .op
                .delete(&redundant)
                .await
                .map_err(|_| Error::storage())?;
        }
        session
            .write_completed_async(m.reserved_file_id)
            .await
            .map_err(|_| Error::storage())?;
        session.drop_payload_async().await;
    }
    response(worker, m, &receipt).map(Some)
}

fn reservation(session: &ChunkedSession, source: u32) -> Result<Reservation, Error> {
    let m = session.manifest();
    let mut upload = [0; 16];
    hex::decode_to_slice(session.upload_id(), &mut upload).map_err(|_| Error::storage())?;
    Ok(Reservation {
        upload,
        source,
        input: NewSession {
            uploader_id: m.uploader_id,
            plaintext_sha256: m.plaintext_sha256.clone(),
            plaintext_size: m.plaintext_size,
            format_version: m.format_version,
            encryption_key_id: m.encryption_key_id,
            chunk_plain_size: m.chunk_plain_size,
            total_size: m.total_size,
            file_type: m.file_type.clone(),
            business_type: m.business_type.clone(),
            filename: m.filename.clone(),
            mime_type: m.mime_type.clone(),
            reserved_file_id: m.reserved_file_id,
            transport: m.transport.clone(),
            s3: None,
        },
    })
}

fn response(worker: &Worker, m: &privchat_file::chunked_upload::Manifest,
    receipt: &privchat_internal::directory_link::publish::Outcome) -> Result<Json<serde_json::Value>, Error> {
    let base = worker.bases.get(&receipt.source).ok_or_else(Error::unavailable)?;
    Ok(Json(json!({"code":0,"message":"OK","data":{
        "file_id":m.reserved_file_id,"file_size":m.plaintext_size,"file_url":format!("{}/{}",base.trim_end_matches('/'),receipt.path),
        "thumbnail_url":null,"original_size":null,"width":null,"height":null,"mime_type":m.mime_type,
        "storage_source_id":receipt.source,"uploaded_at":receipt.uploaded_at
    }})))
}
