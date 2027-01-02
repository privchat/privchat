//! File proxy and resume listener for an existing, node-local upload volume.
mod complete;
mod control;
mod origin;
mod whole;
use anyhow::{ensure, Context, Result};
use axum::{
    body::{to_bytes, Body},
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use privchat_file::{
    chunked_upload::{chunked_root, ChunkedSession, OpenError, MAX_CHUNK_BYTES},
    proxy::{self, ChunkQuery, Failure},
};
use privchat_internal::{
    directory::Role,
    directory_agent::{Agent, PublicationClient, Settings, View},
};
use serde::Deserialize;
use serde_json::json;
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Semaphore;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    bind: SocketAddr,
    session_root: PathBuf,
    max_inflight: usize,
    control: Option<control::Config>,
    #[serde(default)]
    publication_lookup: bool,
    completion: Option<complete::Config>,
}

#[derive(Clone)]
struct Service {
    publication: Option<Arc<PublicationClient>>,
    worker: Option<Arc<complete::Worker>>,
    node: String,
    root: PathBuf,
    lease: View,
    permits: Arc<Semaphore>,
    downloads: Arc<Semaphore>,
}

struct Error(u16, u32, String);
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (
            StatusCode::from_u16(self.0).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(json!({"code":self.1,"message":self.2,"data":null})),
        )
            .into_response()
    }
}
impl From<Failure> for Error {
    fn from(value: Failure) -> Self {
        match value {
            Failure::Coded(code, status, message) => Self(status, code, message),
            Failure::Storage(_) => Self::storage(),
        }
    }
}
impl Error {
    fn storage() -> Self {
        Self(500, 4, "Upload storage unavailable".into())
    }
    fn unavailable() -> Self {
        Self(503, 3, "File temporarily unavailable".into())
    }
}
impl Service {
    async fn open(&self, headers: HeaderMap) -> Result<ChunkedSession, Error> {
        let token = headers
            .get("X-Upload-Token")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| Error(400, 10100, "Missing upload token".into()))?
            .to_owned();
        let root = self.root.clone();
        let session = tokio::task::spawn_blocking(move || {
            // An unavailable mount is retryable. A 410 would tell the SDK
            // to discard an otherwise recoverable upload.
            if !chunked_root(&root).is_dir() {
                return Err(Error::unavailable());
            }
            ChunkedSession::open(&root, &token).map_err(|e| match e {
                OpenError::Malformed => Error(400, 10100, "Invalid upload token".into()),
                OpenError::Gone | OpenError::Expired | OpenError::BadSecret => {
                    Error(410, 20613, "Upload session unavailable".into())
                }
                OpenError::Io(_) => Error::storage(),
            })
        })
        .await
        .map_err(|_| Error::storage())??;
        // Shared staging visibility never implies permission to take over.
        if session
            .manifest()
            .file_node
            .as_ref()
            .is_some_and(|owner| owner != &self.node)
            || !self.lease.locally_ready()
        {
            return Err(Error::unavailable());
        }
        Ok(session)
    }
}

async fn admission(
    State(service): State<Service>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<Response, Error> {
    if !service.lease.locally_ready() {
        return Err(Error::unavailable());
    }
    let _permit = service
        .permits
        .try_acquire()
        .map_err(|_| Error::unavailable())?;
    Ok(next.run(request).await)
}
async fn chunk(
    State(service): State<Service>,
    headers: HeaderMap,
    Query(q): Query<ChunkQuery>,
    body: Body,
) -> Result<Json<serde_json::Value>, Error> {
    let bytes = tokio::time::timeout(Duration::from_secs(60), to_bytes(body, MAX_CHUNK_BYTES))
        .await
        .map_err(|_| Error(408, 10100, "Chunk read timed out".into()))?
        .map_err(|_| Error(413, 10100, "Invalid chunk body".into()))?;
    let session = service.open(headers.clone()).await?;
    let data = proxy::put(&session, &headers, q.offset, bytes).await?;
    Ok(Json(json!({"code":0,"message":"OK","data":data})))
}
async fn abort(
    State(service): State<Service>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Error> {
    match service.open(headers).await {
        Ok(session) if complete::direct::is_s3(&session) => complete::direct::abort(&service, session).await?,
        Ok(session) => proxy::abort(session).await?,
        Err(Error(410, 20613, _)) => {}
        Err(e) => return Err(e),
    }
    Ok(Json(
        json!({"code":0,"message":"OK","data":{"aborted":true}}),
    ))
}

async fn status(
    State(service): State<Service>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Error> {
    let session = service.open(headers.clone()).await?;
    if complete::direct::is_s3(&session) {
        return complete::direct::status(&service, session).await;
    }
    let mut data = proxy::status(&session).await?;
    if let Some(logic) = &service.publication {
        let m = session.manifest();
        if !data.completed
            && m.file_node.as_deref() == Some(service.node.as_str())
            && m.publication_guard == Some(1)
            && {
                let pending = session.clone();
                tokio::task::spawn_blocking(move || pending.publication_started())
                    .await
                    .map_err(|_| Error::storage())?
                    .map_err(|_| Error::storage())?
            }
        {
            if service.worker.is_some() {
                data.completed = complete::replay(service.clone(), headers).await?;
                return Ok(Json(json!({"code":0,"message":"OK","data":data})));
            }
            let mut sha256 = [0; 32];
            hex::decode_to_slice(&m.plaintext_sha256, &mut sha256).map_err(|_| Error::storage())?;
            let query = privchat_internal::directory_link::Publication {
                file_id: m.reserved_file_id,
                uploader: m.uploader_id,
                size: m.plaintext_size,
                sha256,
            };
            let confirmed = logic
                .published(&service.lease, &query, uuid::Uuid::new_v4())
                .await
                .map_err(|_| Error::unavailable())?;
            if confirmed {
                if !session
                    .restore_confirmed_publication(&service.node)
                    .await
                    .map_err(|_| Error::storage())?
                {
                    return Err(Error::unavailable());
                }
                data.completed = true;
            }
        }
    }
    Ok(Json(json!({"code":0,"message":"OK","data":data})))
}
fn probe(root: &std::path::Path) -> Result<()> {
    let file = chunked_root(root).join(format!(".probe-{}", uuid::Uuid::new_v4()));
    let mut fd = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file)?;
    use std::io::Write;
    let result = fd.write_all(&[0]).and_then(|_| fd.sync_all());
    drop(fd);
    std::fs::remove_file(file)?;
    result?;
    Ok(())
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    ensure!(
        args.len() == 3
            && (args[0] == "--resume-only" || args[0] == "--proxy")
            && args[1] == "--config-file",
        "usage: privchat-file (--resume-only | --proxy) --config-file PATH"
    );
    let cfg: Config = serde_json::from_slice(&std::fs::read(&args[2])?)?;
    ensure!(
        cfg.bind.ip().is_loopback()
            && cfg.bind.port() != 0
            && (1..=128).contains(&cfg.max_inflight),
        "invalid local File listener"
    );
    ensure!(
        (args[0] == "--proxy") == cfg.control.is_some(),
        "proxy mode requires an explicit control listener"
    );
    let settings = Settings::from_env()?.context("missing PRIVCHAT_DIRECTORY_CLIENT")?;
    let publication = if cfg.publication_lookup {
        ensure!(
            cfg.control.is_some(),
            "publication lookup requires proxy mode"
        );
        Some(Arc::new(PublicationClient::new(&settings)?))
    } else {
        None
    };
    let node = settings.node.clone();
    let root = cfg.session_root.canonicalize()?;
    if cfg.control.is_some() {
        std::fs::create_dir_all(chunked_root(&root))?;
    }
    probe(&root)?;
    let listener = tokio::net::TcpListener::bind(cfg.bind).await?;
    let independent = cfg.completion.is_some();
    let agent = match &cfg.control {
        Some(c) => Agent::start_proxy_file(settings, c.bind, independent)?,
        None => Agent::start(settings, Role::File, Some(cfg.bind))?,
    };
    let lease = agent.view();
    ensure!(
        cfg.completion.is_none() || publication.is_some(),
        "completion requires publication lookup"
    );
    let worker = cfg
        .completion
        .map(|c| c.open(&root, cfg.control.as_ref().map_or(&[], |c| c.read_sources.as_slice())).map(Arc::new))
        .transpose()?;
    let mut app = Router::new();
    if worker.as_ref().is_some_and(|w| w.origin.is_some()) {
        app = app.route("/files/{*key}", get(origin::serve));
    }
    if worker.is_some() {
        let limit = privchat_internal::file_upload::FileType::http_body_limit_bytes();
        app = app
            .route("/api/app/files/complete", post(complete::complete))
            .route("/api/app/files/upload", post(complete::upload).layer(axum::extract::DefaultBodyLimit::max(limit)));
    }
    let retirement = publication.clone();
    let service = Service {
        worker: worker.clone(),
        publication,
        node: node.clone(),
        root: root.clone(),
        lease: lease.clone(),
        permits: Arc::new(Semaphore::new(cfg.max_inflight)),
        downloads: Arc::new(Semaphore::new(cfg.max_inflight)),
    };
    let app = app
        .route("/api/app/files/part-url", post(complete::direct::sign))
        .route("/api/app/files/chunk", put(chunk))
        .route("/api/app/files/status", get(status))
        .route("/api/app/files/abort", post(abort))
        .layer(axum::middleware::from_fn_with_state(
            service.clone(),
            admission,
        ))
        .with_state(service);
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let direct = worker.as_ref().and_then(|w| w.direct.clone());
    let control = match cfg.control {
        Some(c) => Some(
            control::listener(
                c,
                root.clone(),
                node.clone(),
                lease.clone(),
                cfg.max_inflight,
                worker,
            )
            .await?,
        ),
        None => None,
    };
    let proxy = control.is_some();
    lease.set_ready(true);
    // Disk walks must never delay the independent volume readiness probe.
    let maintenance = proxy.then(|| {
        let view = lease.clone();
        let volume = root.clone();
        tokio::spawn(async move {
            loop {
                let Ok(grant) = view.projection_grant() else {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    continue;
                };
                if let (Some(wiring), Some(logic)) = (&direct, &retirement) {
                    let active = || view.locally_ready() && view.projection_grant().ok() == Some(grant);
                    wiring.recover_owned_anchors(&volume, &node, &active).await;
                    if let Err(e) = complete::direct::sweep(&volume, &node, wiring, logic, &view, &active).await {
                        eprintln!("File S3 maintenance interrupted: {e}");
                    }
                }
                let owner = node.clone();
                let root = volume.clone();
                let lease = view.clone();
                let task = tokio::task::spawn_blocking(move || {
                    let active =
                        || lease.locally_ready() && lease.projection_grant().ok() == Some(grant);
                    if active() {
                        let report =
                            privchat_file::chunked_upload::sweep_owned_proxy(&root, &owner, active);
                        if report.pending > 0 || report.errors > 0 {
                            eprintln!(
                                "File staging sweep pending={} errors={} root_error={:?}",
                                report.pending, report.errors, report.root_error
                            );
                        }
                        if active() && control::purge(&root, active).is_err() {
                            eprintln!("File claim cleanup failed");
                        }
                    }
                });
                if task.await.is_err() {
                    eprintln!("File staging sweep interrupted");
                }
                tokio::time::sleep(Duration::from_secs(300)).await;
            }
        })
    });
    let monitor = lease.clone();
    let health = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(10)).await;
            let volume = root.clone();
            let ok = matches!(
                tokio::task::spawn_blocking(move || probe(&volume)).await,
                Ok(Ok(()))
            );
            monitor.set_ready(ok);
        }
    });
    let stop = async move {
        #[cfg(unix)]
        tokio::select! {_=term.recv()=>{},_=tokio::signal::ctrl_c()=>{}}
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
        lease.set_ready(false);
        health.abort();
        if let Some(task) = maintenance {
            task.abort();
        }
    };
    let http = axum::serve(listener, app).with_graceful_shutdown(stop);
    let result = if let Some(server) = control {
        let result = tokio::select! {
            result=http=>result,
            result=server.serve()=>result.map_err(std::io::Error::other),
        };
        agent.view().set_ready(false);
        server.shutdown().await;
        result
    } else {
        http.await
    };
    agent.shutdown().await;
    result?;
    Ok(())
}
