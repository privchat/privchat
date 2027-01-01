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

pub mod around;
pub mod get;
pub mod search;

use super::super::RpcServiceContext;

async fn read_page(
    services: &RpcServiceContext,
    request: privchat_logic::history_page::Request,
) -> crate::rpc::error::RpcResult<privchat_logic::history_page::Page> {
    use crate::rpc::error::RpcError;
    tokio::time::timeout(std::time::Duration::from_secs(6), async {
        crate::regional::barrier().await?;
        services
            .channel_service
            .entity_reads()
            .history_page(request)
            .await
    })
    .await
    .map_err(|_| {
        RpcError::from_code(
            privchat_protocol::ErrorCode::SystemBusy,
            "history timed out".to_string(),
        )
    })?
    .map_err(|_| RpcError::internal("history unavailable".to_string()))?
    .ok_or_else(|| RpcError::not_found("消息不存在".to_string()))
}

/// 注册 history 模块的所有路由
pub async fn register_routes(router: &crate::rpc::RpcRouter, services: RpcServiceContext) -> crate::rpc::router::RegistrationResult {
    use privchat_internal::gate_routes::methods;

    router
        .register(methods::MESSAGE_HISTORY_GET, {
            let services = services.clone();
            Box::new(move |body, ctx| {
                let services = services.clone();
                Box::pin(async move { get::handle(body, services, ctx).await })
            })
        })
        .await?;

    router
        .register(methods::MESSAGE_HISTORY_SEARCH, {
            let services = services.clone();
            Box::new(move |body, ctx| {
                let services = services.clone();
                Box::pin(async move { search::handle(body, services, ctx).await })
            })
        })
        .await?;

    router
        .register(methods::MESSAGE_HISTORY_AROUND, {
            let services = services.clone();
            Box::new(move |body, ctx| {
                let services = services.clone();
                Box::pin(async move { around::handle(body, services, ctx).await })
            })
        })
        .await?;

    tracing::debug!(
        "📋 history 模块路由注册完成（get / search / around，MESSAGE_HISTORY spec §3-§5）"
    );
    Ok(())
}
