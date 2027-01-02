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
use crate::service::file_service::FileService;
use crate::service::upload_token_service::UploadTokenService;
use privchat_file::preflight::{Plan, Policy};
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

use privchat_logic::file_upload::prepare::{self, Prepared};

impl ChunkedTokenServices<'_> {
    pub(super) fn policy(&self) -> Policy {
        Policy {
            s3: privchat_file::chunked_upload::S3DirectGate {
                open: self.file_service.independent_s3() || self.file_service.s3_direct().is_some(),
            },
            key_id: self.config.attachment_keys.first().map(|(id, _)| *id),
        }
    }

    pub(super) async fn prepare(
        &self,
        trace: uuid::Uuid,
        user: u64,
        request: privchat_internal::file_upload::UploadAdmission,
    ) -> RpcResult<Prepared> {
        let authority = self.file_service.authority(trace)?;
        prepare::prepare(
            &authority,
            self.upload_token_service,
            self.file_service.private_completion(),
            self.file_api_base_url,
            user,
            request,
        )
        .await
        .map_err(|e| match e {
            prepare::Error::Invalid(message) => RpcError::validation(message),
            prepare::Error::Placement(e) => RpcError::from(crate::error::ServerError::from(e)),
            _ => RpcError::internal(e.to_string()),
        })
    }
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
    let Plan {
        admission,
        frozen,
        transport,
    } = services
        .policy()
        .chunked(request)
        .map_err(super::preflight_error)?;
    let trace = crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4);
    let prepared = services.prepare(trace, user_id, admission).await?;
    let (input, upload_url, reserved_file_id) = match prepared {
        Prepared::Credential {
            token,
            already_exists: true,
            ..
        } => {
            return Ok(FileRequestChunkedUploadTokenResponse {
                attachment_key: services.attachment_key.clone(),
                already_exists: true,
                claim_token: Some(token),
                ..Default::default()
            });
        }
        Prepared::Credential { .. } => {
            return Err(RpcError::internal("invalid chunked credential"))
        }
        Prepared::Reservation {
            reservation,
            upload_url,
        } => {
            let file = reservation.file;
            (frozen.reserve(reservation), upload_url, file)
        }
    };
    let issued = services
        .file_service
        .create_upload_session(input, trace)
        .await?;

    tracing::info!(
        "🎫 分片上传会话已建 upload_id={} 用户={} 大小={} 预留 file_id={}",
        issued.upload_id,
        user_id,
        frozen.sealed_size,
        reserved_file_id
    );

    frozen
        .chunked_response(
            issued,
            services.attachment_key.clone(),
            upload_url,
            transport.selected.into(),
            transport.declared,
        )
        .map_err(RpcError::internal)
}
