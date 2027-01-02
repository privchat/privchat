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
use crate::rpc::{helpers, RpcServiceContext};
use crate::service::EntityInvalidationPublisher;
use privchat_protocol::error_code::ErrorCode;
use privchat_protocol::rpc::group::group::GroupCreateRequest;
use privchat_protocol::EntityMutationHint;
use serde_json::{json, Value};

const USER_TYPE_SYSTEM: i16 = 1;

/// 处理 创建群组 请求
pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    tracing::debug!("🔧 处理 创建群组 请求: {:?}", body);

    // ✨ 使用协议层类型自动反序列化
    let mut request: GroupCreateRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("请求参数格式错误: {}", e)))?;

    // 从 ctx 填充 creator_id
    request.creator_id = crate::rpc::get_current_user_id(&ctx)?;

    let name = &request.name;
    let description = request.description.as_deref().unwrap_or("");
    let creator_id = request.creator_id;

    // 单次邀请人数上限（CHANNEL_SPEC §7.1.1）。上限值取自 protocol 常量，
    // 不在这里另写一个数字——客户端提示读的是同一个来源。
    if let Some(initial_members) = request.member_ids.as_deref() {
        if initial_members.len() > privchat_protocol::rpc::group::group::GROUP_INVITE_BATCH_LIMIT {
            return Err(RpcError::from_code(
                ErrorCode::GroupInviteBatchTooLarge,
                format!(
                    "one invite may carry at most {} members, got {}",
                    privchat_protocol::rpc::group::group::GROUP_INVITE_BATCH_LIMIT,
                    initial_members.len()
                ),
            ));
        }
    }

    // System User (user_type=1) 禁止入群——spec 07-application/SYSTEM_USER_SPEC §4
    // + 02-server/CHANNEL_SPEC §10.5。Logic 在写事务内再次校验初始成员。
    let mut unreachable_members = std::collections::HashSet::new();
    if let Some(initial_members) = request.member_ids.as_deref() {
        for &uid in initial_members {
            if uid == creator_id {
                continue;
            }
            match helpers::lookup_user_type(uid, &services.user_repository, &services.cache_manager)
                .await
            {
                Ok(Some(t)) if t == USER_TYPE_SYSTEM => {
                    return Err(RpcError::from_code(
                        ErrorCode::SystemUserNotGroupInvitable,
                        format!("user {} is a system user and cannot join a group", uid),
                    ));
                }
                // 私人助理首版不可入群（ACCOUNT_IDENTITY_SPEC §6.5）：与不存在的用户一样
                // 落进 failed_member_ids，不单独报错——否则回包能区分出它是私人助理。
                Ok(Some(t)) if helpers::is_unreachable_user_type(t) => {
                    unreachable_members.insert(uid);
                }
                Ok(None) => {
                    unreachable_members.insert(uid);
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::error!("校验 initial_members user_type 失败 uid={}: {}", uid, e);
                    return Err(RpcError::internal("校验成员身份失败".to_string()));
                }
            }
        }
    }

    // 检查创建者是否存在（从数据库读取）
    match helpers::get_user_profile_with_fallback(
        creator_id,
        &services.user_repository,
        &services.cache_manager,
    )
    .await
    {
        Ok(Some(_)) => {
            // ✨ 创建数据库会话（channel_service 会在内部创建群组记录）
            use crate::model::channel::{ChannelType, CreateChannelRequest};

            let mut seen = std::collections::HashSet::new();
            let initial_members: Vec<u64> = request
                .member_ids
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .copied()
                .filter(|uid| *uid != creator_id && seen.insert(*uid))
                .collect();

            let create_request = CreateChannelRequest {
                channel_type: ChannelType::Group,
                name: Some(name.to_string()),
                description: if description.is_empty() {
                    None
                } else {
                    Some(description.to_string())
                },
                member_ids: initial_members.iter().copied()
                    .filter(|uid| !unreachable_members.contains(uid)).collect(),
                is_public: Some(false),
                max_members: None,
            };

            // 创建数据库会话（让数据库自动生成 channel_id）
            match services
                .channel_service
                .create_channel(creator_id, create_request)
                .await
            {
                Ok(response) => {
                    // ✨ 检查响应是否成功
                    if !response.success {
                        let error_msg =
                            response.error.unwrap_or_else(|| "创建会话失败".to_string());
                        tracing::error!("❌ 创建群聊会话失败: {}", error_msg);
                        return Err(RpcError::internal(format!(
                            "创建群聊会话失败: {}",
                            error_msg
                        )));
                    }

                    let actual_channel_id = response.channel.id;
                    if actual_channel_id == 0 {
                        tracing::error!("❌ 创建群聊会话失败: channel_id 为 0");
                        return Err(RpcError::internal(
                            "创建群聊会话失败: channel_id 为 0".to_string(),
                        ));
                    }

                    tracing::debug!("✅ 群聊会话已创建: {}", actual_channel_id);

                    let (initial_members, failed_members): (Vec<_>,Vec<_>) = initial_members
                        .into_iter().partition(|uid| response.channel.is_member(*uid));

                    if !initial_members.is_empty() {
                        // 构建系统消息 payload —— spec §3 + §4 + §5
                        // template = "system.member_invited"
                        // refs = [{user, 邀请者}, {user, 受邀者1}, {user, 受邀者2}, ...]
                        // 客户端用 `{0} 邀请 {1+} 加入了群聊` 模板 + `{1+}` 列表展开渲染。
                        async fn resolve_name(
                            services: &crate::rpc::RpcServiceContext,
                            uid: u64,
                        ) -> String {
                            services
                                .user_service
                                .find_by_id(uid)
                                .await
                                .ok()
                                .flatten()
                                .and_then(|u| u.display_name.or(u.username))
                                .unwrap_or_else(|| uid.to_string())
                        }

                        let inviter_name = resolve_name(&services, creator_id).await;
                        let mut refs: Vec<Value> = vec![json!({
                            "type": "user",
                            "target_id": creator_id.to_string(),
                            "text": inviter_name,
                        })];
                        for &uid in &initial_members {
                            let name = resolve_name(&services, uid).await;
                            refs.push(json!({
                                "type": "user",
                                "target_id": uid.to_string(),
                                "text": name,
                            }));
                        }

                        let sys_payload = json!({
                            "message_type": "system",
                            "template": "system.member_invited",
                            "refs": refs,
                        });
                        if let Err(e) = services
                            .message_service
                            .send_group_system_message(
                                actual_channel_id,
                                sys_payload.to_string(),
                                json!({}),
                            )
                            .await
                        {
                            tracing::warn!(
                                "⚠️ 写入入群系统消息失败 group_id={}: {}",
                                actual_channel_id,
                                e
                            );
                        }
                    }

                    // 返回客户端期望的群组信息格式（返回 channel_id，客户端应使用此 ID 发送消息）
                    let member_count = 1 + initial_members.len();
                    let publisher =
                        EntityInvalidationPublisher::new(services.connection_manager.clone());
                    let recipients = std::iter::once(creator_id)
                        .chain(initial_members.iter().copied())
                        .collect::<Vec<_>>();
                    if let Err(error) = publisher
                        .publish_group_projection_change(
                            recipients,
                            actual_channel_id,
                            EntityMutationHint::Upsert,
                        )
                        .await
                    {
                        tracing::warn!(group_id = actual_channel_id, %error, "group invalidation failed");
                    }
                    Ok(json!({
                        "group_id": actual_channel_id, // ✨ 返回会话 ID 给客户端
                        "name": name,
                        "description": description,
                        "member_count": member_count,
                        "created_at": response.channel.created_at.timestamp_millis(),
                        "creator_id": creator_id,
                        // 没能加进来的人。老客户端会忽略这个字段，新客户端可以据此
                        // 提示"部分成员未能加入"，而不是让用户自己发现群里少人。
                        "failed_member_ids": failed_members
                    }))
                }
                Err(e) => {
                    tracing::error!("❌ 创建群聊会话失败: {}", e);
                    Err(RpcError::internal(format!("创建群聊会话失败: {}", e)))
                }
            }
        }
        Ok(None) => Err(RpcError::not_found(format!(
            "Creator '{}' not found",
            creator_id
        ))),
        Err(e) => {
            tracing::error!("Failed to get user profile: {}", e);
            Err(RpcError::internal("Database error".to_string()))
        }
    }
}
