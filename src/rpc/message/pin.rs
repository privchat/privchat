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

//! 群消息置顶 RPC handler（P1）
//!
//! - `message/pin`：群主/管理员置顶 / 取消置顶群内消息
//! - `message/pin/list`：获取群置顶消息列表
//!
//! 请求/响应均使用 privchat-protocol 的 typed 类型，不手写 JSON。
//! 持久化表：`privchat_group_pinned_messages`（migration 003）。

use crate::rpc::{
    error::{RpcError, RpcResult},
    RpcContext, RpcServiceContext,
};
use privchat_logic::channel::pin::{Reply, Request};
use privchat_protocol::rpc::message::pin::{
    MessagePinListRequest, MessagePinListResponse, MessagePinRequest, MessagePinResponse,
    PinnedMessageItem,
};
use serde_json::Value;

async fn execute(services: &RpcServiceContext, q: Request) -> RpcResult<Reply> {
    if !q.valid() {
        return Err(RpcError::validation("无效的置顶参数"));
    }
    let regional = crate::regional::enabled();
    let unavailable = || {
        RpcError::from(crate::error::ServerError::ServiceUnavailable(
            "置顶服务暂不可用".into(),
        ))
    };
    let _guard = if regional {
        Some(
            crate::regional::projected_view()
                .await
                .map_err(|_| unavailable())?,
        )
    } else {
        None
    };
    let reply = services
        .channel_service
        .entity_reads()
        .pin(q, regional)
        .await
        .map_err(|error| {
            tracing::warn!(%error,"group pin unavailable");
            unavailable()
        })?;
    match reply {
        Reply::Forbidden => Err(RpcError::forbidden("无权执行置顶操作")),
        Reply::Missing => Err(RpcError::not_found("群组或消息不存在")),
        Reply::Revoked => Err(RpcError::validation("消息已被撤回，无法置顶")),
        Reply::Invalid => Err(RpcError::validation("频道或消息不匹配")),
        other => Ok(other),
    }
}

pub async fn handle(body: Value, services: RpcServiceContext, ctx: RpcContext) -> RpcResult<Value> {
    let request: MessagePinRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("请求参数格式错误: {e}")))?;
    let q = Request {
        actor: crate::rpc::get_current_user_id(&ctx)? as i64,
        group: request.group_id as i64,
        channel: request.channel_id as i64,
        message: request.message_id as i64,
        action: if request.pinned { 1 } else { 2 },
    };
    let (pinned_by, pinned_at) = match execute(&services, q).await? {
        Reply::Pinned(by, at) => (Some(by as u64), Some(at as u64)),
        Reply::Removed => (None, None),
        _ => return Err(RpcError::internal("置顶响应异常")),
    };
    crate::rpc::group::group::notify::publish_changed(
        &services,
        request.channel_id,
        "pinned_messages_changed",
    )
    .await;
    serde_json::to_value(MessagePinResponse {
        success: true,
        group_id: request.group_id,
        message_id: request.message_id,
        pinned: request.pinned,
        pinned_at,
        pinned_by,
    })
    .map_err(|e| RpcError::internal(e.to_string()))
}

pub async fn handle_list(
    body: Value,
    services: RpcServiceContext,
    ctx: RpcContext,
) -> RpcResult<Value> {
    let request: MessagePinListRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("请求参数格式错误: {e}")))?;
    let q = Request {
        actor: crate::rpc::get_current_user_id(&ctx)? as i64,
        group: request.group_id as i64,
        channel: 0,
        message: 0,
        action: 0,
    };
    let Reply::List(rows) = execute(&services, q).await? else {
        return Err(RpcError::internal("置顶列表响应异常"));
    };
    let items = rows
        .into_iter()
        .map(|(message, channel, by, at)| PinnedMessageItem {
            message_id: message as u64,
            channel_id: channel as u64,
            pinned_by: by as u64,
            pinned_at: at as u64,
        })
        .collect();
    serde_json::to_value(MessagePinListResponse {
        group_id: request.group_id,
        items,
    })
    .map_err(|e| RpcError::internal(e.to_string()))
}
