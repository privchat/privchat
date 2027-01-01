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

async fn read(
    services: RpcServiceContext,
    method: privchat_internal::gate_routes::Method,
    params: Value,
) -> RpcResult<Value> {
    let reads = services.channel_service.entity_reads();
    services
        .sticker_service
        .catalog_rpc(reads.remote.as_ref(), method, params)
        .await
        .map_err(|(code, message)| RpcError::from_code(code, message))
}
