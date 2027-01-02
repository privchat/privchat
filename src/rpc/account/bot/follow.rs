// Copyright 2024 Shanghai Boyu Information Technology Co., Ltd.
// https://privchat.dev
//
// Author: zoujiaqing <zoujiaqing@gmail.com>
//
// Licensed under the Apache License, Version 2.0.

//! `account/bot/follow` handler (spec §3.1).

use crate::rpc::error::{RpcError, RpcResult};
use crate::rpc::RpcServiceContext;
use crate::server_event::types::ServerEvent;
use privchat_protocol::rpc::account::bot::{BotFollowRequest, BotFollowResponse};
use serde_json::{json, Value};

/// Bot user_type sentinel — kept in sync with `model::user` comment "2=机器人".
const USER_TYPE_BOT: i16 = 2;

pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    let request: BotFollowRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("请求参数格式错误: {}", e)))?;

    let user_id = crate::rpc::get_current_user_id(&ctx)?;
    let bot_user_id = request.bot_user_id;

    if bot_user_id == 0 {
        return Err(RpcError::validation("bot_user_id 不能为 0".to_string()));
    }
    if user_id == bot_user_id {
        return Err(RpcError::validation("不能关注自己".to_string()));
    }

    let (channel_id, created, now_ms) =
        super::change(&services, user_id, bot_user_id, true).await?;

    // Emit server event `bot.followed` — best-effort, fire-and-forget
    // (spec SERVER_EVENT_DISPATCH_SPEC §6)。Downstream 按 event_type 路由到
    // 自己的 handler 处理 binding / 欢迎语 / 业务副作用。
    if let Some(client) = services.server_event_client.clone() {
        match ServerEvent::bot_followed(
            user_id,
            bot_user_id,
            channel_id,
            i32::from(USER_TYPE_BOT),
            created,
            now_ms,
        ) {
            Ok(event) => {
                tokio::spawn(async move {
                    if let Err(e) = client.send(&event).await {
                        tracing::warn!(
                            target: "bot_follow",
                            "server-event 通知失败 (bot.followed): {}",
                            e
                        );
                    }
                });
            }
            Err(e) => {
                tracing::warn!(
                    target: "bot_follow",
                    "server-event payload 序列化失败 (bot.followed): {}",
                    e
                );
            }
        }
    }

    let response = BotFollowResponse {
        bot_user_id,
        channel_id,
        account_user_type: USER_TYPE_BOT,
        followed: true,
        created,
    };

    tracing::info!(user_id, bot_user_id, channel_id, created, "bot follow ok");

    Ok(json!(response))
}
