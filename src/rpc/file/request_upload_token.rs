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

//! RPC: 请求上传许可

use serde_json::Value;

use crate::rpc::{RpcContext, RpcError, RpcResult, RpcServiceContext};
use crate::service::FileType;
use privchat_protocol::rpc::{FileRequestUploadTokenRequest, FileRequestUploadTokenResponse};

/// 请求上传 token
pub async fn request_upload_token(
    services: RpcServiceContext,
    params: Value,
    ctx: RpcContext,
) -> RpcResult<Value> {
    // ✨ 使用协议层类型自动反序列化
    let request: FileRequestUploadTokenRequest = serde_json::from_value(params)
        .map_err(|e| RpcError::validation(format!("请求参数格式错误: {}", e)))?;

    // uploader 必须取自鉴权 session，绝不信客户端传的 user_id（TS SDK 传 0，且客户端
    // 伪造 uploader 会让 send 校验 file 所有权失效）。这也是 web 发文件失败的根因。
    let user_id = crate::rpc::get_current_user_id(&ctx)?;
    let narrowed = super::request_chunked_upload_token::ChunkedTokenServices {
        file_service: &services.file_service,
        upload_token_service: &services.upload_token_service,
        file_api_base_url: services.config.file_api_base_url.as_deref(),
        attachment_key: super::current_attachment_key(&services.config),
        config: &services.config,
    };
    let response = issue_whole(&narrowed, user_id, request).await?;
    serde_json::to_value(response).map_err(|e| RpcError::internal(e.to_string()))
}

pub async fn issue_whole(
    services: &super::request_chunked_upload_token::ChunkedTokenServices<'_>,
    user_id: u64,
    request: FileRequestUploadTokenRequest,
) -> RpcResult<FileRequestUploadTokenResponse> {
    let file_type_str = &request.file_type;
    let file_size = request.plaintext_size;
    let mime_type = request.mime_type;
    let business_type = request.business_type;
    let filename = request.filename;

    let file_type = FileType::from_str(file_type_str)
        .ok_or_else(|| RpcError::validation(format!("无效的文件类型: {}", file_type_str)))?;

    tracing::debug!(
        "📥 用户 {} 请求上传许可: 类型={}, 大小={} bytes, 业务={}",
        user_id,
        file_type_str,
        file_size,
        business_type
    );

    // ---- §8.2 单一数据面：整包端点属于内置面（第三十轮修订，判据 35）----
    // 🔴 最先校验，与分片 token 同口径：S3 面下整包一律拒绝，不接收字节、不建会话。
    // 判定复用 select_transport 的数据面判据（whole_file_allowed），不在这里另写一份。
    crate::service::chunked_upload::whole_file_allowed(
        &crate::service::chunked_upload::S3DirectGate {
            open: services.file_service.s3_direct().is_some()
                || services.file_service.independent_s3(),
        },
    )
    .map_err(|_| {
        RpcError::validation(
            "不支持该上传模式：服务端已配置 S3 直传，客户端必须声明 s3_multipart_v1".to_string(),
        )
    })?;

    let (max_size, digest) = privchat_file::admission::whole(
        &file_type,
        file_size,
        filename.as_deref(),
        request.plaintext_sha256.as_deref(),
    )
    .map_err(super::admission_error)?;

    use privchat_logic::file_upload::prepare::{Mode, Prepared, Request};
    let frozen = super::freeze_crypto(services.config, file_size).map_err(RpcError::internal)?;
    let trace = crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4);
    let prepared = services
        .prepare(
            trace,
            Request {
                user: user_id,
                kind: file_type,
                max_size,
                filename,
                business_type,
                mode: Mode::Whole,
                identity: super::upload_identity(&frozen, file_size, digest, mime_type),
            },
        )
        .await?;
    match prepared {
        Prepared::Reservation {
            file,
            sha256,
            kind,
            filename,
            business_type,
            mime_type,
            ..
        } => {
            let input = frozen.reserve(privchat_file::plan::Reservation {
                user: user_id,
                file,
                kind,
                sha256,
                business_type,
                filename,
                mime_type,
                transport: privchat_internal::file_open::WHOLE.into(),
            });
            let issued = services
                .file_service
                .create_upload_session(input, trace)
                .await?;
            frozen
                .whole_response(issued, services.attachment_key.clone(), max_size)
                .map_err(RpcError::internal)
        }
        Prepared::Credential {
            token,
            expires_at,
            already_exists,
            upload_url,
        } => Ok(FileRequestUploadTokenResponse {
            attachment_key: super::current_attachment_key(&services.config),
            chunk_plain_size: Some(frozen.chunk_plain_size),
            total_size: Some(frozen.sealed_size as u64),
            token,
            upload_url: upload_url.ok_or_else(|| RpcError::internal("missing whole upload URL"))?,
            already_exists,
            file_id: String::new(),
            expires_at: Some(expires_at),
            max_size: Some(max_size),
            upload_plan: None,
        }),
    }
}
