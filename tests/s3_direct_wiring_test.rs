//! 真实启动/签发链路门禁（RESUMABLE_UPLOAD_SPEC §2.2/§8.2/§8.7，第十六轮评审
//! P0）：不再靠手改 manifest 的夹具证明冻结字段，而是驱动**生产签发入口**
//! `issue_chunked_upload_token` + `install_s3_direct` 接线 + `FileHttpServer::new`
//! 装配，断言：
//!   1. 门禁开启 → 真实签发先 `CreateMultipartUpload` 再写 manifest，
//!      全部冻结字段（含 `storage_source_id`）一次写成；
//!   2. 🔴 单一数据面（第二十轮）：S3 接线在位时未声明/只声明 proxy → 报
//!      「不支持该上传模式」，绝不回退建 proxy 会话；
//!   3. `CreateMultipartUpload` 失败 → 签发报错且不落本地会话目录；
//!   4. `FileHttpServer::new` 与扫描任务拿同一份接线（`Arc::ptr_eq`），不再恒 None；
//!   5. 用该接线跑一次 `sweep_expired_s3`，过期 S3 会话按生产编排被清理。
//!
//! 本文件不写 `privchat_file_uploads` 行（签发只占序列号与会话目录），
//! 无真库行卫生负担；仍需真库连接（`reserve_file_id` 用 PG 序列）。

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sqlx::postgres::PgPoolOptions;

use privchat::config::FileStorageSourceConfig;
use privchat::http::FileHttpServer;
use privchat::rpc::error::RpcError;
use privchat::rpc::file::request_chunked_upload_token::{
    issue_chunked_upload_token, ChunkedTokenServices,
};
use privchat::service::chunked_upload::{self, s3_part_geometry, ChunkedSession, NewSession, S3SessionSetup};
use privchat::service::file_service::{FileService, S3DirectUploadWiring};
use privchat::service::final_object_probe::{FinalObjectHead, FinalObjectProbe, ProbeError};
use privchat::service::numbered_parts::{
    CompletedPart, ListedPart, NumberedPartBackend, NumberedPartError, UploadReference,
};
use privchat::service::upload_token_service::UploadTokenService;
use privchat_protocol::error_code::ErrorCode;
use privchat_protocol::rpc::FileRequestChunkedUploadTokenRequest;

const UPLOADER: u64 = 9_975_001;
const BUCKET: &str = "privchat-wiring";
const PREFIX: &str = "files";
const PROVIDER_UPLOAD_ID: &str = "mpu-issued-1";

// ---------- 记录 create 调用的 fake 后端（签发链路专用） ----------

#[derive(Clone, Debug)]
struct CreateCall {
    session_upload_id: String,
    bucket: String,
    final_key: String,
    total_size: u64,
}

struct IssuanceBackend {
    create_calls: Mutex<Vec<CreateCall>>,
    create_result: Mutex<Result<String, NumberedPartError>>,
    abort_calls: Mutex<usize>,
    fail_abort: Mutex<bool>,
}

impl IssuanceBackend {
    fn new() -> Self {
        Self {
            create_calls: Mutex::new(Vec::new()),
            create_result: Mutex::new(Ok(PROVIDER_UPLOAD_ID.to_string())),
            abort_calls: Mutex::new(0),
            fail_abort: Mutex::new(false),
        }
    }
    fn calls(&self) -> Vec<CreateCall> {
        self.create_calls.lock().unwrap().clone()
    }
    fn fail_create(&self) {
        *self.create_result.lock().unwrap() =
            Err(NumberedPartError::Backend("s3 down".into()));
    }
    fn set_fail_abort(&self, fail: bool) {
        *self.fail_abort.lock().unwrap() = fail;
    }
    fn abort_count(&self) -> usize {
        *self.abort_calls.lock().unwrap()
    }
}

#[async_trait]
impl NumberedPartBackend for IssuanceBackend {
    async fn create(
        &self,
        session_upload_id: &str,
        bucket: &str,
        final_key: &str,
        total_size: u64,
    ) -> Result<UploadReference, NumberedPartError> {
        self.create_calls.lock().unwrap().push(CreateCall {
            session_upload_id: session_upload_id.to_string(),
            bucket: bucket.to_string(),
            final_key: final_key.to_string(),
            total_size,
        });
        let pid = self.create_result.lock().unwrap().clone()?;
        Ok(UploadReference {
            bucket: bucket.to_string(),
            final_key: final_key.to_string(),
            provider_upload_id: pid,
        })
    }
    async fn sign_part_url(
        &self,
        _reference: &UploadReference,
        _part_number: u32,
        _content_length: u64,
        _checksum_sha256_b64: &str,
        _ttl_secs: u64,
    ) -> Result<String, NumberedPartError> {
        Err(NumberedPartError::Backend("sign_part_url 不在本测试路径上".into()))
    }
    async fn list_parts(
        &self,
        _reference: &UploadReference,
    ) -> Result<Vec<ListedPart>, NumberedPartError> {
        // 扫描用例：abort 后 MPU 已彻底关闭。
        Err(NumberedPartError::NoSuchUpload)
    }
    async fn complete(
        &self,
        _reference: &UploadReference,
        _parts: &[CompletedPart],
    ) -> Result<(), NumberedPartError> {
        Err(NumberedPartError::Backend("complete 不在本测试路径上".into()))
    }
    async fn abort(&self, _reference: &UploadReference) -> Result<(), NumberedPartError> {
        *self.abort_calls.lock().unwrap() += 1;
        if *self.fail_abort.lock().unwrap() {
            return Err(NumberedPartError::Backend("abort refused".into()));
        }
        Ok(())
    }
}

/// 最小对象探测：签发/装配用例不碰它；扫描用例里 HEAD 空 = 无残留对象。
struct IdleProbe;

#[async_trait]
impl FinalObjectProbe for IdleProbe {
    async fn head(
        &self,
        _reference: &UploadReference,
    ) -> Result<Option<FinalObjectHead>, ProbeError> {
        Ok(None)
    }
    async fn open_stream(
        &self,
        _reference: &UploadReference,
    ) -> Result<(u64, std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send + Unpin>>), ProbeError> {
        Err(ProbeError::Backend("open_stream 不在本测试路径上".into()))
    }
    async fn delete_if_match(
        &self,
        _reference: &UploadReference,
        _etag: &str,
    ) -> Result<bool, ProbeError> {
        Err(ProbeError::Backend("delete_if_match 不在本测试路径上".into()))
    }
}

// ---------- rig ----------

/// 装配一份带附件密钥的配置：`freeze_crypto` 没有密钥就直接失败，那是有意的
/// fail-closed（"没配密钥就当明文"会让全部新附件明文进桶）。
fn test_config() -> privchat::config::ServerConfig {
    privchat::config::ServerConfig {
        attachment_keys: privchat::config::AttachmentKeys(vec![(
            1,
            "WlpaWlpaWlpaWlpaWlpaWlpaWlpaWlpaWlpaWlpaWlo".to_string(),
        )]),
        ..privchat::config::ServerConfig::default()
    }
}

struct Rig {
    file_service: Arc<FileService>,
    upload_token_service: UploadTokenService,
    backend: Arc<IssuanceBackend>,
    /// 同上：签发要按它冻结加密参数。
    config: privchat::config::ServerConfig,
    _dir: tempfile::TempDir,
}

async fn make_rig(wired: bool) -> Rig {
    let url = privchat::require_test_database_url()
        .expect("真库门禁需要 PRIVCHAT_TEST_DATABASE_URL / DATABASE_URL");
    let pool = Arc::new(
        PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap_or_else(|e| panic!("连接测试数据库失败（{url}）: {e}")),
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let source = FileStorageSourceConfig {
        id: 0,
        storage_type: "local".to_string(),
        storage_root: dir.path().to_string_lossy().to_string(),
        base_url: Some("http://e2e.local/files".to_string()),
        endpoint: None,
        bucket: None,
        access_key_id: None,
        secret_access_key: None,
        path_prefix: None,
        direct_upload: None,
        region: None,
        addressing_style: None,
    };
    let file_service = Arc::new(FileService::new(vec![source], 0, privchat_logic::file_upload::FileUploadRepository::new(pool)));
    file_service.init().await.expect("init storage");
    let backend = Arc::new(IssuanceBackend::new());
    if wired {
        file_service.install_s3_direct(S3DirectUploadWiring {
            source_id: 1,
            bucket: BUCKET.to_string(),
            path_prefix: PREFIX.to_string(),
            backend: backend.clone(),
            probe: Arc::new(IdleProbe),
        });
    }
    Rig {
        file_service,
        upload_token_service: UploadTokenService::new(),
        config: test_config(),
        backend,
        _dir: dir,
    }
}

fn services(rig: &Rig) -> ChunkedTokenServices<'_> {
    ChunkedTokenServices {
        // 本用例验的是直传接线，不涉及加密密钥下发。
        attachment_key: None,
        file_service: &rig.file_service,
        upload_token_service: &rig.upload_token_service,
        file_api_base_url: Some("http://e2e.local/files"),
        config: &rig.config,
    }
}

fn req(plaintext_size: i64) -> FileRequestChunkedUploadTokenRequest {
    FileRequestChunkedUploadTokenRequest {
        file_type: "file".to_string(),
        business_type: "message".to_string(),
        plaintext_size,
        plaintext_sha256: format!("ab{plaintext_size:062x}"),
        mime_type: "application/octet-stream".to_string(),
        filename: Some("payload.bin".to_string()),
        force_upload: true,
        supported_upload_transports: Some(vec![
            "proxy_offset_v1".to_string(),
            "s3_multipart_v1".to_string(),
        ]),
    }
}

// ================= 1. 真实签发链路 =================

/// 🔴 生产签发入口（非手改 manifest 的夹具）：S3 单一数据面 → 先
/// `CreateMultipartUpload`（记录会话 id）再写 manifest，全部冻结字段一次写成。
#[tokio::test]
async fn real_issuance_creates_mpu_then_freezes_all_fields() {
    let rig = make_rig(true).await;
    let plaintext_size: i64 = 32 << 20;
    let resp = issue_chunked_upload_token(&services(&rig), UPLOADER, req(plaintext_size))
        .await
        .expect("真实签发应成功");
    assert_eq!(resp.transport.as_deref(), Some("s3_multipart_v1"));

    // 🔴 **长度公式门禁**：几何一律按服务端算出的**密文**长度，不按请求里的明文长度。
    //
    // 客户端申请时报的是明文大小（它此刻还没拿到密钥，封装不出最终字节）；密文比明文
    // 多一个文件头和每块的 nonce/tag。按明文算几何的话，客户端会照着一个偏小的
    // total_size 切片，最后一片对不上、complete 的长度核对也必然失败——而这个错
    // 在申请阶段完全看不出来。
    let sealed_size = privchat_protocol::attachment_crypto::sealed_len(
        plaintext_size as u64,
        privchat_protocol::attachment_crypto::DEFAULT_CHUNK_PLAIN_SIZE,
    )
    .expect("sealed_len");
    assert!(sealed_size > plaintext_size as u64, "前提：密文必然比明文长");
    let (part_size, total_parts) = s3_part_geometry(sealed_size);
    assert_eq!(resp.part_size, Some(part_size), "响应片大小按密文长度算");
    assert_eq!(resp.total_parts, Some(total_parts), "响应片数按密文长度算");

    // CreateMultipartUpload 发生在写 manifest 之前，且参数与会话一致。
    let token = resp.upload_token.expect("token");
    let upload_id = token.split('.').next().expect("upload id");
    let calls = rig.backend.calls();
    assert_eq!(calls.len(), 1, "签发必须且只能建一次 MPU");
    let call = &calls[0];
    assert_eq!(call.session_upload_id, upload_id, "MPU metadata 记会话 id");
    assert_eq!(call.bucket, BUCKET);
    // MPU 也按密文长度建：三处（响应、manifest、MPU）必须是同一个数。
    assert_eq!(call.total_size, sealed_size);
    assert!(
        call.final_key.starts_with(&format!("{PREFIX}/")),
        "final_key 走接线 path_prefix 拼接"
    );

    // manifest 冻结字段全部来自本次签发（含 storage_source_id，§3.2）。
    let root = rig.file_service.upload_session_root().expect("session root");
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root.join("chunked").join(upload_id).join("manifest.json"))
            .expect("read manifest"),
    )
    .expect("parse manifest");
    assert_eq!(manifest["transport"], "s3_multipart_v1");
    assert_eq!(manifest["storage_source_id"], serde_json::json!(1));
    assert_eq!(manifest["bucket"], serde_json::json!(BUCKET));
    assert_eq!(manifest["final_key"], serde_json::json!(call.final_key));
    assert_eq!(manifest["provider_upload_id"], serde_json::json!(PROVIDER_UPLOAD_ID));
    assert_eq!(manifest["part_size"], serde_json::json!(part_size));
    assert_eq!(manifest["total_parts"], serde_json::json!(total_parts));

    // 第十七轮评审 P1：签发成功后锚点必须删掉（manifest 接管），不得残留。
    let anchor_root = root.join("s3-anchors");
    let left = std::fs::read_dir(&anchor_root).map(|rd| rd.count()).unwrap_or(0);
    assert_eq!(left, 0, "签发成功后锚点必须删除，不得残留");
    assert_eq!(rig.backend.abort_count(), 0, "成功路径不该调 abort");
}

/// 🔴 第二十轮：单一数据面禁止兜底。S3 接线在位时，旧客户端（不带声明）或只声明
/// proxy 的客户端 → 报「不支持该上传模式」（参数错误），绝不静默改走内置上传服务；
/// 不建 MPU，不落会话目录。与文件大小无关（没有阈值）。
#[tokio::test]
async fn s3_data_plane_refuses_clients_without_s3_declaration() {
    let rig = make_rig(true).await;
    // 旧客户端：不带 supported_upload_transports。
    let mut legacy = req(1 << 20);
    legacy.supported_upload_transports = None;
    let err = issue_chunked_upload_token(&services(&rig), UPLOADER, legacy)
        .await
        .expect_err("旧客户端在 S3 数据面必须被拒");
    assert!(matches!(err, RpcError { code: ErrorCode::InvalidParams, .. }));
    assert!(format!("{err}").contains("不支持该上传模式"));
    // 只声明 proxy：同样拒绝（不得回退）。
    let mut proxy_only = req(1 << 20);
    proxy_only.supported_upload_transports = Some(vec!["proxy_offset_v1".to_string()]);
    let err = issue_chunked_upload_token(&services(&rig), UPLOADER, proxy_only)
        .await
        .expect_err("只声明 proxy 在 S3 数据面必须被拒");
    assert!(matches!(err, RpcError { code: ErrorCode::InvalidParams, .. }));
    assert!(format!("{err}").contains("不支持该上传模式"));
    // 拒绝路径无副作用：不建 MPU、不落会话目录。
    assert!(rig.backend.calls().is_empty(), "拒绝路径绝不建 MPU");
    assert_eq!(rig.backend.abort_count(), 0);
    let root = rig.file_service.upload_session_root().expect("session root");
    let chunked = root.join("chunked");
    let dirs = std::fs::read_dir(&chunked).map(|rd| rd.count()).unwrap_or(0);
    assert_eq!(dirs, 0, "拒绝后不得落下会话目录");
}

/// proxy 数据面（未接线）：声明两种 transport 也只发 proxy（无 S3 可发，非回退）。
#[tokio::test]
async fn proxy_data_plane_issues_proxy_when_not_wired() {
    // 未接线：服务端只配内置上传服务（唯一数据面是 proxy）。
    let rig = make_rig(false).await;
    let resp = issue_chunked_upload_token(&services(&rig), UPLOADER, req(1 << 20))
        .await
        .expect("proxy 数据面签发应成功");
    assert_eq!(resp.transport.as_deref(), Some("proxy_offset_v1"));
    assert!(resp.part_size.is_none() && resp.total_parts.is_none());
    assert!(rig.backend.calls().is_empty(), "proxy 数据面绝不建 MPU");

    let token = resp.upload_token.expect("token");
    let upload_id = token.split('.').next().expect("upload id");
    let root = rig.file_service.upload_session_root().expect("session root");
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root.join("chunked").join(upload_id).join("manifest.json"))
            .expect("read manifest"),
    )
    .expect("parse manifest");
    assert!(manifest["storage_source_id"].is_null(), "proxy 会话无冻结存储源");
    assert!(manifest["provider_upload_id"].is_null());
}

/// `CreateMultipartUpload` 失败 → 签发报错，不落本地会话目录（无半建目录泄漏）。
#[tokio::test]
async fn issuance_fails_without_leaving_a_session_when_create_mpu_fails() {
    let rig = make_rig(true).await;
    rig.backend.fail_create();
    let err = issue_chunked_upload_token(&services(&rig), UPLOADER, req(32 << 20))
        .await
        .expect_err("MPU 建不了必须报错");
    assert!(
        matches!(err, RpcError { code: ErrorCode::InternalError, .. }),
        "MPU 创建失败应映射为内部错误"
    );
    assert!(err.message.contains("S3"));
    assert_eq!(rig.backend.calls().len(), 1);
    // chunked/ 下不该多出任何会话目录。
    let root = rig.file_service.upload_session_root().expect("session root");
    let chunked = root.join("chunked");
    let count = std::fs::read_dir(&chunked)
        .map(|rd| rd.count())
        .unwrap_or(0);
    assert_eq!(count, 0, "签发失败不得留下半建会话目录");
    // MPU 创建失败：锚点写发生在 create 之后，失败路径也没来得及建锚。
    let anchor_root = root.join("s3-anchors");
    let left = std::fs::read_dir(&anchor_root).map(|rd| rd.count()).unwrap_or(0);
    assert_eq!(left, 0, "create 失败不得留下锚点");
}

/// 🔴 第十七轮评审 P1：锚点写入失败且 abort 也失败时，错误不得吞掉——
/// 必须携带可恢复引用（bucket / key / uploadId），且不落本地会话目录。
#[tokio::test]
async fn issuance_anchor_write_and_abort_fail_error_carries_recovery_reference() {
    let rig = make_rig(true).await;
    rig.backend.set_fail_abort(true);
    // 把 session_root 下的 s3-anchors 占成普通文件，write_s3_anchor 的
    // create_dir_all 必然失败。
    let root = rig.file_service.upload_session_root().expect("session root");
    std::fs::create_dir_all(&root).expect("ensure root");
    std::fs::write(root.join("s3-anchors"), b"blocker").expect("block anchor dir");

    let err = issue_chunked_upload_token(&services(&rig), UPLOADER, req(32 << 20))
        .await
        .expect_err("锚点写不了 + abort 失败必须报错");
    assert!(err.message.contains("恢复信息"), "错误必须说明留有恢复信息");
    assert!(err.message.contains(BUCKET), "错误必须带 bucket");
    assert!(err.message.contains("uploadId="), "错误必须带 provider upload id");
    assert_eq!(rig.backend.abort_count(), 1, "必须尝试过 abort");

    // 会话目录与锚点都不落（锚点目录是占位文件，不是目录）。
    let chunked = root.join("chunked");
    let count = std::fs::read_dir(&chunked).map(|rd| rd.count()).unwrap_or(0);
    assert_eq!(count, 0, "清理失败也不得留下半建会话目录");
    std::fs::remove_file(root.join("s3-anchors")).expect("unblock");
}

/// 🔴 第十七轮评审 P1：manifest 写入失败、abort 也失败时，锚点必须保留（扫描器
/// 凭锚点重试清理），且错误携带可恢复引用。
#[tokio::test]
async fn issuance_manifest_fail_abort_fail_keeps_anchor_for_scanner_retry() {
    let rig = make_rig(true).await;
    rig.backend.set_fail_abort(true);
    let root = rig.file_service.upload_session_root().expect("session root");
    // 把 chunked 占成普通文件，create_with_ids 的 create_dir_all 必然失败，
    // 且失败发生在锚点已经落盘之后。
    std::fs::create_dir_all(&root).expect("ensure root");
    std::fs::write(root.join("chunked"), b"blocker").expect("block chunked dir");

    let err = issue_chunked_upload_token(&services(&rig), UPLOADER, req(32 << 20))
        .await
        .expect_err("manifest 写不了 + abort 失败必须报错");
    assert!(err.message.contains("恢复信息"), "错误必须说明留有恢复信息");
    assert!(err.message.contains(BUCKET));
    assert!(err.message.contains("uploadId="));
    assert_eq!(rig.backend.abort_count(), 1, "必须尝试过 abort");

    // 锚点保留：扫描器下一轮凭它重试清理（不变式：MPU 存在 ⇒ 锚点在）。
    let anchor_root = root.join("s3-anchors");
    let left = std::fs::read_dir(&anchor_root).map(|rd| rd.count()).unwrap_or(0);
    assert_eq!(left, 1, "abort 失败时锚点必须保留供扫描器重试");
    std::fs::remove_file(root.join("chunked")).expect("unblock");
}

/// 🔴 第十八轮评审 P1：锚点补偿路径的真实扫描回归——签发失败留下的「无 manifest 锚点」，
/// 首轮扫描 abort 仍失败 → 锚点保留；下一轮 abort 恢复 → ListParts 确认（NoSuchUpload）
/// → HEAD 空 → 锚点被收。补偿闭环不靠局部单测背书。
#[tokio::test]
async fn scanner_recovers_anchor_left_by_failed_issuance() {
    let rig = make_rig(true).await;
    rig.backend.set_fail_abort(true);
    let root = rig.file_service.upload_session_root().expect("session root");
    std::fs::create_dir_all(&root).expect("ensure root");
    // chunked 占位文件：manifest 从未写成。
    std::fs::write(root.join("chunked"), b"blocker").expect("block chunked dir");

    let err = issue_chunked_upload_token(&services(&rig), UPLOADER, req(32 << 20))
        .await
        .expect_err("manifest 写不了 + abort 失败必须报错");
    assert!(err.message.contains("恢复信息"));
    std::fs::remove_file(root.join("chunked")).expect("unblock");
    let anchor_root = root.join("s3-anchors");
    let anchors = || std::fs::read_dir(&anchor_root).map(|rd| rd.count()).unwrap_or(0);
    assert_eq!(anchors(), 1, "锚点必须保留供扫描器重试");

    let wiring = rig.file_service.s3_direct().expect("接线必须存在");
    // 第一轮扫描：abort 仍失败 → 锚点保留。
    chunked_upload::sweep_expired_s3(
        &root,
        Some(&wiring.backend),
        Some(&wiring.probe),
        &rig.file_service,
    )
    .await;
    assert_eq!(anchors(), 1, "abort 失败的扫描轮次不得丢锚点");
    assert_eq!(rig.backend.abort_count(), 2, "签发 1 次 + 扫描 1 次都尝试过 abort");

    // 第二轮：S3 恢复 → abort 成功 + ListParts 确认（NoSuchUpload）+ HEAD 空 → 收锚点。
    rig.backend.set_fail_abort(false);
    chunked_upload::sweep_expired_s3(
        &root,
        Some(&wiring.backend),
        Some(&wiring.probe),
        &rig.file_service,
    )
    .await;
    assert_eq!(anchors(), 0, "恢复确认后锚点必须被收掉");
    assert_eq!(rig.backend.abort_count(), 3, "恢复轮次再 abort 一次");
}

// ================= 2. 启动装配：HTTP 服务器与扫描共用一份接线 =================

/// 🔴 `FileHttpServer::new` 从 `s3_direct()` 拿真实接线（第十六轮评审 P0：
/// 不再恒 None），且与签发/扫描共用同一份 `Arc`（`ptr_eq`）。
#[tokio::test]
async fn file_http_server_wires_backend_and_probe_from_s3_direct() {
    let rig = make_rig(true).await;
    let server = FileHttpServer::new(
        rig.file_service.clone(),
        Arc::new(UploadTokenService::new()),
        None,
        0,
        "127.0.0.1".to_string(),
        Default::default(),
    );
    let state = server.state();
    let wiring = rig.file_service.s3_direct().expect("接线必须存在");
    let backend = state.numbered_part_backend.as_ref().expect("后端已接线");
    let probe = state.final_object_probe.as_ref().expect("探测已接线");
    assert!(Arc::ptr_eq(&wiring.backend, backend), "HTTP 与接线同一份后端");
    assert!(Arc::ptr_eq(&wiring.probe, probe), "HTTP 与接线同一份探测");
    assert_eq!(wiring.source_id, 1);
    assert_eq!(wiring.bucket, BUCKET);

    // 未接线的进程：装配结果保持 None（端点回「门禁未接入」）。
    let unwired = make_rig(false).await;
    let server = FileHttpServer::new(
        unwired.file_service.clone(),
        Arc::new(UploadTokenService::new()),
        None,
        0,
        "127.0.0.1".to_string(),
        Default::default(),
    );
    assert!(server.state().numbered_part_backend.is_none());
    assert!(server.state().final_object_probe.is_none());
}

/// 扫描任务按 `server.rs` 的同一口径（`file_service.s3_direct()`）拿接线：
/// 过期且无墓碑的 S3 会话经生产编排被清掉，证明扫描不再是 `None, None` 空转。
#[tokio::test]
async fn sweep_with_installed_wiring_cleans_expired_s3_session() {
    let rig = make_rig(true).await;
    let wiring = rig.file_service.s3_direct().expect("接线必须存在");
    let root = rig.file_service.upload_session_root().expect("session root");

    // 用真实建会话原语建一个带全部冻结字段的过期 S3 会话。
    let (session, token, _) = ChunkedSession::create(
        &root,
        bound_session(),
    )
    .expect("建 S3 会话");
    drop(session);
    let dir = root.join("chunked").join(token.split('.').next().expect("upload id"));
    // 改成过期。
    let manifest_path = dir.join("manifest.json");
    let mut m: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).expect("read")).expect("parse");
    m.as_object_mut()
        .expect("object")
        .insert("expires_at".into(), serde_json::json!(1));
    std::fs::write(&manifest_path, m.to_string()).expect("rewrite");

    // 与 server.rs 扫描循环同一份接线。
    let removed = chunked_upload::sweep_expired_s3(
        &root,
        Some(&wiring.backend),
        Some(&wiring.probe),
        &rig.file_service,
    )
    .await;
    assert_eq!(removed, 1, "接线后扫描必须真的清掉过期 S3 会话");
    assert!(!dir.exists());
}

fn bound_session() -> NewSession {
    NewSession {
        uploader_id: UPLOADER,
        total_size: 10 << 20,
        // 冻结身份（S3 会话在本用例里不走校验，成形即可）。
        plaintext_sha256: "0".repeat(64),
        plaintext_size: 16,
        format_version: privchat_protocol::attachment_crypto::FORMAT_VERSION,
        encryption_key_id: 1,
        chunk_plain_size: privchat_protocol::attachment_crypto::DEFAULT_CHUNK_PLAIN_SIZE,
        file_type: "file".into(),
        business_type: "message".into(),
        filename: "payload.bin".into(),
        mime_type: "application/octet-stream".into(),
        reserved_file_id: 9_975_901,
        transport: "s3_multipart_v1".to_string(),
        s3: Some(S3SessionSetup {
            part_size: 8 << 20,
            total_parts: 2,
            bucket: BUCKET.to_string(),
            final_key: format!("{PREFIX}/files/sweep.bin"),
            provider_upload_id: PROVIDER_UPLOAD_ID.to_string(),
            storage_source_id: 1,
        }),
    }
}

#[tokio::test]
async fn file_rejects_bound_or_proxy_sessions_before_mpu_creation() {
    let rig = make_rig(true).await;
    let wiring = rig.file_service.s3_direct().unwrap();
    let root = rig.file_service.upload_session_root().unwrap();
    let mut proxy = bound_session();
    proxy.s3 = None;
    proxy.transport = chunked_upload::TRANSPORT_PROXY_OFFSET_V1.into();
    for input in [bound_session(), proxy] {
        assert!(wiring.issue(&root, "files/test.bin", input).await.is_err());
    }
    assert!(rig.backend.calls().is_empty());
    assert_eq!(rig.backend.abort_count(), 0);
}

#[tokio::test]
async fn owned_open_reserves_once_and_hands_off_to_the_same_node() {
    let rig = make_rig(true).await;
    let wiring = rig.file_service.s3_direct().unwrap();
    let root = rig.file_service.upload_session_root().unwrap();
    std::fs::create_dir_all(root.join("open-claims")).unwrap();
    let mut input = bound_session();
    input.s3 = None;
    let seed = chunked_upload::new_session_ids();
    let ids = || chunked_upload::SessionIds {
        upload_id: seed.upload_id.clone(),
        secret: seed.secret.clone(),
    };
    let issue = |node| wiring.issue_owned(&root, "files/test.bin", input.clone(), ids(), node, [7; 32]);
    assert!(issue("").await.is_err());
    assert!(rig.backend.calls().is_empty());
    let (_, token, _) = issue("file-a").await.unwrap();
    assert!(issue("file-a").await.is_err());
    assert_eq!(rig.backend.calls().len(), 1);
    let session = ChunkedSession::open(&root, &token).unwrap();
    assert_eq!(session.manifest().file_node.as_deref(), Some("file-a"));
    assert_eq!(session.manifest().storage_source_id, Some(1));
    assert!(chunked_upload::read_s3_anchor(&root, &seed.upload_id).unwrap().is_none());
}

#[tokio::test]
async fn orphan_anchor_is_fenced_by_node_source_bucket_and_lease() {
    let rig = make_rig(true).await;
    let wiring = rig.file_service.s3_direct().unwrap();
    let root = rig.file_service.upload_session_root().unwrap();
    let id = chunked_upload::new_session_ids().upload_id;
    let anchor = chunked_upload::S3Anchor {
        file_node: Some("file-a".into()),
        storage_source_id: Some(1),
        bucket: BUCKET.into(),
        final_key: format!("{PREFIX}/files/test.bin"),
        provider_upload_id: PROVIDER_UPLOAD_ID.into(),
        created_at: 1,
    };
    chunked_upload::write_s3_anchor(&root, &id, &anchor).unwrap();
    let mut competing = anchor.clone();
    competing.file_node = None;
    assert!(chunked_upload::write_s3_anchor(&root, &id, &competing).is_err());
    chunked_upload::sweep_expired_s3(&root, Some(&wiring.backend), Some(&wiring.probe), &rig.file_service).await;
    wiring.recover_owned_anchors(&root, "file-b", &|| true).await;
    wiring.recover_owned_anchors(&root, "file-a", &|| false).await;
    for (source_id, bucket) in [(2, BUCKET), (1, "other")] {
        let changed = S3DirectUploadWiring {
            source_id, bucket: bucket.into(), path_prefix: PREFIX.into(),
            backend: wiring.backend.clone(), probe: wiring.probe.clone(),
        };
        changed.recover_owned_anchors(&root, "file-a", &|| true).await;
    }
    assert_eq!(rig.backend.abort_count(), 0);
    assert!(chunked_upload::read_s3_anchor(&root, &id).unwrap().is_some());
    wiring.recover_owned_anchors(&root, "file-a", &|| true).await;
    assert_eq!(rig.backend.abort_count(), 1);
    assert!(chunked_upload::read_s3_anchor(&root, &id).unwrap().is_none());
}

#[tokio::test]
async fn retirement_obeys_owner_expiry_lock_and_lease_after_abort() {
    use chunked_upload::ExpiredS3;
    use privchat_internal::directory_link::publish::Retirement;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let rig = make_rig(true).await;
    let wiring = rig.file_service.s3_direct().unwrap();
    let root = rig.file_service.upload_session_root().unwrap();
    let (session, _, _) = ChunkedSession::create_for_owner(
        &root,
        chunked_upload::new_session_ids(),
        bound_session(),
        Some("file-a".into()),
    ).unwrap();
    let acquire = |node| ExpiredS3::acquire(&root, session.upload_id(), node).unwrap();
    assert!(acquire("file-a").is_none());
    let path = session.dir().join("manifest.json");
    let mut manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest["expires_at"] = serde_json::json!(1);
    std::fs::write(path, manifest.to_string()).unwrap();
    assert!(acquire("file-b").is_none());
    let held = session.try_lock().unwrap().unwrap();
    assert!(acquire("file-a").is_none());
    drop(held);
    let retire = || acquire("file-a").unwrap();
    assert!(!retire().retire(&wiring, Retirement::Unreferenced, &|| false).await.unwrap());
    assert_eq!(rig.backend.abort_count(), 0);
    let calls = AtomicUsize::new(0);
    assert!(!retire().retire(&wiring, Retirement::Unreferenced,
        &|| calls.fetch_add(1, Ordering::SeqCst) == 0).await.unwrap());
    assert_eq!(rig.backend.abort_count(), 1);
    assert!(session.dir().exists());
    assert!(retire().retire(&wiring, Retirement::Unreferenced, &|| true).await.unwrap());
    assert!(!session.dir().exists());
}
