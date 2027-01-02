// Copyright 2024 Shanghai Boyu Information Technology Co., Ltd.
// https://privchat.dev
//
// Author: zoujiaqing <zoujiaqing@gmail.com>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! RPC: 申请**分片**上传 token（RESUMABLE_UPLOAD_SPEC §2）。
//!
//! 与 `file/request_upload_token` 是两个接口：调了这条就是要分片，调不通直接报错，
//! 不会静默退化成整包。

use serde_json::Value;

use crate::rpc::{RpcContext, RpcError, RpcResult, RpcServiceContext};
use crate::service::chunked_upload::{
    select_transport, S3DirectGate,
};
use crate::service::file_service::FileService;
use crate::service::upload_token_service::UploadTokenService;
use crate::service::FileType;
use privchat_protocol::rpc::{
    FileRequestChunkedUploadTokenRequest, FileRequestChunkedUploadTokenResponse,
};

/// 签发分片上传 token 所需的窄依赖（把生产接线从 `RpcServiceContext` 里剥出来，
/// 让测试能直接驱动，见 `tests/chunked_token_negotiation_test.rs`）。
pub struct ChunkedTokenServices<'a> {
    pub file_service: &'a FileService,
    pub upload_token_service: &'a UploadTokenService,
    pub file_api_base_url: Option<&'a str>,
    /// 本次上传该用的全站加密密钥。`None` = 服务端未配置——那不是"客户端自己看着办"，
    /// 而是签发必须直接失败（见 `freeze_crypto`）。
    pub attachment_key: Option<privchat_protocol::rpc::file::upload::AttachmentKey>,
    /// 冻结加密参数要读它。
    pub config: &'a crate::config::ServerConfig,
}

pub async fn request_chunked_upload_token(
    services: RpcServiceContext,
    params: Value,
    ctx: RpcContext,
) -> RpcResult<Value> {
    let request: FileRequestChunkedUploadTokenRequest = serde_json::from_value(params)
        .map_err(|e| RpcError::validation(format!("请求参数格式错误: {}", e)))?;
    let user_id = crate::rpc::get_current_user_id(&ctx)?;

    let narrowed = ChunkedTokenServices {
        attachment_key: super::current_attachment_key(&services.config),
        file_service: &services.file_service,
        upload_token_service: &services.upload_token_service,
        file_api_base_url: services.config.file_api_base_url.as_deref(),
        config: &services.config,
    };
    let response = issue_chunked_upload_token(&narrowed, user_id, request).await?;
    serde_json::to_value(response).map_err(|e| RpcError::internal(format!("序列化响应失败: {}", e)))
}

/// 签发的真实接线（RESUMABLE_UPLOAD_SPEC §2.2/§8.2）：参数校验 → 🔴 协商集合校验与
/// 模式选择（**在秒传预检之前**，见下）→ 秒传 → 建会话。RPC 层只做解码与身份提取。
pub async fn issue_chunked_upload_token(
    services: &ChunkedTokenServices<'_>,
    user_id: u64,
    request: FileRequestChunkedUploadTokenRequest,
) -> RpcResult<FileRequestChunkedUploadTokenResponse> {
    let file_type = FileType::from_str(&request.file_type)
        .ok_or_else(|| RpcError::validation(format!("无效的文件类型: {}", request.file_type)))?;
    let (max_size, sha256) = privchat_file::admission::chunked(
        &file_type, request.plaintext_size, request.filename.as_deref(),
        &request.plaintext_sha256, &request.business_type,
    ).map_err(super::admission_error)?;

    // ---- §8.2 单一数据面模式选择（第二十轮：配置单选，禁回退/兜底）----
    // 🔴 校验在秒传预检之前：同一非法请求不会因文件是否已存在而一会儿成功一会儿失败。
    // 规则由 select_transport 自身强制（不靠注释）：配了 S3 则只认 s3_multipart_v1
    // 声明（未声明直接报「不支持该上传模式」，绝不静默改走内置服务）；没配则隐式/
    // 声明 proxy，集合存在必含 proxy_offset_v1。没有阈值、没有能力协商、没有切换。
    let declared_transports = request.supported_upload_transports.is_some();
    let independent_s3 = services.file_service.independent_s3();
    let s3_wiring = services.file_service.s3_direct();
    let transport = select_transport(
        request.supported_upload_transports.as_deref(),
        &S3DirectGate {
            open: independent_s3 || s3_wiring.is_some(),
        },
    )
    .map_err(|e| match e {
        crate::service::chunked_upload::TransportSelectError::ServerS3Only => RpcError::validation(
            "不支持该上传模式：服务端已配置 S3 直传，客户端必须声明 s3_multipart_v1".to_string(),
        ),
        crate::service::chunked_upload::TransportSelectError::SetMissingProxy => {
            RpcError::validation("supported_upload_transports 必须包含 proxy_offset_v1".to_string())
        }
    })?
    .to_string();

    // 服务端冻结本次上传的加密参数（格式、密钥、分块几何、密文大小）。
    //
    // 🔴 在秒传预检**之前**冻结：命中要发 claim token、未命中要发上传 token，两条路
    // 都需要这组参数，放在分支里会漏掉一边。
    let frozen = super::freeze_crypto(services.config, request.plaintext_size)
        .map_err(RpcError::internal)?;
    let attachment_format_version = frozen.format_version;
    let attachment_key_id = Some(frozen.encryption_key_id);
    let chunk_plain_size = frozen.chunk_plain_size;
    let sealed_size = Some(frozen.sealed_size);

    // ---- 2.1 秒传预检：命中就回 claim_token，不建任何目录（协商校验已在它之前）----
    let trace = crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4);
    if !request.force_upload {
        let hit = services
            .file_service
            .attachment_exists_at(&sha256, trace)
            .await
            .map_err(RpcError::from)?;
        if hit {
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            // 复用整包那条路径的秒传签发逻辑：一张 purpose=ClaimExisting 的 token。
            let (claim_token, _, _) = services
                .upload_token_service
                .issue(
                    now_secs,
                    user_id,
                    file_type,
                    max_size,
                    request.business_type.clone(),
                    request.filename.clone(),
                    crate::service::upload_token_service::UploadIdentity {
                        plaintext_sha256: Some(sha256.clone()),
                        plaintext_size: Some(request.plaintext_size),
                        declared_size: sealed_size,
                        mime_type: Some(request.mime_type.clone()),
                        format_version: Some(attachment_format_version),
                        encryption_key_id: attachment_key_id,
                        chunk_plain_size: Some(chunk_plain_size),
                    },
                    crate::service::upload_token_service::UploadTokenPurpose::ClaimExisting,
                    None,
                )
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            let response = FileRequestChunkedUploadTokenResponse {
                attachment_key: services.attachment_key.clone(),
                already_exists: true,
                claim_token: Some(claim_token),
                ..Default::default()
            };
            return Ok(response);
        }
    }

    // ---- 2.2 建会话 ----
    let upload_url = services
        .file_api_base_url
        .filter(|base_url| !base_url.trim().is_empty())
        .map(|base_url| format!("{}/files", base_url.trim_end_matches('/')));
    if upload_url.is_none() && !services.file_service.private_completion() {
        return Err(RpcError::internal("缺少配置: file_api_base_url，拒绝签发上传 token".to_string()));
    }

    let reserved_file_id = services.file_service.allocate_upload(trace).await?;
    let input = frozen.reserve(privchat_file::plan::Reservation {
        user: user_id,
        file: reserved_file_id,
        kind: file_type,
        sha256,
        business_type: request.business_type,
        filename: request.filename,
        mime_type: request.mime_type,
        transport: transport.clone(),
    });
    let issued =
        services.file_service.create_upload_session(input, trace).await?;

    tracing::info!(
        "🎫 分片上传会话已建 upload_id={} 用户={} 大小={} 预留 file_id={}",
        issued.upload_id,
        user_id,
        frozen.sealed_size,
        reserved_file_id
    );

    frozen.chunked_response(
        issued, services.attachment_key.clone(), upload_url, transport, declared_transports,
    ).map_err(RpcError::internal)
}
