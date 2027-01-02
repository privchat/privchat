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
use privchat_protocol::rpc::message::reaction::MessageReactionListRequest;
use serde_json::{json, Value};

/// 处理 获取 Reaction 列表 请求
pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    // ✨ 使用协议层类型自动反序列化
    let request: MessageReactionListRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("请求参数格式错误: {}", e)))?;

    // 从 ctx 填充 user_id
    let actor = crate::rpc::get_current_user_id(&ctx)?;
    use privchat_logic::message_commit::reaction::Action;
    let stats = services
        .message_service
        .reaction(request.server_message_id, actor, Action::Read)
        .await?
        .ok_or_else(|| RpcError::internal("缺少表情统计"))?;
    Ok(json!({"success": true, "reactions": stats.reactions, "total_count": stats.total_count}))
}
