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
use crate::rpc::RpcContext;
use crate::rpc::RpcServiceContext;
use privchat_logic::identity::push::preference::parse_update;
use serde_json::Value;

/// `device/push/preference/get`
pub async fn handle_get(
    _body: Value,
    services: RpcServiceContext,
    ctx: RpcContext,
) -> RpcResult<Value> {
    let user_id = crate::rpc::get_current_user_id(&ctx)?;
    let preference = services
        .user_device_repo
        .as_ref()
        .get_push_preference(user_id)
        .await
        .map_err(|e| RpcError::internal(format!("查询推送偏好失败: {}", e)))?;

    Ok(preference.rpc_response())
}

/// `device/push/preference/update`
///
/// 两个字段都可选：只带要改的那个。合并在**数据库内部**一条 UPSERT 里完成——
/// 先 SELECT 再整体 UPDATE 的话，两台设备同时改不同开关时两边都读到旧值，
/// 后写的那次会撤销对方的改动。字段可选本身不解决并发，只是把竞态挪了个位置。
///
/// 返回合并后的完整偏好：客户端按返回值落地，不用自己猜合并结果。
pub async fn handle_update(
    body: Value,
    services: RpcServiceContext,
    ctx: RpcContext,
) -> RpcResult<Value> {
    let request = parse_update(body).map_err(RpcError::validation)?;
    let user_id = crate::rpc::get_current_user_id(&ctx)?;
    let updated = services
        .user_device_repo
        .as_ref()
        .merge_push_preference(user_id, request.show_preview, request.global_mute)
        .await
        .map_err(|e| RpcError::internal(format!("保存推送偏好失败: {}", e)))?;

    tracing::debug!(
        "✅ 推送偏好已更新: user_id={}, show_preview={}, global_mute={}",
        user_id,
        updated.show_preview,
        updated.global_mute
    );

    Ok(updated.rpc_response())
}
