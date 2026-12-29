//! Local proxy uploads. A session token is bound to a manifest on this volume.
//! No issuance, publication, or application database access lives here.
use crate::{
    chunked_upload::{ChunkError, ChunkedSession, PartOutcome, Range, TRANSPORT_PROXY_OFFSET_V1},
    UploadError,
};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};

#[derive(Debug)]
pub enum Failure {
    Coded(u32, u16, String),
    Storage(UploadError),
}
impl From<UploadError> for Failure {
    fn from(e: UploadError) -> Self {
        Self::Storage(e)
    }
}
fn coded(code: u32, status: u16, message: impl Into<String>) -> Failure {
    Failure::Coded(code, status, message.into())
}

/// `GET /files/status` 的响应：已收与缺失**都回**——`missing` 是客户端直接可用的工作
/// 清单，让它自己求补集就是把区间运算实现两遍。
#[derive(Debug, Serialize)]
pub struct ChunkedStatusResponse {
    pub received: Vec<Range>,
    pub missing: Vec<Range>,
    pub received_bytes: u64,
    pub total_size: u64,
    /// 已经完成（墓碑在）：客户端直接调 complete 拿 `file_id`。
    pub completed: bool,
}

/// `PUT /files/chunk` 的响应。
#[derive(Debug, Serialize)]
pub struct ChunkResponse {
    /// `written` / `already_present`。
    pub outcome: &'static str,
    pub received_bytes: u64,
    pub total_size: u64,
    /// 全部收齐 → 客户端该调 complete 了。
    pub complete: bool,
}

#[derive(Debug, Deserialize)]
pub struct ChunkQuery {
    pub offset: u64,
}

/// 客户端声明的分片摘要，必须带（坏的那一片当场定位并单独重传）。
fn declared_chunk_digest(headers: &HeaderMap) -> Result<String, Failure> {
    headers
        .get("X-Chunk-SHA256")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| v.len() == 64 && v.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or_else(|| {
            coded(
                20611,
                400,
                "缺少或非法的 X-Chunk-SHA256（必须是 64 位十六进制）",
            )
        })
}

pub async fn put(
    session: &ChunkedSession,
    headers: &HeaderMap,
    offset: u64,
    body: bytes::Bytes,
) -> Result<ChunkResponse, Failure> {
    // 🔴 端点与 transport 强绑定（RESUMABLE §8.3）：S3 会话的分片字节只能经
    // part-url 直连 S3，绝不落本地 part——串用即终局 20616。
    if session.manifest().transport != TRANSPORT_PROXY_OFFSET_V1 {
        return Err(coded(
            20616,
            409,
            "该会话是 s3_multipart_v1：分片字节只能经 /files/part-url 直传 S3",
        ));
    }
    let declared = declared_chunk_digest(headers)?;
    let lock = session
        .lock(std::time::Duration::from_secs(2))
        .await?
        .ok_or_else(|| coded(20612, 409, "该上传正被另一个请求占用，请稍后重试"))?;

    // Cancellation of the HTTP future must not release the lock while a
    // blocking write is still running. Keep the whole transaction in one job.
    let session = session.clone();
    tokio::task::spawn_blocking(move || {
        let _lock = lock;
        if chrono::Utc::now().timestamp() > session.manifest().expires_at {
            return Err(coded(
                20613,
                410,
                "该上传的会话已不存在或已过期，请重新申请 token 从头上传",
            ));
        }
        // 已完成的会话不再收字节：迟到的分片对结果没有意义。
        ensure_mutable(&session)?;

        let outcome = match session.write_part(offset, &body, &declared) {
            Ok(PartOutcome::Written) => "written",
            Ok(PartOutcome::AlreadyPresent) => "already_present",
            Err(ChunkError::OutOfRange(m)) | Err(ChunkError::NotAligned(m)) => {
                return Err(coded(20617, 400, m))
            }
            Err(ChunkError::Digest) => {
                return Err(coded(
                    20611,
                    422,
                    "分片内容与 X-Chunk-SHA256 不符，请重传这一片",
                ))
            }
            Err(ChunkError::Overlap(m)) => return Err(coded(20610, 409, m)),
            Err(ChunkError::Io(e)) => return Err(e.into()),
        };
        let (_, missing, received_bytes) = session.status()?;
        Ok(ChunkResponse {
            outcome,
            received_bytes,
            total_size: session.manifest().total_size,
            complete: missing.is_empty(),
        })
    })
    .await
    .map_err(|_| UploadError::Internal("分片写入任务失败".into()))?
}

fn ensure_mutable(session: &ChunkedSession) -> Result<(), Failure> {
    if session.completed_file_id()?.is_some() {
        return Err(coded(20614, 409, "该上传已完成"));
    }
    if session.publication_started()? {
        return Err(coded(20612, 409, "发布结果待确认，请重试 complete"));
    }
    Ok(())
}

/// No database access here. An older publisher may have committed without a marker.
pub async fn abort(session: ChunkedSession) -> Result<(), Failure> {
    if session.manifest().transport != TRANSPORT_PROXY_OFFSET_V1 {
        return Err(coded(20616, 409, "该会话不支持本地中止"));
    }
    if session.manifest().publication_guard != Some(1) {
        return Err(coded(3, 503, "旧版会话请通过原服务中止"));
    }
    tokio::task::spawn_blocking(move || {
        let _lock = session.try_lock()?.ok_or_else(|| coded(20612, 409, "上传正在使用中"))?;
        ensure_mutable(&session)?;
        session.discard_durably()?;
        Ok(())
    })
    .await
    .map_err(|_| UploadError::Internal("中止上传任务失败".into()))?
}

pub async fn status(session: &ChunkedSession) -> Result<ChunkedStatusResponse, Failure> {
    if session.manifest().transport != TRANSPORT_PROXY_OFFSET_V1 {
        return Err(coded(20616, 409, "该会话不支持本地分片查询"));
    }
    let completed = session.completed_file_id_async().await?.is_some();
    let (received, missing, received_bytes) = session.status_async().await?;
    Ok(ChunkedStatusResponse {
        received,
        missing,
        received_bytes,
        total_size: session.manifest().total_size,
        completed,
    })
}
