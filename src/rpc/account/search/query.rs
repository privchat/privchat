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
use privchat_protocol::rpc::account::search::{
    AccountSearchQueryRequest, AccountSearchResponse, SearchedUser,
};
use serde_json::Value;

/// 处理 用户搜索 请求（精确搜索）
///
/// 通过关键词精确搜索用户，支持搜索 username、phone、email
/// 输入必须完全匹配，例如输入 "alice_xxx" 只会返回该用户
///
/// 返回结果包含 search_session_id，用于后续查看用户详情
pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    // ✨ 使用协议层类型自动反序列化
    let mut request: AccountSearchQueryRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("请求参数格式错误: {}", e)))?;

    // 从 ctx 填充 from_user_id
    request.from_user_id = crate::rpc::get_current_user_id(&ctx)?;

    let searcher_id = request.from_user_id;
    let raw_query = request.query.trim().to_string();
    // username + email 走 case-insensitive；phone 是 E.164 数字串，
    // 不应小写化（虽然 ASCII 数字小写化是 no-op，但保持语义清晰）。
    let query = raw_query.to_lowercase();

    if raw_query.is_empty() || raw_query.len() > 1024 || raw_query.contains('\0') {
        return Err(RpcError::validation("invalid search query".to_string()));
    }
    crate::regional::barrier()
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    let hit = services
        .channel_service
        .entity_reads()
        .search(searcher_id, &raw_query)
        .await
        .map_err(|_| RpcError::internal("account search unavailable".to_string()))?;
    let mut results = Vec::new();
    if let Some(user) = hit {
        let search_session_id = services
            .cache_manager
            .create_search_record(searcher_id, user.id, user.hit_by)
            .await
            .map(|record| record.search_session_id)
            .unwrap_or(0);
        results.push(SearchedUser {
            user_id: user.id,
            username: user.username,
            nickname: user.nickname,
            avatar_url: user.avatar_url,
            user_type: user.user_type,
            search_session_id,
            is_friend: user.friend,
            can_send_message: user.can_send,
            is_follow: user.followed,
        });
    }

    let response = AccountSearchResponse {
        users: results.clone(),
        total: results.len(),
        query: query.clone(),
    };

    Ok(serde_json::to_value(response).unwrap())
}
