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

use crate::rpc::error::{RpcError, RpcResult};
use crate::rpc::RpcServiceContext;
use privchat_logic::privacy::profile::Failure;
use privchat_protocol::rpc::account::user::AccountUserDetailRequest;
use serde_json::Value;

/// 处理 获取用户详情 请求
///
/// 通过 user_id 获取用户完整信息
/// 必须提供来源（source）和来源ID（source_id）进行权限验证
/// 来源类型定义见 `privchat_protocol::rpc::account::user::DetailSourceType`
pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    let request: AccountUserDetailRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("请求参数格式错误: {}", e)))?;
    let viewer = crate::rpc::get_current_user_id(&ctx)?;
    let target = request.target_user_id;
    crate::regional::barrier()
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    let reads = services.channel_service.entity_reads();
    let (response, grant) = reads
        .profile_detail(
            viewer,
            request,
            services.privacy_service.as_ref(),
            crate::infra::next_message_id,
        )
        .await
        .map_err(|e| match e {
            Failure::Missing => RpcError::not_found(format!("User '{}' not found", target)),
            Failure::Invalid(message) => RpcError::validation(message),
            Failure::Probe => RpcError::internal("profile visibility unavailable"),
            Failure::Access(e @ crate::error::ServerError::ServiceUnavailable(_)) => {
                RpcError::from(e)
            }
            Failure::Access(e) => RpcError::forbidden(format!("Access denied: {}", e)),
            Failure::Read(e) => {
                tracing::error!("Failed to get user profile: {}", e);
                RpcError::internal("Database error")
            }
        })?;
    if let Err(e) = services.cache_manager.save_profile_view_grant(&grant).await {
        tracing::warn!("Failed to cache profile view grant: {}", e);
    }
    Ok(response)
}
