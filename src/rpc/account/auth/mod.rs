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

pub mod login;
pub mod logout;
pub mod refresh;

use super::super::RpcServiceContext;

/// 注册 auth 模块的所有路由
/// 注意：login/logout 主要用于本地测试；refresh 是生产路径（Phase B1）。
pub async fn register_routes(router: &crate::rpc::RpcRouter, services: RpcServiceContext) -> crate::rpc::router::RegistrationResult {
    use privchat_internal::gate_routes::methods;
    let services_login = services.clone();
    router
        .register(methods::ACCOUNT_AUTH_LOGIN, move |body, ctx| {
            let services = services_login.clone();
            Box::pin(async move { login::handle(body, services, ctx).await })
        })
        .await?;

    let services_logout = services.clone();
    router
        .register(methods::ACCOUNT_AUTH_LOGOUT, move |body, ctx| {
            let services = services_logout.clone();
            Box::pin(async move { logout::handle(body, services, ctx).await })
        })
        .await?;

    let services_refresh = services.clone();
    router
        .register(methods::ACCOUNT_AUTH_REFRESH, move |body, ctx| {
            let services = services_refresh.clone();
            Box::pin(async move { refresh::handle(body, services, ctx).await })
        })
        .await?;

    tracing::debug!("🔧 Auth 模块路由注册完成（login/logout/refresh）");
    Ok(())
}
