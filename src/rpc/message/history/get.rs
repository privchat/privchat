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

    let user_id = crate::rpc::get_current_user_id(&ctx)?;
    if channel_id == 0 || channel_id > i64::MAX as u64 {
        return Err(RpcError::not_found("消息不存在".to_string()));
    }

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
