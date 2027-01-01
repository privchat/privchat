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

//! 表情包库相关 RPC 接口

pub mod detail;
pub mod list;

use crate::rpc::{
    error::{RpcError, RpcResult},
    RpcServiceContext,
};
use serde_json::Value;

async fn read(services: RpcServiceContext, key: Option<&str>) -> RpcResult<Value> {
    let reads = services.channel_service.entity_reads();
    let unavailable = || {
        RpcError::from_code(
            privchat_protocol::ErrorCode::ServiceUnavailable,
            "Sticker catalog unavailable".to_string(),
        )
    };
    services
        .sticker_service
        .read(reads.remote.as_ref(), key)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(|| match key {
            Some(id) => RpcError::not_found(format!("表情包库 {} 不存在", id)),
            None => unavailable(),
        })
}
