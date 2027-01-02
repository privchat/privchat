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
use privchat_logic::relationship::check::Check;
use serde_json::Value;

pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    let user = crate::rpc::get_current_user_id(&ctx)?;
    let check = Check::Blocked;
    let peer = check.target(body).map_err(RpcError::validation)?;
    let value = services
        .blacklist_service
        .is_blocked(user, peer)
        .await
        .map_err(|_| RpcError::internal("联系人关系查询暂不可用"))?;
    Ok(check.response(user, peer, value))
}
