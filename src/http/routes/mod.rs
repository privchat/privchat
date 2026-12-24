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

//! HTTP 路由模块
//!
//! 路由结构：
//! - 文件服务（端口 9083，对外）：
//!   - `/api/app/files/upload` - 文件上传
//!   - `/metrics` - Prometheus 指标
//! - Service API（端口 9090，仅内网）：
//!   - `/api/service/*` - 服务对服务的内网管理接口（统一前缀，X-Service-Key 鉴权）
//!
//! 历史 `/api/admin/*` 前缀已于 v1.3 移除（spec SERVICE_API_SPEC v1.3）。

pub mod admin;
pub mod components;
pub mod auth;
pub mod auth_jwks;
pub mod metrics;
pub mod room_tickets;
pub mod transfer;
pub mod upload;
mod upload_s3;

use crate::http::{AdminServerState, FileServerState};
use axum::{routing::get, Router};

/// 创建文件服务路由
pub fn create_file_routes() -> Router<FileServerState> {
    Router::new()
        .route("/metrics", get(metrics::metrics_handler))
        .merge(upload::create_route())
        .layer(axum::middleware::from_fn(regional_read))
}

/// 创建 Service API 路由（统一 `/api/service/*` 前缀）。
///
/// 历史 `/api/admin/*` 前缀已于 v1.3 移除（spec SERVICE_API_SPEC v1.3）。
/// 所有内网 service-to-service 接口都走 X-Service-Key 鉴权，权限一致。
///
/// `/api/service/auth/*` 是 spec TOKEN_UNIFICATION_SPEC v1.3 §6.1 unified token API：
/// - `/auth/issue|refresh|introspect|revoke` 走 service-key（在 handler 里 `verify_service_key`）
/// - `/auth/jwks` **不**走 service master key（公钥发布，安全边界在私钥）
pub fn create_admin_routes() -> Router<AdminServerState> {
    Router::new()
        .nest("/api/service", admin::create_route())
        .nest("/api/service/auth", auth::create_route())
        .route("/api/service/auth/jwks", get(auth_jwks::handler))
        // Channel Transfer push endpoint (server spec §5.2). Inherits the
        // existing X-Service-Key check from `/api/service/*` via the route
        // handler's explicit `verify_service_key` call. NOT a business
        // dispatch — pure packet-delivery extension of channel pub/sub
        // (server spec §1.4).
        .nest("/api/service/transfer", transfer::create_route())
        // Room subscribe ticket issuer (spec ROOM_CHANNEL_SPEC §4.5). Same
        // X-Service-Key gate; business APIs call this after deciding the
        // requesting user should be admitted to a Room channel.
        .nest("/api/service/room-tickets", room_tickets::create_route())
        .layer(axum::middleware::from_fn(regional_read))
}

async fn regional_read(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, axum::http::StatusCode> {
    crate::regional::barrier().await.map_err(|_| axum::http::StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(next.run(req).await)
}
