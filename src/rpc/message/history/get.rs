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
use privchat_logic::history_page::Request;
use serde_json::{json, Value};

/// 处理 获取历史消息 请求
///
/// ✨ 从数据库获取完整的历史消息（不再使用内存缓存）
pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    // 解析参数
    let channel_id = body
        .get("channel_id")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| RpcError::validation("channel_id is required (must be u64)".to_string()))?;

    // MESSAGE_HISTORY_AND_SEARCH spec §3：读路径成员鉴权。此前 handler 拿到 ctx
    // 但从未校验，任意登录用户可拉任意会话历史（P0 越权）。非成员/频道不存在
    // 统一 not_found，不泄露频道存在性。
    let user_id = crate::rpc::get_current_user_id(&ctx)?;
    crate::rpc::ensure_channel_visible(services.channel_service.as_ref(), channel_id, user_id)
        .await?;

    let limit = body
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 100) as u8;
    let cursor = body.get("before_server_message_id").and_then(Value::as_u64);
    let page = super::read_page(
        &services,
        Request::older(user_id, channel_id, cursor, limit),
    )
    .await?;
    Ok(json!({
        "total": page.before.len(),
        "has_more": page.more_before,
        "snapshot_latest_message_pts": page.head.map(|h|h.0),
        "snapshot_latest_message_id": page.head.map(|h|h.1),
        "messages": page.before,
    }))
}
