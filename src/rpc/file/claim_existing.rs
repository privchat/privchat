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

//! 秒传命中后的**取得所有权**这一步：`file/claim_existing`。
//!
//! 上传流程被明确拆成两件事，不许合并：
//!
//! ```text
//! file/request_upload_token   探测：这份内容在不在？（无副作用）
//!   already_exists = false → 照常上传字节，走 /files/upload 完成
//!   already_exists = true  → file/claim_existing（本文件）换自己的 file_id
//! ```
//!
//! 🔴 拆开的理由是「探测」会被重试。放在一起的话，每探测一次就多给调用方
//! 一份文件记录，攒出一堆没有任何消息使用的孤儿句柄。
//!
//! 两条路径最终都产出**当前用户自己的** `file_id`，形状一致；后续发消息就是
//! 普通的 image / video / file，没有任何秒传专用分支。

use serde_json::Value;

use crate::rpc::error::{RpcError, RpcResult};
use crate::rpc::{RpcContext, RpcServiceContext};

pub async fn claim_existing(
    services: RpcServiceContext,
    params: Value,
    ctx: RpcContext,
) -> RpcResult<Value> {
    let user_id = crate::rpc::get_current_user_id(&ctx)?;

    let trace = crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4);
    let files = &services.file_service;
    let authority = files.authority(trace)?;
    privchat_logic::file_upload::claim::handle(
        &authority,
        &services.upload_token_service,
        user_id,
        &params,
        |path, source| files.build_access_url(path, source),
    )
    .await
    .map_err(|error| RpcError::from(crate::error::ServerError::from(error)))
}
