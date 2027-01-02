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

//! RPC: 验证上传 token（内部 RPC）
//!
//! 由文件服务器调用，验证上传 token 的有效性

use serde_json::Value;

use crate::rpc::{RpcError, RpcResult, RpcServiceContext};

/// 验证上传 token
pub async fn validate_upload_token(services: RpcServiceContext, params: Value) -> RpcResult<Value> {
    // 解析参数
    let upload_token = params
        .get("token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| RpcError::validation("缺少 token 参数".to_string()))?;

    privchat_logic::file_upload::prepare::validate(&services.upload_token_service, upload_token)
        .await
        .map_err(|_| RpcError::internal("上传凭证服务暂不可用"))
}
