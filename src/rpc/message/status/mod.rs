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

pub mod count;
pub mod policy;
pub mod read_list;
pub mod read_pts;
pub mod read_stats;

use super::super::RpcServiceContext;

/// 注册 status 模块的所有路由
pub async fn register_routes(router: &crate::rpc::RpcRouter, services: RpcServiceContext) -> crate::rpc::router::RegistrationResult {
    use privchat_internal::gate_routes::methods;

    router
        .register(methods::MESSAGE_STATUS_READ_PTS, {
            let services = services.clone();
            Box::new(move |body, ctx| {
                let services = services.clone();
                Box::pin(async move { read_pts::handle(body, services, ctx).await })
            })
        })
        .await?;

    router
        .register(methods::MESSAGE_STATUS_COUNT, {
            let services = services.clone();
            Box::new(move |body, ctx| {
                let services = services.clone();
                Box::pin(async move { count::handle(body, services, ctx).await })
            })
        })
        .await?;

    router
        .register(methods::MESSAGE_STATUS_READ_LIST, {
            let services = services.clone();
            Box::new(move |body, ctx| {
                let services = services.clone();
                Box::pin(async move { read_list::handle(body, services, ctx).await })
            })
        })
        .await?;

    router
        .register(methods::MESSAGE_STATUS_READ_STATS, {
            let services = services.clone();
            Box::new(move |body, ctx| {
                let services = services.clone();
                Box::pin(async move { read_stats::handle(body, services, ctx).await })
            })
        })
        .await?;

    tracing::debug!("📋 status 模块路由注册完成 (read_pts, count, read_list, read_stats)");
    Ok(())
}
