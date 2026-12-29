//! Frozen proxy session contract between Logic and File.
/// 建会话时的输入：除 secret / id / 时间之外的全部冻结事实。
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
fn field(b: &mut BytesMut, v: &str) -> Result<()> {
    ensure!(v.len() <= 2048, "oversized upload field");
    b.put_u16(v.len() as u16);
    b.extend_from_slice(v.as_bytes());
    Ok(())
}
fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    ensure!(b.len() >= n, "short upload command");
    let (v, tail) = b.split_at(n);
    *b = tail;
    Ok(v)
}
fn text(b: &mut &[u8]) -> Result<String> {
    let n = u16::from_be_bytes(take(b, 2)?.try_into()?) as usize;
    ensure!(n <= 2048, "oversized upload field");
    Ok(std::str::from_utf8(take(b, n)?)?.to_owned())
}
impl Open {
    pub fn encode(&self) -> Result<Bytes> {
        let i = &self.input;
        ensure!(
            i.transport == "proxy_offset_v1" && i.s3.is_none(),
            "not a proxy upload"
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
            transport: "proxy_offset_v1".into(),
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
    pub file_node: String,
    pub file_server_name: String,
}
pub struct Opener {
    agent: Agent,
    node: String,
    name: String,
    ca: String,
    cert: String,
    key: String,
    connection: Mutex<Option<(Target, Arc<TransportClient>)>>,
}
impl Opener {
    pub fn start(cfg: Config) -> Result<Self> {
        ensure!(
            !cfg.file_node.is_empty() && !cfg.file_server_name.is_empty(),
            "missing File identity"
        );
        let c = cfg.directory;
        Ok(Self {
            node: cfg.file_node,
            name: cfg.file_server_name,
            ca: std::fs::read_to_string(&c.ca)?,
            cert: std::fs::read_to_string(&c.certificate)?,
            key: private_key(&c.key)?,
            agent: Agent::start(c, Role::Logic, None)?,
            connection: Mutex::new(None),
        })
    }
    fn target(&self) -> Option<Target> {
        self.agent
            .view()
            .targets()
            .into_iter()
            .find(|t| t.node == self.node && t.address.ip().is_loopback())
    }
    pub fn available(&self) -> bool {
        self.target().is_some()
    }
    async fn connection(&self, target: &Target) -> Result<Arc<TransportClient>> {
        let mut slot = self.connection.lock().await;
        if let Some((current, c)) = slot.as_ref() {
            if current == target {
                return Ok(c.clone());
            }
        }
        if let Some((_, old)) = slot.take() {
            let _ = old.shutdown().await;
        }
        let tcp = TcpClientConfig::new(&target.address.to_string())?
            .ca_cert_pem(&self.ca)
            .server_name(&self.name)
            .client_identity_pem(&self.cert, &self.key)
            .connect_timeout(TIMEOUT);
        let mut c = TransportClientBuilder::new().protocol(tcp).build().await?;
        c.connect().await?;
        let c = Arc::new(c);
        *slot = Some((target.clone(), c.clone()));
        Ok(c)
    }
    pub async fn create(
        &self,
        ids: SessionIds,
        input: NewSession,
        trace: Uuid,
    ) -> Result<(String, i64)> {
        let target = self.target().context("no eligible File owner")?;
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
        for _ in 0..2 {
            let c = tokio::time::timeout(TIMEOUT, self.connection(&target)).await??;
            ensure!(self.agent.view().permits(&target), "File owner expired");
            let opts = RequestOptions::new()
                .ext_header(trace_header::encode(HEADER, trace)?)
                .timeout(TIMEOUT);
            if let Ok(Ok(reply)) =
                tokio::time::timeout(TIMEOUT, c.request_with_options(wire.clone(), opts)).await
            {
                ensure!(
                    reply.len() == 24 && reply[..16] == id && self.agent.view().permits(&target),
                    "File refused upload"
                );
                let expires = i64::from_be_bytes(reply[16..].try_into()?);
                ensure!(expires > 0, "invalid upload expiry");
                return Ok((token, expires));
            }
            let mut slot = self.connection.lock().await;
            if slot.as_ref().is_some_and(|(_, old)| Arc::ptr_eq(old, &c)) {
                slot.take();
                drop(slot);
                let _ = tokio::time::timeout(TIMEOUT, c.shutdown()).await;
            }
        }
        anyhow::bail!("File open outcome unknown")
    }
}
