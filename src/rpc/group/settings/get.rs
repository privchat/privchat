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
use privchat_protocol::rpc::group::settings::GroupSettingsGetResponse;
use serde_json::Value;

/// 处理 获取群设置 请求
///
/// RPC: group/settings/get
///
/// 请求参数：
/// ```json
/// {
///   "group_id": "group_123",
///   "user_id": "alice"  // 请求者ID（需验证是否为群成员）
/// }
/// ```
///
/// 响应：
/// ```json
/// {
///   "group_id": "group_123",
///   "settings": {
///     "join_need_approval": false,
///     "member_can_invite": false,
///     "all_muted": false,
///     "max_members": 500,
///     "announcement": "欢迎加入群组",
///     "description": "技术交流群",
///     "created_at": "2026-01-01T00:00:00Z",
///     "updated_at": "2026-01-10T00:00:00Z"
///   }
/// }
/// ```
pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    tracing::debug!("🔧 处理 获取群设置 请求: {:?}", body);

    // 解析参数
    // 兼容数字与字符串两种形态(typed FFI 客户端发数字,老客户端发字符串)
    let group_id = match body.get("group_id") {
        Some(Value::String(s)) => s.parse::<u64>().ok(),
        Some(v) => v.as_u64(),
        None => None,
    }
    .ok_or_else(|| RpcError::validation("group_id is required".to_string()))?;

    // 从 ctx 获取当前用户 ID
    let user_id = crate::rpc::get_current_user_id(&ctx)?;

    let settings = services.channel_service.entity_reads()
        .group_settings(group_id, user_id).await
        .map_err(|_| RpcError::from(crate::error::ServerError::ServiceUnavailable(
            "group settings unavailable".into(),
        )))?
        .ok_or_else(|| RpcError::forbidden("您不是有效群成员"))?;
    serde_json::to_value(GroupSettingsGetResponse { group_id, settings })
        .map_err(|e| RpcError::internal(e.to_string()))
}
