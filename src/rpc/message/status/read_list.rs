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

use super::policy::{
    ensure_read_list_allowed, read_detail, read_detail_retention_days, resolve_read_receipt_mode,
};
use crate::rpc::error::{RpcError, RpcResult};
use crate::rpc::RpcServiceContext;
use serde_json::{json, Value};

/// 名单分页：默认 30、上限 100（READ_STATUS_SPEC §6.5.7）。
const DEFAULT_PAGE_SIZE: u32 = 30;
const MAX_PAGE_SIZE: u32 = 100;

fn u64_field(body: &Value, key: &str) -> RpcResult<u64> {
    body.get(key)
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        })
        .ok_or_else(|| RpcError::validation(format!("{} is required (must be u64)", key)))
}

/// 查询某条群消息的已读**名单**（READ_STATUS_SPEC §6.5）。
pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    let message_id = u64_field(&body, "message_id")?;
    let channel_id = u64_field(&body, "channel_id")?;
    // 键集分页：上一页最后一个 user_id。首页传 0/不传。
    let after_user_id = body
        .get("after_user_id")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let limit = body
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|v| v.clamp(1, u64::from(MAX_PAGE_SIZE)) as u32)
        .unwrap_or(DEFAULT_PAGE_SIZE);

    // 🔴 模式来自服务端，不从请求体解析。
    ensure_read_list_allowed(resolve_read_receipt_mode())?;

    let requester_id = crate::rpc::get_current_user_id(&ctx)?;
    let retention_days = read_detail_retention_days(&services.config.message);
    let page = read_detail(
        &services,
        requester_id,
        channel_id,
        message_id,
        after_user_id,
        limit as u8,
    )
    .await?;
    let recipient_count = page.recipients;
    let read_count = page.reads;
    let mut read_list = Vec::with_capacity(page.readers.len());
    for reader in &page.readers {
        read_list.push(json!({
            "user_id": reader.id,
            // PROFILE_VISIBILITY：公开投影，不回他人 username。
            "username": String::new(),
            "nickname": reader.nickname,
            "avatar_url": reader.avatar_url,
            "profile_loaded": reader.loaded,
        }));
    }

    Ok(json!({
        "message_id": message_id,
        "channel_id": channel_id,
        "recipient_count": recipient_count,
        "read_count": read_count,
        "limit": limit,
        "next_after_user_id": page.readers.last().map(|r| r.id),
        "has_more": page.more,
        "detail_expires_at": page.expires,
        "retention_days": retention_days,
        "read_list": read_list,
    }))
}
