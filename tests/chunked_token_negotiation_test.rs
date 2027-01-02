//! 模式选择门禁（RESUMABLE_UPLOAD_SPEC §8.2，第二十轮起为单一数据面）：
//! 直接驱动**生产接线** `issue_chunked_upload_token`（RPC 处理器剥出来的窄依赖版本，
//! 不是复制品）。本文件的 rig 未配 S3（唯一数据面 = 内置上传服务）。
//!
//! 五个用例：
//!   1. 不带 supported_upload_transports → 响应保持旧格式（无 transport 等新字段）
//!   2. `[proxy_offset_v1]` → transport = proxy_offset_v1
//!   3. `[proxy_offset_v1, s3_multipart_v1]` 且服务端未配 S3 → 发 proxy（无 S3 可发，非回退）
//!   4. `[]` → 参数错误
//!   5. `[s3_multipart_v1]` → 参数错误
//! 外加顺序用例：非法集合 + 秒传命中 → 仍然参数错误（🔴 校验在秒传预检之前，
//! 同一非法请求不因文件是否已存在而改变结局）。
//! 🔴 S3 单一数据面的拒绝用例（未声明即报「不支持该上传模式」）在
//! `s3_direct_wiring_test.rs`（需要真实接线）。

use std::sync::Arc;

use bytes::Bytes;
use futures::FutureExt as _;
use sha2::Digest as _;
use sqlx::postgres::PgPoolOptions;

use privchat::config::FileStorageSourceConfig;
use privchat::rpc::error::RpcError;
use privchat::rpc::file::request_chunked_upload_token::{
    issue_chunked_upload_token, ChunkedTokenServices,
};
use privchat::service::file_service::FileService;
use privchat::service::upload_token_service::UploadTokenService;
use privchat::service::FileType;
use privchat_protocol::error_code::ErrorCode;
use privchat_protocol::rpc::FileRequestChunkedUploadTokenRequest;

const UPLOADER: u64 = 9_972_001;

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
    pool: Arc<sqlx::PgPool>,
    file_service: FileService,
    upload_token_service: UploadTokenService,
    /// 冻结加密参数要读它：没有配置附件密钥时签发直接失败（fail-closed），
    /// 所以测试装配必须给一把真的。
    config: privchat::config::ServerConfig,
    _dir: tempfile::TempDir,
}

/// 🔴 真库卫生：本测试的秒传对照用例会往 `privchat_file_uploads` 写正式行，而
/// TempDir 销毁后物理对象就没了——不清库就会留下「有记录、无对象」的垃圾行，
/// 后续重跑的秒传对照可能靠陈旧记录假绿，也会污染共享真库的其他测试。
/// 按 uploader 全量清：测试开头清一次（吃掉上次 panic 留下的残留），结尾再清一次。
/// 🔴 清理失败不得静默：DELETE 出错或清完仍有残留都算清理失败，否则污染会
/// 在测试绿灯下持续累积（第十二轮评审 P2）。
async fn cleanup(pool: &sqlx::PgPool) -> Result<(), String> {
    sqlx::query("DELETE FROM privchat_file_uploads WHERE uploader_id = $1")
        .bind(UPLOADER as i64)
        .execute(pool)
        .await
        .map_err(|e| format!("cleanup DELETE 失败: {e}"))?;
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM privchat_file_uploads WHERE uploader_id = $1")
            .bind(UPLOADER as i64)
            .fetch_one(pool)
            .await
            .map_err(|e| format!("cleanup 复查失败: {e}"))?;
    if remaining != 0 {
        return Err(format!("cleanup 后仍残留 {remaining} 行 uploader_id={UPLOADER}"));
    }
    Ok(())
}

async fn rig() -> Rig {
    let url = privchat::require_test_database_url()
        .expect("真库门禁需要 PRIVCHAT_TEST_DATABASE_URL / DATABASE_URL");
    let pool = Arc::new(
        PgPoolOptions::new()
            .max_connections(4)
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
    let file_service = FileService::new(vec![source], 0, privchat_logic::file_upload::FileUploadRepository::new(pool.clone()));
    file_service.init().await.expect("init storage");
    cleanup(&pool)
        .await
        .expect("测试开始前的清库必须成功，否则陈旧记录会造成假绿");
    Rig {
        pool,
        file_service,
        upload_token_service: UploadTokenService::new(),
        config: test_config(),
        _dir: dir,
    }
}

fn services(rig: &Rig) -> ChunkedTokenServices<'_> {
    ChunkedTokenServices {
        // 这些用例验的是分片协商，不涉及加密密钥下发。
        attachment_key: None,
        file_service: &rig.file_service,
        upload_token_service: &rig.upload_token_service,
        file_api_base_url: Some("http://e2e.local/files"),
        config: &rig.config,
    }
}

fn req(plaintext_sha256: &str, transports: Option<Vec<&str>>) -> FileRequestChunkedUploadTokenRequest {
    FileRequestChunkedUploadTokenRequest {
        file_type: "file".to_string(),
        business_type: "message".to_string(),
        plaintext_size: 1 << 20,
        plaintext_sha256: plaintext_sha256.to_string(),
        mime_type: "application/octet-stream".to_string(),
        filename: None,
        force_upload: false,
        supported_upload_transports: transports
            .map(|list| list.into_iter().map(str::to_string).collect()),
    }
}

/// 每个用例一个不会撞到库里已有内容的摘要。
fn fresh_hash(tag: &str) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"chunked-token-negotiation ");
    hasher.update(tag.as_bytes());
    hex::encode(sha2::Digest::finalize(hasher))
}

#[tokio::test]
async fn legacy_request_keeps_the_old_response_shape() {
    let rig = rig().await;
    let resp = issue_chunked_upload_token(&services(&rig), UPLOADER, req(&fresh_hash("legacy"), None))
        .await
        .expect("旧客户端请求应成功");
    assert!(!resp.already_exists);
    assert!(resp.upload_token.is_some());
    assert!(resp.upload_url.is_some());
    assert!(resp.transport.is_none(), "旧客户端响应不得带 transport");
    assert!(resp.part_size.is_none());
    assert!(resp.total_parts.is_none());
    // 序列化层面再锁一遍：wire JSON 里不允许出现任何新键。
    let v = serde_json::to_value(&resp).expect("serialize");
    for key in ["transport", "part_size", "total_parts"] {
        assert!(v.get(key).is_none(), "旧响应 wire JSON 不得含 {}", key);
    }
}

#[tokio::test]
async fn declaring_only_proxy_returns_proxy() {
    let rig = rig().await;
    let resp = issue_chunked_upload_token(
        &services(&rig),
        UPLOADER,
        req(&fresh_hash("only-proxy"), Some(vec!["proxy_offset_v1"])),
    )
    .await
    .expect("声明 proxy 应成功");
    assert_eq!(resp.transport.as_deref(), Some("proxy_offset_v1"));
    assert!(resp.part_size.is_none() && resp.total_parts.is_none());
}

#[tokio::test]
async fn declaring_both_returns_proxy_when_server_is_proxy_mode() {
    let rig = rig().await;
    let resp = issue_chunked_upload_token(
        &services(&rig),
        UPLOADER,
        req(
            &fresh_hash("both"),
            Some(vec!["proxy_offset_v1", "s3_multipart_v1"]),
        ),
    )
    .await
    .expect("声明两种 transport 应成功");
    // 🔴 单一数据面：服务端未配 S3 → 唯一数据面是内置服务，发 proxy（与文件大小无关）。
    assert_eq!(resp.transport.as_deref(), Some("proxy_offset_v1"));
}

#[tokio::test]
async fn empty_transport_set_is_rejected() {
    let rig = rig().await;
    let err = issue_chunked_upload_token(
        &services(&rig),
        UPLOADER,
        req(&fresh_hash("empty"), Some(vec![])),
    )
    .await
    .expect_err("空集合必须被拒绝");
    assert!(matches!(err, RpcError { code: ErrorCode::InvalidParams, .. }));
}

#[tokio::test]
async fn s3_only_transport_set_is_rejected() {
    let rig = rig().await;
    let err = issue_chunked_upload_token(
        &services(&rig),
        UPLOADER,
        req(&fresh_hash("s3-only"), Some(vec!["s3_multipart_v1"])),
    )
    .await
    .expect_err("只声明 S3 必须被拒绝");
    assert!(matches!(err, RpcError { code: ErrorCode::InvalidParams, .. }));
}

/// 🔴 顺序门禁：「字段存在必须含 proxy_offset_v1」是**无条件协议约束**——先把一份
/// 文件真的传上去让秒传可命中，然后用同一个摘要带非法集合再请求：仍然必须参数错误，
/// 而不是因秒传命中而放行。反向验证：同一摘要的旧格式请求正常命中秒传。
#[tokio::test]
async fn invalid_transport_set_is_rejected_even_when_dedup_would_hit() {
    let rig = rig().await;
    // 失败路径也必须清库：用 catch_unwind 接住用例主体（含断言 panic），先清掉
    // 本 uploader 的行，再把失败原样重新抛出；双保险：下次 rig() 开头还会再清一次。
    let outcome = std::panic::AssertUnwindSafe(ordering_case_core(&rig))
        .catch_unwind()
        .await;
    if let Err(payload) = outcome {
        // 用例已经失败：清理失败只报不盖，不掩盖原始断言失败。
        if let Err(e) = cleanup(&rig.pool).await {
            eprintln!("[negotiation] 用例后清库失败（真库可能已被污染）: {e}");
        }
        std::panic::resume_unwind(payload);
    }
    // 🔴 正常路径：清库必须成功且残留为 0，否则测试该红（第十二轮评审 P2）。
    cleanup(&rig.pool)
        .await
        .expect("用例后清库必须成功，否则真库污染会在绿灯下持续累积");
}

async fn ordering_case_core(rig: &Rig) {
    use privchat_protocol::attachment_crypto as ac;

    // 🔴 落库的必须是**真的密文**：commit 会解密重算明文摘要来核对身份，喂明文
    // 进去连不上这条路径。秒传判重键也是明文摘要（密文每次封装都不同）。
    let plain: &[u8] = b"privchat negotiation ordering fixture";
    let site_key = [0x5au8; 32];
    let blob = ac::encrypt_attachment_with_chunk_size(
        plain,
        &site_key,
        1,
        ac::DEFAULT_CHUNK_PLAIN_SIZE,
    )
    .expect("封装测试密文");
    let sha = hex::encode(sha2::Sha256::digest(plain));

    // 走真实流式上传把文件落库，保证 find_by_content 能命中。
    let mut upload = rig
        .file_service
        .begin_streaming_upload(
            "application/octet-stream",
            "ordering.bin",
            blob.len() as i64,
            None,
            Some(FileType::from_str("file").expect("file type")),
            UPLOADER,
            "ordering-session",
        )
        .await
        .expect("begin streaming upload");
    upload
        .write_chunk(Bytes::copy_from_slice(&blob))
        .await
        .expect("write chunk");
    rig.file_service
        .commit_streaming_upload(
            upload,
            "ordering.bin".to_string(),
            "application/octet-stream".to_string(),
            UPLOADER,
            None,
            "message".to_string(),
            None,
            // 冻结身份：明文摘要 / 明文大小 / 格式版本 / 密钥 id / 块几何。
            sha.clone(),
            plain.len() as u64,
            ac::FORMAT_VERSION,
            1,
            ac::DEFAULT_CHUNK_PLAIN_SIZE,
            Some(blob.len() as i64),
            &site_key,
        )
        .await
        .expect("commit streaming upload");

    // 非法集合 → 即便秒传会命中，也必须参数错误（校验在秒传预检之前）。
    let err = issue_chunked_upload_token(
        &services(rig),
        UPLOADER,
        req(&sha, Some(vec!["s3_multipart_v1"])),
    )
    .await
    .expect_err("秒传命中也不能放行非法集合");
    assert!(matches!(err, RpcError { code: ErrorCode::InvalidParams, .. }));

    // 反向对照：同一摘要的旧格式请求确实命中秒传，证明文件存在、上面的拒绝
    // 不是因为「文件不存在」。
    let resp = issue_chunked_upload_token(&services(rig), UPLOADER, req(&sha, None))
        .await
        .expect("旧格式请求应成功");
    assert!(resp.already_exists, "同摘要旧请求应命中秒传");
    use privchat::rpc::file::request_upload_token::issue_whole;
    use privchat_logic::file_upload::credentials::UploadTokenPurpose;
    let whole = issue_whole(&services(rig), UPLOADER, whole_request(Some(sha.clone()))).await.unwrap();
    assert!(whole.already_exists);
    for raw in [resp.claim_token.unwrap(), whole.token] {
        let token = rig.upload_token_service.validate_any(chrono::Utc::now().timestamp() as u64, &raw).await.unwrap();
        assert!(matches!(token.purpose, UploadTokenPurpose::ClaimExisting));
        assert_eq!(token.user_id, UPLOADER);
    }
    check_reservation_sequence(rig, &sha).await;
    let mut forced = req(&sha, None);
    forced.force_upload = true;
    let upload = issue_chunked_upload_token(&services(rig), UPLOADER, forced).await.unwrap();
    assert!(!upload.already_exists);
    assert!(upload.claim_token.is_none() && upload.upload_token.is_some());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM privchat_file_uploads WHERE uploader_id = $1")
        .bind(UPLOADER as i64).fetch_one(&*rig.pool).await.unwrap();
    assert_eq!(count, 1, "prepare must not create ownership records");
    check_claim_and_callback(rig, &sha, plain.len() as i64).await;
}

fn whole_request(digest: Option<String>) -> privchat_protocol::rpc::FileRequestUploadTokenRequest {
    privchat_protocol::rpc::FileRequestUploadTokenRequest {
        user_id: 123,
        filename: Some("a.bin".into()),
        plaintext_size: 1 << 20,
        mime_type: "application/octet-stream".into(),
        file_type: "file".into(),
        business_type: "message".into(),
        plaintext_sha256: digest,
    }
}

#[tokio::test]
async fn whole_upload_is_bound_to_session_and_validation_is_read_only() {
    use privchat::rpc::file::request_upload_token::issue_whole;
    use privchat_logic::file_upload::{credentials::UploadTokenPurpose, prepare::validate};
    let rig = rig().await;
    let digest = fresh_hash("whole");
    let mut svc = services(&rig);
    svc.file_api_base_url = Some("http://e2e.local/api/app/");
    for hash in [Some(digest.to_uppercase()), None] {
        let prepared = issue_whole(&svc, UPLOADER, whole_request(hash.clone())).await.unwrap();
        assert!(!prepared.already_exists);
        assert!(prepared.upload_plan.is_none());
        assert_eq!(prepared.upload_url, "http://e2e.local/api/app/files/upload");
        let tokens = &rig.upload_token_service;
        for _ in 0..2 {
            let result = validate(tokens, &prepared.token).await.unwrap();
            assert_eq!(result["valid"], true);
            assert_eq!(result["user_id"], UPLOADER);
            assert_eq!(result["business_type"], "message");
        }
        let token = tokens.validate_any(chrono::Utc::now().timestamp() as u64, &prepared.token).await.unwrap();
        assert!(matches!(token.purpose, UploadTokenPurpose::Upload));
        assert_eq!(token.plaintext_sha256, hash.map(|_| digest.clone()));
        assert_eq!(token.sealed_blob_size, prepared.total_size.map(|s| s as i64));
    }
    let mut missing = services(&rig);
    missing.file_api_base_url = None;
    assert!(issue_whole(&missing, UPLOADER, whole_request(None)).await.is_err());
    assert!(issue_whole(&svc, 0, whole_request(None)).await.is_err());
}

#[test]
fn preflight_requires_server_key_and_respects_the_storage_mode() {
    use privchat_file::{chunked_upload::S3DirectGate, preflight::{Error, Policy}};
    let digest = fresh_hash("preflight");
    let mut policy = Policy { s3: S3DirectGate { open: false }, key_id: None };
    assert!(matches!(policy.whole(whole_request(None)), Err(Error::Crypto(_))));
    assert!(matches!(policy.chunked(req(&digest, None)), Err(Error::Crypto(_))));
    policy.s3.open = true;
    assert!(matches!(policy.whole(whole_request(None)), Err(Error::Rejected(_))));
    assert!(matches!(policy.chunked(req(&digest, None)), Err(Error::Rejected(_))));
    policy.key_id = Some(5);
    let s3 = policy.chunked(req(&digest, Some(vec!["s3_multipart_v1"]))).unwrap();
    assert_eq!(s3.admission.transport, "s3_multipart_v1");
    assert_eq!(s3.transport.selected, s3.admission.transport);
    assert!(s3.transport.declared);
    policy.s3.open = false;
    let whole = policy.whole(whole_request(Some(digest.to_uppercase()))).unwrap();
    let chunked = policy.chunked(req(&digest, None)).unwrap();
    assert_eq!(whole.admission.transport, privchat_internal::file_open::WHOLE);
    assert_eq!(chunked.admission.transport, "proxy_offset_v1");
    assert!(!chunked.transport.declared);
    for admission in [whole.admission, chunked.admission, s3.admission] {
        assert_eq!(admission.plaintext_sha256.as_ref(), Some(&digest));
        assert_eq!(admission.encryption_key_id, 5);
        assert_eq!(admission.sealed_size, whole.frozen.sealed_size);
        assert_eq!(admission.chunk_plain_size, whole.frozen.chunk_plain_size);
        assert_eq!(admission.format_version, whole.frozen.format_version);
    }
}

/// currval is session-local, so unrelated uploads cannot affect this check.
async fn check_reservation_sequence(rig: &Rig, digest: &str) {
    use privchat_file::{chunked_upload::S3DirectGate, preflight::Policy};
    use privchat_logic::file_upload::{authority::Authority, prepare::{prepare, Prepared}, FileUploadRepository};
    let db = PgPoolOptions::new().max_connections(1)
        .connect_with((*rig.pool.connect_options()).clone()).await.unwrap();
    let repo = FileUploadRepository::new(Arc::new(db.clone()));
    let authority = Authority::Embedded(&repo);
    let policy = Policy { s3: S3DirectGate { open: false }, key_id: Some(1) };
    let before = repo.next_file_id().await.unwrap();
    for force in [false, true] {
        let mut request = req(digest, None);
        request.force_upload = force;
        let admission = policy.chunked(request).unwrap().admission;
        let decision = prepare(&authority, &rig.upload_token_service, true, None, UPLOADER, admission)
            .await.unwrap();
        let current: i64 = sqlx::query_scalar("SELECT currval('public.privchat_file_uploads_id_seq')")
            .fetch_one(&db).await.unwrap();
        match (force, decision) {
            (false, Prepared::Credential { already_exists: true, .. }) => assert_eq!(current as u64, before),
            (true, Prepared::Reservation { reservation, .. }) => {
                assert!(reservation.file > before);
                assert_eq!(reservation.file, current as u64);
            }
            _ => panic!("unexpected upload decision"),
        }
    }
    db.close().await;
}

async fn check_claim_and_callback(rig: &Rig, digest: &str, size: i64) {
    use privchat_logic::file_upload::{
        authority::Authority, callback, claim,
        credentials::{CredentialError, CredentialStore}, FileUploadRepository,
    };
    use privchat_logic::placement::PlacementError;
    struct Offline;
    #[async_trait::async_trait]
    impl CredentialStore for Offline {
        async fn setex(&self, _: &str, _: usize, _: &str) -> Result<(), CredentialError> {
            panic!("unexpected credential write")
        }
        async fn get(&self, _: &str) -> Result<Option<String>, CredentialError> {
            Err(CredentialError::Internal("offline".into()))
        }
    }
    let offline = UploadTokenService::with_store(Arc::new(Offline));
    let tokens = &rig.upload_token_service;
    let repo = FileUploadRepository::new(rig.pool.clone());
    let authority = Authority::Embedded(&repo);
    let mut request = req(digest, None);
    request.plaintext_size = size;
    let response = issue_chunked_upload_token(&services(rig), UPLOADER, request).await.unwrap();
    let raw = response.claim_token.unwrap();
    let params = serde_json::json!({"token":raw,"sha256":digest,"user_id":123});
    let url = |path: &str, source| rig.file_service.build_access_url(path, source);
    let failed = claim::handle(&authority, &offline, UPLOADER, &params, url).await;
    assert!(matches!(failed, Err(claim::ClaimError::Placement(PlacementError::ServiceUnavailable(_)))));
    let claimed = claim::handle(&authority, tokens, UPLOADER, &params, url).await.unwrap();
    let retry = claim::handle(&authority, &offline, UPLOADER, &params, url).await.unwrap();
    let id = claimed["file_id"].as_u64().unwrap();
    assert_eq!(retry["file_id"], id);
    assert_eq!(retry["file_url"], claimed["file_url"]);
    assert_eq!(claimed["file_size"], size);
    let body = serde_json::json!({"token":raw, "file_id":id.to_string()});
    let rejected = callback::handle(&authority, &rig.file_service, tokens, UPLOADER + 1, &body).await;
    assert!(matches!(rejected, Err(callback::CallbackError::Rejected(_))));
    let confirmed = callback::handle(&authority, &rig.file_service, tokens, UPLOADER, &body).await.unwrap();
    assert_eq!(confirmed["success"], true);
}
