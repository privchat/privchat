//! 真实后端正向链路验收（第二十轮评审 P1）：在真实 S3 兼容服务上跑通
//! 「真实签发 → part-url → 预签名直传 → status（ListParts）→ complete
//! （If-None-Match + 整文件回读）→ PG 建行」与「abort / 扫描恢复」，
//! 证明数据面正向实现本身可工作——不只有负向门禁有效。
//!
//! 🔴 **能力口径（第二十一轮起）**：本地 MinIO 不支持条件删除（DELETE If-Match
//! 被忽略），启动期探测会告警但不再拒绝启动（运营策略：上传期失败返回错误码）。
//! 本用例经测试钩子 `install_s3_direct` 接线，验证数据面正向链路实现本身可工作；
//! 生产能力验收（判据 33）仍是放行建议依据，由运营监控基于告警决定。
//!
//! 门禁：`PRIVCHAT_S3_LIVE_ENDPOINT` / `_ACCESS_KEY` / `_SECRET_KEY` / `_BUCKET`，
//! 缺失整体跳过。真库卫生：建行后按 file_id 删行，失败路径同样清（同 §8.7 口径）。

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures::FutureExt as _;
use sha2::Digest as _;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use tower::ServiceExt;

use privchat::config::FileStorageSourceConfig;
use privchat::http::FileServerState;
use privchat::rpc::file::request_chunked_upload_token::{
    issue_chunked_upload_token, ChunkedTokenServices,
};
use privchat::service::chunked_upload;
use privchat::service::file_service::{FileService, S3DirectUploadWiring};
use privchat::service::final_object_probe::FinalObjectProbe;
use privchat::service::s3_backend::S3DirectBackend;
use privchat::service::upload_token_service::UploadTokenService;
use privchat_protocol::rpc::FileRequestChunkedUploadTokenRequest;

const UPLOADER: u64 = 9_976_100; // 真库卫生区间 9970000..9980000 内
const PREFIX: &str = "files";

struct LiveEnv {
    endpoint: String,
    access_key: String,
    secret_key: String,
    bucket: String,
    region: String,
    /// 🔴 第二十八轮：寻址方式（`PRIVCHAT_S3_LIVE_ADDRESSING`，腾讯 COS 必须 virtual）。
    addressing: Option<String>,
}

fn live_env() -> Option<LiveEnv> {
    let get = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let (Some(endpoint), Some(access_key), Some(secret_key), Some(bucket)) = (
        get("PRIVCHAT_S3_LIVE_ENDPOINT"),
        get("PRIVCHAT_S3_LIVE_ACCESS_KEY"),
        get("PRIVCHAT_S3_LIVE_SECRET_KEY"),
        get("PRIVCHAT_S3_LIVE_BUCKET"),
    ) else {
        // 🔴 缺凭据时跳过，但**跳过不等于通过**。以前这里只 eprintln 一句就
        // return，而 eprintln 默认被 cargo 吞掉——于是一套从没连过对象存储的
        // 用例，在报告里和真跑过的一模一样绿。发布门禁要的是"执行过"，不是
        // "定义过"。
        //
        // 所以给出一个显式开关：PRIVCHAT_S3_LIVE_REQUIRED=1 时跳过即失败。
        // 发布门禁把它打开，本机开发不设就照常跳过。
        let required = std::env::var("PRIVCHAT_S3_LIVE_REQUIRED")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        assert!(
            !required,
            "PRIVCHAT_S3_LIVE_REQUIRED=1 但未配置 PRIVCHAT_S3_LIVE_ENDPOINT / \
             _ACCESS_KEY / _SECRET_KEY / _BUCKET：正向链路验收没有真正执行，\
             不能记为通过"
        );
        eprintln!("跳过：未配置 PRIVCHAT_S3_LIVE_* 环境变量（正向链路验收未启用）");
        return None;
    };
    Some(LiveEnv {
        endpoint,
        access_key,
        secret_key,
        bucket,
        region: get("PRIVCHAT_S3_LIVE_REGION").unwrap_or_else(|| "us-east-1".to_string()),
        addressing: get("PRIVCHAT_S3_LIVE_ADDRESSING"),
    })
}

/// 与生产 `object_url` 同口径的测试辅助：按寻址方式拼对象 URL。
fn live_object_url(env: &LiveEnv, key: &str) -> String {
    if env.addressing.as_deref() == Some("virtual") {
        let (scheme, host) = env.endpoint.split_once("://").unwrap_or(("https", &env.endpoint));
        format!("{scheme}://{}.{host}/{}", env.bucket, key.trim_start_matches('/'))
    } else {
        format!("{}/{}/{}", env.endpoint.trim_end_matches('/'), env.bucket, key)
    }
}

fn source_config(env: &LiveEnv, id: u32, direct_upload: Option<&str>) -> FileStorageSourceConfig {
    FileStorageSourceConfig {
        id,
        storage_type: if id == 0 { "local" } else { "s3" }.to_string(),
        storage_root: String::new(),
        base_url: None,
        endpoint: Some(env.endpoint.clone()),
        bucket: Some(env.bucket.clone()),
        access_key_id: Some(env.access_key.clone()),
        secret_access_key: Some(env.secret_key.clone()),
        path_prefix: None,
        direct_upload: direct_upload.map(|s| s.to_string()),
        region: Some(env.region.clone()),
        addressing_style: env.addressing.clone(),
    }
}

/// 确认桶可用（第二十八轮，与 `s3_backend_live_test.rs` 同口径）：腾讯 COS 禁止
/// PutBucket 且强制虚拟主机寻址，旧版建桶不适用；桶都是控制台预建的。改为零字节
/// 探针：2xx/403 均证明桶可达且凭证有效；网络层失败立即终止。
async fn ensure_bucket(env: &LiveEnv) {
    let signer = reqsign::AwsV4Signer::new("s3", &env.region);
    let cred = reqsign::AwsCredential {
        access_key_id: env.access_key.clone(),
        secret_access_key: env.secret_key.clone(),
        session_token: None,
        expires_in: None,
    };
    let url = live_object_url(env, "__privchat_probe__/bucket-check");
    let mut req = reqwest::Client::new()
        .put(&url)
        .header("content-length", "0")
        .build()
        .expect("build 探针 PUT");
    signer.sign(&mut req, &cred).expect("sign 探针 PUT");
    let resp = reqwest::Client::new()
        .execute(req)
        .await
        .expect("探针 PUT 请求失败（网络层）");
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    assert!(
        status.is_success() || status == reqwest::StatusCode::FORBIDDEN,
        "桶不可用: HTTP {} body={body}",
        status.as_u16()
    );
}

struct Rig {
    state: FileServerState,
    backend: Arc<S3DirectBackend>,
    pool: Arc<PgPool>,
    config: privchat::config::ServerConfig,
    _dir: tempfile::TempDir,
}

/// 🔴 接线走测试钩子：`direct_upload` 设为 None（生产 init 的能力门禁照常对
/// MinIO 拒绝，本用例不绕过判定逻辑，只是自己把执行体装上跑正向链路）。
async fn make_rig(env: &LiveEnv) -> Rig {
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
    let mut local = source_config(env, 0, None);
    local.storage_root = dir.path().to_string_lossy().to_string();
    local.base_url = Some("http://e2e.local/files".to_string());
    // S3 源 id=1 进源表但不开 direct_upload：建行冻结校验（判据 28）需要它在。
    let s3_source = source_config(env, 1, None);
    let file_service = Arc::new(FileService::new(vec![local, s3_source], 0, privchat_logic::file_upload::FileUploadRepository::new(pool.clone())));
    file_service.init().await.expect("init storage（无 direct_upload，不触发能力门禁）");
    let backend = Arc::new(S3DirectBackend::from_source(&source_config(env, 1, Some("s3_multipart_v1")))
        .expect("live 配置完整，构建不应失败"));
    file_service.install_s3_direct(S3DirectUploadWiring {
        source_id: 1,
        bucket: env.bucket.clone(),
        path_prefix: PREFIX.to_string(),
        backend: backend.clone(),
        probe: backend.clone(),
    });
    Rig {
        state: FileServerState {
            file_service: file_service.clone(),
            upload_token_service: Arc::new(UploadTokenService::new()),
            auth: None,
            numbered_part_backend: Some(backend.clone()),
            final_object_probe: Some(backend.clone()),
            attachment_keys: test_config().attachment_keys.clone(),
        },
        backend,
        pool,
        config: test_config(),
        _dir: dir,
    }
}

fn services(rig: &Rig) -> ChunkedTokenServices<'_> {
    ChunkedTokenServices {
        // 🔴 按生产口径把密钥下发出去（生产走 `current_attachment_key(config)`）。
        // 这里原来写死 None，理由是"只验分片协商"——可正向链路要真封装才能上传，
        // 拿不到密钥就只能退回上传明文，于是这条链路验的就不再是它要验的东西。
        attachment_key: Some(privchat_protocol::rpc::file::upload::AttachmentKey {
            key_id: test_config().attachment_keys.0[0].0,
            key: test_config().attachment_keys.0[0].1.clone(),
        }),
        file_service: &rig.state.file_service,
        upload_token_service: &rig.state.upload_token_service,
        config: &rig.config,
        file_api_base_url: Some("http://e2e.local/files"),
    }
}

/// 单一数据面：S3 接线在位 → 客户端必须声明 s3_multipart_v1（带全两项声明）。
fn req(file_size: i64, plaintext_sha256: &str) -> FileRequestChunkedUploadTokenRequest {
    FileRequestChunkedUploadTokenRequest {
        file_type: "file".to_string(),
        business_type: "message".to_string(),
        plaintext_size: file_size,
        plaintext_sha256: plaintext_sha256.to_string(),
        mime_type: "application/octet-stream".to_string(),
        filename: Some("payload.bin".to_string()),
        force_upload: true,
        supported_upload_transports: Some(vec![
            "proxy_offset_v1".to_string(),
            "s3_multipart_v1".to_string(),
        ]),
    }
}

async fn call(rig: &Rig, request: Request<Body>) -> (StatusCode, serde_json::Value) {
    let resp = privchat::http::routes::upload::create_route()
        .with_state(rig.state.clone())
        .oneshot(request)
        .await
        .expect("router response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("read body");
    let json: serde_json::Value = serde_json::from_slice(&bytes).expect("json envelope");
    (status, json)
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(data))
}

fn part_data(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| seed.wrapping_add((i % 251) as u8)).collect()
}

/// 真库卫生：按 uploader 清行并复查为 0；失败路径（含断言 panic）也必清。
async fn cleanup(pool: &PgPool) {
    sqlx::query("DELETE FROM privchat_file_uploads WHERE uploader_id = $1")
        .bind(UPLOADER as i64)
        .execute(pool)
        .await
        .expect("cleanup DELETE");
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM privchat_file_uploads WHERE uploader_id = $1")
            .bind(UPLOADER as i64)
            .fetch_one(pool)
            .await
            .expect("cleanup 复查");
    assert_eq!(remaining, 0, "cleanup 后不得残留行");
}

async fn run_with_cleanup<F>(pool: &PgPool, fut: F)
where
    F: std::future::Future<Output = ()>,
{
    let outcome = std::panic::AssertUnwindSafe(fut).catch_unwind().await;
    cleanup(pool).await;
    if let Err(payload) = outcome {
        std::panic::resume_unwind(payload);
    }
}

// ================= 1. 正向全链路：签发 → part-url → 直传 → status → complete → 建行 =================

/// 几何冻结公式（§8.1）：16 MiB + 100 KiB → part_size=8 MiB、3 片（末片 100 KiB）。
const PART_SIZE: usize = 8 << 20;

/// 🔴 第二十轮评审 P1 正向验收：真实签发（真 CreateMPU）→ 预签名分片直传 →
/// status/ListParts → complete（If-None-Match + 整文件回读摘要）→ PG 建行。
/// 内容随机种子保证每次运行摘要唯一，不命中秒传索引。
/// 签发要按配置冻结加密参数；没有附件密钥时 `freeze_crypto` 直接失败（fail-closed）。
fn test_config() -> privchat::config::ServerConfig {
    privchat::config::ServerConfig {
        attachment_keys: privchat::config::AttachmentKeys(vec![(
            1,
            "WlpaWlpaWlpaWlpaWlpaWlpaWlpaWlpaWlpaWlpaWlo".to_string(),
        )]),
        ..privchat::config::ServerConfig::default()
    }
}

#[tokio::test]
async fn live_forward_chain_issue_to_pg_row() {
    let Some(env) = live_env() else { return };
    ensure_bucket(&env).await;
    let rig = make_rig(&env).await;
    let pool = rig.pool.clone();
    run_with_cleanup(&pool, async move {
        let seed: u8 = rand::random();
        let mut plaintext = part_data(seed, PART_SIZE);
        plaintext[0] = seed; // 随机种子落首字节，整文件摘要唯一
        plaintext.extend_from_slice(&part_data(seed.wrapping_add(1), PART_SIZE));
        plaintext.extend_from_slice(&part_data(seed.wrapping_add(2), 100 << 10));
        let plaintext_size = plaintext.len() as i64;
        let plaintext_digest = sha256_hex(&plaintext);

        // ① 真实签发：真 CreateMultipartUpload，冻结字段一次写成。
        let resp = issue_chunked_upload_token(
            &services(&rig),
            UPLOADER,
            req(plaintext_size, &plaintext_digest),
        )
        .await
        .expect("真实签发应成功");
        assert_eq!(resp.transport.as_deref(), Some("s3_multipart_v1"));

        // 🔴 分片几何按**密文**长度算，不按明文。上传的也是密文——这条链路上传的
        // 每一个字节都是封装之后的，明文只用来算判重键和最后的身份复核。
        // 早先这里按明文切片，服务端按密文收，于是最后一片总差 36 + 32×块数 个字节。
        let total_size = resp.total_size.expect("签发必须下发密文总长");
        let chunk_plain_size = resp.chunk_plain_size.expect("签发必须下发分块几何");
        let key = base64::Engine::decode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            &test_config().attachment_keys.0[0].1,
        )
        .expect("测试密钥必须是 base64url");
        let sealed_blob = privchat_protocol::attachment_crypto::encrypt_attachment_with_chunk_size(
            &plaintext,
            &key,
            resp.attachment_key.as_ref().expect("签发必须下发密钥").key_id,
            chunk_plain_size,
        )
        .expect("封装");
        assert_eq!(
            sealed_blob.len() as u64,
            total_size,
            "🔴 客户端封出的长度必须等于服务端签下的 total_size"
        );
        let sealed_digest = sha256_hex(&sealed_blob);

        let (part_size, total_parts) = chunked_upload::s3_part_geometry(total_size);
        assert_eq!((part_size, total_parts), (PART_SIZE as u64, 3));
        let token = resp.upload_token.expect("token");
        let upload_id = token.split('.').next().expect("upload id").to_string();

        // 按服务端几何切密文，而不是切明文。
        let parts: Vec<Vec<u8>> = (0..total_parts)
            .map(|i| {
                let start = i as usize * part_size as usize;
                let end = ((start + part_size as usize) as u64).min(total_size) as usize;
                sealed_blob[start..end].to_vec()
            })
            .collect();

        // ② part-url：批量签发真实预签名（3 片一次）。
        let items: Vec<serde_json::Value> = parts
            .iter()
            .enumerate()
            .map(|(i, data)| {
                serde_json::json!({
                    "part_number": i as u32 + 1,
                    "content_length": data.len() as u64,
                    "checksum_sha256_hex": sha256_hex(data),
                })
            })
            .collect();
        let (status, json) = call(
            &rig,
            Request::builder()
                .method("POST")
                .uri("/api/app/files/part-url")
                .header("X-Upload-Token", &token)
                .header("Content-Type", "application/json")
                .body(Body::from(serde_json::json!({ "parts": items }).to_string()))
                .expect("build part-url"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "part-url 必须放行：{json}");

        // ③ 预签名直传：照抄 required_headers（客户端口径）。
        for (i, data) in parts.iter().enumerate() {
            let part = &json["data"]["parts"][i];
            let url = part["url"].as_str().expect("url");
            let mut put = reqwest::Client::new().put(url).body(data.to_vec());
            if let Some(headers) = part["required_headers"].as_object() {
                for (k, v) in headers {
                    put = put.header(k.as_str(), v.as_str().expect("header value"));
                }
            }
            let resp = put.send().await.expect("PUT 分片");
            let st = resp.status();
            let body = resp.text().await.unwrap_or_default();
            assert!(st.is_success(), "分片 {} 直传失败: HTTP {} body={body}", i + 1, st.as_u16());
        }

        // ④ status：真实 ListParts 换算，三片齐 → completed。
        let (status, json) = call(
            &rig,
            Request::builder()
                .method("GET")
                .uri("/api/app/files/status")
                .header("X-Upload-Token", &token)
                .body(Body::empty())
                .expect("build status"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["data"]["received_bytes"], total_size);
        assert_eq!(json["data"]["missing"].as_array().expect("missing").len(), 0);

        // ⑤ complete：If-None-Match complete + 整文件回读摘要核对 + PG 建行。
        let (status, json) = call(
            &rig,
            Request::builder()
                .method("POST")
                .uri("/api/app/files/complete")
                .header("X-Upload-Token", &token)
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"encryption_version":0}"#))
                .expect("build complete"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "complete 必须成功：{json}");
        let file_id: i64 = json["data"]["file_id"].as_i64().expect("file_id");
        assert!(file_id > 0);

        // ⑥ 建行核对 + 对象回读身份一致。
        // 身份字段都在对象行上（引用行只留 object_id）。
        let (row_sealed_sha, row_plaintext_sha, row_uploader): (String, String, i64) =
            sqlx::query_as(
                "SELECT o.sealed_sha256, o.plaintext_sha256, u.uploader_id \
                 FROM privchat_file_uploads u \
                 JOIN privchat_attachment_objects o ON o.object_id = u.object_id \
                 WHERE u.file_id = $1",
            )
            .bind(file_id)
            .fetch_one(&*rig.pool)
            .await
            .expect("建行必须在");
        // 两个摘要各司其职，混用过一次就再也发现不了：密文摘要证明桶里那串字节没被
        // 动过，明文摘要才是判重键、也才是服务端解密回读之后重算出来的身份。
        assert_eq!(
            row_sealed_sha, sealed_digest,
            "对象行的密文摘要 = 服务端回读算出的整文件摘要"
        );
        assert_eq!(
            row_plaintext_sha, plaintext_digest,
            "对象行的明文摘要 = 申请时冻结的那个"
        );
        assert_eq!(row_uploader, UPLOADER as i64);

        // 收尾：删 PG 行 + 删桶内对象（对 ETag 条件删；MinIO 上条件被忽略，
        // 这里是测试清理不是安全验收——条件删除安全由判据 29/33 与放行后端保证）。
        sqlx::query("DELETE FROM privchat_file_uploads WHERE file_id = $1")
            .bind(file_id)
            .execute(&*rig.pool)
            .await
            .expect("删测试行");
        let reference = privchat::service::numbered_parts::UploadReference {
            bucket: env.bucket.clone(),
            // 🔴 manifest 里的 final_key 已经是**完整对象 key**（`path_prefix` 在
            // `object_key()` 那步就拼进去了）。这里再拼一次 PREFIX 会得到
            // `files/files/files/...`，head 自然找不到——而原来的清理代码把
            // 「找不到」当成「没什么可清」，静默跳过。
            final_key: manifest_final_key(&rig, &upload_id),
            provider_upload_id: String::new(),
        };
        // 🔴 清理必须是断言，不能是「拿得到就删」。
        //
        // 原来写成 `if let Ok(Some(head)) = head(...)`：head 报错或返回 None 时整段
        // 连同后面的断言一起被跳过，测试照样绿，而 16MB 的对象留在桶里。实测就是
        // 这样——三个用例全过，桶里多一个。测试自己漏掉的东西，没有第二道防线。
        let head = rig
            .backend
            .head(&reference)
            .await
            .unwrap_or_else(|e| panic!("清理前 head 失败 key={} err={e}", reference.final_key))
            .unwrap_or_else(|| panic!("清理前对象不存在 key={}", reference.final_key));
        rig.backend
            .delete_if_match(&reference, &head.etag)
            .await
            .unwrap_or_else(|e| panic!("删除失败 key={} err={e}", reference.final_key));
        assert!(
            rig.backend.head(&reference).await.unwrap().is_none(),
            "清理后对象仍在 key={}",
            reference.final_key
        );
    })
    .await;
}

fn manifest_final_key(rig: &Rig, upload_id: &str) -> String {
    let root = rig.state.file_service.upload_session_root().expect("session root");
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root.join("chunked").join(upload_id).join("manifest.json"))
            .expect("read manifest"),
    )
    .expect("parse manifest");
    manifest["final_key"].as_str().expect("final_key").to_string()
}

// ================= 2. abort：真实 AbortMPU + ListParts 确认 + 目录清理 =================

/// 传一片后 abort：真实 MPU 被清（ListParts → NoSuchUpload）、无 final 对象、
/// 会话目录删除。全程无桶内残留。
#[tokio::test]
async fn live_abort_cleans_real_mpu_and_session() {
    let Some(env) = live_env() else { return };
    ensure_bucket(&env).await;
    let rig = make_rig(&env).await;
    let pool = rig.pool.clone();
    run_with_cleanup(&pool, async move {
        let seed: u8 = rand::random();
        let p1 = part_data(seed, PART_SIZE);
        let p2 = part_data(seed.wrapping_add(1), PART_SIZE);
        let full: Vec<u8> = p1.iter().chain(&p2).copied().collect();
        let total = full.len() as i64;
        let resp = issue_chunked_upload_token(&services(&rig), UPLOADER, req(total, &sha256_hex(&full)))
            .await
            .expect("签发");
        let token = resp.upload_token.expect("token");
        let upload_id = token.split('.').next().expect("upload id").to_string();
        // abort 会删会话目录：先读出 final_key 供事后核验。
        let final_key = manifest_final_key(&rig, &upload_id);

        // 只传第 1 片。
        let body = serde_json::json!({ "parts": [{
            "part_number": 1,
            "content_length": p1.len() as u64,
            "checksum_sha256_hex": sha256_hex(&p1),
        }] });
        let (status, json) = call(
            &rig,
            Request::builder()
                .method("POST")
                .uri("/api/app/files/part-url")
                .header("X-Upload-Token", &token)
                .header("Content-Type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("build part-url"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let url = json["data"]["parts"][0]["url"].as_str().expect("url");
        let mut put = reqwest::Client::new().put(url).body(p1.clone());
        if let Some(headers) = json["data"]["parts"][0]["required_headers"].as_object() {
            for (k, v) in headers {
                put = put.header(k.as_str(), v.as_str().expect("header value"));
            }
        }
        assert!(put.send().await.expect("PUT").status().is_success());

        // abort。
        let (status, json) = call(
            &rig,
            Request::builder()
                .method("POST")
                .uri("/api/app/files/abort")
                .header("X-Upload-Token", &token)
                .body(Body::empty())
                .expect("build abort"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "abort 必须成功：{json}");

        // 真实确认：MPU 已彻底关闭，无 final 对象，会话目录删除。
        let reference = privchat::service::numbered_parts::UploadReference {
            bucket: env.bucket.clone(),
            final_key,
            provider_upload_id: String::new(),
        };
        assert!(rig.backend.head(&reference).await.unwrap().is_none(), "abort 不得产生 final 对象");
        let root = rig.state.file_service.upload_session_root().expect("session root");
        assert!(!root.join("chunked").join(&upload_id).exists(), "abort 后会话目录必须删除");
    })
    .await;
}

// ================= 3. 扫描恢复：过期会话经真实接线被扫描器清掉 =================

/// 判据 20 的真实版：签发后不传任何片，把会话改成过期，`sweep_expired_s3`
/// 持生产接线 → 真实 abort（幂等）+ HEAD 空 → 删目录，桶内无残留。
#[tokio::test]
async fn live_scanner_cleans_expired_session_with_real_wiring() {
    let Some(env) = live_env() else { return };
    ensure_bucket(&env).await;
    let rig = make_rig(&env).await;
    let pool = rig.pool.clone();
    run_with_cleanup(&pool, async move {
        let seed: u8 = rand::random();
        let p1 = part_data(seed, PART_SIZE);
        let full = p1.clone();
        let resp = issue_chunked_upload_token(
            &services(&rig),
            UPLOADER,
            req(full.len() as i64, &sha256_hex(&full)),
        )
        .await
        .expect("签发");
        let token = resp.upload_token.expect("token");
        let upload_id = token.split('.').next().expect("upload id").to_string();

        // 改成过期。
        let root = rig.state.file_service.upload_session_root().expect("session root");
        let manifest_path = root.join("chunked").join(&upload_id).join("manifest.json");
        let mut m: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest_path).expect("read")).expect("parse");
        m.as_object_mut()
            .expect("object")
            .insert("expires_at".into(), serde_json::json!(1));
        std::fs::write(&manifest_path, m.to_string()).expect("rewrite");

        // 与 server.rs 扫描循环同一口径的接线。
        let wiring = rig.state.file_service.s3_direct().expect("接线必须存在");
        let removed = chunked_upload::sweep_expired_s3(
            &root,
            Some(&wiring.backend),
            Some(&wiring.probe),
            &rig.state.file_service,
        )
        .await;
        assert_eq!(removed, 1, "真实接线下扫描必须清掉过期 S3 会话");
        assert!(!root.join("chunked").join(&upload_id).exists(), "目录必须删除");
        assert!(
            std::fs::read_dir(root.join("s3-anchors")).map(|rd| rd.count()).unwrap_or(0) == 0,
            "锚点不得残留"
        );
    })
    .await;
}

#[tokio::test]
async fn live_owned_open_replays_exact_command_and_rejects_conflicts() {
    use privchat_internal::file_open::{NewSession, Open, S3};
    let Some(env) = live_env() else { return };
    ensure_bucket(&env).await;
    let mut source = source_config(&env, 1, Some(S3));
    source.path_prefix = Some("owner-test".into());
    let wiring = S3DirectUploadWiring::from_source(&source).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(chunked_upload::chunked_root(root)).unwrap();
    std::fs::create_dir_all(root.join("open-claims")).unwrap();
    let ids = chunked_upload::new_session_ids();
    let token = format!("{}.{}", ids.upload_id, ids.secret);
    let cmd = Open {
        epoch: uuid::Uuid::new_v4(),
        generation: 1,
        issued: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
        node: "file-a".into(),
        ids,
        input: NewSession {
            uploader_id: 23,
            reserved_file_id: 121,
            plaintext_sha256: "ab".repeat(32),
            plaintext_size: 100,
            total_size: 168,
            format_version: 1,
            encryption_key_id: 1,
            chunk_plain_size: 65536,
            file_type: "image".into(),
            business_type: "message".into(),
            filename: "test.png".into(),
            mime_type: "image/png".into(),
            transport: S3.into(),
            s3: None,
        },
    };
    let wire = cmd.encode().unwrap();
    let digest = sha2::Sha256::digest(&wire).into();
    let first = wiring.open_owned(root, Open::decode(&wire).unwrap(), digest).await.unwrap();
    let retry = wiring.open_owned(root, Open::decode(&wire).unwrap(), digest).await.unwrap();
    assert_eq!(first, retry);
    assert_eq!(first.len(), 24);
    assert!(wiring.open_owned(root, Open::decode(&wire).unwrap(), [0; 32]).await.is_err());
    let mut proxy = wire.to_vec();
    assert_eq!(proxy.pop(), Some(b'S'));
    assert!(wiring.open_owned(root, Open::decode(&proxy).unwrap(), digest).await.is_err());
    let session = chunked_upload::ChunkedSession::open(root, &token).unwrap();
    let (_, _, reference) = privchat_file::s3_control::s3_reference_of(session.manifest()).unwrap();
    wiring.backend.abort(&reference).await.unwrap();
    assert_eq!(reference.final_key, format!("owner-test/images/ab/ab/{}-121.bin", "ab".repeat(32)));
}
