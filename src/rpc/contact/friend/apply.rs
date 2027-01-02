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

use crate::rpc::contact::friend::push_helpers;
use crate::rpc::error::{RpcError, RpcResult};
use crate::rpc::RpcServiceContext;
use crate::service::EntityInvalidationPublisher;
use privchat_protocol::rpc::contact::friend::FriendApplyRequest;
use privchat_protocol::EntityMutationHint;
use serde_json::{json, Value};

/// 处理 好友申请 请求
pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    // ✨ 使用协议层类型自动反序列化
    let mut request: FriendApplyRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("请求参数格式错误: {}", e)))?;

    // 从 ctx 填充 from_user_id
    request.from_user_id = crate::rpc::get_current_user_id(&ctx)?;

    let from_user_id = request.from_user_id;
    let target_user_id = request.target_user_id;
    let message = request.message.as_deref().unwrap_or("");

    // 私人助理首版不可加好友（ACCOUNT_IDENTITY_SPEC §6.5），按用户不存在处理。
    let access = application_access(&services, from_user_id, target_user_id).await?;

    // ✨ 凭证路径(PROFILE_VISIBILITY §2.5.1):携带 grant_id 时按 detail 时刻
    // 的判定快照放行,不再重跑来源校验;黑名单在 apply 时刻重验(拉黑必须即时
    // 生效)。凭证无效/过期 → 20313,客户端重拉 detail 自愈。
    if let Some(grant_id_str) = request.grant_id.as_deref() {
        let grant_id = grant_id_str
            .parse::<u64>()
            .map_err(|_| RpcError::validation(format!("Invalid grant_id: {}", grant_id_str)))?;
        let grant = services
            .cache_manager
            .get_profile_view_grant(grant_id)
            .await
            .ok()
            .flatten()
            .ok_or_else(|| {
                RpcError::from_code(
                    privchat_protocol::ErrorCode::ProfileViewGrantExpired,
                    "查看凭证已过期,请重新打开对方资料".to_string(),
                )
            })?;
        use privchat_logic::privacy::profile::Denial;
        use privchat_protocol::ErrorCode;
        grant.authorize(grant_id, from_user_id, target_user_id, access.blocked)
            .map_err(|denial| match denial {
                Denial::Expired => RpcError::from_code(ErrorCode::ProfileViewGrantExpired,
                    "查看凭证已过期,请重新打开对方资料".into()),
                Denial::Mismatch => RpcError::forbidden("Profile view grant does not match this request"),
                Denial::Group => RpcError::from_code(ErrorCode::GroupAddFriendDisabled,
                    "该群不允许成员互相添加好友".into()),
                Denial::Personal => RpcError::from_code(ErrorCode::GroupAddFriendPersonalDisabled,
                    "对方不允许通过此方式添加好友".into()),
                Denial::AlreadyFriends => RpcError::from_code(ErrorCode::AlreadyFriends,
                    "你们已经是好友".into()),
                Denial::Forbidden => RpcError::forbidden("Cannot add this user as friend"),
                Denial::Blocked => blocked_request(),
            })?;
        let grant_source = grant.request_source();
        return finish_apply(
            services,
            from_user_id,
            target_user_id,
            message,
            grant_source,
        )
        .await;
    }

    let (Some(kind), Some(id)) = (request.source.as_deref(), request.source_id.as_deref()) else {
        return Err(RpcError::validation("source and source_id are required (same as detail interface)"));
    };
    let source = crate::model::privacy::UserDetailSource::for_application(kind, id)
        .map_err(RpcError::validation)?;
    let verdict = services.privacy_service
        .detail_access_with_friendship(from_user_id, target_user_id, source.clone(), access.friend)
        .await
        .map_err(|e| RpcError::forbidden(format!("Source validation failed: {}", e)))?;
    if !verdict.can_add_friend && !verdict.is_friend {
        return Err(match verdict.deny_reason {
            Some("group_policy") => RpcError::from_code(
                privchat_protocol::ErrorCode::GroupAddFriendDisabled,
                "该群不允许成员互相添加好友".into(),
            ),
            Some("personal_privacy") => RpcError::from_code(
                privchat_protocol::ErrorCode::GroupAddFriendPersonalDisabled,
                "对方不允许通过此方式添加好友".into(),
            ),
            _ => RpcError::forbidden("Cannot add this user as friend"),
        });
    }
    let source = source.into_request_source();
    if access.blocked {
        return Err(blocked_request());
    }
    finish_apply(services, from_user_id, target_user_id, message, source).await
}

fn blocked_request() -> RpcError {
    RpcError::from_code(
        privchat_protocol::ErrorCode::UserInBlacklist,
        "无法添加该用户".to_string(),
    )
}

async fn application_access(
    services: &RpcServiceContext,
    viewer: u64,
    target: u64,
) -> RpcResult<privchat_logic::channel::account_detail::Access> {
    let missing = || RpcError::not_found(format!("User '{}' not found", target));
    if target == 0 || viewer == target {
        return Err(missing());
    }
    crate::regional::barrier()
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    services
        .channel_service
        .entity_reads()
        .detail_access(privchat_internal::moderation::AccountDetailQuery {
            viewer: viewer.try_into().map_err(|_| missing())?,
            target: target.try_into().map_err(|_| missing())?,
            origin: 0,
            mode: 0,
        })
        .await
        .map_err(|_| RpcError::internal("friend access unavailable".to_string()))?
        .ok_or_else(missing)
}

async fn finish_apply(
    services: RpcServiceContext,
    from_user_id: u64,
    target_user_id: u64,
    message: &str,
    source: Option<crate::model::privacy::FriendRequestSource>,
) -> RpcResult<Value> {
    // 如果来源是名片分享，标记分享记录为已使用
    if let Some(crate::model::privacy::FriendRequestSource::CardShare { share_id }) = &source {
        if let Err(e) = services
            .cache_manager
            .mark_card_share_as_used(*share_id, from_user_id)
            .await
        {
            tracing::warn!("⚠️ 标记名片分享为已使用失败: {}", e);
            // 不阻止好友申请，只记录警告
        }
    }

    // 发送好友请求（带来源）
    match services
        .friend_service
        .send_friend_request_with_source(
            from_user_id,
            target_user_id,
            if message.is_empty() {
                None
            } else {
                Some(message.to_string())
            },
            source,
        )
        .await
    {
        Ok(_) => {
            tracing::debug!(
                "✅ 好友申请已发送: {} -> {} ({})",
                from_user_id,
                target_user_id,
                message
            );

            // 双路 push（USER_INBOX_EVENT_ENVELOPE_SPEC + F-sync.1）：
            // 1. friend.request.received → target 所有设备；
            // 2. friend.request.sent → requester 自己所有设备（多端同步）。
            //
            // 仅在线唤醒——对端没有活跃 session 时它什么都不做。离线的那份
            // 由下面的 FriendRequestReceived 事件走 PushPlanner 发远程推送，
            // 外加 friendships 表 + entity sync 在用户下次打开时兜底。
            push_helpers::push_friend_request_received(
                &services,
                from_user_id,
                target_user_id,
                message,
            )
            .await;

            // 远程推送（APNs / FCM）。socket 那条只覆盖在线设备，App 被杀掉
            // 的用户此前对好友申请毫无感知。
            if let Some(event_bus) = crate::handler::send_message_handler::get_global_event_bus() {
                let requester_name = services
                    .cache_manager
                    .get_user_profile(from_user_id)
                    .await
                    .ok()
                    .flatten()
                    // 通知里显示昵称；没设昵称就退回用户名，两者都空时
                    // 由 locale 的兜底文案给出「有人请求添加你为好友」。
                    .map(|u| {
                        if u.nickname.trim().is_empty() {
                            u.username
                        } else {
                            u.nickname
                        }
                    })
                    .unwrap_or_default();
                let event = crate::domain::events::DomainEvent::FriendRequestReceived {
                    requester_id: from_user_id,
                    requester_name,
                    target_user_id,
                    timestamp: chrono::Utc::now().timestamp_millis(),
                };
                if let Err(e) = event_bus.publish(event) {
                    tracing::warn!("⚠️ 发布 FriendRequestReceived 事件失败: {}", e);
                }
            }
            push_helpers::push_friend_request_sent(&services, from_user_id, target_user_id).await;
            let publisher = EntityInvalidationPublisher::new(services.connection_manager.clone());
            if let Err(error) = publisher
                .publish_friend_pair_change(
                    from_user_id,
                    target_user_id,
                    EntityMutationHint::Upsert,
                )
                .await
            {
                tracing::warn!(from_user_id, target_user_id, %error, "friend invalidation failed");
            }

            Ok(json!({
                // 协议约定 user_id 必须是 u64 数字，不是字符串
                "user_id": target_user_id,
                "username": "",
                "status": "pending",
                "added_at": chrono::Utc::now().timestamp_millis(),
                "message": message
            }))
        }
        Err(crate::error::ServerError::Forbidden(_)) => Err(blocked_request()),
        Err(e) => {
            tracing::error!("❌ 发送好友申请失败: {}", e);
            Err(RpcError::internal(format!("发送好友申请失败: {}", e)))
        }
    }
}
