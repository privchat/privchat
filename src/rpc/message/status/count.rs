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
use serde_json::{json, Value};

/// 处理 消息计数 请求
pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    let reader = i64::try_from(crate::rpc::get_current_user_id(&ctx)?)
        .map_err(|_| RpcError::unauthorized("invalid reader"))?;
    let channel_id = channel(&body)?;
    let count = services
        .channel_service
        .entity_reads()
        .badge(reader, channel_id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "badge read unavailable");
            RpcError::from(crate::error::ServerError::ServiceUnavailable(
                "badge read unavailable".into(),
            ))
        })?;
    Ok(match channel_id {
        Some(id) => json!({"unread_count":count, "channel_id":id.to_string()}),
        None => json!({"unread_count":count}),
    })
}

fn channel(body: &Value) -> RpcResult<Option<i64>> {
    match body.get("channel_id") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .or_else(|| v.as_str()?.parse().ok())
            .filter(|id| *id > 0)
            .map(Some)
            .ok_or_else(|| RpcError::validation("invalid channel_id")),
    }
}

#[test]
fn malformed_channel_never_expands_to_all_channels() {
    assert_eq!(channel(&json!({})).unwrap(), None);
    for id in [json!(9), json!("9")] {
        assert_eq!(channel(&json!({"channel_id":id})).unwrap(), Some(9));
    }
    for id in [
        json!(0),
        json!(-1),
        json!("bad"),
        json!(u64::MAX),
        json!(false),
    ] {
        assert!(channel(&json!({"channel_id":id})).is_err());
    }
}
