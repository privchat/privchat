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

//! 表情包系统 RPC 接口

pub mod package;

use super::RpcServiceContext;

/// 注册表情包系统的所有路由
pub async fn register_routes(
    router: &crate::rpc::RpcRouter,
    services: RpcServiceContext,
) -> crate::rpc::router::RegistrationResult {
    use privchat_internal::gate_routes::methods;
    // 表情包库列表
    let services_clone = services.clone();
    router
        .register(methods::STICKER_PACKAGE_LIST, move |params, ctx| {
            let services = services_clone.clone();
            Box::pin(async move {
                crate::rpc::get_current_user_id(&ctx)?;
                package::list::handle(services, params).await
            })
        })
        .await?;

    // 表情包库详情
    let services_clone = services.clone();
    router
        .register(methods::STICKER_PACKAGE_DETAIL, move |params, ctx| {
            let services = services_clone.clone();
            Box::pin(async move {
                crate::rpc::get_current_user_id(&ctx)?;
                package::detail::handle(services, params).await
            })
        })
        .await?;

    tracing::debug!("📦 Sticker 系统路由注册完成");
    Ok(())
}
