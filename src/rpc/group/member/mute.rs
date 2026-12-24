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
use privchat_protocol::rpc::group::member::GroupMemberMuteRequest;
use serde_json::{json, Value};

/// 处理 禁言成员 请求
pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    tracing::debug!("🔧 处理 禁言成员 请求: {:?}", body);

    // ✨ 使用协议层类型自动反序列化
    let mut request: GroupMemberMuteRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("请求参数格式错误: {}", e)))?;

    // 从 ctx 填充 operator_id
    request.operator_id = crate::rpc::get_current_user_id(&ctx)?;

    let group_id = request.group_id;
    let operator_id = request.operator_id;
    let user_id = request.user_id;
    let mute_duration = request.mute_duration;

    // 计算禁言到期时间
    let invalid_duration = || RpcError::validation("禁言时长超出范围".to_string());
    let duration = if mute_duration > 0 {
        i64::try_from(mute_duration)
            .ok()
            .and_then(chrono::Duration::try_seconds)
            .ok_or_else(invalid_duration)?
    } else {
        chrono::Duration::days(365 * 100)
    };
    let mute_until = chrono::Utc::now()
        .checked_add_signed(duration)
        .ok_or_else(invalid_duration)?;

    // 调用 Channel 服务禁言成员
    // 权限矩阵（MEMBER_MUTE）：群主>管理员>成员；不能操作自己/群主。
    {
        let channel = services
            .channel_service
            .get_channel(&group_id)
            .await
            .map_err(|e| RpcError::not_found(format!("Group not found: {}", e)))?;
        let operator_member = channel
            .members
            .get(&operator_id)
            .ok_or_else(|| RpcError::forbidden("操作者不是群成员".to_string()))?;
        let target_member = channel
            .members
            .get(&user_id)
            .ok_or_else(|| RpcError::not_found("目标用户不是群成员".to_string()))?;
        crate::model::channel::can_moderate_mute(
            operator_id,
            user_id,
            operator_member.role,
            target_member.role,
        )
        .map_err(|msg| RpcError::forbidden(msg.to_string()))?;
    }

    match services
        .channel_service
        .moderate_member(group_id, user_id, operator_id, Some(mute_until))
        .await
    {
        Ok(()) => {
            tracing::debug!(
                "✅ 成功禁言成员: group={}, user={}, duration={}秒",
                group_id,
                user_id,
                mute_duration
            );
            // 返回禁言到期时间戳（毫秒），0 表示永久禁言
            let muted_until_ts = if mute_duration > 0 {
                mute_until.timestamp_millis() as u64
            } else {
                0 // 永久禁言
            };
            Ok(json!(muted_until_ts))
        }
        Err(e) => {
            tracing::error!(
                "❌ 禁言成员失败: group={}, user={}, error={}",
                group_id,
                user_id,
                e
            );
            Err(RpcError::internal(format!("禁言成员失败: {}", e)))
        }
    }
}
