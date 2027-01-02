//! Frozen proxy session contract between Logic and File.
/// 建会话时的输入：除 secret / id / 时间之外的全部冻结事实。
#[derive(Clone)]
pub struct NewSession {
    pub uploader_id: u64,
    /// token 冻结的身份，原样落进 manifest。
    pub plaintext_sha256: String,
    pub plaintext_size: u64,
    pub format_version: u8,
    pub encryption_key_id: u8,
    pub chunk_plain_size: u32,
    pub total_size: u64,
    pub file_type: String,
    pub business_type: String,
    pub filename: String,
    pub mime_type: String,
    pub reserved_file_id: u64,
    /// 协商选定的数据面（RESUMABLE §8.2）。
    pub transport: String,
    /// 仅 `s3_multipart_v1`：建会话时一次写齐的冻结字段（含 `storage_source_id`，
    /// RESUMABLE §3.2）。proxy 会话恒 `None`。
    pub s3: Option<S3SessionSetup>,
}

/// S3 会话的冻结字段（RESUMABLE §3.2）：建会话时一次写成，complete 建行按它校验，
/// 🔴 绝不重新读取当前默认存储源。`provider_upload_id` 来自建会话前的
/// `CreateMultipartUpload`（§2.2：先建 MPU 再写 manifest）。
#[derive(Clone)]
pub struct S3SessionSetup {
    pub part_size: u64,
    pub total_parts: u32,
    pub bucket: String,
    pub final_key: String,
    pub provider_upload_id: String,
    pub storage_source_id: u32,
}

/// 预生成的会话身份（第十六轮评审 P0）：S3 签发链路必须在写 manifest **之前**
/// 拿 `CreateMultipartUpload`（对象 metadata 要写 `privchat-upload-id = session_id`，
/// RESUMABLE §2.2），所以 id/secret 的生成从建目录里剖出来。
pub struct SessionIds {
    pub upload_id: String,
    pub secret: String,
}

use crate::{
    directory::Role,
    directory_agent::{private_key, Agent, Settings, Target},
    trace_header,
};
use anyhow::{ensure, Context, Result};
use bytes::{BufMut, Bytes, BytesMut};
use msgtrans::{RequestOptions, TcpClientConfig, TransportClient, TransportClientBuilder};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex;
use uuid::Uuid;

pub const S3: &str = "s3_multipart_v1";
pub const WHOLE: &str = "proxy_whole_v1";
pub fn proxy_mode(mode: &str) -> bool {
    matches!(mode, "proxy_offset_v1" | WHOLE)
}
pub(crate) fn put_mode(b: &mut BytesMut, mode: &str) -> Result<()> {
    match mode {
        "proxy_offset_v1" => {}
        WHOLE => b.put_u8(b'W'),
        S3 => b.put_u8(b'S'),
        _ => anyhow::bail!("unknown upload mode"),
    }
    Ok(())
}
pub(crate) fn mode_tail(b: &mut &[u8]) -> Result<String> {
    match *b {
        [] => Ok("proxy_offset_v1".into()),
        [b'S'] => { *b = &[]; Ok(S3.into()) },
        [b'W'] => { *b = &[]; Ok(WHOLE.into()) },
        _ => anyhow::bail!("unknown upload mode"),
    }
}

pub const S3_HEADER: &[u8] = b"PC/file/s3-open/1";
pub const PRIVATE_HEADER: &[u8] = b"PC/file/private-open/1";
pub const HEADER: &[u8] = b"PC/file/open/1";
pub const LIMIT: usize = 8192;
const TIMEOUT: Duration = Duration::from_secs(4);
pub struct Open {
    pub epoch: Uuid,
    pub generation: i64,
    pub node: String,
    pub issued: u64,
    pub ids: SessionIds,
    pub input: NewSession,
}
pub(crate) fn field(b: &mut BytesMut, v: &str) -> Result<()> {
    ensure!(v.len() <= 2048, "oversized upload field");
    b.put_u16(v.len() as u16);
    b.extend_from_slice(v.as_bytes());
    Ok(())
}
pub(crate) fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    ensure!(b.len() >= n, "short upload command");
    let (v, tail) = b.split_at(n);
    *b = tail;
    Ok(v)
}
pub(crate) fn text(b: &mut &[u8]) -> Result<String> {
    let n = u16::from_be_bytes(take(b, 2)?.try_into()?) as usize;
    ensure!(n <= 2048, "oversized upload field");
    Ok(std::str::from_utf8(take(b, n)?)?.to_owned())
}
impl Open {
    pub fn encode(&self) -> Result<Bytes> {
        let i = &self.input;
        ensure!(
            i.s3.is_none(),
            "MPU must be assigned by File"
        );
        let mut b = BytesMut::with_capacity(384);
        b.extend_from_slice(self.epoch.as_bytes());
        b.put_i64(self.generation);
        b.put_u64(self.issued);
        for (s, n) in [
            (&self.ids.upload_id, 16),
            (&self.ids.secret, 32),
            (&i.plaintext_sha256, 32),
        ] {
            ensure!(s.len() == 2 * n, "invalid upload identity");
            b.extend_from_slice(&hex::decode(s)?);
        }
        for n in [
            i.uploader_id,
            i.reserved_file_id,
            i.total_size,
            i.plaintext_size,
        ] {
            b.put_u64(n);
        }
        b.put_u8(i.format_version);
        b.put_u8(i.encryption_key_id);
        b.put_u32(i.chunk_plain_size);
        for v in [
            &self.node,
            &i.file_type,
            &i.business_type,
            &i.filename,
            &i.mime_type,
        ] {
            field(&mut b, v)?;
        }
        put_mode(&mut b, &i.transport)?;
        ensure!(b.len() <= LIMIT, "oversized upload command");
        Ok(b.freeze())
    }
    pub fn decode(mut b: &[u8]) -> Result<Self> {
        ensure!(b.len() <= LIMIT, "oversized upload command");
        let epoch = Uuid::from_slice(take(&mut b, 16)?)?;
        let generation = i64::from_be_bytes(take(&mut b, 8)?.try_into()?);
        let issued = u64::from_be_bytes(take(&mut b, 8)?.try_into()?);
        let ids = SessionIds {
            upload_id: hex::encode(take(&mut b, 16)?),
            secret: hex::encode(take(&mut b, 32)?),
        };
        let plaintext_sha256 = hex::encode(take(&mut b, 32)?);
        let mut number = || -> Result<u64> { Ok(u64::from_be_bytes(take(&mut b, 8)?.try_into()?)) };
        let uploader_id = number()?;
        let reserved_file_id = number()?;
        let total_size = number()?;
        let plaintext_size = number()?;
        let format_version = take(&mut b, 1)?[0];
        let encryption_key_id = take(&mut b, 1)?[0];
        let chunk_plain_size = u32::from_be_bytes(take(&mut b, 4)?.try_into()?);
        let node = text(&mut b)?;
        let input = NewSession {
            uploader_id,
            reserved_file_id,
            total_size,
            plaintext_size,
            format_version,
            encryption_key_id,
            chunk_plain_size,
            plaintext_sha256,
            file_type: text(&mut b)?,
            business_type: text(&mut b)?,
            filename: text(&mut b)?,
            mime_type: text(&mut b)?,
            transport: mode_tail(&mut b)?,
            s3: None,
        };
        ensure!(
            b.is_empty()
                && !epoch.is_nil()
                && generation > 0
                && !node.is_empty()
                && uploader_id > 0
                && reserved_file_id > 0
                && total_size > plaintext_size
                && chunk_plain_size > 0,
            "invalid upload command"
        );
        Ok(Self {
            epoch,
            generation,
            node,
            issued,
            ids,
            input,
        })
    }
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub directory: Settings,
    #[serde(default)]
    pub file_node: Option<String>,
    #[serde(default)]
    pub file_server_name: Option<String>,
    #[serde(default)]
    pub files: Vec<Endpoint>,
    #[serde(default)]
    pub independent_completion: bool,
    #[serde(default)]
    pub remote_grants: bool,
    #[serde(default)]
    pub remote_read_sources: Vec<u32>,
    pub direct_source: Option<u32>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    pub node: String,
    pub server_name: String,
    pub upload_url: String,
    #[serde(default)]
    pub storage_source_id: Option<u32>,
}

use std::sync::atomic::{AtomicUsize, Ordering};
struct Owner {
    node: String,
    name: String,
    upload_url: Option<String>,
    storage_source_id: Option<u32>,
    connection: Mutex<Option<(Target, Arc<TransportClient>)>>,
    inflight: AtomicUsize,
}
impl Owner {
    fn new(node: String, name: String, upload_url: Option<String>) -> Result<Self> {
        ensure!(
            !node.is_empty() && !name.is_empty(),
            "missing File identity"
        );
        Ok(Self {
            node,
            name,
            upload_url,
            storage_source_id: None,
            connection: Mutex::new(None),
            inflight: AtomicUsize::new(0),
        })
    }
}
struct Admission<'a>(&'a Owner);
impl Drop for Admission<'_> {
    fn drop(&mut self) {
        self.0.inflight.fetch_sub(1, Ordering::Relaxed);
    }
}

fn owners(
    single: Option<String>,
    name: Option<String>,
    files: Vec<Endpoint>,
) -> Result<Vec<Owner>> {
    if files.is_empty() {
        return Ok(vec![Owner::new(
            single.context("missing File node")?,
            name.context("missing File server name")?,
            None,
        )?]);
    }
    ensure!(
        single.is_none() && name.is_none() && files.len() <= 64,
        "invalid File owner pool"
    );
    let mut nodes = std::collections::HashSet::new();
    let mut urls = std::collections::HashSet::new();
    files
        .into_iter()
        .map(|entry| {
            let parsed = url::Url::parse(entry.upload_url.trim_end_matches('/'))?;
            ensure!(
                parsed.scheme() == "https"
                    && parsed.host_str().is_some()
                    && parsed.username().is_empty()
                    && parsed.password().is_none()
                    && parsed.query().is_none()
                    && parsed.fragment().is_none()
                    && parsed.path().ends_with("/files"),
                "expected HTTPS files base URL"
            );
            let url = parsed.to_string();
            ensure!(
                nodes.insert(entry.node.clone()) && urls.insert(url.clone()),
                "duplicate File node or public endpoint"
            );
            let mut owner = Owner::new(entry.node, entry.server_name, Some(url))?;
            owner.storage_source_id = entry.storage_source_id;
            Ok(owner)
        })
        .collect()
}
pub struct Opened {
    target: Target,
    pub token: String,
    pub expiry: i64,
    pub node: String,
    pub upload_url: Option<String>,
    pub source: Option<u32>,
}
pub struct Opener {
    issuer: Option<crate::directory_agent::PublicationClient>,
    pub completion_cluster: Option<String>,
    reads: Vec<u32>,
    direct: Option<(u32, [u8; 32])>,
    agent: Agent,
    owners: Vec<Owner>,
    next: AtomicUsize,
    ca: String,
    cert: String,
    key: String,
}
impl Opener {
    pub fn direct_source(&self) -> Option<u32> {
        self.direct.map(|(id, _)| id)
    }
    pub fn start(cfg: Config, scope: Option<[u8; 32]>) -> Result<Self> {
        ensure!(cfg.direct_source.is_some() == scope.is_some(), "missing direct upload scope");
        if let Some(id) = cfg.direct_source {
            ensure!(cfg.remote_grants && cfg.remote_read_sources.contains(&id)
                && cfg.files.iter().all(|f| f.storage_source_id != Some(id)),
                "S3 requires remote grants and a distinct read source");
        }
        ensure!(
            !cfg.independent_completion || !cfg.files.is_empty(),
            "independent completion requires File URLs"
        );
        ensure!(
            cfg.files
                .iter()
                .all(|f| f.storage_source_id.is_some() == cfg.independent_completion),
            "missing or unexpected owner source"
        );
        ensure!(
            !cfg.remote_grants || cfg.independent_completion,
            "remote grants require private volumes"
        );
        let c = cfg.directory;
        let issuer = cfg
            .remote_grants
            .then(|| crate::directory_agent::PublicationClient::new(&c))
            .transpose()?;
        Ok(Self {
            issuer,
            completion_cluster: cfg.independent_completion.then(|| c.cluster.clone()),
            reads: cfg.remote_read_sources,
            direct: cfg.direct_source.zip(scope),
            owners: owners(cfg.file_node, cfg.file_server_name, cfg.files)?,
            next: AtomicUsize::new(0),
            ca: std::fs::read_to_string(&c.ca)?,
            cert: std::fs::read_to_string(&c.certificate)?,
            key: private_key(&c.key)?,
            agent: if cfg.remote_grants {
                Agent::start_issuer(c)?
            } else {
                Agent::start(c, Role::Logic, None)?
            },
        })
    }
    pub fn remote_grants(&self) -> bool {
        self.issuer.is_some()
    }
    pub async fn download_access(
        &self,
        user: u64,
        file: u64,
        trace: Uuid,
    ) -> Result<crate::file_access::Access> {
        let q = crate::directory_link::download::Lookup { user, file };
        self.issuer.as_ref().context("remote issuance disabled")?
            .download_access(&self.agent.view(), q, trace).await
    }
    pub async fn claim_file(
        &self,
        q: &crate::directory_link::claim::Claim,
        trace: Uuid,
    ) -> Result<Option<crate::file_upload::FileMetadata>> {
        self.issuer
            .as_ref()
            .context("remote issuance disabled")?
            .claim_file(&self.agent.view(), q, trace)
            .await
    }
    pub async fn issue_file(
        &self,
        request: crate::directory_link::issuance::Request<'_>,
        trace: Uuid,
    ) -> Result<i64> {
        self.issuer
            .as_ref()
            .context("remote issuance disabled")?
            .issue_file(&self.agent.view(), request, trace)
            .await
    }
    async fn grant(
        &self,
        opened: &Opened,
        callback: [u8; 32],
        reservation: &crate::directory_link::publish::Reservation,
        trace: Uuid,
    ) -> Result<()> {
        ensure!(
            self.agent.view().permits(&opened.target),
            "File owner expired"
        );
        self.issue_file(
            crate::directory_link::issuance::Request::Grant {
                callback,
                node: &opened.node,
                generation: opened.target.generation,
                expiry: opened.expiry,
                reservation,
            },
            trace,
        )
        .await?;
        ensure!(
            self.agent.view().permits(&opened.target),
            "File owner changed"
        );
        Ok(())
    }
    fn candidates(&self) -> Vec<(&Owner, Target)> {
        let mut live: std::collections::HashMap<_, _> = self
            .agent
            .view()
            .targets_requiring(if self.completion_cluster.is_some() {
                crate::directory_agent::FILE_PRIVATE_OWNER
            } else {
                1
            })
            .into_iter()
            .filter(|t| t.address.ip().is_loopback())
            .map(|t| (t.node.clone(), t))
            .collect();
        self.owners
            .iter()
            .filter_map(|owner| live.remove(&owner.node).map(|target| (owner, target)))
            .collect()
    }
    pub fn available(&self) -> bool {
        !self.candidates().is_empty()
    }
    pub fn eligible_count(&self) -> usize {
        self.candidates().len()
    }
    async fn connection(&self, owner: &Owner, target: &Target) -> Result<Arc<TransportClient>> {
        let mut slot = owner.connection.lock().await;
        if let Some((current, c)) = slot.as_ref() {
            if current == target && c.is_connected().await {
                return Ok(c.clone());
            }
        }
        if let Some((_, old)) = slot.take() {
            let _ = old.shutdown().await;
        }
        let tcp = TcpClientConfig::new(&target.address.to_string())?
            .ca_cert_pem(&self.ca)
            .server_name(&owner.name)
            .client_identity_pem(&self.cert, &self.key)
            .connect_timeout(TIMEOUT);
        let mut c = TransportClientBuilder::new().protocol(tcp).build().await?;
        crate::directory_link::connect_rpc(&mut c).await?;
        let c = Arc::new(c);
        *slot = Some((target.clone(), c.clone()));
        Ok(c)
    }
    pub fn remote_read(&self, source: u32) -> bool {
        self.reads.contains(&source)
    }

    /// Signing is read-only. Try another live owner within the same deadline.
    pub async fn sign_read(
        &self,
        source: u32,
        scope: [u8; 32],
        key: &str,
        trace: Uuid,
        node_base: Option<&str>,
    ) -> Result<(String, i64)> {
        use crate::file_read::{parse_reply, Read, HEADER as READ};
        ensure!(self.remote_read(source), "remote signing disabled");
        let end = tokio::time::Instant::now() + TIMEOUT;
        let mut candidates = if node_base.is_some() {
            ensure!(self.owners.iter().any(|o| o.storage_source_id == Some(source)), "unknown File signer");
            self.agent.view().await_discovery(end, || {
                let mut matches = self.candidates();
                matches.retain(|(owner, _)| owner.storage_source_id == Some(source));
                (!matches.is_empty()).then_some(matches)
            }).await?
        } else {
            self.candidates()
        };
        let n = candidates.len();
        ensure!(n > 0, "no File signer");
        candidates.rotate_left(self.next.fetch_add(1, Ordering::Relaxed) % n);
        candidates.sort_by_cached_key(|(o, _)| o.inflight.load(Ordering::Relaxed));
        let issued = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        for (index, (owner, target)) in candidates.into_iter().enumerate() {
            let now = tokio::time::Instant::now();
            if now >= end {
                break;
            }
            let until = if index + 1 < n {
                now + (end - now) / 2
            } else {
                end
            };
            let wire = Read {
                epoch: target.epoch,
                generation: target.generation,
                node: target.node.clone(),
                issued,
                source,
                scope,
                key: key.to_owned(),
            }
            .encode()?;
            let expected = trace_header::encode(READ, trace)?;
            let opts = RequestOptions::new()
                .metadata(expected.clone())
                .timeout(until - now);
            owner.inflight.fetch_add(1, Ordering::Relaxed);
            let _permit = Admission(owner);
            let attempt = async {
                let c = self.connection(owner, &target).await?;
                ensure!(self.agent.view().permits(&target), "stale File");
                let packet = c.request_packet_with_options(wire, opts).await?;
                let reply = trace_header::checked_payload(packet, &expected)?;
                ensure!(self.agent.view().permits(&target), "expired File");
                let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
                match node_base {
                    Some(base) => crate::file_read::parse_node_reply(&reply, now, base, key),
                    None => parse_reply(&reply, now),
                }
            };
            if let Ok(Ok(signed)) = tokio::time::timeout_at(until, attempt).await {
                return Ok(signed);
            }
        }
        anyhow::bail!("no File signed the requested object")
    }

    /// With remote grants a token never escapes between File Open and the
    /// matching durable Logic reservation. A failed grant cannot reselect File.
    pub async fn create(&self, ids: SessionIds, input: NewSession, trace: Uuid) -> Result<Opened> {
        if !self.remote_grants() {
            return self.open_on_file(ids, input, trace).await;
        }
        use sha2::{Digest, Sha256};
        let mut upload = [0; 16];
        hex::decode_to_slice(&ids.upload_id, &mut upload)?;
        let opened = self.open_on_file(ids, input.clone(), trace).await?;
        let reservation = crate::directory_link::publish::Reservation {
            upload,
            source: opened.source.context("missing private File source")?,
            input,
        };
        let callback = Sha256::digest(opened.token.as_bytes()).into();
        self.grant(&opened, callback, &reservation, trace).await?;
        Ok(opened)
    }

    async fn open_on_file(&self, ids: SessionIds, input: NewSession, trace: Uuid) -> Result<Opened> {
        ensure!((input.transport == S3) == self.direct.is_some(), "upload mode mismatch");
        // Only connection failures BEFORE sending can select another owner.
        let mut candidates = self.candidates();
        let n = candidates.len();
        ensure!(n > 0, "no eligible File owner");
        candidates.rotate_left(self.next.fetch_add(1, Ordering::Relaxed) % n);
        // Concurrent requests change counters while sorting. Snapshot each
        // key once to keep comparison transitive and ties in rotation order.
        candidates.sort_by_cached_key(|(owner, _)| owner.inflight.load(Ordering::Relaxed));
        let mut selected = None;
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        for (index, (owner, target)) in candidates.into_iter().enumerate() {
            // Leave time for another owner if a TLS handshake stalls.
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let until = if index + 1 < n {
                now + (deadline - now) / 2
            } else {
                deadline
            };
            if !self.agent.view().permits(&target) {
                continue;
            }
            owner.inflight.fetch_add(1, Ordering::Relaxed);
            let admission = Admission(owner);
            if let Ok(Ok(c)) = tokio::time::timeout_at(until, self.connection(owner, &target)).await
            {
                if self.agent.view().permits(&target) {
                    selected = Some((admission, target, c));
                    break;
                }
            }
        }
        let (admission, target, mut c) = selected.context("no reachable File owner")?;
        let owner = admission.0;
        let token = format!("{}.{}", ids.upload_id, ids.secret);
        let id = hex::decode(&ids.upload_id)?;
        let wire = Open {
            epoch: target.epoch,
            generation: target.generation,
            node: target.node.clone(),
            issued: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            ids,
            input,
        }
        .encode()?;
        let selected_source = self.direct_source().or(owner.storage_source_id);
        let (selector, wire) = if let Some((source, scope)) = self.direct {
            ensure!(wire.len() + 36 <= LIMIT, "oversized S3 Open");
            let mut buf = BytesMut::with_capacity(36 + wire.len());
            buf.put_u32(source);
            buf.put_slice(&scope);
            buf.extend_from_slice(&wire);
            (S3_HEADER, buf.freeze())
        } else if let Some(source) = owner.storage_source_id {
            ensure!(wire.len() + 4 <= LIMIT, "oversized private upload command");
            let mut buf = BytesMut::with_capacity(4 + wire.len());
            buf.put_u32(source);
            buf.extend_from_slice(&wire);
            (PRIVATE_HEADER, buf.freeze())
        } else {
            (HEADER, wire)
        };
        for attempt in 0..2 {
            if attempt == 1 {
                c = tokio::time::timeout(TIMEOUT, self.connection(owner, &target)).await??;
            }
            ensure!(self.agent.view().permits(&target), "File owner expired");
            let expected = trace_header::encode(selector, trace)?;
            let opts = RequestOptions::new()
                .metadata(expected.clone())
                .timeout(TIMEOUT);
            if let Ok(Ok(reply)) =
                tokio::time::timeout(TIMEOUT, c.request_packet_with_options(wire.clone(), opts)).await
            {
                let reply = trace_header::checked_payload(reply, &expected)?;
                ensure!(
                    reply.len() == 24 && reply[..16] == id && self.agent.view().permits(&target),
                    "File refused upload"
                );
                let expires = i64::from_be_bytes(reply[16..].try_into()?);
                ensure!(expires > 0, "invalid upload expiry");
                return Ok(Opened {
                    target,
                    token,
                    expiry: expires,
                    node: owner.node.clone(),
                    upload_url: owner.upload_url.clone(),
                    source: selected_source,
                });
            }
            let mut slot = owner.connection.lock().await;
            if slot.as_ref().is_some_and(|(_, old)| Arc::ptr_eq(old, &c)) {
                slot.take();
                drop(slot);
                let _ = tokio::time::timeout(TIMEOUT, c.shutdown()).await;
            }
        }
        anyhow::bail!("File open outcome unknown")
    }
}

#[cfg(test)]
mod placement_tests {
    use super::*;
    fn endpoint(node: &str, url: &str) -> Endpoint {
        Endpoint {
            node: node.into(),
            server_name: "control.internal".into(),
            upload_url: url.into(),
            storage_source_id: None,
        }
    }
    #[test]
    fn public_endpoints_are_unambiguous_and_never_contain_credentials() {
        let url = "https://one.test/api/app/files";
        for bad in [
            "http://one.test/files",
            "https://user:pass@one.test/files",
            "https://one.test/files?secret=x",
            "https://one.test/files#extra",
            "https://one.test/other",
        ] {
            assert!(owners(None, None, vec![endpoint("one", bad)]).is_err());
        }
        for other in [
            endpoint("one", "https://two.test/files"),
            endpoint("two", "https://ONE.test:443/api/app/files/"),
        ] {
            assert!(owners(None, None, vec![endpoint("one", url), other]).is_err());
        }
        assert!(owners(
            Some("old".into()),
            Some("localhost".into()),
            vec![endpoint("new", url)]
        )
        .is_err());
        assert!(owners(None, None, vec![]).is_err());
        assert_eq!(
            owners(Some("old".into()), Some("localhost".into()), vec![]).unwrap()[0].upload_url,
            None
        );
    }
}
