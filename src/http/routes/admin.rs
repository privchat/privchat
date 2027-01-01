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

//! 管理 API 路由模块
//!
//! 统一的管理接口，使用 X-Service-Key 进行安全认证
//!
//! 路径前缀：本模块返回相对路径（如 `/users`），由 `routes::create_admin_routes`
//! 通过 axum `nest()` 同时挂载到 `/api/service/*`（legacy）和 `/api/service/*`（v1.2）
//! 两个前缀下，行为完全一致。下方 handler 文档里 `/api/service/...` 的示例同样适用
//! `/api/service/...`。
//!
//! 包含以下管理功能：
//! - Token 管理：签发 token
//! - 用户管理：查询、更新、删除、封禁/解封用户
//! - 设备管理：查询设备、强制踢出设备
//! - 群组管理：查询、解散群组、成员管理
//! - 好友管理：查询好友关系
//! - 消息管控：查询消息、管理员撤回、发送系统消息
//! - 安全管控：Shadow Ban 管理、用户安全状态
//! - 在线状态：在线人数统计
//! - 系统运维：健康检查
//! - 登录日志：查询登录记录
//! - 统计报表：系统统计数据

use base64::Engine as _;
use super::components::{get_components, update_rtc_component};
use crate::auth::service_key_manager::fingerprint;
use crate::auth::{IssueTokenRequest, IssueTokenResponse};
use crate::error::{Result, ServerError};
use crate::http::dto::admin as dto;
use crate::http::dto::qr_login as qr_dto;
use crate::http::{AdminServerState, ApiEnvelope, ApiResult};
use axum::{
    extract::{ConnectInfo, Path, Query, State},
    http::HeaderMap,
    response::Json,
    routing::{delete, get, post, put},
    Router,
};
use futures::stream::{self, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use tracing::{debug, info, warn};

const ROOM_BROADCAST_MAX_CONCURRENCY: usize = 128;

/// 创建管理 API 路由（返回相对路径 router，由 caller 决定前缀挂载点）
pub fn create_route() -> Router<AdminServerState> {
    Router::new()
        .route("/config/components", get(get_components))
        .route("/config/components/rtc", put(update_rtc_component))
        // Token 管理
        .route("/token/issue", post(issue_token)) // legacy 别名（v1.0/v1.1），保留向后兼容
        .route(
            "/users/{user_id}/tokens",
            post(issue_token_for_user), // v1.2 新路径：uid-scoped IM token 签发
        )
        // 用户管理
        .route("/account-mode", get(get_account_mode)) // 账号体系归属(BUILTIN/PLATFORM)
        .route("/privacy-config", get(get_privacy_config)) // 平台隐私开关(PROFILE_VISIBILITY P2)
        .route("/privacy-config", put(update_privacy_config))
        .route("/users", post(create_user)) // 创建用户
        .route("/users", get(list_users))
        .route(
            "/users/by-mobile/{mobile}", // v1.2 新增：按手机号查询 uid（注册前判重）
            get(get_user_by_mobile),
        )
        .route("/users/{user_id}", get(get_user))
        .route("/users/{user_id}", put(update_user))
        .route("/users/{user_id}", delete(delete_user))
        .route(
            "/users/{user_id}/sessions/bump", // v1.2 新增：bump 全设备 session_version（不踢）
            post(bump_user_sessions),
        )
        // 群组管理
        .route("/groups", get(list_groups))
        .route("/groups/{group_id}", get(get_group))
        .route("/groups/{group_id}", delete(dissolve_group))
        // 资金授权用:判定 user 是否为 channel 成员(#84)
        .route(
            "/channels/{channel_id}/members/{user_id}",
            get(check_channel_member),
        )
        // Room 频道管理
        .route("/room", post(create_room_channel))
        .route("/room", get(list_room_channels))
        .route("/room/{channel_id}", get(get_room_channel))
        .route("/room/{channel_id}/broadcast", post(room_broadcast))
        .route("/room/{channel_id}/revoke", post(revoke_room_access))
        // 好友管理
        .route("/friendships", post(create_friendship)) // 创建好友关系
        .route("/friendships", get(list_friendships))
        // 登录日志
        .route("/login-logs", get(list_login_logs))
        .route("/login-logs/{log_id}", get(get_login_log))
        // 设备管理
        .route("/devices", get(list_devices))
        .route("/devices/{device_id}", get(get_device))
        // 统计报表
        .route("/stats", get(get_stats))
        .route("/stats/users", get(get_user_stats))
        .route("/stats/groups", get(get_group_stats))
        .route("/stats/messages", get(get_message_stats))
        // 聊天记录
        .route("/messages", get(list_messages))
        .route("/messages/{message_id}", get(get_message))
        // === P0: 用户封禁/解封 ===
        .route("/users/{user_id}/suspend", post(suspend_user))
        .route("/users/{user_id}/unsuspend", post(unsuspend_user))
        // === P0: 设备强制踢出 ===
        .route("/devices/{device_id}/revoke", post(revoke_device))
        .route(
            "/users/{user_id}/revoke-all-devices",
            post(revoke_all_user_devices),
        )
        // === P0: 群组管理 ===
        .route("/groups", post(create_group))
        .route(
            "/groups/{group_id}/members",
            get(list_group_members).post(add_group_member),
        )
        .route(
            "/groups/{group_id}/members/{user_id}",
            delete(remove_group_member),
        )
        .route(
            "/groups/{group_id}/members/{user_id}/role",
            put(set_group_member_role),
        )
        // === P0: 消息撤回 + 系统消息 ===
        .route("/messages/{message_id}/revoke", post(revoke_message))
        .route("/messages/send-system", post(send_system_message))
        .route("/messages/send", post(send_message))
        .route(
            "/system-messages/send-to-user",
            post(send_system_message_to_user),
        )
        .route("/system-messages/senders", get(list_system_senders))
        // === P0: 安全管控 ===
        .route("/security/shadow-banned", get(list_shadow_banned))
        .route("/security/shadow-ban/{user_id}", delete(unshadow_ban_user))
        .route(
            "/security/users/{user_id}/state",
            get(get_user_security_state),
        )
        .route(
            "/security/users/{user_id}/reset",
            post(reset_user_security_state),
        )
        // === P0: 在线状态 ===
        .route("/presence/online-count", get(get_online_count))
        .route("/presence/users", get(list_online_users))
        .route("/presence/user/{user_id}", get(get_user_connection))
        // === P1: 用户资源 ===
        .route("/users/{user_id}/friends", get(get_user_friends))
        .route("/users/{user_id}/devices", get(get_user_devices))
        .route("/users/{user_id}/groups", get(get_user_groups))
        // === P1: 会话管理 ===
        .route("/users/{user_id}/channels", get(list_user_channels))
        .route("/channels/{channel_id}", get(get_channel))
        .route(
            "/channels/{channel_id}/participants",
            get(list_channel_participants),
        )
        .route("/direct-channels/lookup", get(lookup_direct_channel))
        .route("/direct-channels/ensure", post(ensure_assistant_direct))
        // === P1: 消息广播与搜索 ===
        .route("/messages/broadcast", post(broadcast_message))
        .route("/messages/search", get(search_messages))
        // === P0: 系统运维 ===
        .route("/messages/dispatch/recover", post(recover_timeline_recipient))
        .route("/system/health", get(health_check))
        .route("/system/ready", get(readiness_check))
        // === QR Login（spec QR_API §4）===
        .route("/qr-login/scenes", post(create_qr_scene))
        .route("/qr-login/scenes/{scene_id}", get(get_qr_scene))
        .route("/qr-login/scenes/{scene_id}/scan", post(scan_qr_scene))
        .route(
            "/qr-login/scenes/{scene_id}/confirm",
            post(confirm_qr_scene),
        )
        .route("/qr-login/scenes/{scene_id}/reject", post(reject_qr_scene))
        .route(
            "/qr-login/scenes/{scene_id}/push-authorized",
            post(push_qr_authorized),
        )
}

// =====================================================
// 中间件：Service Key 验证
// =====================================================

/// 从请求头中提取并验证 Service Key
pub(crate) async fn verify_service_key(
    headers: &HeaderMap,
    state: &AdminServerState,
) -> Result<()> {
    verify_service_key_with_manager(headers, &state.service_key_manager).await
}

pub(crate) async fn verify_service_key_with_manager(
    headers: &HeaderMap,
    manager: &crate::auth::ServiceKeyManager,
) -> Result<()> {
    let key = headers
        .get("X-Service-Key")
        .or_else(|| headers.get("x-service-key"))
        .ok_or_else(|| {
            warn!("缺少 X-Service-Key 请求头");
            ServerError::Unauthorized("缺少 X-Service-Key 请求头".to_string())
        })?;

    let service_key = key.to_str().map(|s| s.to_string()).map_err(|_| {
        warn!("X-Service-Key 格式无效");
        ServerError::Unauthorized("X-Service-Key 格式无效".to_string())
    })?;

    // 验证 service key
    if !manager.verify(&service_key).await {
        // 🔴 提交的 key 和期望的 key 都只记**指纹**，绝不记原文。
        // 这里曾经直接打 `service_key` 原文 + `display_expected()`（后者当时返回
        // master.clone()），于是每一次错误的 key 尝试都把真实密钥写进日志。
        warn!(
            "❌ 无效的 service key（指纹 {}），期望: {}",
            fingerprint(&service_key),
            manager.display_expected().await
        );
        return Err(ServerError::Unauthorized("无效的 service key".to_string()));
    }

    Ok(())
}

// =====================================================
// Token 管理（三方对接接口）
// =====================================================

/// Token 签发接口
///
/// **定位：三方对接接口**
///
/// 此接口用于业务系统为用户签发 IM token，属于三方对接层面。
/// 业务系统通过此接口为已有用户生成 IM 登录凭证。
///
/// **重要说明**：
/// 1. `device_id` 是**可选**的：
///    - 如果客户端提供 `device_id`，必须是小写带连字符的 UUID v4，服务器会使用此 `device_id`
///    - 如果客户端不提供，服务器会自动生成 UUID 作为 `device_id`
/// 2. 客户端在连接 WebSocket 时，`ConnectMessage.device_info.device_id` **必须与**返回的 `device_id` 一致
/// 3. JWT token 中已绑定 `device_id`，连接时验证会检查一致性，不匹配将拒绝连接
///
/// **注意**：如果需要管理员为用户签发 token（管理层面），可以添加新接口：
/// - `POST /api/service/users/{user_id}/token` - 管理员为用户签发 token
///
/// POST /api/service/token/issue
/// Headers: X-Service-Key: <service_key>
/// Body: IssueTokenRequest
///
/// 请求示例（客户端提供 device_id）：
/// ```json
/// {
///   "user_id": 12345,
///   "business_system_id": "ecommerce",
///   "device_id": "550e8400-e29b-41d4-a716-446655440000",  // 可选，必须是小写带连字符的 UUID v4
///   "device_info": {
///     "app_id": "ios",
///     "device_name": "我的 iPhone",
///     "device_model": "iPhone 15 Pro",
///     "os_version": "iOS 17.2",
///     "app_version": "1.0.0"
///   },
///   "ttl": 604800  // 可选，默认 7 天
/// }
/// ```
///
/// 请求示例（服务器自动生成 device_id）：
/// ```json
/// {
///   "user_id": 12345,
///   "business_system_id": "ecommerce",
///   "device_info": {
///     "app_id": "ios",
///     "device_name": "我的 iPhone",
///     "device_model": "iPhone 15 Pro",
///     "os_version": "iOS 17.2",
///     "app_version": "1.0.0"
///   }
/// }
/// ```
///
/// 响应示例：
/// ```json
/// {
///   "im_token": "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9...",
///   "device_id": "550e8400-e29b-41d4-a716-446655440000",  // ⚠️ 客户端必须使用此 device_id
///   "expires_in": 604800,
///   "expires_at": "2026-02-01T12:00:00Z"
/// }
/// ```
async fn issue_token(
    State(state): State<AdminServerState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(request): Json<IssueTokenRequest>,
) -> ApiResult<IssueTokenResponse> {
    verify_service_key(&headers, &state).await?;

    debug!("收到 token 签发请求: user_id={}", request.user_id);

    let response = state
        .token_issue_service
        .issue_token(
            &extract_service_key(&headers)?,
            request,
            addr.ip().to_string(),
        )
        .await?;

    Ok(ApiEnvelope::ok(response))
}

/// v1.2 新增：uid-scoped IM Token 签发请求
///
/// 请求体不含 `user_id`（uid 来自 URL path）；其它字段与 [`IssueTokenRequest`] 一致。
#[derive(Debug, Deserialize)]
struct UidScopedIssueTokenRequest {
    /// 设备ID（可选，UUID v4）
    device_id: Option<String>,
    /// 设备信息
    device_info: crate::auth::models::DeviceInfo,
    /// 自定义 TTL (秒)
    ttl: Option<i64>,
    /// 业务系统标识（v1.2 起可选；仅审计）
    #[serde(default)]
    business_system_id: Option<String>,
}

/// v1.2 新路径：按 uid 签发 IM Token
///
/// `POST /api/service/users/{user_id}/tokens`
///
/// 跟老的 `POST /api/service/token/issue` 等价，但路径上把 uid 显式从 body 提到 path，
/// 同时返回 `session_version` + `device_created`。老路径保留为 deprecated alias。
async fn issue_token_for_user(
    State(state): State<AdminServerState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
    Json(req): Json<UidScopedIssueTokenRequest>,
) -> ApiResult<IssueTokenResponse> {
    verify_service_key(&headers, &state).await?;

    // 校验 uid 存在（404 USER_NOT_FOUND）
    if !state.user_service.exists(user_id).await? {
        return Err(ServerError::NotFound(format!(
            "USER_NOT_FOUND: uid {}",
            user_id
        )));
    }

    let request = IssueTokenRequest {
        user_id,
        business_system_id: req.business_system_id.unwrap_or_default(),
        device_id: req.device_id,
        device_info: req.device_info,
        ttl: req.ttl,
    };

    debug!("收到 uid-scoped token 签发请求: user_id={}", user_id);

    let response = state
        .token_issue_service
        .issue_token(
            &extract_service_key(&headers)?,
            request,
            addr.ip().to_string(),
        )
        .await?;

    Ok(ApiEnvelope::ok(response))
}

/// v1.2 新路径：按手机号查询用户
///
/// `GET /api/service/users/by-mobile/{mobile}`
///
/// `mobile` 必须 E.164 格式（与 USER_API §3 创建路径一致）；命中返回最少必要字段，
/// 未命中 404 USER_NOT_FOUND，非法格式 400 INVALID_PHONE_FORMAT。
async fn get_user_by_mobile(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(mobile): Path<String>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let trimmed = mobile.trim();
    if !crate::service::validate_phone_e164(trimmed) {
        return Err(ServerError::Validation(format!(
            "INVALID_PHONE_FORMAT: phone must be E.164 (e.g. +8613800000000), got {}",
            trimmed
        )));
    }

    let user = state
        .user_service
        .find_by_phone(trimmed)
        .await?
        .ok_or_else(|| {
            ServerError::NotFound(format!("USER_NOT_FOUND: no user with phone {}", trimmed))
        })?;

    Ok(ApiEnvelope::ok(json!({
        "user_id": user.id,
        "username": user.username,
        "phone": user.phone,
        "email": user.email,
        "display_name": user.display_name,
        "avatar_url": user.avatar_url,
        "user_type": user.user_type,
        "status": user.status as i16,
        "business_system_id": user.business_system_id,
        "created_at": user.created_at.timestamp_millis(),
        "updated_at": user.updated_at.timestamp_millis(),
    })))
}

/// v1.2 新增：bump 用户全设备 session_version（不踢、不改 state）
///
/// `POST /api/service/users/{user_id}/sessions/bump`
///
/// 与 `revoke-all-devices` 的差别：本接口仅推进 `session_version`，旧 IM token
/// 因版本不匹配而失效，但用户可立即重新登录（不进入 Revoked 终态）。
/// 改密、改手机号等场景使用。
#[derive(Debug, Deserialize, Default)]
struct BumpSessionsRequest {
    /// 自由文本，落审计；可选
    #[serde(default)]
    reason: Option<String>,
}

async fn bump_user_sessions(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
    body: Option<Json<BumpSessionsRequest>>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    if !state.user_service.exists(user_id).await? {
        return Err(ServerError::NotFound(format!(
            "USER_NOT_FOUND: uid {}",
            user_id
        )));
    }

    let reason = body
        .and_then(|Json(req)| req.reason)
        .unwrap_or_else(|| "service_bump".to_string());

    let devices_affected = state.device_manager_db.bump_user_sessions(user_id).await?;

    info!(
        "✅ sessions bumped: user_id={}, devices_affected={}, reason={}",
        user_id, devices_affected, reason
    );

    Ok(ApiEnvelope::ok(json!({
        "user_id": user_id,
        "devices_affected": devices_affected,
        "reason": reason,
    })))
}

/// 从请求头中提取 Service Key（内部使用）
pub(crate) fn extract_service_key(headers: &HeaderMap) -> Result<String> {
    let key = headers
        .get("X-Service-Key")
        .or_else(|| headers.get("x-service-key"))
        .ok_or_else(|| ServerError::Unauthorized("缺少 X-Service-Key 请求头".to_string()))?;

    key.to_str()
        .map(|s| s.to_string())
        .map_err(|_| ServerError::Unauthorized("X-Service-Key 格式无效".to_string()))
}

// =====================================================
// 用户管理
// =====================================================

/// 创建用户请求（v1.2 service API）
///
/// 所有标识字段（username / phone / email）均可选；三者全空也合法（创建占位 uid）。
/// 详细语义见 `docs/spec/02-server/api/USER_API.md` §3。
#[derive(Debug, Deserialize)]
struct CreateUserRequest {
    /// 用户名（可选；v1.2 起可空）
    username: Option<String>,
    /// 显示名称（可选）
    display_name: Option<String>,
    /// 邮箱（可选）
    email: Option<String>,
    /// 手机号（可选；非空时必须 E.164 格式 `^\+[1-9]\d{1,14}$`）
    phone: Option<String>,
    /// 头像URL（可选）
    avatar_url: Option<String>,
    /// 用户类型（可选，默认 0=NORMAL）
    user_type: Option<i16>,
    /// 业务系统标识（可选，仅落审计）
    business_system_id: Option<String>,
}

/// 创建用户（多键幂等）
///
/// `POST /api/service/users`（v1.2）/ `POST /api/service/users`（兼容别名）
///
/// 行为详见 USER_API §3：phone > email > username 顺序判幂等；命中已有用户返回
/// `created=false` + 不覆盖任何字段；全空合法。
async fn create_user(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Json(request): Json<CreateUserRequest>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let CreateUserRequest {
        username,
        display_name,
        email,
        phone,
        avatar_url,
        user_type,
        business_system_id,
    } = request;

    info!(
        "创建用户: phone={:?}, email={:?}, username={:?}, business_system_id={:?}",
        phone, email, username, business_system_id
    );

    let outcome = state
        .user_service
        .create_user_admin(crate::service::CreateUserAdminParams {
            username,
            display_name,
            email,
            phone,
            avatar_url,
            user_type,
            business_system_id,
        })
        .await?;

    let created_flag = outcome.was_created();
    let user = outcome.into_user();

    Ok(ApiEnvelope::ok(json!({
        "user_id": user.id,
        "created": created_flag,
        "username": user.username,
        "display_name": user.display_name,
        "email": user.email,
        "phone": user.phone,
        "avatar_url": user.avatar_url,
        "user_type": user.user_type,
        "business_system_id": user.business_system_id,
        "created_at": user.created_at.timestamp_millis(),
    })))
}

/// 用户列表查询参数
#[derive(Debug, Deserialize)]
struct UserListQuery {
    page: Option<u32>,
    page_size: Option<u32>,
    search: Option<String>,
    status: Option<i16>,
    /// 按 user_type 过滤（0=Normal, 1=System, 2=Bot）。
    user_type: Option<i16>,
}

/// 获取用户列表
///
/// GET /api/service/users?page=1&page_size=20&search=alice
async fn list_users(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Query(params): Query<UserListQuery>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let page = params.page.unwrap_or(1);
    let page_size = params.page_size.unwrap_or(20).min(100); // 最大 100

    let (users, total) = if let Some(ref search) = params.search {
        // 搜索路径：先按关键字搜，再在内存里按 user_type 过滤（v1 简化；后续可下沉 SQL）。
        let mut users = state.user_service.search(search).await?;
        if let Some(ut) = params.user_type {
            users.retain(|u| u.user_type == ut);
        }
        let total = users.len() as u32;
        (users, total)
    } else {
        state
            .user_service
            .find_all_paginated(page, page_size, params.user_type)
            .await?
    };

    let user_list: Vec<Value> = users
        .into_iter()
        .map(|u| {
            json!({
                "user_id": u.id,
                "username": u.username,
                "display_name": u.display_name,
                "email": u.email,
                "phone": u.phone,
                "avatar_url": u.avatar_url,
                "user_type": u.user_type,
                "status": u.status.to_i16(),
                "created_at": u.created_at.timestamp_millis(),
                "last_active_at": u.last_active_at.map(|dt| dt.timestamp_millis()),
            })
        })
        .collect();

    Ok(ApiEnvelope::ok(json!({
        "users": user_list,
        "total": total,
        "page": page,
        "page_size": page_size,
    })))
}

/// 获取用户详情
///
/// GET /api/service/users/:user_id
async fn get_user(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let user = state
        .user_service
        .find_by_id(user_id)
        .await?
        .ok_or_else(|| ServerError::NotFound(format!("用户 {} 不存在", user_id)))?;

    Ok(ApiEnvelope::ok(json!({
        "user_id": user.id,
        "username": user.username,
        "display_name": user.display_name,
        "email": user.email,
        "phone": user.phone,
        "avatar_url": user.avatar_url,
        "user_type": user.user_type,
        "status": user.status,
        "privacy_settings": user.privacy_settings,
        "created_at": user.created_at.timestamp_millis(),
        "updated_at": user.updated_at.timestamp_millis(),
        "last_active_at": user.last_active_at.map(|dt| dt.timestamp_millis()),
    })))
}

/// 更新用户信息
///
/// PUT /api/service/users/:user_id
///
/// `username` 是 application member 改名的镜像通道（spec
/// MODULE_MEMBER_PROFILE_SPEC §7.1）：server 不做格式校验、保留词、频控；
/// 仅依靠 DB UNIQUE 兜底，冲突 → 409 `OperationConflict`。
#[derive(Debug, Deserialize)]
struct UpdateUserRequest {
    username: Option<String>,
    display_name: Option<String>,
    email: Option<String>,
    phone: Option<String>,
    avatar_url: Option<String>,
    status: Option<i16>,
}

async fn update_user(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
    Json(request): Json<UpdateUserRequest>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let UpdateUserRequest {
        username,
        display_name,
        email,
        phone,
        avatar_url,
        status,
    } = request;

    let updated = state
        .user_service
        .update_user_admin(
            user_id,
            crate::service::UpdateUserAdminParams {
                username,
                display_name,
                email,
                phone,
                avatar_url,
                status,
            },
        )
        .await?;

    // 清缓存 + 广播失效：与自助改资料共用同一个实现（成对的顺序在那里说明）。
    crate::service::invalidate_user_profile_everywhere(
        user_id,
        &state.cache_manager,
        &state.friend_service,
        &state.channel_service,
        state.connection_manager.clone(),
    )
    .await;

    Ok(ApiEnvelope::ok(json!({
        "user_id": updated.id,
        "username": updated.username,
        "display_name": updated.display_name,
        "email": updated.email,
        "phone": updated.phone,
        "avatar_url": updated.avatar_url,
        "user_type": updated.user_type,
        "status": updated.status,
        "privacy_settings": updated.privacy_settings,
        "business_system_id": updated.business_system_id,
        "created_at": updated.created_at.timestamp_millis(),
        "updated_at": updated.updated_at.timestamp_millis(),
        "last_active_at": updated.last_active_at.map(|dt| dt.timestamp_millis()),
    })))
}

/// 删除/禁用用户
///
/// DELETE /api/service/users/:user_id
async fn delete_user(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    state.user_service.delete_user_admin(user_id).await?;

    Ok(ApiEnvelope::ok(json!({
        "success": true,
        "user_id": user_id,
        "message": "用户已删除"
    })))
}

// =====================================================
// 群组管理
// =====================================================

/// 获取群组列表
///
/// GET /api/service/groups?page=1&page_size=20
async fn list_groups(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let page = params
        .get("page")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1);
    let page_size = params
        .get("page_size")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(20)
        .min(100);

    let (group_list, total) = state
        .channel_service
        .list_groups_admin(page, page_size)
        .await
        .map_err(|e| ServerError::Database(format!("查询群组列表失败: {}", e)))?;

    Ok(ApiEnvelope::ok(json!({
        "groups": group_list,
        "total": total,
        "page": page,
        "page_size": page_size,
    })))
}

/// 获取群组详情
///
/// GET /api/service/groups/:group_id
/// GET /api/service/channels/{channel_id}/members/{user_id}
/// 内部资金授权(#84):判定 user 是否为 channel 成员(DM 双方 / 群成员)。X-Service-Key 鉴权。
/// channel 不存在或非成员 → is_member=false(不泄露存在性,授权层按 false 拒绝)。
async fn check_channel_member(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path((channel_id, user_id)): Path<(u64, u64)>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;
    let is_member = state
        .channel_service
        .get_channel_opt(channel_id)
        .await
        .map(|c| c.is_member(user_id))
        .unwrap_or(false);
    Ok(ApiEnvelope::ok(serde_json::json!({
        "channel_id": channel_id.to_string(),
        "user_id": user_id.to_string(),
        "is_member": is_member,
    })))
}

async fn get_group(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(group_id): Path<u64>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let group = state
        .channel_service
        .get_group_admin(group_id)
        .await
        .map_err(|e| match e {
            ServerError::NotFound(msg) => ServerError::NotFound(msg),
            _ => ServerError::Database(format!("查询群组详情失败: {}", e)),
        })?;

    Ok(ApiEnvelope::ok(group))
}

/// 解散群组
///
/// DELETE /api/service/groups/:group_id
async fn dissolve_group(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(group_id): Path<u64>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    state
        .channel_service
        .dissolve_group_admin(group_id)
        .await
        .map_err(|e| match e {
            ServerError::NotFound(msg) => ServerError::NotFound(msg),
            ServerError::ServiceUnavailable(_) => e,
            _ => ServerError::Database(format!("解散群组失败: {}", e)),
        })?;

    Ok(ApiEnvelope::ok(json!({
        "success": true,
        "group_id": group_id,
        "message": "群组已解散"
    })))
}

// =====================================================
// Room 频道管理
// =====================================================

use crate::infra::next_channel_id;

/// 创建 Room 频道
///
/// POST /api/service/room
async fn create_room_channel(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Json(payload): Json<dto::CreateRoomChannelRequest>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let channel_id = next_channel_id();
    if payload.ticket_required {
        state.room_access.set_ticket_required(channel_id, true).await?;
    }
    let name = payload
        .name
        .unwrap_or_else(|| format!("Room-{}", channel_id));

    info!(
        "📡 Admin: 创建 Room 频道 channel_id={}, name={}",
        channel_id, name
    );

    Ok(ApiEnvelope::ok(json!({
        "success": true,
        "channel_id": channel_id,
        "name": name,
        "ticket_required": payload.ticket_required,
        "message": "频道创建成功"
    })))
}

/// 获取 Room 频道列表
///
/// GET /api/service/room?page=1&page_size=20
async fn list_room_channels(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let page = params
        .get("page")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1)
        .max(1);
    let page_size = params
        .get("page_size")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(20)
        .min(100);

    let all_channels = state.subscribe_manager.get_all_channels();
    let total_channels = all_channels.len();
    let total_sessions = state.subscribe_manager.get_total_session_count();

    // 分页
    let start = ((page - 1) * page_size) as usize;
    let channels: Vec<Value> = all_channels
        .into_iter()
        .skip(start)
        .take(page_size as usize)
        .map(|(channel_id, session_count)| {
            json!({
                "channel_id": channel_id,
                "online_count": session_count,
            })
        })
        .collect();

    Ok(ApiEnvelope::ok(json!({
        "channels": channels,
        "total": total_channels,
        "total_sessions": total_sessions,
        "page": page,
        "page_size": page_size,
    })))
}

/// 获取 Room 频道详情
///
/// GET /api/service/room/:channel_id
async fn get_room_channel(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(channel_id): Path<u64>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let online_count = state.subscribe_manager.get_channel_online_count(channel_id);

    Ok(ApiEnvelope::ok(json!({
        "channel_id": channel_id,
        "online_count": online_count,
    })))
}

/// Room 访问撤权（ROOM_CHANNEL_SPEC §4.8）
///
/// POST /api/service/room/:channel_id/revoke `{user_id, device_id?}`。持久记录撤权，清除该
/// UID（指定设备或全部设备）在此 Room 的现有订阅；签发早于撤权的旧票据不能再入场。
async fn revoke_room_access(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(channel_id): Path<u64>,
    Json(payload): Json<dto::RevokeRoomAccessRequest>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;
    // An absent device_id revokes every device; a supplied one must be canonical.
    let device = payload.device_id.as_deref();
    if let Some(d) = device {
        crate::auth::validate_device_id(d)?;
    }
    let removed = match payload.revoked_before_ms {
        Some(cutoff) => state.room_access.revoke_before(channel_id, payload.user_id, device, cutoff).await?,
        None => state.room_access.revoke(channel_id, payload.user_id, device).await?,
    };
    Ok(ApiEnvelope::ok(json!({
        "channel_id": channel_id,
        "user_id": payload.user_id,
        "device_id": device.unwrap_or(""),
        "sessions_removed": removed,
    })))
}

/// Room 频道广播
///
/// POST /api/service/room/:channel_id/broadcast
async fn room_broadcast(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(channel_id): Path<u64>,
    Json(payload): Json<dto::RoomBroadcastRequest>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    // 持票订阅已到期的会话不再投递（ROOM_CHANNEL_SPEC §4.8）。
    let sessions = state
        .room_access
        .deliverable(channel_id, state.subscribe_manager.get_channel_sessions(channel_id), true).await;
    let online_count = sessions.len();

    let message_bytes: Vec<u8> = match payload.content_base64.as_deref() {
        Some(b64) => match base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()) {
            Ok(bytes) => bytes,
            Err(e) => {
                return Err(ServerError::BadRequest(format!("invalid content_base64: {e}")));
            }
        },
        None => payload.content.clone().into_bytes(),
    };
    let publisher = payload.sender_id.map(|id| id.to_string());
    let server_msg_id = crate::infra::next_message_id();

    // Room 广播使用 PublishRequest（发布订阅协议）
    let publish_request = privchat_protocol::protocol::PublishRequest {
        channel_id,
        topic: payload.topic.clone().filter(|t| !t.is_empty()),
        timestamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        payload: message_bytes,
        publisher,
        server_message_id: Some(server_msg_id),
    };

    if let Err(e) = state
        .room_history_service
        .append_history(channel_id, &publish_request)
        .await
    {
        warn!(
            "⚠️ Room history append 失败 channel_id={}, server_msg_id={}, error={}",
            channel_id, server_msg_id, e
        );
    }

    if sessions.is_empty() {
        debug!(
            "📡 Room broadcast: channel_id={}, 无在线订阅者，仅写入历史",
            channel_id
        );
        return Ok(ApiEnvelope::ok(json!({
            "success": true,
            "channel_id": channel_id,
            "online_count": 0,
            "delivered": 0,
            "server_message_id": server_msg_id,
            "message": "频道内无在线订阅者"
        })));
    }

    let transport = state.connection_manager.transport_server.read().await;
    let Some(server) = transport.as_ref() else {
        return Err(ServerError::Internal("TransportServer 未就绪".to_string()));
    };

    let server = server.clone();
    drop(transport);

    let payload_bytes = privchat_protocol::encode_message(&publish_request)
        .map_err(|e| ServerError::Protocol(format!("编码消息失败: {}", e)))?;

    // 有界并发广播：避免在线人数过多时为每个 session spawn 一个 task。
    let payload_bytes = std::sync::Arc::new(payload_bytes);
    let mut delivered = 0usize;
    for batch in sessions.chunks(ROOM_BROADCAST_MAX_CONCURRENCY) {
        // Recheck persisted revocations for each bounded batch, not only when
        // the broadcast was first queued. Already in-flight sends cannot be recalled.
        let batch = state.room_access.deliverable(channel_id, batch.to_vec(), true).await;
        delivered += stream::iter(batch)
        .map(|sid| {
            let server = server.clone();
            let bytes = payload_bytes.clone();
            let room_access = state.room_access.clone();
            async move {
                // A queued recipient may have expired/unsubscribed after the fanout snapshot.
                if !room_access.is_locally_current(channel_id, &sid) {
                    return false;
                }
                let options = privchat_protocol::protocol::MessageType::PublishRequest as u8;
                match server
                    .send_with_options(sid.clone(), (*bytes).clone().into(), options)
                    .await {
                    Ok(_) => {
                        debug!("📡 Room publish -> session {} 成功", sid);
                        true
                    }
                    Err(e) => {
                        warn!("📡 Room publish -> session {} 失败: {}", sid, e);
                        false
                    }
                }
            }
        })
        .buffer_unordered(ROOM_BROADCAST_MAX_CONCURRENCY)
        .fold(0usize, |acc, ok| async move { acc + usize::from(ok) })
        .await;
    }

    info!(
        "📡 Admin: Room 广播 channel_id={}, 在线={}, 投递={}",
        channel_id, online_count, delivered
    );

    Ok(ApiEnvelope::ok(json!({
        "success": true,
        "channel_id": channel_id,
        "online_count": online_count,
        "delivered": delivered,
        "server_message_id": server_msg_id,
    })))
}

// =====================================================
// 好友管理
// =====================================================

/// 创建好友关系
///
/// POST /api/service/friendships
///
/// 让两个用户成为好友，并自动创建私聊会话
async fn create_friendship(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Json(request): Json<dto::CreateFriendshipRequest>,
) -> ApiResult<dto::CreateFriendshipResponse> {
    verify_service_key(&headers, &state).await?;

    let user1_id = request.user1_id;
    let user2_id = request.user2_id;

    info!("创建好友关系: {} <-> {}", user1_id, user2_id);

    if !state.user_service.exists(user1_id).await? {
        return Err(ServerError::NotFound(format!("用户 {} 不存在", user1_id)));
    }
    if !state.user_service.exists(user2_id).await? {
        return Err(ServerError::NotFound(format!("用户 {} 不存在", user2_id)));
    }

    let channel_id = state
        .channel_service
        .create_friendship_admin(user1_id, user2_id)
        .await
        .map_err(|e| match e {
            ServerError::Validation(msg) => ServerError::Validation(msg),
            _ => ServerError::Database(format!("创建好友关系失败: {}", e)),
        })?;

    // 通知双方在线设备(与常规 accept 同一事件),避免客户端要重登才看到新好友。
    crate::rpc::contact::friend::push_helpers::push_friend_request_status_changed_via(
        &state.connection_manager,
        user1_id,
        user2_id,
        1,
        user1_id,
    )
    .await;

    // 🔴 好友关系成立必须走**通用失效控制面**，与 `friend/accept` 同一条路
    // （`rpc/contact/friend/accept.rs`）。
    //
    // 上面那条 `friend.request.status_changed` 是老的专用 topic：Rust SDK 收到它
    // 只当提醒，TS SDK 根本不认这个 topic。于是这条 admin 路径（邀请码注册自动加好友
    // 用的就是它）建好的好友关系，客户端要等下一次冷启动 resume sync 才知道——
    // 真机表现是新 DM 的标题一直停在「加载中」。
    //
    // entity invalidation 两端 SDK 都会真的去拉 friend 增量，而 friend payload 里
    // 内嵌了对端的 user 实体，会话标题因此一次到位。
    let publisher =
        crate::service::EntityInvalidationPublisher::new(state.connection_manager.clone());
    if let Err(error) = publisher
        .publish_friend_pair_change(
            user1_id,
            user2_id,
            privchat_protocol::EntityMutationHint::Upsert,
        )
        .await
    {
        // 推送是尽力而为：客户端下次 resume sync 仍会收敛，不能因此让建好友失败。
        warn!(user1_id, user2_id, %error, "friend invalidation dispatch failed");
    }

    Ok(ApiEnvelope::ok(dto::CreateFriendshipResponse {
        success: true,
        user1_id,
        user2_id,
        channel_id,
        message: "好友关系已创建，会话已生成".to_string(),
    }))
}

/// 获取好友关系列表
///
/// GET /api/service/friendships?page=1&page_size=20
///
/// 注意：好友关系存储在内存中（FriendService），这里通过私聊会话推断好友关系
async fn list_friendships(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let page = params
        .get("page")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1);
    let page_size = params
        .get("page_size")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(20)
        .min(100);

    let (friendship_list, total) = state
        .channel_service
        .list_friendships_admin(page, page_size)
        .await
        .map_err(|e| ServerError::Database(format!("查询好友关系失败: {}", e)))?;

    Ok(ApiEnvelope::ok(json!({
        "friendships": friendship_list,
        "total": total,
        "page": page,
        "page_size": page_size,
    })))
}

/// 获取用户的好友列表
///
/// GET /api/service/friendships/:user_id
///
/// 通过私聊会话推断用户的好友列表
async fn get_user_friends(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let friend_ids = state
        .channel_service
        .get_user_friends_admin(user_id)
        .await
        .map_err(|e| ServerError::Database(format!("查询用户好友列表失败: {}", e)))?;

    let mut friends = Vec::new();
    for friend_id in friend_ids {
        // 获取好友用户信息
        if let Ok(Some(friend_user)) = state.user_service.find_by_id(friend_id).await {
            friends.push(json!({
                "user_id": friend_id,
                "username": friend_user.username,
                "display_name": friend_user.display_name,
                "avatar_url": friend_user.avatar_url,
            }));
        }
    }

    Ok(ApiEnvelope::ok(json!({
        "user_id": user_id,
        "friends": friends,
        "total": friends.len(),
    })))
}

// =====================================================
// 用户群组
// =====================================================

/// 获取用户加入的群组列表
///
/// GET /api/service/users/:user_id/groups
async fn get_user_groups(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let groups = state
        .channel_service
        .get_user_groups_admin(user_id)
        .await
        .map_err(|e| ServerError::Database(format!("查询用户群组列表失败: {}", e)))?;

    Ok(ApiEnvelope::ok(json!({
        "user_id": user_id,
        "groups": groups,
    })))
}

// =====================================================
// 登录日志
// =====================================================

/// 登录日志查询参数
#[derive(Debug, Deserialize)]
struct LoginLogQuery {
    user_id: Option<i64>,
    ip_address: Option<String>,
    status: Option<i16>,
    start_time: Option<i64>,
    end_time: Option<i64>,
    page: Option<i64>,
    page_size: Option<i64>,
}

/// 获取登录日志列表
///
/// GET /api/service/login-logs?user_id=123&page=1&page_size=20
async fn list_login_logs(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Query(params): Query<LoginLogQuery>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let page = params.page.unwrap_or(1);
    let page_size = params.page_size.unwrap_or(20).min(100);
    if page < 1 || page_size < 1 {
        return Err(ServerError::Validation("页码和每页条数必须为正数".into()));
    }
    let offset = (page - 1).checked_mul(page_size)
        .ok_or_else(|| ServerError::Validation("分页范围过大".into()))?;

    let query = crate::repository::LoginLogQuery {
        user_id: params.user_id,
        device_id: None,
        ip_address: params.ip_address,
        status: params.status,
        start_time: params.start_time,
        end_time: params.end_time,
        limit: Some(page_size),
        offset: Some(offset),
    };

    let (total, log_list) = state
        .login_log_repository
        .admin_page(query)
        .await
        .map_err(|_| ServerError::Database("查询登录日志失败".into()))?;

    Ok(ApiEnvelope::ok(json!({
        "logs": log_list,
        "total": total,
        "page": page,
        "page_size": page_size,
    })))
}

/// 获取登录日志详情
///
/// GET /api/service/login-logs/:log_id
async fn get_login_log(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(log_id): Path<i64>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let log = state
        .login_log_repository
        .get_by_id(log_id)
        .await
        .map_err(|_| ServerError::Database("查询登录日志详情失败".into()))?
        .ok_or_else(|| ServerError::NotFound(format!("登录日志 {} 不存在", log_id)))?;

    Ok(ApiEnvelope::ok(json!({
        "log_id": log.log_id,
        "user_id": log.user_id,
        "device_id": log.device_id.to_string(),
        "token_jti": log.token_jti,
        "token_created_at": log.token_created_at,
        "token_first_used_at": log.token_first_used_at,
        "device_type": log.device_type,
        "device_name": log.device_name,
        "device_model": log.device_model,
        "os_version": log.os_version,
        "app_id": log.app_id,
        "app_version": log.app_version,
        "ip_address": log.ip_address,
        "user_agent": log.user_agent,
        "login_method": log.login_method,
        "auth_source": log.auth_source,
        "status": log.status,
        "risk_score": log.risk_score,
        "is_new_device": log.is_new_device,
        "is_new_location": log.is_new_location,
        "risk_factors": log.risk_factors,
        "notification_sent": log.notification_sent,
        "notification_method": log.notification_method,
        "notification_sent_at": log.notification_sent_at,
        "metadata": log.metadata,
        "created_at": log.created_at,
    })))
}

// =====================================================
// 设备管理
// =====================================================

/// 获取设备列表
///
/// GET /api/service/devices?user_id=123&page=1&page_size=20
async fn list_devices(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let page = params
        .get("page")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1).max(1);
    let page_size = params
        .get("page_size")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(20)
        .clamp(1, 100);
    let user_id_filter = params.get("user_id").and_then(|s| s.parse::<u64>().ok());

    let (devices, total) = state
        .device_manager_db
        .list_devices_admin(page, page_size, user_id_filter)
        .await
        .map_err(|e| ServerError::Database(format!("查询设备列表失败: {}", e)))?;

    let device_list: Vec<Value> = devices
        .into_iter()
        .map(|d| {
            let device_type_str = match d.device_type {
                crate::auth::models::DeviceType::IOS => "ios",
                crate::auth::models::DeviceType::Android => "android",
                crate::auth::models::DeviceType::MacOS => "macos",
                crate::auth::models::DeviceType::Windows => "windows",
                crate::auth::models::DeviceType::Linux => "linux",
                crate::auth::models::DeviceType::HarmonyOS => "ohos",
                crate::auth::models::DeviceType::Mobile => "mobile",
                crate::auth::models::DeviceType::Desktop => "desktop",
                crate::auth::models::DeviceType::Web => "web",
                crate::auth::models::DeviceType::Unknown => "unknown",
            };
            json!({
                "device_id": d.device_id,
                "device_name": d.device_name,
                "device_model": d.device_model,
                "app_id": d.app_id,
                "device_type": device_type_str,
                "last_active_at": d.last_active_at.timestamp_millis(),
                "created_at": d.created_at.timestamp_millis(),
                "ip_address": d.ip_address,
            })
        })
        .collect();

    Ok(ApiEnvelope::ok(json!({
        "devices": device_list,
        "total": total,
        "page": page,
        "page_size": page_size,
    })))
}

/// 获取设备详情
///
/// GET /api/service/devices/:device_id
async fn get_device(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;
    crate::auth::validate_device_id(&device_id)?;

    let device = state
        .device_manager_db
        .get_device_admin(&device_id)
        .await
        .map_err(|e| match e {
            ServerError::NotFound(msg) => ServerError::NotFound(msg),
            _ => ServerError::Database(format!("查询设备详情失败: {}", e)),
        })?;

    let device_type_str = match device.device_type {
        crate::auth::models::DeviceType::IOS => "ios",
        crate::auth::models::DeviceType::Android => "android",
        crate::auth::models::DeviceType::MacOS => "macos",
        crate::auth::models::DeviceType::Windows => "windows",
        crate::auth::models::DeviceType::Linux => "linux",
        crate::auth::models::DeviceType::HarmonyOS => "ohos",
        crate::auth::models::DeviceType::Mobile => "mobile",
        crate::auth::models::DeviceType::Desktop => "desktop",
        crate::auth::models::DeviceType::Web => "web",
        crate::auth::models::DeviceType::Unknown => "unknown",
    };

    Ok(ApiEnvelope::ok(json!({
        "device_id": device.device_id,
        "device_name": device.device_name,
        "device_model": device.device_model,
        "app_id": device.app_id,
        "device_type": device_type_str,
        "last_active_at": device.last_active_at.timestamp_millis(),
        "created_at": device.created_at.timestamp_millis(),
        "ip_address": device.ip_address,
    })))
}

/// 获取用户的所有设备
///
/// GET /api/service/devices/user/:user_id
async fn get_user_devices(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let devices = state
        .device_manager_db
        .get_user_devices(user_id)
        .await
        .map_err(|e| ServerError::Database(format!("查询用户设备失败: {}", e)))?;

    let device_list: Vec<Value> = devices
        .into_iter()
        .map(|d| {
            let device_type_str = match d.device_type {
                crate::auth::models::DeviceType::IOS => "ios",
                crate::auth::models::DeviceType::Android => "android",
                crate::auth::models::DeviceType::MacOS => "macos",
                crate::auth::models::DeviceType::Windows => "windows",
                crate::auth::models::DeviceType::Linux => "linux",
                crate::auth::models::DeviceType::HarmonyOS => "ohos",
                crate::auth::models::DeviceType::Mobile => "mobile",
                crate::auth::models::DeviceType::Desktop => "desktop",
                crate::auth::models::DeviceType::Web => "web",
                crate::auth::models::DeviceType::Unknown => "unknown",
            };
            json!({
                "device_id": d.device_id,
                "device_name": d.device_name,
                "device_model": d.device_model,
                "app_id": d.app_id,
                "device_type": device_type_str,
                "last_active_at": d.last_active_at.timestamp_millis(),
                "created_at": d.created_at.timestamp_millis(),
                "ip_address": d.ip_address,
            })
        })
        .collect();

    Ok(ApiEnvelope::ok(json!({
        "user_id": user_id,
        "devices": device_list,
        "total": device_list.len(),
    })))
}

// =====================================================
// 统计报表
// =====================================================

/// 获取系统统计信息
///
/// GET /api/service/stats
async fn get_stats(State(state): State<AdminServerState>, headers: HeaderMap) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    // 用户数
    let user_count = state.user_service.count().await?;

    // 群组数
    let group_stats = state
        .channel_service
        .get_group_stats_admin()
        .await
        .map_err(|e| ServerError::Database(format!("获取群组统计失败: {}", e)))?;
    let group_total = group_stats["total"].as_u64().unwrap_or(0) as usize;

    // 消息数
    let message_stats = message_counts(&state).await?;
    let message_total = message_stats["total"].as_u64().unwrap_or(0) as usize;

    // 设备数
    let (_, device_total) = state
        .device_manager_db
        .list_devices_admin(1, 1, None)
        .await
        .map_err(|e| ServerError::Database(format!("获取设备统计失败: {}", e)))?;

    Ok(ApiEnvelope::ok(json!({
        "users": {
            "total": user_count,
        },
        "groups": {
            "total": group_total,
        },
        "messages": {
            "total": message_total,
        },
        "devices": {
            "total": device_total as usize,
        },
    })))
}

/// 获取用户统计
///
/// GET /api/service/stats/users
async fn get_user_stats(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let total = state.user_service.count().await?;

    Ok(ApiEnvelope::ok(json!({
        "total": total,
        "active": 0,  // TODO
        "inactive": 0,  // TODO
    })))
}

/// 获取群组统计
///
/// GET /api/service/stats/groups
async fn get_group_stats(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let stats = state
        .channel_service
        .get_group_stats_admin()
        .await
        .map_err(|e| ServerError::Database(format!("获取群组统计失败: {}", e)))?;

    Ok(ApiEnvelope::ok(stats))
}

/// 获取消息统计
///
/// GET /api/service/stats/messages
async fn get_message_stats(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let stats = message_counts(&state).await?;

    Ok(ApiEnvelope::ok(stats))
}

// =====================================================
// 聊天记录
// =====================================================

/// 消息查询参数
#[derive(Debug, Deserialize)]
struct MessageQuery {
    after_message_id: Option<u64>,
    asc: Option<bool>,
    channel_id: Option<u64>,
    user_id: Option<u64>,
    start_time: Option<i64>,
    end_time: Option<i64>,
    page: Option<u32>,
    page_size: Option<u32>,
}

/// 获取消息列表
///
/// GET /api/service/messages?channel_id=123&user_id=456&page=1&page_size=20
async fn list_messages(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Query(params): Query<MessageQuery>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let page = params.page.unwrap_or(1).max(1);
    let page_size = params.page_size.unwrap_or(20).clamp(1, 100);
    if params.after_message_id.is_some() || params.asc.is_some() {
        if params.asc != Some(true)
            || params.after_message_id.is_none()
            || params.channel_id.is_none()
            || params.page.is_some_and(|p| p != 1)
            || params.user_id.is_some()
            || params.start_time.is_some()
            || params.end_time.is_some()
        {
            return Err(ServerError::Validation(
                "cursor requires channel_id, after_message_id and asc=true; no offset/filter"
                    .into(),
            ));
        }
        let messages = state
            .message_service
            .admin_list_after(
                params.channel_id.unwrap(),
                params.after_message_id.unwrap(),
                page_size,
            )
            .await?;
        return Ok(ApiEnvelope::ok(
            json!({"messages":messages,"total":messages.len(),"page":1,"page_size":page_size}),
        ));
    }

    let (message_list, total) = state
        .message_service
        .admin_list(
            params.channel_id,
            params.user_id,
            params.start_time,
            params.end_time,
            page,
            page_size,
        )
        .await?;

    Ok(ApiEnvelope::ok(json!({
        "messages": message_list,
        "total": total,
        "page": page,
        "page_size": page_size,
    })))
}

/// 获取消息详情
///
/// GET /api/service/messages/:message_id
async fn get_message(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(message_id): Path<u64>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;

    let message = state
        .message_service
        .admin_get(message_id)
        .await?
        .ok_or_else(|| ServerError::NotFound(format!("消息 {} 不存在", message_id)))?;

    Ok(ApiEnvelope::ok(message))
}

// =====================================================
// P0: 用户封禁/解封
// =====================================================

/// 封禁用户
///
/// POST /api/service/users/:user_id/suspend
async fn suspend_user(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
    Json(request): Json<dto::SuspendUserRequest>,
) -> ApiResult<dto::SuspendUserResponse> {
    verify_service_key(&headers, &state).await?;

    let reason = request.reason.as_deref().unwrap_or("admin_suspend");
    let result = state.admin_service.suspend_user(user_id, reason).await?;

    Ok(ApiEnvelope::ok(dto::SuspendUserResponse {
        success: true,
        user_id,
        previous_status: result.previous_status,
        current_status: 2,
        reason: request.reason,
        revoked_devices: result.revoked_devices,
        message: "用户已封禁".to_string(),
    }))
}

/// 解封用户
///
/// POST /api/service/users/:user_id/unsuspend
async fn unsuspend_user(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
) -> ApiResult<dto::UnsuspendUserResponse> {
    verify_service_key(&headers, &state).await?;

    let result = state.admin_service.unsuspend_user(user_id).await?;

    Ok(ApiEnvelope::ok(dto::UnsuspendUserResponse {
        success: true,
        user_id,
        previous_status: result.previous_status,
        current_status: 0,
        message: "用户已解封".to_string(),
    }))
}

// =====================================================
// P0: 设备强制踢出
// =====================================================

/// 踢出指定设备
///
/// POST /api/service/devices/:device_id/revoke
async fn revoke_device(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
    Json(request): Json<dto::RevokeDeviceRequest>,
) -> ApiResult<dto::RevokeDeviceResponse> {
    verify_service_key(&headers, &state).await?;
    crate::auth::validate_device_id(&device_id)?;

    let reason = request.reason.as_deref().unwrap_or("admin_revoke");
    state
        .admin_service
        .revoke_device(request.user_id, &device_id, reason)
        .await?;

    Ok(ApiEnvelope::ok(dto::RevokeDeviceResponse {
        success: true,
        device_id,
        user_id: request.user_id,
        message: "设备已踢出".to_string(),
    }))
}

/// 撤销用户的全部设备
///
/// POST /api/service/users/:user_id/revoke-all-devices
async fn revoke_all_user_devices(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
    Json(request): Json<dto::RevokeAllDevicesRequest>,
) -> ApiResult<dto::RevokeAllDevicesResponse> {
    verify_service_key(&headers, &state).await?;

    let reason = request.reason.as_deref().unwrap_or("admin_revoke_all");
    let revoked_count = state
        .admin_service
        .revoke_all_devices(user_id, reason)
        .await?;

    Ok(ApiEnvelope::ok(dto::RevokeAllDevicesResponse {
        success: true,
        user_id,
        revoked_count,
        message: format!("已撤销 {} 个设备", revoked_count),
    }))
}

// =====================================================
// P0: 群组成员管理
// =====================================================

/// 获取群组成员列表（分页）
///
/// GET /api/service/groups/:group_id/members?page=1&page_size=20
///
/// 群详情不再内嵌完整成员数组，成员一律从这里翻页取。
async fn list_group_members(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(group_id): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
) -> ApiResult<dto::ListGroupMembersResponse> {
    verify_service_key(&headers, &state).await?;

    let page = params
        .get("page")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1)
        .max(1);
    let page_size = params
        .get("page_size")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(20)
        .clamp(1, 200);

    let (members, total) = state
        .channel_service
        .list_members_admin(group_id, page, page_size)
        .await?;

    Ok(ApiEnvelope::ok(dto::ListGroupMembersResponse {
        group_id,
        members,
        total,
        page,
        page_size,
    }))
}

/// 移除群组成员
///
/// DELETE /api/service/groups/:group_id/members/:user_id
async fn remove_group_member(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path((group_id, user_id)): Path<(u64, u64)>,
) -> ApiResult<dto::RemoveGroupMemberResponse> {
    verify_service_key(&headers, &state).await?;

    state
        .channel_service
        .remove_member_admin(group_id, user_id)
        .await?;

    Ok(ApiEnvelope::ok(dto::RemoveGroupMemberResponse {
        success: true,
        group_id,
        user_id,
        message: "成员已移除".to_string(),
    }))
}

/// 更新群成员角色（管理 API，仅 Admin / Member 互切；Owner 不允许通过此接口设置）
///
/// PUT /api/service/groups/:group_id/members/:user_id/role
/// body: { "role": "admin" | "member" }
#[derive(Debug, serde::Deserialize)]
struct SetMemberRoleRequest {
    role: String,
}

async fn set_group_member_role(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path((group_id, user_id)): Path<(u64, u64)>,
    Json(req): Json<SetMemberRoleRequest>,
) -> ApiResult<serde_json::Value> {
    verify_service_key(&headers, &state).await?;

    let role = match req.role.to_lowercase().as_str() {
        "admin" => crate::model::channel::MemberRole::Admin,
        "member" => crate::model::channel::MemberRole::Member,
        "owner" => {
            return Err(ServerError::Validation(
                "禁止通过此接口设置 Owner 角色".to_string(),
            ));
        }
        other => {
            return Err(ServerError::Validation(format!(
                "不支持的角色: {}（仅支持 admin / member）",
                other
            )));
        }
    };

    state
        .channel_service
        .set_member_role_admin(group_id, user_id, role)
        .await?;

    Ok(ApiEnvelope::ok(serde_json::json!({
        "success": true,
        "group_id": group_id,
        "user_id": user_id,
        "role": req.role.to_lowercase(),
        "message": "角色已更新",
    })))
}

// =====================================================
// P0: 消息撤回 + 系统消息
// =====================================================

/// 管理员撤回消息
///
/// POST /api/service/messages/:message_id/revoke
///
/// admin 入口只做权限校验（`verify_service_key`）+ 委托到 `MessageService::revoke_message_admin`。
/// 跳过发送者/48h 限制，但共享 RPC 侧同一套副作用编排（事件/缓存/PTS/推送/离线清理）。
/// 见 `ADMIN_API_SPEC §1.4 Global Service Convergence Rule`。
async fn revoke_message(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(message_id): Path<u64>,
    Json(_request): Json<dto::RevokeMessageRequest>,
) -> ApiResult<dto::RevokeMessageResponse> {
    verify_service_key(&headers, &state).await?;

    let summary = state
        .message_service
        .revoke_message_admin(message_id, crate::config::SYSTEM_USER_ID)
        .await?;

    Ok(ApiEnvelope::ok(dto::RevokeMessageResponse {
        success: true,
        message_id: summary.message_id,
        channel_id: summary.channel_id,
        revoked_at: summary.revoked_at_ms,
        message: "消息已撤回".to_string(),
    }))
}

/// 发送系统消息
///
/// POST /api/service/messages/send-system
async fn send_system_message(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Json(request): Json<dto::SendSystemMessageRequest>,
) -> ApiResult<dto::SendSystemMessageResponse> {
    verify_service_key(&headers, &state).await?;

    let message_type = parse_content_message_type(request.message_type.as_deref())?;

    let metadata = request
        .metadata
        .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));

    // sender_id 缺省 SYSTEM_USER_ID；非缺省时强校验 user_type ∈ {System, Bot}。
    let sender_id = request.sender_id.unwrap_or(crate::config::SYSTEM_USER_ID);
    if sender_id != crate::config::SYSTEM_USER_ID {
        ensure_system_sender(&state, sender_id).await?;
    }

    let (channel_type, recipients) =
        resolve_channel_type_and_members(&state, request.channel_id).await?;

    let result = state
        .message_service
        .send_system_as_admin(crate::service::ServerSendMessageRequest {
            channel_id: request.channel_id,
            sender_id,
            content: request.content.clone(),
            message_type,
            metadata,
            channel_type,
            recipient_user_ids: recipients,
            dedup_key: None, // 系统灰条通知不需要卡片幂等
            attachment_refs_override: None,
        })
        .await
        .map_err(|e| ServerError::Internal(format!("发送系统消息失败: {}", e)))?;

    Ok(ApiEnvelope::ok(dto::SendSystemMessageResponse {
        success: true,
        message_id: result.message_id,
        channel_id: request.channel_id,
        created_at: result.created_at,
        message: "系统消息已发送".to_string(),
    }))
}

/// 发送系统消息到指定用户（私聊形式）
///
/// POST /api/service/system-messages/send-to-user
///
/// body: { "user_id": <u64>, "content": <string>, "message_type": "text"?, "metadata": {}? }
///
/// 使用 SYSTEM_USER_ID 作为发送者，自动 ensure 系统账号与目标用户之间的私聊频道，然后写消息。
/// 返回 { channel_id, message_id, created_at }。
#[derive(Debug, serde::Deserialize)]
struct SendSystemMessageToUserRequest {
    user_id: u64,
    dedup_key: Option<String>,
    content: String,
    message_type: Option<String>,
    metadata: Option<serde_json::Value>,
    /// 发送者 user_id（可选，缺省 SYSTEM_USER_ID）。**必须** user_type ∈ {1,2}。
    sender_id: Option<u64>,
}

fn notice_failure(stage: &'static str) {
    if std::env::var_os("PRIVCHAT_LOOKUP_FAILURES").is_some() {
        eprintln!("system_notice_failure {stage}");
    }
}

async fn send_system_message_to_user(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Json(request): Json<SendSystemMessageToUserRequest>,
) -> ApiResult<serde_json::Value> {
    verify_service_key(&headers, &state).await?;

    // sender_id 缺省 SYSTEM_USER_ID；非缺省时强校验 user_type ∈ {System, Bot}。
    let sender_id = request.sender_id.unwrap_or(crate::config::SYSTEM_USER_ID);
    if sender_id != crate::config::SYSTEM_USER_ID {
        ensure_system_sender(&state, sender_id).await
            .inspect_err(|_| notice_failure("sender"))?;
    }

    let dedup_key = request.dedup_key.as_ref().map(|key| {
        if key.is_empty() || key.len() > 128 || !key.bytes().all(|c| c.is_ascii_alphanumeric() || b":-_".contains(&c)) {
            return Err(ServerError::Validation("invalid system message dedup_key".into()));
        }
        Ok(format!("service-notice:{sender_id}:{}:{key}", request.user_id))
    }).transpose()?;
    let message_type = parse_content_message_type(request.message_type.as_deref())?;
    let metadata = request
        .metadata
        .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));

    // ChannelService.ensure_direct_channel_for_admin 内部已校验 sender_id != target_user_id。
    let channel_id = state
        .channel_service
        .ensure_direct_channel_for_admin(sender_id, request.user_id)
        .await.inspect_err(|_| notice_failure("direct"))?;

    let result = state
        .message_service
        .send_system_as_admin(crate::service::ServerSendMessageRequest {
            channel_id,
            sender_id,
            content: request.content.clone(),
            message_type,
            metadata,
            channel_type: privchat_protocol::protocol::ChannelType::Direct.as_wire(),
            recipient_user_ids: vec![sender_id, request.user_id],
            dedup_key,
            attachment_refs_override: None,
        })
        .await
        .map_err(|error| match error.downcast::<ServerError>() {
            Ok(conflict @ ServerError::Duplicate(_)) => conflict,
            _ => {
                notice_failure("commit");
                ServerError::Internal("发送系统消息失败".into())
            }
        })?;

    // Service messages bypass SendMessageHandler. Publish only after the first durable
    // insert, leaving mute, device presence and privacy decisions to PushPlanner.
    if result.inserted && request.dedup_key.is_some() {
        if let Some(bus) = crate::handler::send_message_handler::get_global_event_bus() {
            let event = crate::domain::events::DomainEvent::MessageCommitted {
                message_id: result.message_id,
                conversation_id: channel_id,
                sender_id,
                recipient_id: request.user_id,
                content_preview: "你有一条新的服务通知".to_owned(),
                channel_type: privchat_protocol::protocol::ChannelType::Direct.as_wire().into(),
                message_type: message_type.as_str().to_string(),
                timestamp: result.created_at / 1000,
                device_id: None,
            };
            if let Err(error) = bus.publish(event) {
                tracing::warn!(%error, "service notification push event not queued");
            }
        }
    }

    Ok(ApiEnvelope::ok(serde_json::json!({
        "success": true,
        "user_id": request.user_id,
        "sender_id": sender_id,
        "channel_id": channel_id,
        "message_id": result.message_id,
        "created_at": result.created_at,
    })))
}

// =====================================================
// P0: 安全管控
// =====================================================

/// 获取 Shadow Ban 用户列表
///
/// GET /api/service/security/shadow-banned
async fn list_shadow_banned(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
) -> ApiResult<dto::ListShadowBannedResponse> {
    verify_service_key(&headers, &state).await?;

    let banned = state.security_service.list_shadow_banned().await;

    let users: Vec<dto::ShadowBannedItem> = banned
        .into_iter()
        .map(
            |(user_id, device_id, state, trust_score)| dto::ShadowBannedItem {
                user_id,
                device_id,
                state: format!("{:?}", state),
                trust_score,
            },
        )
        .collect();

    let total = users.len();

    Ok(ApiEnvelope::ok(dto::ListShadowBannedResponse {
        users,
        total,
    }))
}

/// 解除用户的 Shadow Ban
///
/// DELETE /api/service/security/shadow-ban/:user_id
async fn unshadow_ban_user(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
) -> ApiResult<dto::UnshadowBanResponse> {
    verify_service_key(&headers, &state).await?;

    let devices = state
        .device_manager_db
        .get_user_devices(user_id)
        .await
        .map_err(|e| ServerError::Database(format!("查询用户设备失败: {}", e)))?;

    let device_ids: Vec<String> = devices.iter().map(|d| d.device_id.clone()).collect();
    let affected = state
        .security_service
        .unban_all_user_devices(user_id, &device_ids)
        .await;

    Ok(ApiEnvelope::ok(dto::UnshadowBanResponse {
        success: true,
        user_id,
        affected_devices: affected,
        message: "Shadow Ban 已解除".to_string(),
    }))
}

/// 获取用户安全状态
///
/// GET /api/service/security/users/:user_id/state
async fn get_user_security_state(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
) -> ApiResult<dto::UserSecurityStateResponse> {
    verify_service_key(&headers, &state).await?;

    let devices = state
        .device_manager_db
        .get_user_devices(user_id)
        .await
        .map_err(|e| ServerError::Database(format!("查询用户设备失败: {}", e)))?;

    let device_ids: Vec<String> = devices.iter().map(|d| d.device_id.clone()).collect();
    let device_states = state
        .security_service
        .get_user_device_states(user_id, &device_ids)
        .await;

    let devices_dto: Vec<dto::DeviceSecurityState> = device_states
        .into_iter()
        .map(
            |(device_id, client_state, trust_score)| dto::DeviceSecurityState {
                device_id,
                state: client_state
                    .map(|s| format!("{:?}", s))
                    .unwrap_or_else(|| "Unknown".to_string()),
                trust_score,
            },
        )
        .collect();

    Ok(ApiEnvelope::ok(dto::UserSecurityStateResponse {
        user_id,
        devices: devices_dto,
    }))
}

/// 重置用户安全状态
///
/// POST /api/service/security/users/:user_id/reset
async fn reset_user_security_state(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
) -> ApiResult<dto::ResetSecurityStateResponse> {
    verify_service_key(&headers, &state).await?;

    let devices = state
        .device_manager_db
        .get_user_devices(user_id)
        .await
        .map_err(|e| ServerError::Database(format!("查询用户设备失败: {}", e)))?;

    let device_ids: Vec<String> = devices.iter().map(|d| d.device_id.clone()).collect();
    let affected = state
        .security_service
        .unban_all_user_devices(user_id, &device_ids)
        .await;

    Ok(ApiEnvelope::ok(dto::ResetSecurityStateResponse {
        success: true,
        user_id,
        affected_devices: affected,
        message: "安全状态已重置".to_string(),
    }))
}

// =====================================================
// P0: 在线状态
// =====================================================

/// 获取在线连接数
///
/// GET /api/service/presence/online-count
async fn get_online_count(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
) -> ApiResult<dto::OnlineCountResponse> {
    verify_service_key(&headers, &state).await?;

    let count = state.connection_manager.get_connection_count().await;

    Ok(ApiEnvelope::ok(dto::OnlineCountResponse {
        online_count: count,
    }))
}

// =====================================================
// P0: 系统运维
// =====================================================

#[derive(Deserialize)]
struct TimelineRecoveryRequest {
    request_id: uuid::Uuid,
    event_id: String,
    user_id: String,
}

async fn recover_timeline_recipient(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Json(request): Json<TimelineRecoveryRequest>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;
    let parse_id = |value: &str| {
        value.parse::<i64>().ok().filter(|id| *id > 0)
            .ok_or_else(|| ServerError::Validation("Invalid timeline recovery identifier".into()))
    };
    let event_id = parse_id(&request.event_id)?;
    let user_id = parse_id(&request.user_id)?;
    if request.request_id.is_nil() {
        return Err(ServerError::Validation("Invalid timeline recovery request".into()));
    }
    let key_fingerprint = fingerprint(
        headers.get("X-Service-Key").and_then(|key| key.to_str().ok())
            .ok_or_else(|| ServerError::Unauthorized("Missing service key".into()))?,
    );
    let store = &state.dispatch_store;
    let (audit, fresh) = store.claim_recovery_hint(
        request.request_id, event_id, user_id, &key_fingerprint,
    ).await?;
    let mut notified = audit.notified_sessions;
    if fresh {
        let publisher = crate::service::entity_invalidation_publisher::EntityInvalidationPublisher::new(
            state.connection_manager.clone(),
        );
        let count = publisher.publish_timeline_recovery(
            audit.user_id as u64, audit.channel_id as u64, audit.wire_channel_type,
        ).await?;
        let count = i32::try_from(count)
            .map_err(|_| ServerError::Internal("Notification count exceeds range".into()))?;
        store.record_recovery_result(request.request_id, event_id, user_id, count).await?;
        notified = Some(count);
    }
    Ok(ApiEnvelope::ok(json!({
        "request_id": request.request_id,
        "notified_sessions": notified,
    })))
}

/// 健康检查
///
/// Fail readiness without restarting a live process during a database outage.
async fn readiness_check(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
) -> ApiResult<dto::HealthCheckResponse> {
    verify_service_key(&headers, &state).await?;
    let repo = &state.readiness_repository;
    let regional = crate::regional::enabled();
    let unavailable = || ServerError::ServiceUnavailable("Message writer not ready".to_owned());
    let writer = async {
        let view = match (regional, repo.commit_view.get(), repo.receipt_view.get()) {
            (_, None, None) => return Ok(()),
            (false, Some(view), None) | (true, None, Some(view)) => view,
            _ => return Err(unavailable()),
        };
        privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        }.writer_ready(regional).await.map_err(|_| unavailable())
    };
    // Msg still depends on local SQL for some paths. Neither dependency
    // can mask a failed probe of the other.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::try_join!(check_postgres_readiness(repo.pool()), writer)
    }).await.map_err(|_| unavailable())??;
    Ok(health_response(&state).await)
}

async fn check_postgres_readiness(pool: &sqlx::PgPool) -> Result<()> {
    let probe = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(pool),
    )
    .await;
    if !matches!(probe, Ok(Ok(1))) {
        return Err(ServerError::ServiceUnavailable("PostgreSQL not ready".to_string()));
    }
    Ok(())
}

/// GET /api/service/system/health
async fn health_check(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
) -> ApiResult<dto::HealthCheckResponse> {
    verify_service_key(&headers, &state).await?;

    Ok(health_response(&state).await)
}

async fn health_response(state: &AdminServerState) -> ApiEnvelope<dto::HealthCheckResponse> {
    let connections = state.connection_manager.get_connection_count().await;

    ApiEnvelope::ok(dto::HealthCheckResponse {
        status: "ok".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        uptime_secs: state.started_at.elapsed().as_secs(),
        connections,
    })
}

// =====================================================
// 管理端发送消息（指定发送者）
// =====================================================

/// 管理端发送消息（可指定发送者）
///
/// POST /api/service/messages/send
///
/// 与 send-system 不同，此接口允许指定任意 sender_id 作为消息发送者。
/// 用于业务系统让某个用户给另一个用户发消息的场景。
async fn send_message(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Json(request): Json<dto::SendMessageRequest>,
) -> ApiResult<dto::SendMessageResponse> {
    verify_service_key(&headers, &state).await?;

    let message_type = parse_content_message_type(request.message_type.as_deref())?;

    let content_len = request.content.chars().count();
    info!(
        "管理端发送消息: channel_id={}, sender_id={}, type={}, content_len={}",
        request.channel_id,
        request.sender_id,
        request.message_type.as_deref().unwrap_or("text"),
        content_len
    );

    let metadata = request
        .metadata
        .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));

    let (channel_type, recipients) =
        resolve_channel_type_and_members(&state, request.channel_id).await?;

    // Delegation can only target the existing assistant/owner direct. Keep the
    // original service notice key even when a retry uses a different sender.
    let delegated = if let Some(key) = request.dedup_key.as_deref().filter(|s| s.starts_with("service-notice:")) {
        let owner = recipients.iter().copied().find(|id| *id != request.sender_id)
            .ok_or_else(|| ServerError::Validation("missing direct recipient".into()))?;
        if channel_type != 1 || recipients.len() != 2 || !recipients.contains(&request.sender_id)
            || !key.starts_with(&format!("service-notice:{}:{owner}:workspace:", crate::config::SYSTEM_USER_ID)) {
            return Err(ServerError::Validation("invalid delegated notice".into()));
        }
        Some(owner)
    } else { None };

    let result = state
        .message_service
        .send_as_admin(crate::service::ServerSendMessageRequest {
            channel_id: request.channel_id,
            sender_id: request.sender_id,
            content: request.content.clone(),
            message_type,
            metadata,
            channel_type,
            recipient_user_ids: recipients,
            dedup_key: request.dedup_key.clone(),
            attachment_refs_override: None,
        }, delegated)
        .await
        .map_err(|e| {
            warn!(
                "管理端发送消息失败: channel_id={}, sender_id={}, error={}",
                request.channel_id, request.sender_id, e
            );
            match e.downcast::<ServerError>() {
                Ok(error) => error,
                Err(error) => ServerError::Internal(format!("发送消息失败: {}", error)),
            }
        })?;

    if let (true, Some(owner), Some(bus)) = (result.inserted, delegated, crate::handler::send_message_handler::get_global_event_bus()) {
        let event = crate::domain::events::DomainEvent::MessageCommitted {
            message_id: result.message_id,
            conversation_id: request.channel_id,
            sender_id: request.sender_id,
            recipient_id: owner,
            content_preview: "你有一条新的服务通知".to_owned(),
            channel_type: channel_type.into(),
            message_type: message_type.as_str().to_string(),
            timestamp: result.created_at / 1000,
            device_id: None,
        };
        if let Err(error) = bus.publish(event) {
            tracing::warn!(%error, "delegated push event not queued");
        }
    }

    info!(
        "管理端发送消息成功: channel_id={}, sender_id={}, message_id={}, pts={}",
        request.channel_id, request.sender_id, result.message_id, result.pts
    );

    Ok(ApiEnvelope::ok(dto::SendMessageResponse {
        success: true,
        message_id: result.message_id,
        channel_id: request.channel_id,
        sender_id: request.sender_id,
        created_at: result.created_at,
        message: "消息已发送".to_string(),
    }))
}

// =====================================================
// 建群（service API）
// =====================================================

/// 创建群聊
///
/// POST /api/service/groups
///
/// 服务端授权建群：调用方指定群主与初始成员，被加入者无需同意、无需互为好友。
/// 与 RPC `group/group/create` 走同一套原语（create_channel 落库 → 建频道缓存 →
/// 逐个 add_participant + add_member_to_group），差别只是授权来源是 service key
/// 而非发起人的 IM 会话。后续加人/踢人用既有的
/// `POST|DELETE /api/service/groups/:group_id/members[/:user_id]`。
async fn create_group(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Json(request): Json<dto::CreateGroupRequest>,
) -> ApiResult<dto::CreateGroupResponse> {
    verify_service_key(&headers, &state).await?;

    let owner_id = request.owner_id;
    let name = request.name.trim().to_string();
    if name.is_empty() {
        return Err(ServerError::Validation("群名称不能为空".to_string()));
    }
    if !state.user_service.exists(owner_id).await? {
        return Err(ServerError::NotFound(format!("用户 {} 不存在", owner_id)));
    }

    // 去重并剔除群主自身（群主由 Channel::new_group 直接持有）
    let mut initial_members: Vec<u64> = Vec::new();
    for uid in request.member_ids {
        if uid != owner_id && !initial_members.contains(&uid) {
            if !state.user_service.exists(uid).await? {
                return Err(ServerError::NotFound(format!("用户 {} 不存在", uid)));
            }
            initial_members.push(uid);
        }
    }

    // 1. 落库建 channel（由数据库分配 channel_id）
    let response = state
        .channel_service
        .create_channel(
            owner_id,
            crate::model::channel::CreateChannelRequest {
                channel_type: crate::model::channel::ChannelType::Group,
                name: Some(name.clone()),
                description: request.description.clone(),
                member_ids: if crate::regional::enabled() {
                    initial_members.clone()
                } else {
                    vec![]
                },
                is_public: Some(false),
                max_members: None,
            },
        )
        .await?;

    if !response.success {
        let err = response.error.unwrap_or_else(|| "创建会话失败".to_string());
        return Err(ServerError::Internal(format!("创建群聊会话失败: {}", err)));
    }
    let group_id = response.channel.id;
    if group_id == 0 {
        return Err(ServerError::Internal(
            "创建群聊会话失败: channel_id 为 0".to_string(),
        ));
    }

    // 2. 建频道缓存
    state
        .channel_service
        .create_group_chat_with_id(owner_id, name.clone(), group_id)
        .await?;

    // Raft creates the initial members atomically with the group.
    if !crate::regional::enabled() {
        for &uid in &initial_members {
            state
                .channel_service
                .add_participant(group_id, uid, crate::model::channel::MemberRole::Member)
                .await
                .map_err(|e| ServerError::Database(format!("初始成员 {} 入库失败: {}", uid, e)))?;
            state
                .channel_service
                .add_member_to_group(group_id, uid)
                .await?;
        }
    }
    info!(
        "✅ service 建群成功: group_id={}, owner={}, name={}, members={:?}",
        group_id, owner_id, name, initial_members
    );

    Ok(ApiEnvelope::ok(dto::CreateGroupResponse {
        success: true,
        group_id,
        owner_id,
        name,
        member_ids: initial_members,
    }))
}

// =====================================================
// 管理端添加群成员
// =====================================================

/// 添加用户到群组
///
/// POST /api/service/groups/:group_id/members
///
/// 自动添加用户到群组并发送系统公告 "[XXX加入了本群]"
async fn add_group_member(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(group_id): Path<u64>,
    Json(request): Json<dto::AddGroupMemberRequest>,
) -> ApiResult<dto::AddGroupMemberResponse> {
    verify_service_key(&headers, &state).await?;

    let result = state
        .admin_service
        .add_user_to_group_with_announcement(group_id, request.user_id)
        .await?;

    Ok(ApiEnvelope::ok(dto::AddGroupMemberResponse {
        success: true,
        group_id,
        user_id: request.user_id,
        announcement_message_id: result.announcement_message_id,
        message: "用户已加入群组".to_string(),
    }))
}

// =====================================================
// 在线用户列表
// =====================================================

/// 获取在线用户列表
///
/// GET /api/service/presence/users
///
/// 返回当前所有在线用户及其设备信息
async fn list_online_users(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Query(params): Query<dto::PageParams>,
) -> ApiResult<dto::ListOnlineUsersResponse> {
    verify_service_key(&headers, &state).await?;

    let page = params.page.unwrap_or(1);
    let page_size = params.page_size.unwrap_or(20).min(100);

    let all_connections: Vec<dto::OnlineDeviceItem> = state
        .connection_manager
        .get_all_connections()
        .await
        .into_iter()
        .map(|conn| dto::OnlineDeviceItem {
            device_id: conn.device_id,
            device_type: None,
            device_name: None,
            ip_address: None,
            connected_at: conn.connected_at,
            last_active: None,
        })
        .collect();

    let total_online = all_connections.len();
    let offset = ((page - 1) * page_size) as usize;
    let paged: Vec<dto::OnlineDeviceItem> = all_connections
        .into_iter()
        .skip(offset)
        .take(page_size as usize)
        .collect();

    Ok(ApiEnvelope::ok(dto::ListOnlineUsersResponse {
        users: vec![], // TODO: 聚合用户信息
        total: total_online,
        page,
        page_size,
    }))
}

/// 获取指定用户的连接详情
///
/// GET /api/service/presence/user/:user_id
async fn get_user_connection(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
) -> ApiResult<dto::UserConnectionResponse> {
    verify_service_key(&headers, &state).await?;

    let connections = state.connection_manager.get_user_connections(user_id).await;

    let user_info = state.user_service.find_by_id(user_id).await.ok().flatten();

    Ok(ApiEnvelope::ok(dto::UserConnectionResponse {
        user_id,
        username: user_info.as_ref().and_then(|u| u.username.clone()),
        nickname: user_info.as_ref().and_then(|u| u.display_name.clone()),
        online: !connections.is_empty(),
        devices: connections
            .into_iter()
            .map(|conn| dto::OnlineDeviceItem {
                device_id: conn.device_id,
                device_type: None,
                device_name: None,
                ip_address: None,
                connected_at: conn.connected_at,
                last_active: None,
            })
            .collect(),
    }))
}

// =====================================================
// 会话管理
// =====================================================

/// 获取会话列表
///
/// GET /api/service/channels
/// 获取用户会话列表
///
/// GET /api/service/users/:user_id/channels
async fn list_user_channels(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
    Query(params): Query<dto::PageParams>,
) -> ApiResult<dto::ListChannelsResponse> {
    verify_service_key(&headers, &state).await?;

    let page = params.page.unwrap_or(1);
    let page_size = params.page_size.unwrap_or(20).min(100);

    let result = state
        .channel_service
        .list_channels_admin(page, page_size, None, Some(user_id))
        .await
        .map_err(|e| ServerError::Database(format!("获取用户会话列表失败: {}", e)))?;

    let channels: Vec<dto::ChannelItem> = result
        .0
        .into_iter()
        .map(|v| dto::ChannelItem {
            channel_id: v
                .get("channel_id")
                .and_then(|v: &serde_json::Value| v.as_u64())
                .unwrap_or(0),
            channel_type: v
                .get("channel_type")
                .and_then(|v: &serde_json::Value| v.as_i64())
                .unwrap_or(0) as i16,
            name: v
                .get("name")
                .and_then(|v: &serde_json::Value| v.as_str())
                .map(|s| s.to_string()),
            avatar_url: v
                .get("avatar_url")
                .and_then(|v: &serde_json::Value| v.as_str())
                .map(|s| s.to_string()),
            member_count: v
                .get("member_count")
                .and_then(|v: &serde_json::Value| v.as_u64())
                .map(|n| n as i32),
            last_message: None,
            created_at: v
                .get("created_at")
                .and_then(|v: &serde_json::Value| v.as_i64())
                .unwrap_or(0),
        })
        .collect();

    Ok(ApiEnvelope::ok(dto::ListChannelsResponse {
        channels,
        total: result.1 as usize,
        page,
        page_size,
    }))
}

/// 获取会话详情
///
/// GET /api/service/channels/:channel_id
async fn get_channel(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(channel_id): Path<u64>,
) -> ApiResult<serde_json::Value> {
    verify_service_key(&headers, &state).await?;

    let channel = state
        .channel_service
        .get_channel_admin(channel_id)
        .await
        .map_err(|e| ServerError::Database(format!("获取会话详情失败: {}", e)))?
        .ok_or_else(|| ServerError::NotFound(format!("会话 {} 不存在", channel_id)))?;

    Ok(ApiEnvelope::ok(channel))
}

/// 按两个用户 ID 查找他们之间的私聊频道。
///
/// GET /api/service/direct-channels/lookup?user_a=&user_b=
///
/// 返回 `{ "channel_id": <u64> }` 或 404。供 admin 端"查 A 与 B 的聊天记录"
/// 这条 UX 用：先 lookup 拿 channel_id，再走 list_messages 取消息。
#[derive(Debug, serde::Deserialize)]
struct DirectChannelLookupQuery {
    user_a: u64,
    user_b: u64,
}

#[derive(Debug, Deserialize)]
struct EnsureAssistantDirectRequest {
    owner_user_id: u64,
    assistant_uid: u64,
}

async fn ensure_assistant_direct(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Json(req): Json<EnsureAssistantDirectRequest>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;
    let (channel_id, created) = state.channel_service
        .ensure_assistant_direct(req.owner_user_id, req.assistant_uid).await?;
    let publisher = crate::service::EntityInvalidationPublisher::new(state.connection_manager.clone());
    if let Err(error) = publisher.publish_friend_pair_change(
        req.owner_user_id, req.assistant_uid, privchat_protocol::EntityMutationHint::Upsert,
    ).await {
        warn!(%error, "assistant friend invalidation failed; resume sync will recover");
    }
    state.message_service.send_assistant_welcome(req.owner_user_id, req.assistant_uid, channel_id)
        .await.map_err(|e| ServerError::Internal(format!("assistant welcome delivery failed: {e}")))?;
    Ok(ApiEnvelope::ok(
        json!({"channel_id":channel_id,"created":created}),
    ))
}

async fn lookup_direct_channel(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Query(params): Query<DirectChannelLookupQuery>,
) -> ApiResult<serde_json::Value> {
    verify_service_key(&headers, &state).await?;

    if params.user_a == params.user_b {
        return Err(ServerError::Validation(
            "user_a 与 user_b 不能相同".to_string(),
        ));
    }

    let left = params.user_a.min(params.user_b);
    let right = params.user_a.max(params.user_b);
    if left == 0 || right > i64::MAX as u64 {
        return Err(ServerError::Validation("无效的用户 ID".into()));
    }
    let (left, right) = (left as i64, right as i64);
    crate::regional::barrier().await.map_err(crate::regional::failure)?;
    let row = if let Some(view) = admin_read_view(&state) {
        let remote = privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        };
        remote.direct_lookup(left, right).await
    } else {
        privchat_logic::channel::lookup_direct(state.channel_service.pool(), left, right).await
    }
    .map_err(|_| ServerError::Database("查找私聊频道失败".into()))?;

    let channel_id = row.ok_or_else(|| {
        ServerError::NotFound(format!(
            "用户 {} 与 {} 之间不存在私聊频道",
            params.user_a, params.user_b
        ))
    })?;

    Ok(ApiEnvelope::ok(serde_json::json!({
        "channel_id": channel_id as u64,
        "user_a": params.user_a,
        "user_b": params.user_b,
    })))
}

/// 获取会话参与者列表
///
/// GET /api/service/channels/:channel_id/participants
async fn list_channel_participants(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(channel_id): Path<u64>,
    Query(params): Query<dto::PageParams>,
) -> ApiResult<serde_json::Value> {
    verify_service_key(&headers, &state).await?;

    let page = params.page.unwrap_or(1);
    let page_size = params.page_size.unwrap_or(20).min(100);

    let result = state
        .channel_service
        .list_participants_admin(channel_id, page, page_size)
        .await
        .map_err(|e| ServerError::Database(format!("获取参与者列表失败: {}", e)))?;

    Ok(ApiEnvelope::ok(serde_json::json!({
        "channel_id": channel_id,
        "participants": result.0,
        "total": result.1,
    })))
}

// =====================================================
// 全局广播
// =====================================================

/// 全局广播消息
///
/// POST /api/service/messages/broadcast
async fn broadcast_message(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Json(request): Json<dto::BroadcastRequest>,
) -> ApiResult<dto::BroadcastResponse> {
    verify_service_key(&headers, &state).await?;

    let target_scope = request.target_scope.unwrap_or_else(|| "all".to_string());
    let message_type = request.message_type.unwrap_or(5);

    let online_count = state.connection_manager.get_connection_count().await;

    info!(
        "开始全局广播, target_scope={}, online={}",
        target_scope, online_count
    );

    Ok(ApiEnvelope::ok(dto::BroadcastResponse {
        success: true,
        target_scope,
        online_recipients: online_count,
        message: "广播已发送".to_string(),
    }))
}

// =====================================================
// 消息搜索
// =====================================================

/// 搜索消息
///
/// GET /api/service/messages/search
async fn search_messages(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Query(params): Query<dto::SearchMessagesRequest>,
) -> ApiResult<dto::SearchMessagesResponse> {
    verify_service_key(&headers, &state).await?;

    if params.keyword.trim().is_empty() {
        return Err(ServerError::Validation("关键词不能为空".to_string()));
    }

    let page = params.page.unwrap_or(1);
    let page_size = params.page_size.unwrap_or(20).min(100);

    let result = state
        .message_service
        .admin_search(
            &params.keyword,
            params.channel_id,
            params.user_id,
            params.message_type,
            params.start_time,
            params.end_time,
            page,
            page_size,
        )
        .await?;

    let messages: Vec<dto::SearchMessageItem> = result
        .0
        .into_iter()
        .map(|v| dto::SearchMessageItem {
            message_id: v
                .get("message_id")
                .and_then(|v: &serde_json::Value| v.as_i64())
                .unwrap_or(0),
            channel_id: v
                .get("channel_id")
                .and_then(|v: &serde_json::Value| v.as_i64())
                .unwrap_or(0),
            sender_id: v
                .get("sender_id")
                .and_then(|v: &serde_json::Value| v.as_i64())
                .unwrap_or(0),
            content: v
                .get("content")
                .and_then(|v: &serde_json::Value| v.as_str())
                .unwrap_or("")
                .to_string(),
            message_type: v
                .get("message_type")
                .and_then(|v: &serde_json::Value| v.as_i64())
                .unwrap_or(0) as i16,
            created_at: v
                .get("created_at")
                .and_then(|v: &serde_json::Value| v.as_i64())
                .unwrap_or(0),
        })
        .collect();

    Ok(ApiEnvelope::ok(dto::SearchMessagesResponse {
        messages,
        total: result.1 as usize,
        page,
        page_size,
    }))
}

async fn message_counts(state: &AdminServerState) -> Result<Value> {
    use privchat_logic::message_stats;
    // Both admin routes share the same full-history scan budget.
    static SCAN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let _scan = SCAN.try_acquire()
        .map_err(|_| ServerError::RateLimit("消息统计正在执行".into()))?;
    crate::regional::barrier().await.map_err(crate::regional::failure)?;
    let counts = if let Some(view) = admin_read_view(state) {
        let remote = privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        };
        remote.message_stats().await.and_then(|data| message_stats::Counts::decode(&data))
    } else {
        message_stats::read(state.channel_service.pool()).await
    };
    counts.map(message_stats::Counts::json)
        .map_err(|_| ServerError::Database("获取消息统计失败".into()))
}

fn admin_read_view(state: &AdminServerState) -> Option<&privchat_internal::directory_agent::View> {
    state.channel_service.admin_reads.get().or_else(|| state.channel_service.moderation.get())
}

async fn sender_reads(state: &AdminServerState) -> Result<privchat_logic::identity::system_sender::Reads<'_>> {
    crate::regional::barrier().await.map_err(crate::regional::failure)?;
    Ok(state.channel_service.sender_reads())
}

/// 列出 user_type ∈ {System, Bot} 的所有用户，作为 admin 系统消息可用 sender 列表。
///
/// GET /api/service/system-messages/senders
async fn list_system_senders(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
) -> ApiResult<serde_json::Value> {
    verify_service_key(&headers, &state).await?;

    let items = sender_reads(&state).await?.list().await
        .map_err(|_| ServerError::Database("查询系统消息发送者失败".into()))?;

    Ok(ApiEnvelope::ok(serde_json::json!({ "items": items })))
}

/// 校验 sender_id 是合法的系统消息发送者：
///   - 必须存在于 privchat_users
///   - user_type ∈ {1=System, 2=Bot}
///
/// **底线**：普通用户（user_type=0）禁止作为系统消息 sender，否则后台可以伪造任意
/// 用户身份发消息。spec SYSTEM_MESSAGE_ADMIN_SPEC §5（v1.5 sender 多元化）。
async fn ensure_system_sender(state: &AdminServerState, sender_id: u64) -> Result<i16> {
    if sender_id == 0 || sender_id > i64::MAX as u64 {
        return Err(ServerError::Validation("无效的 sender_id".into()));
    }
    let user_type = sender_reads(state).await?.check(sender_id as i64).await
        .map_err(|_| ServerError::Database("查询 sender 失败".into()))?;

    let user_type = user_type
        .ok_or_else(|| ServerError::NotFound(format!("sender_id {} 不存在", sender_id)))?;

    if !matches!(user_type, 1 | 2) {
        return Err(ServerError::Validation(format!(
            "sender_id {} 不是系统/机器人账号（user_type={}），禁止作为系统消息 sender",
            sender_id, user_type
        )));
    }
    Ok(user_type)
}

/// 解析消息类型字符串为 ContentMessageType
fn parse_content_message_type(s: Option<&str>) -> Result<privchat_protocol::ContentMessageType> {
    use privchat_protocol::ContentMessageType;
    match s {
        Some("image") => Ok(ContentMessageType::Image),
        // 普通音频文件作为 File 消息发送，不再有独立 Audio 消息类型
        Some("file") | Some("audio") => Ok(ContentMessageType::File),
        Some("voice") => Ok(ContentMessageType::Voice),
        Some("video") => Ok(ContentMessageType::Video),
        Some("system") => Ok(ContentMessageType::System),
        Some("location") => Ok(ContentMessageType::Location),
        Some("contact_card") => Ok(ContentMessageType::ContactCard),
        Some("sticker") => Ok(ContentMessageType::Sticker),
        Some("forward") => Err(ServerError::Validation(
            "forward 消息类型已废弃，请使用普通消息类型".to_string(),
        )),
        Some("link") => Ok(ContentMessageType::Link),
        // RP-12：资金消息卡片由 platform 服务端注入（server-authoritative）。
        // 协议枚举早已支持 RedPacket=11 / MoneyTransfer=12，此前该 match 漏映射会兜底成 Text。
        Some("red_packet") => Ok(ContentMessageType::RedPacket),
        Some("money_transfer") => Ok(ContentMessageType::MoneyTransfer),
        _ => Ok(ContentMessageType::Text),
    }
}

/// 获取频道类型和成员 ID 列表（用于 Admin 主动发消息）
///
/// Direct 频道的权威成员源是 `privchat_channels.direct_user1_id / direct_user2_id`，
/// 不走 `members` HashMap（历史数据 participants 表可能缺行，SendMessageHandler
/// 对等路径也是直接读 direct_userX_id，此处对齐）。
/// 群聊只投递给仍在群内的成员。
async fn resolve_channel_type_and_members(
    state: &AdminServerState,
    channel_id: u64,
) -> Result<(u8, Vec<u64>)> {
    use privchat_logic::channel::snapshot;
    let id = i64::try_from(channel_id)
        .ok().filter(|id| *id > 0)
        .ok_or_else(|| ServerError::BadRequest("无效的频道 ID".into()))?;
    crate::regional::barrier().await.map_err(crate::regional::failure)?;
    let result = if let Some(view) = admin_read_view(state) {
        let remote = privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        };
        snapshot::remote_recipients(&remote, id).await
    } else {
        snapshot::recipients(state.channel_service.pool(), id).await
    };
    result.map_err(|_| ServerError::Database("查询频道收件人失败".into()))?
        .ok_or_else(|| ServerError::NotFound(format!("频道 {channel_id} 不存在")))
}

// =====================================================
// QR Login（spec QR_API §4）
// =====================================================

/// `POST /qr-login/scenes` —— Web 申请创建二维码场景。
async fn create_qr_scene(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Json(request): Json<qr_dto::CreateQrSceneRequest>,
) -> ApiResult<qr_dto::QrSceneResponse> {
    verify_service_key(&headers, &state).await?;
    crate::auth::validate_device_id(&request.device_id)?;
    let scene = state
        .qr_login_service
        .create_scene(
            request.purpose,
            request.device_id,
            request.device_info.into_snapshot(),
            request.ttl,
        )
        .await;
    Ok(ApiEnvelope::ok(qr_dto::QrSceneResponse {
        rpc_topic: scene.rpc_topic(),
        scene_id: scene.scene_id,
        qr_token: scene.qr_token,
        expires_at: scene.expires_at,
    }))
}

/// `GET /qr-login/scenes/{scene_id}` —— 兜底查询当前状态（正常路径走 RPC 推送）。
async fn get_qr_scene(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(scene_id): Path<String>,
) -> ApiResult<qr_dto::QrSceneStatusResponse> {
    verify_service_key(&headers, &state).await?;
    let scene = state.qr_login_service.get_scene(&scene_id).await?;
    Ok(ApiEnvelope::ok(qr_dto::QrSceneStatusResponse {
        scene_id: scene.scene_id,
        state: scene.state,
        expires_at: scene.expires_at,
        scanned_at: scene.scanned_at,
        scanner_uid: scene.scanner_uid,
        scanner_avatar: scene.scanner_avatar,
        scanner_display_name: scene.scanner_display_name,
    }))
}

/// `POST /qr-login/scenes/{scene_id}/scan` —— App 扫码（state=created → scanned）。
async fn scan_qr_scene(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(scene_id): Path<String>,
    Json(request): Json<qr_dto::ScanQrSceneRequest>,
) -> ApiResult<qr_dto::ScanQrSceneResponse> {
    verify_service_key(&headers, &state).await?;
    crate::auth::validate_device_id(&request.scanner_device_id)?;
    let result = state
        .qr_login_service
        .scan_scene(
            &scene_id,
            request.scanner_uid,
            request.scanner_device_id,
            &request.qr_token,
            request.scanner_avatar,
            request.scanner_display_name,
        )
        .await?;
    Ok(ApiEnvelope::ok(qr_dto::ScanQrSceneResponse {
        scene_id: result.scene.scene_id,
        state: result.scene.state,
        confirm_token: result.confirm_token,
        purpose: result.scene.purpose,
        web_device_info: result.scene.web_device_info,
    }))
}

/// `POST /qr-login/scenes/{scene_id}/confirm` —— App 确认（state=scanned → authorized）。
async fn confirm_qr_scene(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(scene_id): Path<String>,
    Json(request): Json<qr_dto::ConfirmQrSceneRequest>,
) -> ApiResult<qr_dto::ConfirmQrSceneResponse> {
    verify_service_key(&headers, &state).await?;
    crate::auth::validate_device_id(&request.scanner_device_id)?;
    let scene = state
        .qr_login_service
        .confirm_scene(
            &scene_id,
            request.scanner_uid,
            &request.scanner_device_id,
            &request.confirm_token,
        )
        .await?;
    let uid = scene.scanner_uid.unwrap_or_default();
    Ok(ApiEnvelope::ok(qr_dto::ConfirmQrSceneResponse {
        scene_id: scene.scene_id,
        state: scene.state,
        uid,
        web_device_id: scene.web_device_id,
        web_device_info: scene.web_device_info,
    }))
}

/// `POST /qr-login/scenes/{scene_id}/reject` —— App 拒绝（state=scanned → rejected）。
async fn reject_qr_scene(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(scene_id): Path<String>,
    Json(request): Json<qr_dto::RejectQrSceneRequest>,
) -> ApiResult<qr_dto::RejectQrSceneResponse> {
    verify_service_key(&headers, &state).await?;
    let scene = state
        .qr_login_service
        .reject_scene(&scene_id, request.scanner_uid, &request.confirm_token)
        .await?;
    Ok(ApiEnvelope::ok(qr_dto::RejectQrSceneResponse {
        scene_id: scene.scene_id,
        state: scene.state,
    }))
}

/// `POST /qr-login/scenes/{scene_id}/push-authorized` —— application 显式推送
/// `qr_login.authorized` 事件给创建该 scene 的 unauth 连接（spec QR_API §5）。
///
/// `data` 字段会原样塞进推送 payload 的 `data`，server **不**解析其 schema —
/// application 通常把自己 `MemberLoginResponse` 的 JSON 直接塞进来。
///
/// `delivered=false` 表示 publisher 找不到 binding（Web 已断开）；调用方应
/// **不**回滚 confirm 业务状态，只记录日志即可（spec §5）。
async fn push_qr_authorized(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    Path(scene_id): Path<String>,
    Json(request): Json<qr_dto::PushQrAuthorizedRequest>,
) -> ApiResult<qr_dto::PushQrAuthorizedResponse> {
    verify_service_key(&headers, &state).await?;
    // 把状态机标记为 authorized（兜底；正常 confirm 已经切过去了）
    let _ = state.qr_login_service.mark_authorized(&scene_id).await.ok();
    let event = privchat_protocol::rpc::qr_login::QrLoginPushEvent {
        event: "qr_login.authorized".to_string(),
        scene_id: scene_id.clone(),
        state: "authorized".to_string(),
        data: Some(request.data),
    };
    let outcome = state
        .qr_login_publisher
        .push_event(state.connection_manager.as_ref(), event, true)
        .await;
    Ok(ApiEnvelope::ok(qr_dto::PushQrAuthorizedResponse {
        scene_id,
        delivered: matches!(outcome, crate::service::PushOutcome::Delivered),
    }))
}

#[cfg(test)]
mod profile_invalidation_tests {
    use crate::service::profile_invalidation_recipients;
    use std::collections::BTreeSet;

    /// 收件人规则搬到了 service 层（自助改资料是第二个调用方），
    /// 这条断言留在这里，是为了钉住 admin 这条路径用的仍然是同一份规则。
    #[test]
    fn recipients_include_self_friends_and_shared_channel_members_once() {
        assert_eq!(
            profile_invalidation_recipients(10, [20, 30], [vec![10, 30, 40], vec![0, 20, 50]],),
            BTreeSet::from([10, 20, 30, 40, 50]),
        );
    }
}

/// 账号体系归属。application 不读 server 配置文件,以此为准判断 PLATFORM 模式
/// (ACCOUNT_IDENTITY_SPEC §6.5:个人助理只在 PLATFORM 开放)。
async fn get_account_mode(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;
    Ok(ApiEnvelope::ok(json!({ "mode": state.account_mode })))
}

/// 平台级隐私配置(PROFILE_VISIBILITY P2 D4 顶层)。
async fn get_privacy_config(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;
    Ok(ApiEnvelope::ok(json!({
        "username_searchable": state.privacy_service.platform_username_searchable().await,
    })))
}

/// 更新平台级隐私配置(写 privchat_platform_settings + 刷内存)。
async fn update_privacy_config(
    State(state): State<AdminServerState>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Value> {
    verify_service_key(&headers, &state).await?;
    let enabled = body
        .get("username_searchable")
        .and_then(|v| v.as_bool())
        .ok_or_else(|| {
            ServerError::Validation("username_searchable (boolean) is required".to_string())
        })?;
    state
        .privacy_service
        .set_platform_username_searchable(enabled)
        .await?;
    Ok(ApiEnvelope::ok(json!({ "username_searchable": enabled })))
}

#[cfg(test)]
mod service_key_gate_tests {
    use super::*;

    /// Room create / broadcast / revoke, room ticket issue and Transfer send all pass this gate:
    /// only the business service holding the service key reaches them.
    #[tokio::test]
    async fn room_and_transfer_service_routes_require_the_service_key() {
        let manager = crate::auth::ServiceKeyManager::new_master_key("the-service-key".into());
        let mut headers = HeaderMap::new();
        assert!(verify_service_key_with_manager(&headers, &manager).await.is_err(), "missing");
        headers.insert("X-Service-Key", "wrong".parse().unwrap());
        assert!(verify_service_key_with_manager(&headers, &manager).await.is_err(), "wrong");
        headers.insert("X-Service-Key", "the-service-key".parse().unwrap());
        assert!(verify_service_key_with_manager(&headers, &manager).await.is_ok());
    }
}

#[cfg(test)]
mod readiness_tests {
    use super::*;

    #[tokio::test]
    async fn postgres_readiness_rejects_a_closed_pool() {
        let Some(url) = crate::require_test_database_url() else {
            return;
        };
        let pool = sqlx::PgPool::connect(&url).await.expect("connect probe database");
        check_postgres_readiness(&pool).await.expect("database is ready");
        pool.close().await;
        let error = check_postgres_readiness(&pool).await.unwrap_err();
        assert_eq!(error.http_status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
    }
}
