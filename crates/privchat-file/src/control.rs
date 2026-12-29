//! Internal Logic -> File requests. Only the private mTLS port accepts issuance.
use anyhow::{ensure, Result};
use msgtrans::{
    CloseReason, ConnectionInfo, Packet, Responder, SessionHandler, SessionId, SessionSender,
    TcpServerConfig, TransportServer, TransportServerBuilder,
};
use privchat_file::chunked_upload::{chunked_root, ChunkedSession};
use privchat_internal::{
    directory_agent::{private_key, View},
    file_open::{Open, HEADER, LIMIT},
    trace_header,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    io::Write,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::Semaphore;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub bind: SocketAddr,
    certificate: PathBuf,
    key: PathBuf,
    ca: PathBuf,
    logic_fingerprints: Vec<String>,
}

struct Handler {
    root: PathBuf,
    lease: View,
    node: String,
    pins: HashSet<[u8; 32]>,
    allowed: Mutex<HashSet<SessionId>>,
    permits: Arc<Semaphore>,
}

// Reserve each upload ID before publishing a manifest. The digest alone
// survives abort so a delayed retry cannot recreate a discarded session.
fn create(root: &Path, cmd: Open, digest: [u8; 32]) -> Result<Vec<u8>> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    ensure!(
        now.abs_diff(cmd.issued) <= 30 && chunked_root(root).is_dir(),
        "upload command expired or volume unavailable"
    );
    let claims = root.join("open-claims");
    let marker = claims.join(&cmd.ids.upload_id);
    let mut reply = hex::decode(&cmd.ids.upload_id)?;
    let expires = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)
    {
        Ok(mut fd) => {
            fd.write_all(&digest)?;
            fd.sync_all()?;
            fs::File::open(&claims)?.sync_all()?;
            ChunkedSession::create_for_owner(root, cmd.ids, cmd.input, Some(cmd.node))?.2
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(fs::read(&marker)? == digest, "conflicting retry");
            let token = format!("{}.{}", cmd.ids.upload_id, cmd.ids.secret);
            let existing = ChunkedSession::open(root, &token)
                .map_err(|_| anyhow::anyhow!("session unavailable"))?;
            ensure!(
                existing.manifest().reserved_file_id == cmd.input.reserved_file_id
                    && existing.manifest().file_node.as_deref() == Some(cmd.node.as_str()),
                "wrong reservation"
            );
            existing.manifest().expires_at
        }
        Err(e) => return Err(e.into()),
    };
    reply.extend_from_slice(&expires.to_be_bytes());
    Ok(reply)
}

// Requests older than 30 seconds are rejected before consulting the marker.
// Retain for much longer than both the skew allowance and the retry window.
pub fn purge(root: &Path) -> Result<()> {
    for entry in fs::read_dir(root.join("open-claims"))? {
        let entry = entry?;
        let name = entry.file_name();
        let n = name.to_string_lossy();
        if n.len() == 32
            && n.bytes().all(|b| b.is_ascii_hexdigit())
            && entry.file_type()?.is_file()
            && entry
                .metadata()?
                .modified()?
                .elapsed()
                .is_ok_and(|d| d.as_secs() > 300)
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

#[async_trait::async_trait]
impl SessionHandler for Handler {
    async fn on_connected(&self, id: SessionId, info: ConnectionInfo) {
        if let Some(cert) = info.tcp_peer_certificate {
            let fingerprint: [u8; 32] = Sha256::digest(cert.as_ref()).into();
            if self.pins.contains(&fingerprint) {
                self.allowed.lock().unwrap().insert(id);
            }
        }
    }
    async fn on_disconnected(&self, id: SessionId, _: CloseReason) {
        self.allowed.lock().unwrap().remove(&id);
    }
    async fn on_message(&self, _: SessionId, _: Packet, _: SessionSender) {}
    async fn on_request(&self, id: SessionId, p: Packet, reply: Responder) {
        let Ok(trace) = trace_header::decode(HEADER, p.ext_header()) else {
            return;
        };
        let outcome = async {
            ensure!(self.allowed.lock().unwrap().contains(&id), "unknown peer");
            let permit = self.permits.clone().try_acquire_owned()?;
            let cmd = Open::decode(p.payload())?;
            ensure!(cmd.node == self.node, "wrong node");
            let digest = Sha256::digest(p.payload()).into();
            let root = self.root.clone();
            let view = self.lease.clone();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                ensure!(
                    view.locally_ready() && view.owns(cmd.epoch, cmd.generation),
                    "File lease changed"
                );
                create(&root, cmd, digest)
            })
            .await?
        }
        .await;
        tracing::debug!(traceId=%trace.simple(),accepted=outcome.is_ok(),"File open");
        if let Ok(h) = trace_header::encode(HEADER, trace) {
            let _ = reply
                .respond_with_options(
                    outcome.unwrap_or_else(|_| vec![0]),
                    msgtrans::SendOptions::new().ext_header(h),
                )
                .await;
        }
    }
}
pub async fn listener(
    cfg: Config,
    root: PathBuf,
    node: String,
    lease: View,
    limit: usize,
) -> Result<TransportServer> {
    ensure!(
        cfg.bind.ip().is_loopback() && cfg.bind.port() != 0 && !cfg.logic_fingerprints.is_empty(),
        "invalid control listener"
    );
    let mut pins = HashSet::new();
    for fingerprint in cfg.logic_fingerprints {
        let mut pin = [0; 32];
        hex::decode_to_slice(fingerprint, &mut pin)?;
        ensure!(pins.insert(pin), "duplicate Logic certificate");
    }
    let tcp = TcpServerConfig::new(&cfg.bind.to_string())?
        .cert_pem(&fs::read_to_string(cfg.certificate)?)
        .key_pem(&private_key(&cfg.key)?)
        .require_client_ca_pem(&fs::read_to_string(cfg.ca)?);
    fs::create_dir_all(root.join("open-claims"))?;
    fs::File::open(&root)?.sync_all()?;
    Ok(TransportServerBuilder::new()
        .protocol(tcp)
        .limits(
            msgtrans::ServerLimits::new()
                .max_payload_size(LIMIT)
                .max_ext_header_size(64),
        )
        .max_connections(64)
        .build(Arc::new(Handler {
            root,
            node,
            lease,
            pins,
            allowed: Mutex::default(),
            permits: Arc::new(Semaphore::new(limit)),
        }))
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use privchat_file::chunked_upload::{new_session_ids, NewSession, TRANSPORT_PROXY_OFFSET_V1};
    #[test]
    fn lost_reply_and_delayed_replay_after_abort() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::create_dir(chunked_root(root))?;
        fs::create_dir(root.join("open-claims"))?;
        let ids = new_session_ids();
        let token = format!("{}.{}", ids.upload_id, ids.secret);
        let mut cmd = Open {
            epoch: uuid::Uuid::new_v4(),
            generation: 3,
            node: "file-1".into(),
            issued: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            ids,
            input: NewSession {
                plaintext_sha256: "a".repeat(64),
                plaintext_size: 100,
                total_size: 168,
                uploader_id: 43,
                reserved_file_id: 198,
                format_version: 1,
                encryption_key_id: 1,
                chunk_plain_size: 65536,
                file_type: "file".into(),
                business_type: "message".into(),
                filename: "upload.bin".into(),
                mime_type: "application/octet-stream".into(),
                s3: None,
                transport: TRANSPORT_PROXY_OFFSET_V1.into(),
            },
        };
        let bytes = cmd.encode()?;
        for end in 0..bytes.len() {
            assert!(Open::decode(&bytes[..end]).is_err());
        }
        let mut trailing = bytes.to_vec();
        trailing.push(0);
        assert!(Open::decode(&trailing).is_err());
        let execute = |wire: &[u8]| create(root, Open::decode(wire)?, Sha256::digest(wire).into());
        let first = execute(&bytes)?;
        assert_eq!(execute(&bytes)?, first);
        assert_eq!(fs::read_dir(chunked_root(root))?.count(), 1);
        cmd.input.reserved_file_id += 1;
        assert!(execute(&cmd.encode()?).is_err());
        let session = ChunkedSession::open(root, &token).unwrap();
        assert_eq!(session.manifest().reserved_file_id, 198);
        session.discard()?;
        assert!(execute(&bytes).is_err());
        assert_eq!(fs::read_dir(chunked_root(root))?.count(), 0);
        cmd.ids = new_session_ids();
        cmd.issued -= 45;
        assert!(execute(&cmd.encode()?).is_err());
        Ok(())
    }
}
