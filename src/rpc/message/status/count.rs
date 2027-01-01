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

use crate::rpc::error::RpcResult;
use crate::rpc::RpcServiceContext;
use serde_json::{json, Value};

/// 处理 消息计数 请求
pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    tracing::debug!("🔧 处理 消息计数 请求: {:?}", body);

    // 从 ctx 获取当前用户 ID
    let user_id = crate::rpc::get_current_user_id(&ctx)?;

    // 兼容数字和字符串两种 channel_id 格式
    let channel_id: Option<u64> = body.get("channel_id").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    });

    let count = privchat_logic::read_cursor::badge_count(
        services.message_repository.pool(), user_id as i64, channel_id.map(|id| id as i64),
    ).await.map_err(|e| crate::rpc::error::RpcError::internal(e.to_string()))?;
    Ok(match channel_id {
        Some(id) => json!({"unread_count":count, "channel_id":id.to_string()}),
        None => json!({"unread_count":count}),
    })
}
