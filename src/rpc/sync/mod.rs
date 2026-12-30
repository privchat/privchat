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

use crate::repository::MessageRepository;
/// Phase 8: 同步相关 RPC 处理器
///
/// RPC 路由：
/// - sync/submit - 客户端提交命令
/// - sync/get_difference - 获取差异
/// - sync/get_channel_pts - 获取频道 pts
/// - sync/batch_get_channel_pts - 批量获取频道 pts
use crate::rpc::router::GLOBAL_RPC_ROUTER;
use crate::rpc::RpcServiceContext;
use chrono::{DateTime, Utc};
use msgtrans::SessionId;
use privchat_protocol::rpc::routes;
use tracing::{error, warn};

// Phase 8 RPC handlers 在本文件中实现

use crate::rpc::error::{RpcError, RpcResult};
use serde_json::Value;

fn sync_authenticated_user_id(ctx: &crate::rpc::RpcContext) -> RpcResult<u64> {
    let user_id_str = ctx.user_id.as_ref().ok_or_else(|| {
        RpcError::from_code(
            privchat_protocol::ErrorCode::SyncFullRebuildRequired,
            "session user missing for sync/session_ready".to_string(),
        )
    })?;

    user_id_str.parse::<u64>().map_err(|_| {
        RpcError::from_code(
            privchat_protocol::ErrorCode::SyncFullRebuildRequired,
            "invalid session user_id for sync/session_ready".to_string(),
        )
    })
}

/// CODEX-8：sync/submit 幂等命名空间的 device 维度取自认证会话（服务端权威，不信 payload）。缺失/空
/// device = 异常会话 —— fail closed 拒绝（否则所有异常会话落入同一空 device 命名空间，跨设备互相判重
/// 静默丢消息）。纯函数便于单测（对齐 [sync_authenticated_user_id]，防未来绕过守卫）。
fn resolve_session_device_id(device_id: Option<String>) -> RpcResult<String> {
    device_id
        .filter(|d| !d.is_empty())
        .ok_or_else(|| RpcError::unauthorized("会话缺少 device_id".to_string()))
}

/// 注册同步系统的所有路由
pub async fn register_routes(services: RpcServiceContext) {
    // sync/get_channel_pts - 获取频道 pts
    let services_clone = services.clone();
    GLOBAL_RPC_ROUTER
        .register(routes::sync::GET_CHANNEL_PTS, move |body, ctx| {
            let services = services_clone.clone();
            async move { handle_get_channel_pts_rpc(body, services, ctx).await }
        })
        .await;

    // sync/get_difference - 获取差异
    let services_clone = services.clone();
    GLOBAL_RPC_ROUTER
        .register(routes::sync::GET_DIFFERENCE, move |body, ctx| {
            let services = services_clone.clone();
            async move {
                let page = handle_get_difference_rpc(body, services, ctx);
                if !crate::regional::enabled() {
                    return page.await;
                }
                tokio::time::timeout(std::time::Duration::from_secs(6), page)
                    .await
                    .map_err(|_| RpcError::from(crate::error::ServerError::ServiceUnavailable(
                        "difference deadline exceeded".into(),
                    )))?
            }
        })
        .await;

    // sync/submit - 客户端提交命令
    let services_clone = services.clone();
    GLOBAL_RPC_ROUTER
        .register(routes::sync::SUBMIT, move |body, ctx| {
            let services = services_clone.clone();
            async move { crate::regional::submit_timing::measure(handle_submit_rpc(body, services, ctx)).await }
        })
        .await;

    // sync/batch_get_channel_pts - 批量获取频道 pts
    let services_clone = services.clone();
    GLOBAL_RPC_ROUTER
        .register(routes::sync::BATCH_GET_CHANNEL_PTS, move |body, ctx| {
            let services = services_clone.clone();
            async move { handle_batch_get_channel_pts_rpc(body, services, ctx).await }
        })
        .await;

    // sync/session_ready - 客户端完成 bootstrap，打开补差+实时闸门
    let services_clone = services.clone();
    GLOBAL_RPC_ROUTER
        .register(routes::sync::SESSION_READY, move |body, ctx| {
            let services = services_clone.clone();
            async move { handle_session_ready_rpc(body, services, ctx).await }
        })
        .await;

    tracing::debug!("📋 Sync 系统路由注册完成 (get_channel_pts, get_difference, submit, batch_get_channel_pts, session_ready)");
}

// Read membership and persisted heads in one SQL snapshot under the caller's
// quorum view. Missing PTS means an empty channel, missing membership omits it.
async fn visible_heads(
    services: &RpcServiceContext,
    ids: &[i64],
    user_id: u64,
) -> RpcResult<std::collections::HashMap<i64, i64>> {
    let user = i64::try_from(user_id).map_err(|e| view_unavailable("subject", e))?;
    if let Some(view) = services.channel_service.moderation.get() {
        let remote = privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        };
        let mut keys: Vec<_> = ids.iter().copied().filter(|id| *id > 0).collect();
        keys.sort_unstable();
        keys.dedup();
        // Caller retains the membership guard across every page. Never return
        // a partial authorization result if a later page fails.
        let mut heads = std::collections::HashMap::new();
        for page in keys.chunks(privchat_internal::directory_link::moderation::MAX_HEADS) {
            heads.extend(remote.visible_heads(user, page).await.map_err(|e| view_unavailable("heads", e))?);
        }
        return Ok(heads);
    }
    privchat_logic::channel::heads::visible(services.channel_service.pool(), ids, user)
        .await
        .map_err(|e| view_unavailable("embedded", e))
}

fn view_unavailable(stage: &'static str, e: impl std::fmt::Display) -> RpcError {
    if std::env::var_os("PRIVCHAT_LOOKUP_FAILURES").is_some() {
        eprintln!("msg_difference_failure {stage}");
    }
    warn!(error=%e,"difference view unavailable");
    RpcError::from(crate::error::ServerError::ServiceUnavailable(
        "difference view unavailable".into(),
    ))
}

struct AuthorizedView {
    _guard: Option<tokio::sync::RwLockReadGuard<'static, ()>>,
    tail: Option<crate::regional::DifferenceTail>,
    head: Option<u64>,
}

// Keep the guard through response construction, including any tail merge.
async fn authorized_view(
    services: &RpcServiceContext,
    channel_id: u64,
    user_id: u64,
    after: u64,
) -> RpcResult<AuthorizedView> {
    let (guard, tail) = crate::regional::difference_view(channel_id, after)
        .await
        .map_err(|e| view_unavailable("tail", e))?;
    let head = if guard.is_some() {
        let id = channel_id as i64;
        let heads = visible_heads(services, &[id], user_id).await?;
        let pts = heads.get(&id)
            .ok_or_else(|| RpcError::not_found(format!("频道不存在: {}", channel_id)))?;
        Some(tail.as_ref().map_or(*pts as u64, |page| page.target))
    } else {
        crate::rpc::ensure_channel_visible(
            services.channel_service.as_ref(),
            channel_id,
            user_id,
        )
        .await?;
        None
    };
    Ok(AuthorizedView { _guard: guard, tail, head })
}

/// RPC 处理函数：获取频道 pts
async fn handle_get_channel_pts_rpc(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    use privchat_protocol::rpc::sync::GetChannelPtsRequest;

    let request: GetChannelPtsRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("请求参数错误: {}", e)))?;

    // 成员鉴权：pts 水位也是会话内信息，非成员不得查（与 get_difference 一致，
    // 非成员/频道不存在统一 not_found）。
    let user_id = crate::rpc::get_current_user_id(&ctx)?;
    // A cursor beyond the head requests only the quorum-visible high watermark.
    let view = authorized_view(&services, request.channel_id, user_id, u64::MAX).await?;
    if let Some(current_pts) = view.head {
        return serde_json::to_value(privchat_protocol::rpc::sync::GetChannelPtsResponse {
            current_pts,
        }).map_err(|e| RpcError::internal(e.to_string()));
    }

    let response = services
        .sync_service
        .handle_get_channel_pts(request)
        .await
        .map_err(|e| {
            error!("SyncService.handle_get_channel_pts 失败: {}", e);
            RpcError::from(e)
        })?;

    serde_json::to_value(&response)
        .map_err(|e| RpcError::internal(format!("序列化响应失败: {}", e)))
}

/// RPC 处理函数：获取差异
async fn handle_get_difference_rpc(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    use privchat_protocol::rpc::sync::GetDifferenceRequest;

    let request: GetDifferenceRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("请求参数错误: {}", e)))?;

    // MESSAGE_HISTORY_AND_SEARCH spec §3：get_difference 是消息内容主通道，此前
    // 注册时直接丢弃 ctx、零鉴权（与 message/history/get 同类 P0 越权）。读路径
    // 成员校验：非成员/频道不存在统一 not_found（被踢用户的 stale resume 会在
    // 此处正确终止该频道的同步）。
    let user_id = crate::rpc::get_current_user_id(&ctx)?;
    let view = authorized_view(&services, request.channel_id, user_id, request.last_pts).await?;

    tracing::debug!(
        "收到差异拉取请求: channel_id={}, channel_type={}, last_pts={}, limit={:?}",
        request.channel_id,
        request.channel_type,
        request.last_pts,
        request.limit
    );

    // 使用 SyncService 处理差异拉取
    let response = services
        .sync_service
        .handle_difference_with_tail(request, view.tail)
        .await
        .map_err(|e| {
            error!("SyncService.handle_get_difference 失败: {}", e);
            RpcError::from(e)
        })?;

    serde_json::to_value(&response)
        .map_err(|e| RpcError::internal(format!("序列化响应失败: {}", e)))
}

/// RPC 处理函数：客户端提交命令
/// 当前登录用户。转发改写要在权限判定之前拿到它，所以单独抽出来。
fn sender_id_early(ctx: &crate::rpc::RpcContext) -> RpcResult<u64> {
    crate::rpc::get_current_user_id(ctx)
}

async fn handle_submit_rpc(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    use privchat_protocol::rpc::sync::ClientSubmitRequest;

    let request: ClientSubmitRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("请求参数错误: {}", e)))?;

    // 转发在这里就地改写成一条普通提交：把源消息的类型/正文/metadata/引用取出来放进
    // 请求本身。改写之后下面每一步都不知道这是转发，也不需要知道。
    //
    // 顺序要紧：改写在**发送权限之前**。目标会话能不能发，判的是改写后的这条消息。
    // `forward` 是**合并转发容器**（聊天记录打包）的内容类型，服务端注入用；
    // 普通客户端不能拿它凭空造一个容器。
    //
    // 单条转发**不是**一种命令：它就是当前用户重新发一条同样的消息，
    // 附件靠秒传复用已有对象，走的是普通 image/video/file 的发送路径。
    if request.command_type.eq_ignore_ascii_case("forward") {
        return Err(RpcError::validation("forward 为保留类型".to_string()));
    }


    let request_for_projection = request.clone();

    // 保存需要的字段（在 request 被移动之前）
    let channel_id = request.channel_id;

    let sender_id = sender_id_early(&ctx)?;

    // device_id 来自认证会话（CODEX-8 幂等命名空间维度，服务端权威）。认证的 sync/submit 必然带
    // device；缺失即异常会话 —— fail closed 拒绝（否则所有异常会话落入同一空 device 命名空间）。
    let device_id = resolve_session_device_id(ctx.device_id.clone())?;
    let version = if crate::regional::enabled() {
        let required = || RpcError::unauthorized("Authenticated session required");
        let raw = ctx.session_id.as_deref().ok_or_else(required)?;
        let id = raw.strip_prefix("session-").unwrap_or(raw)
            .parse::<u64>().map_err(|_| required())?;
        let info = services.auth_session_manager
            .get_session_info(&msgtrans::SessionId::from(id)).await
            .filter(|s| s.user_id == sender_id.to_string() && s.device_id == device_id)
            .ok_or_else(required)?;
        Some(info.jwt_claims.session_version)
    } else {
        None
    };
    if let Some(version) = version {
        if let Some(receipt) = crate::regional::submit_view::pending_retry(
            &request, sender_id, &device_id, version, &services.message_repository,
        ).await.map_err(RpcError::from)? {
            return serde_json::to_value(receipt)
                .map_err(|e| RpcError::internal(format!("序列化响应失败: {}", e)));
        }
        // Read a confirmed receipt before evaluating current send policy. A
        // retry must not append SendDenied for an already committed message.
        use crate::regional::submit_timing::{mark, Stage};
        mark(Stage::Policy);
        let projected = services.sync_service.projected_receipt(
            &request, sender_id, &device_id, Some(version),
        ).await.map_err(RpcError::from)?;
        mark(Stage::Registry);
        if let Some(receipt) = projected {
            return serde_json::to_value(receipt)
                .map_err(|e| RpcError::internal(format!("序列化响应失败: {}", e)));
        }
    }

    // 发送权限：与 wire 发送路径**共用同一个** `authorize_send_to_channel`。
    //
    // 🔴 这里原本是手抄的一份子集（成员 + 个人禁言 + 全员禁言），缺了角色权限、
    // 群 `allow_member_post`、**拉黑**、好友与隐私。也就是说被拉黑的人从 wire
    // 发不出去，换 `sync/submit` 就发得出去——两条主路径对同一个问题给不同答案时，
    // 攻击者只会走松的那条。策略只能有一份。
    {
        let channel = services
            .channel_service
            .channel_for_submit(channel_id, sender_id)
            .await
            .map_err(RpcError::from)?
            .ok_or_else(|| RpcError::validation(format!("频道不存在: {}", channel_id)))?;

        let deps = crate::service::send_authorization::SendAuthorizationDeps {
            channel_service: services.channel_service.clone(),
            friend_service: services.friend_service.clone(),
            blacklist_service: services.blacklist_service.clone(),
            privacy_service: services.privacy_service.clone(),
        };
        if let Err(refusal) =
            crate::service::send_authorization::authorize_send_to_channel(&deps, &channel, sender_id)
                .await
        {
            // 保留 typed 错误码：客户端据此区分「被禁言」「被拉黑」「稍后重试」，
            // 压成一个 forbidden 会让这些提示全变成同一句话。
            return Err(RpcError::from_code(refusal.error_code(), refusal.message()));
        }
    }

    crate::regional::submit_timing::mark(crate::regional::submit_timing::Stage::Policy);
    let response = services
        .sync_service
        .submit_with_session(request, sender_id, &device_id, version)
        .await
        .map_err(|e| {
            if matches!(e, crate::error::ServerError::Unauthorized(_)) {
                return RpcError::unauthorized("Authenticated session required");
            }
            if matches!(e, crate::error::ServerError::ServiceUnavailable(_)) {
                return RpcError::from(e);
            }
            error!("SyncService.handle_client_submit 失败: {}", e);
            RpcError::internal(format!("提交失败: {}", e))
        })?;

    if crate::regional::enabled() {
        crate::regional::submit_timing::acknowledged(response.server_msg_id);
        // Message views are already part of the replicated event. Only the
        // optional external event needs a post-projection lookup.
        if services.server_event_client.is_some() {
            let receipt = response.clone();
            tokio::spawn(async move {
                if crate::regional::barrier().await.is_ok() {
                    if let Err(e) = project_submit_to_message_views(&services, &request_for_projection, sender_id, &receipt).await {
                        warn!("async view update failed: {e}");
                    }
                }
            });
        }
    } else if let Err(e) =
        project_submit_to_message_views(&services, &request_for_projection, sender_id, &response)
            .await
    {
        warn!(
            "sync/submit 投影到消息视图失败: channel_id={}, local_message_id={}, error={}",
            request_for_projection.channel_id, request_for_projection.local_message_id, e
        );
    }

    tracing::debug!(
        "✅ sync/submit 成功: local_message_id={}, channel_id={}, pts={:?}, has_gap={}",
        response.local_message_id,
        channel_id,
        response.pts,
        response.has_gap
    );

    serde_json::to_value(&response)
        .map_err(|e| RpcError::internal(format!("序列化响应失败: {}", e)))
}

/// RPC 处理函数：批量获取频道 pts
async fn handle_batch_get_channel_pts_rpc(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    use privchat_protocol::rpc::sync::BatchGetChannelPtsRequest;

    let mut request: BatchGetChannelPtsRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("请求参数错误: {}", e)))?;

    // 成员鉴权：批量语义下逐个过滤（只返回用户有权访问的频道的 pts），而非整体拒绝——
    // 混合成员/非成员时成员频道正常返回，非成员/不存在的频道静默剔除，不泄露 pts 水位。
    let user_id = crate::rpc::get_current_user_id(&ctx)?;
    if crate::regional::enabled() {
        use privchat_protocol::rpc::sync::{BatchGetChannelPtsResponse, ChannelPtsInfo};
        let keys: Vec<_> = request.channels.iter().map(|ch| ch.channel_id).collect();
        let (_guard, pending) = crate::regional::batch_view(&keys).await.map_err(|e| view_unavailable("batch", e))?;
        let ids: Vec<_> = keys.into_iter().map(|id| id as i64).collect();
        let heads = visible_heads(&services, &ids, user_id).await?;
        let channel_pts_map = request.channels.into_iter().filter_map(|ch| {
            // A journal row never grants visibility. PG may have advanced
            // further since ReadIndex, but must not regress the observed PTS.
            let visible = *heads.get(&(ch.channel_id as i64))? as u64;
            Some(ChannelPtsInfo {
                channel_id: ch.channel_id,
                channel_type: ch.channel_type,
                current_pts: visible.max(pending.get(&ch.channel_id).copied().unwrap_or(0)),
            })
        }).collect();
        return serde_json::to_value(BatchGetChannelPtsResponse { channel_pts_map })
            .map_err(|e| RpcError::internal(e.to_string()));
    }
    let mut allowed = Vec::with_capacity(request.channels.len());
    for ch in request.channels.drain(..) {
        if crate::rpc::ensure_channel_visible(
            services.channel_service.as_ref(),
            ch.channel_id,
            user_id,
        )
        .await
        .is_ok()
        {
            allowed.push(ch);
        }
    }
    request.channels = allowed;

    // 使用 SyncService 处理批量获取 pts
    let response = services
        .sync_service
        .handle_batch_get_channel_pts(request)
        .await
        .map_err(|e| {
            error!("SyncService.handle_batch_get_channel_pts 失败: {}", e);
            RpcError::internal(format!("批量获取 pts 失败: {}", e))
        })?;

    tracing::debug!(
        "✅ sync/batch_get_channel_pts 成功: 返回 {} 个频道的 pts",
        response.channel_pts_map.len()
    );

    serde_json::to_value(&response)
        .map_err(|e| RpcError::internal(format!("序列化响应失败: {}", e)))
}

/// RPC 处理函数：会话 READY（幂等）
async fn handle_session_ready_rpc(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    use privchat_protocol::rpc::sync::{SessionReadyRequest, SessionReadyResponse};

    // 兼容 {} / null 空请求
    if !body.is_null() {
        let _: SessionReadyRequest = serde_json::from_value(body)
            .map_err(|e| RpcError::validation(format!("请求参数错误: {}", e)))?;
    }

    let user_id = sync_authenticated_user_id(&ctx)?;
    let session_id_str = ctx.session_id.as_ref().ok_or_else(|| {
        RpcError::from_code(
            privchat_protocol::ErrorCode::SyncFullRebuildRequired,
            "missing session_id for sync/session_ready".to_string(),
        )
    })?;
    let session_id = parse_session_id(session_id_str)?;

    let transitioned = services
        .auth_session_manager
        .mark_ready_for_push(&session_id)
        .await;

    if transitioned {
        tracing::info!(
            "✅ sync/session_ready: session={} user={} 首次 READY，触发补差推送",
            session_id,
            user_id
        );
        services.offline_worker.trigger_push(user_id).await;
    } else {
        tracing::info!(
            "ℹ️ sync/session_ready: session={} user={} 重复 READY（幂等）",
            session_id,
            user_id
        );
    }

    let response: SessionReadyResponse = true;
    serde_json::to_value(response).map_err(|e| RpcError::internal(format!("序列化响应失败: {}", e)))
}

fn parse_session_id(session_id_str: &str) -> RpcResult<SessionId> {
    let raw = session_id_str
        .strip_prefix("session-")
        .unwrap_or(session_id_str);
    let id = raw
        .parse::<u64>()
        .map_err(|_| RpcError::validation(format!("无效 session_id: {}", session_id_str)))?;
    Ok(SessionId::from(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_session_ready_user_requires_full_rebuild() {
        let err = sync_authenticated_user_id(&crate::rpc::RpcContext::new()).expect_err("missing");
        assert_eq!(
            err.code,
            privchat_protocol::ErrorCode::SyncFullRebuildRequired
        );
    }

    #[test]
    fn invalid_session_ready_user_requires_full_rebuild() {
        let ctx = crate::rpc::RpcContext::new().with_user_id("not-a-u64".to_string());
        let err = sync_authenticated_user_id(&ctx).expect_err("invalid");
        assert_eq!(
            err.code,
            privchat_protocol::ErrorCode::SyncFullRebuildRequired
        );
    }

    // CODEX-8 复审#3 P2：sync/submit 缺 device 的 RPC 层守卫回归（防未来绕过 helper）。
    #[test]
    fn submit_missing_device_id_rejected() {
        let err = resolve_session_device_id(None).expect_err("missing device");
        assert_eq!(err.code, privchat_protocol::ErrorCode::AuthRequired);
    }

    #[test]
    fn submit_empty_device_id_rejected() {
        let err = resolve_session_device_id(Some(String::new())).expect_err("empty device");
        assert_eq!(err.code, privchat_protocol::ErrorCode::AuthRequired);
    }

    #[test]
    fn submit_valid_device_id_accepted() {
        assert_eq!(
            resolve_session_device_id(Some("dev-abc".to_string())).unwrap(),
            "dev-abc"
        );
    }
}

async fn project_submit_to_message_views(
    services: &RpcServiceContext,
    request: &privchat_protocol::rpc::sync::ClientSubmitRequest,
    sender_id: u64,
    response: &privchat_protocol::rpc::sync::ClientSubmitResponse,
) -> Result<(), String> {
    if !matches!(
        response.decision,
        privchat_protocol::rpc::sync::ServerDecision::Accepted
    ) {
        return Ok(());
    }
    let Some(server_msg_id) = response.server_msg_id else {
        return Ok(());
    };
    let Some(pts) = response.pts else {
        return Ok(());
    };

    let existing = services
        .message_repository
        .find_by_id(server_msg_id)
        .await
        .map_err(|e| format!("query message by id failed: {e}"))?;
    let msg = if let Some(message) = existing {
        message
    } else {
        if crate::regional::enabled() {
            return Err("regional projection unavailable".into());
        }
        // Rolling compatibility for a mixed deployment where an older
        // SyncService still commits before the message projection.
        let (message_type, content, metadata) = normalize_submit_payload(request);
        let server_ts = DateTime::<Utc>::from_timestamp_millis(response.server_timestamp)
            .unwrap_or_else(Utc::now);
        let message = crate::model::message::Message {
            message_id: server_msg_id,
            channel_id: request.channel_id,
            sender_id,
            pts: Some(pts as i64),
            local_message_id: Some(request.local_message_id),
            content,
            message_type,
            metadata,
            reply_to_message_id: None,
            created_at: server_ts,
            updated_at: server_ts,
            deleted: false,
            deleted_at: None,
            revoked: false,
            revoked_at: None,
            revoked_by: None,
            // 发送时固定明细截止时间：之后调大配置不会重新开放旧名单（§6.5.4）。
            read_detail_expires_at: None,
        };
        services
            .message_repository
            .create(&message)
            .await
            .map_err(|e| format!("create message failed: {e}"))?;
        message
    };

    let _ = services
        .channel_service
        .update_last_message(request.channel_id, server_msg_id)
        .await;
    // channel last preview is derived on client from local message table.

    // ServerEvent emit: `system_user.message_received`
    // (spec SERVER_EVENT_DISPATCH_SPEC §11.1 + SYSTEM_USER_SPEC §3)
    //
    // 与 wire SendMessageHandler 的逻辑同形：direct channel + 对端 user_type=1
    // + 发送方 user_type!=1 才 emit。fire-and-forget，失败 warn-log，不阻塞
    // 投影主流程。
    if let Some(event_client) = services.server_event_client.clone() {
        let channel_id = request.channel_id;
        let pts_val = pts;
        let mtype_str = msg.message_type.as_str().to_string();
        let server_ts_ms = response.server_timestamp;
        let user_repo = services.user_repository.clone();
        let cache = services.cache_manager.clone();
        let channel_service = services.channel_service.clone();
        tokio::spawn(async move {
            let channel = match channel_service.get_channel_opt(channel_id).await {
                Some(c) => c,
                None => return,
            };
            if channel.channel_type != crate::model::channel::ChannelType::Direct {
                return;
            }
            // 权威对端识别（direct_user1/2，不依赖 participants）。
            let Some(peer_id) = channel.direct_peer(sender_id) else {
                return;
            };
            let sender_t =
                match crate::rpc::helpers::lookup_user_type(sender_id, &user_repo, &cache).await {
                    Ok(t) => t,
                    Err(_) => return,
                };
            if sender_t == Some(1) {
                return;
            }
            let peer_t =
                match crate::rpc::helpers::lookup_user_type(peer_id, &user_repo, &cache).await {
                    Ok(t) => t,
                    Err(_) => return,
                };
            if peer_t == Some(3) && sender_t == Some(0) {
                match crate::service::assistant_direct::received_event(
                    channel_service.pool(),
                    channel_id,
                    server_msg_id,
                    sender_id,
                    peer_id,
                    server_ts_ms,
                )
                .await
                {
                    Ok(Some(event)) => {
                        if let Err(e) = event_client.send(&event).await {
                            tracing::warn!("assistant event failed: {e}");
                        }
                    }
                    Ok(None) => {}
                    Err(e) => tracing::warn!("assistant event authorization failed: {e}"),
                }
                return;
            }
            if peer_t != Some(1) {
                return;
            }
            let event = match crate::server_event::ServerEvent::system_user_message_received(
                peer_id,
                sender_id,
                channel_id,
                server_msg_id,
                pts_val as u64,
                mtype_str,
                server_ts_ms,
            ) {
                Ok(ev) => ev,
                Err(_) => return,
            };
            if let Err(e) = event_client.send(&event).await {
                tracing::warn!(
                    target: "system_user_event",
                    "system_user.message_received emit 失败 system_user_id={} channel_id={}: {}",
                    peer_id,
                    channel_id,
                    e
                );
            }
        });
    }

    Ok(())
}

fn normalize_submit_payload(
    request: &privchat_protocol::rpc::sync::ClientSubmitRequest,
) -> (
    privchat_protocol::ContentMessageType,
    String,
    serde_json::Value,
) {
    let cmd = request.command_type.to_lowercase();
    let msg_type = match cmd.as_str() {
        "image" => privchat_protocol::ContentMessageType::Image,
        // 普通音频文件以 File 消息发送，不再有独立 Audio 消息类型
        "file" | "audio" => privchat_protocol::ContentMessageType::File,
        "voice" => privchat_protocol::ContentMessageType::Voice,
        "video" => privchat_protocol::ContentMessageType::Video,
        "location" => privchat_protocol::ContentMessageType::Location,
        "contact_card" => privchat_protocol::ContentMessageType::ContactCard,
        "sticker" => privchat_protocol::ContentMessageType::Sticker,
        "forward" => privchat_protocol::ContentMessageType::Forward,
        "link" => privchat_protocol::ContentMessageType::Link,
        "system" => privchat_protocol::ContentMessageType::System,
        _ => privchat_protocol::ContentMessageType::Text,
    };

    let content = request
        .payload
        .get("text")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .or_else(|| {
            request
                .payload
                .get("content")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| match msg_type {
            privchat_protocol::ContentMessageType::Location => "[location]".to_string(),
            privchat_protocol::ContentMessageType::ContactCard => "[contact_card]".to_string(),
            _ => request.payload.to_string(),
        });

    (msg_type, content, request.payload.clone())
}
