//! S3 multipart control shared by embedded and independent File adapters.
use crate::{
    chunked_upload::{ChunkedSession, Manifest, Range, SessionLock, TRANSPORT_S3_MULTIPART_V1},
    final_object_probe::FinalObjectProbe,
    numbered_parts::{
        check_part_geometry, NumberedPartBackend, NumberedPartError, UploadReference,
    },
    proxy::{ChunkedStatusResponse, Failure},
    UploadError,
};
use privchat_protocol::ErrorCode as E;
use serde::{Deserialize, Serialize};
use std::time::Duration;

fn coded(code: E, status: u16, message: impl Into<String>) -> Failure {
    Failure::Coded(code.code(), status, message.into())
}
fn internal(msg: String) -> Failure {
    UploadError::Internal(msg).into()
}

pub struct Locked {
    session: ChunkedSession,
    guard: SessionLock,
}
impl Locked {
    pub async fn acquire(mut session: ChunkedSession, wait: Duration) -> Result<Self, Failure> {
        if session.manifest().transport != TRANSPORT_S3_MULTIPART_V1 {
            return Err(coded(E::UploadModeConflict, 409, "该会话不是 S3 直传"));
        }
        let guard = session
            .lock(wait)
            .await?
            .ok_or_else(|| coded(E::UploadSessionBusy, 409, "上传正忙，请重试"))?;
        tokio::task::spawn_blocking(move || {
            if !session.refresh_locked()? {
                return Err(coded(E::UploadSessionGone, 410, "上传会话已失效"));
            }
            Ok(Self { session, guard })
        })
        .await
        .map_err(|_| internal("读取上传清单失败".into()))?
    }
    pub fn session(&self) -> &ChunkedSession {
        &self.session
    }
    async fn finish(
        self,
        work: impl FnOnce(&mut ChunkedSession) -> crate::Result<()> + Send + 'static,
    ) -> Result<(), Failure> {
        tokio::task::spawn_blocking(move || {
            let Self {
                mut session,
                guard: _guard,
            } = self;
            work(&mut session)
        })
        .await
        .map_err(|_| internal("写入上传清单失败".into()))??;
        Ok(())
    }
}
/// manifest 平铺字段 → MPU 引用。🔴 五个字段作为整体原子使用（§8.7），
/// 缺一即会话半建，按内部错误处理。part-url 与三个分流共用这一处提取。
pub fn s3_reference_of(manifest: &Manifest) -> Result<(u64, u32, UploadReference), UploadError> {
    match (
        manifest.part_size,
        manifest.total_parts,
        manifest.bucket.as_deref(),
        manifest.final_key.as_deref(),
        manifest.provider_upload_id.as_deref(),
    ) {
        (Some(part_size), Some(total_parts), Some(bucket), Some(final_key), Some(pid)) => Ok((
            part_size,
            total_parts,
            UploadReference {
                bucket: bucket.to_string(),
                final_key: final_key.to_string(),
                provider_upload_id: pid.to_string(),
            },
        )),
        _ => Err(UploadError::Internal(
            "S3 会话缺少 part_size/total_parts/bucket/final_key/provider_upload_id".to_string(),
        )),
    }
}

/// `ListParts` → received 区间（§8.3）：🔴 换算前逐片校验——几何异常
/// （part_number 越界 / 长度不符）的片一律视为缺失（不进 received，留给
/// 客户端重传），不得产出语义不明的区间。🔴 第二十九轮：换算依据只有几何证据，
/// 不依赖逐片 checksum 回读（COS 的 ListParts 不回逐片摘要）。
pub fn ranges_from_parts(
    parts: &[crate::numbered_parts::ListedPart],
    part_size: u64,
    total_parts: u32,
    total_size: u64,
) -> Vec<Range> {
    let mut ranges: Vec<Range> = parts
        .iter()
        .filter(|p| {
            check_part_geometry(p.part_number, p.size, total_parts, part_size, total_size).is_ok()
        })
        .map(|p| Range {
            offset: (p.part_number as u64 - 1) * part_size,
            length: p.size,
        })
        .collect();
    ranges.sort_by_key(|r| r.offset);
    // 相邻合并（与 ChunkedSession::status 同口径）；重复片号按最后写入者覆盖，
    // 这里只保留并集端点，防御性处理。
    let mut merged: Vec<Range> = Vec::new();
    for r in ranges {
        match merged.last_mut() {
            Some(last) if last.offset + last.length >= r.offset => {
                let end = (last.offset + last.length).max(r.offset + r.length);
                last.length = end - last.offset;
            }
            _ => merged.push(r),
        }
    }
    merged
}

/// received 的补集 = missing（与 `ChunkedSession::status` 同口径）。
pub fn missing_complement(received: &[Range], total_size: u64) -> Vec<Range> {
    let mut missing = Vec::new();
    let mut cursor = 0u64;
    for r in received {
        if r.offset > cursor {
            missing.push(Range {
                offset: cursor,
                length: r.offset - cursor,
            });
        }
        cursor = cursor.max(r.offset + r.length);
    }
    if cursor < total_size {
        missing.push(Range {
            offset: cursor,
            length: total_size - cursor,
        });
    }
    missing
}

/// `POST /api/app/files/part-url` 请求体（RESUMABLE §8.3）：批量 ≤ 100。
#[derive(Debug, Deserialize)]
pub struct PartUrlRequest {
    parts: Vec<PartUrlItem>,
}

#[derive(Debug, Deserialize)]
struct PartUrlItem {
    part_number: u32,
    content_length: u64,
    /// 64 位 hex，与 `X-Chunk-SHA256` 同口径；服务端转 RFC 4648 Base64 签进 URL。
    checksum_sha256_hex: String,
}

/// 🔴 通用响应结构：客户端不硬编码头名，PUT 时原样发送 `required_headers`。
#[derive(Debug, Serialize)]
pub struct PartUrlResponse {
    parts: Vec<SignedPart>,
}

#[derive(Debug, Serialize)]
struct SignedPart {
    part_number: u32,
    url: String,
    required_headers: std::collections::BTreeMap<String, String>,
}

/// `POST /api/app/files/part-url` —— 仅 S3 会话可调：批量预签名 UploadPart URL。
///
/// 🔴 端点与 transport 强绑定（RESUMABLE §8.3）：proxy 会话调它回 `UploadModeConflict`
/// （20616，终局失败）；S3 会话绝不落本地 part 文件。checksum 编码冻结：hex →
/// RFC 4648 标准 Base64（保留 padding，禁 base64url）→ 签入 `x-amz-checksum-sha256`。
pub async fn part_urls(
    session: ChunkedSession,
    backend: Option<&dyn NumberedPartBackend>,
    body: PartUrlRequest,
) -> Result<PartUrlResponse, Failure> {
    let locked = Locked::acquire(session, Duration::from_secs(2)).await?;
    part_urls_locked(locked, backend, body).await
}

pub async fn part_urls_locked(
    locked: Locked,
    backend: Option<&dyn NumberedPartBackend>,
    body: PartUrlRequest,
) -> Result<PartUrlResponse, Failure> {
    use crate::numbered_parts::{checksum_b64_from_hex, MAX_PARTS_PER_REQUEST, PART_URL_TTL_SECS};
    let session = locked.session();
    // 🔴 完成墓碑必须在**拿到锁之后**查：锁前查、锁后签的话，complete 可以在两者
    // 之间完成，这里就会给已关闭的 MPU 签出无效 URL（第十二轮评审 P1）。
    if session.completed_file_id_async().await?.is_some() {
        return Err(coded(E::UploadSessionCompleted, 409, "该上传已完成"));
    }

    let manifest = session.manifest();
    // spec 冻结的 manifest 平铺字段：与分片参数作为整体原子使用（提取逻辑与
    // status/complete/abort 分流共用一处）。
    let (part_size, total_parts, reference) = s3_reference_of(manifest)?;

    if body.parts.is_empty() || body.parts.len() > MAX_PARTS_PER_REQUEST {
        return Err(coded(
            E::InvalidParams,
            400,
            format!("parts 必须非空且单次最多 {MAX_PARTS_PER_REQUEST} 片"),
        ));
    }

    let backend = backend
        .ok_or_else(|| internal("直传后端未配置（direct_upload 门禁未接入）".to_string()))?;

    let mut out = Vec::with_capacity(body.parts.len());
    // 第二十九轮：签发成功的逐片声明摘要，统一在签发后写入 manifest。
    let mut decls: Vec<(u32, String)> = Vec::with_capacity(body.parts.len());
    for item in body.parts {
        // 几何校验同 chunk 端点口径：part_number ∈ [1, total_parts]、非末片 = part_size、
        // 末片 = 余数。
        check_part_geometry(
            item.part_number,
            item.content_length,
            total_parts,
            part_size,
            manifest.total_size,
        )
        .map_err(|m| coded(E::UploadChunkNotAligned, 400, m))?;
        let checksum_b64 = checksum_b64_from_hex(&item.checksum_sha256_hex)
            .map_err(|m| coded(E::InvalidParams, 400, m))?;
        let url = backend
            .sign_part_url(
                &reference,
                item.part_number,
                item.content_length,
                &checksum_b64,
                PART_URL_TTL_SECS,
            )
            .await
            .map_err(|e| match e {
                // MPU 已关闭：会话无法继续，客户端重新申请 token 从零传。
                // NoSuchUpload 不是归属证明，这里不做任何删除（RESUMABLE §2.2）。
                NumberedPartError::NoSuchUpload => coded(
                    E::UploadSessionGone,
                    410,
                    "分片上传已被关闭，请重新申请 token 从头上传",
                ),
                // 签发阶段不该出现的两种 complete 语义错误：不当成可重试。
                NumberedPartError::Conflict | NumberedPartError::PreconditionFailed => {
                    internal(format!("预签名分片遇到意外错误: {e:?}"))
                }
                NumberedPartError::Backend(m) => internal(format!("预签名分片失败: {m}")),
            })?;
        // 第二十九轮：声明摘要记入 manifest（Complete 组装来源，§8.5 第 4 步）；
        // 支持逐片校验的后端仍由签名头在传输时强制，不支持的（COS）靠整文件回读兜底。
        decls.push((item.part_number, checksum_b64.clone()));
        let mut required_headers = std::collections::BTreeMap::new();
        required_headers.insert("x-amz-checksum-sha256".to_string(), checksum_b64);
        out.push(SignedPart {
            part_number: item.part_number,
            url,
            required_headers,
        });
    }
    // 🔴 写失败必须报错：Complete 体依赖这些声明组装，丢下来 complete 永远过不去；
    // 此刻客户端还没拿到 URL、未传任何字节，重试无损。
    locked
        .finish(move |s| s.record_part_digests(&decls))
        .await?;
    Ok(PartUrlResponse { parts: out })
}
pub async fn status(
    session: ChunkedSession,
    backend: Option<&dyn NumberedPartBackend>,
    probe: Option<&dyn FinalObjectProbe>,
) -> Result<ChunkedStatusResponse, Failure> {
    let locked = Locked::acquire(session, Duration::from_secs(2)).await?;
    status_locked(&locked, backend, probe).await
}

pub async fn status_locked(
    locked: &Locked,
    backend: Option<&dyn NumberedPartBackend>,
    probe: Option<&dyn FinalObjectProbe>,
) -> Result<ChunkedStatusResponse, Failure> {
    let session = locked.session();
    let total = session.manifest().total_size;

    if session.completed_file_id_async().await?.is_some() {
        return Ok(ChunkedStatusResponse {
            received: vec![Range {
                offset: 0,
                length: total,
            }],
            missing: vec![],
            received_bytes: total,
            total_size: total,
            completed: true,
        });
    }

    let (part_size, total_parts, reference) = s3_reference_of(session.manifest())?;
    let backend = backend.ok_or_else(|| internal("直传后端未配置".into()))?;

    match backend.list_parts(&reference).await {
        Ok(parts) => {
            let received = ranges_from_parts(&parts, part_size, total_parts, total);
            let missing = missing_complement(&received, total);
            let received_bytes: u64 = received.iter().map(|r| r.length).sum();
            Ok(ChunkedStatusResponse {
                received,
                missing,
                received_bytes,
                total_size: total,
                completed: false,
            })
        }
        Err(NumberedPartError::NoSuchUpload) => {
            // MPU 已关闭：🔴 status 只报告字节状态，不建行/不写墓碑/不做删除
            // （建行需要 complete 体里的 CEK/business_id/encryption_version）。
            let probe = probe.ok_or_else(|| internal("对象探测未配置".into()))?;
            match probe.head(&reference).await {
                Err(e) => Err(internal(format!("HEAD final key 失败: {e}"))),
                Ok(None) => Err(coded(
                    E::UploadSessionGone,
                    410,
                    "分片上传已被关闭，请重新申请 token 从头上传",
                )),
                Ok(Some(head)) => {
                    if head.privchat_upload_id.as_deref() != Some(session.upload_id()) {
                        tracing::error!(
                            "final key 上对象 metadata 不属于会话 {}，保留对象人工排查",
                            session.upload_id()
                        );
                        return Err(internal(
                            "final key 上存在不属于当前会话的对象，已保留，请人工排查".to_string(),
                        ));
                    }
                    if head.content_length == total {
                        // 字节已齐：照常 complete（带 CEK）走 §8.5 第 3 步真正恢复。
                        Ok(ChunkedStatusResponse {
                            received: vec![Range {
                                offset: 0,
                                length: total,
                            }],
                            missing: vec![],
                            received_bytes: total,
                            total_size: total,
                            completed: false,
                        })
                    } else {
                        // 🔴 长度不符不得把明显不完整的对象报告成完整。
                        tracing::warn!(
                            "final key 对象长度 {} 与声明 {total} 不符（会话 {}），回可重试错误",
                            head.content_length,
                            session.upload_id()
                        );
                        Err(internal(format!(
                            "final key 上对象长度 {} 与声明 {total} 不符，不能报告为完整，请重试",
                            head.content_length
                        )))
                    }
                }
            }
        }
        Err(e) => Err(internal(format!("ListParts 失败: {e:?}"))),
    }
}

/// `POST /files/abort` 的 S3 分支（§8.3）。🔴 顺序冻结：先 S3 abort +
/// ListParts 确认清空，**才删本地目录**；S3 调用失败会话保持可重试，绝不先
/// 置本地终态。
pub async fn abort_after_publication_check(
    locked: Locked,
    backend: &dyn NumberedPartBackend,
) -> Result<(), Failure> {
    let session = locked.session();
    let (_, _, reference) = s3_reference_of(session.manifest())?;
    // AbortMultipartUpload（NoSuchUpload 视为成功）。
    match backend.abort(&reference).await {
        Ok(()) | Err(NumberedPartError::NoSuchUpload) => {}
        Err(e) => {
            return Err(internal(format!(
                "中止分片上传失败，会话保留，请稍后重试: {e:?}"
            )))
        }
    }

    // 🔴 用 ListParts 确认清理：返回空或 NoSuchUpload 都算成功；仍有 part 则
    // 继续 abort（in-flight UploadPart 可能在 abort 后仍写入成功）。
    let mut confirmed = false;
    for attempt in 0..3u32 {
        if attempt > 0 {
            match backend.abort(&reference).await {
                Ok(()) | Err(NumberedPartError::NoSuchUpload) => {}
                Err(e) => {
                    return Err(internal(format!(
                        "重试中止分片上传失败，会话保留，请稍后重试: {e:?}"
                    )))
                }
            }
        }
        match backend.list_parts(&reference).await {
            Ok(parts) if parts.is_empty() => {
                confirmed = true;
                break;
            }
            Ok(_) => continue,
            Err(NumberedPartError::NoSuchUpload) => {
                confirmed = true;
                break;
            }
            Err(e) => {
                return Err(internal(format!(
                    "确认分片清理失败，会话保留，请稍后重试: {e:?}"
                )))
            }
        }
    }
    if !confirmed {
        return Err(internal(
            "分片上传多次中止后仍有残留 part，会话保留，请稍后重试".to_string(),
        ));
    }

    // 确认清空后才删本地目录。
    locked.finish(|s| s.discard()).await
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::chunked_upload::{NewSession, S3SessionSetup};

    fn session() -> (tempfile::TempDir, ChunkedSession) {
        let dir = tempfile::tempdir().unwrap();
        let (session, _, _) = ChunkedSession::create(
            dir.path(),
            NewSession {
                uploader_id: 7,
                reserved_file_id: 12,
                plaintext_sha256: "ab".repeat(32),
                plaintext_size: 1,
                total_size: 128,
                format_version: 1,
                encryption_key_id: 1,
                chunk_plain_size: 1024,
                file_type: "file".into(),
                business_type: "message".into(),
                filename: "a.bin".into(),
                mime_type: "application/octet-stream".into(),
                transport: TRANSPORT_S3_MULTIPART_V1.into(),
                s3: Some(S3SessionSetup {
                    part_size: 8 << 20,
                    total_parts: 1,
                    bucket: "bucket".into(),
                    final_key: "a".into(),
                    provider_upload_id: "mpu".into(),
                    storage_source_id: 1,
                }),
            },
        )
        .unwrap();
        (dir, session)
    }

    #[tokio::test]
    async fn cancellation_does_not_release_a_running_manifest_write() {
        let (_dir, session) = session();
        let locked = Locked::acquire(session.clone(), Duration::ZERO)
            .await
            .unwrap();
        let (started, entered) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let task = tokio::spawn(locked.finish(move |s| {
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            s.record_part_digests(&[(1, "first".into())])
        }));
        entered.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(session.try_lock().unwrap().is_none());
        release.send(()).unwrap();
        let next = Locked::acquire(session, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(next.session().manifest().part_digests[&1], "first");
    }

    #[tokio::test]
    async fn replacement_object_is_not_authorized_by_an_old_open() {
        let (_dir, session) = session();
        let mut changed = session.manifest().clone();
        changed.final_key = Some("replacement".into());
        std::fs::write(
            session.dir().join("manifest.json"),
            serde_json::to_vec(&changed).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            Locked::acquire(session, Duration::ZERO).await,
            Err(Failure::Coded(_, 410, _))
        ));
    }
}
