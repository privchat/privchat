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

//! MessageService — 通用消息发送服务
//!
//! 封装完整的服务端消息发送链路：
//! 分配 pts → 写入 DB → 记录 sync commit → 写入 user_message_index
//! → 更新未读计数 → 实时推送 / 离线队列 → 更新 last_message
//!
//! 供登录通知、Admin API 发消息、系统公告等所有服务端主动发消息场景复用。

use std::sync::Arc;

use chrono::Utc;
use privchat_protocol::{
    CanonicalTimelineEvent, ContentMessageType, MessageMetadata, MessagePayloadEnvelope,
    NewMessageEvent, RevokeEvent,
};
use serde_json::Value;
use tracing::{info, warn};

use crate::error::ServerError;
use crate::model::channel::MemberRole;
use crate::model::message::Message;
use crate::model::pts::UserMessageIndex;
use crate::repository::{AtomicMessageCommitRequest, MessageRepository, PgMessageRepository};
use crate::service::message_history_service::MessageHistoryService;
use crate::service::sync::get_global_sync_service;
use crate::service::{ChannelService, OfflineQueueService, UnreadCountService};

/// 撤回时限（秒）——普通用户在此窗口内才能撤回自己的消息；群主/管理员不受限。
///
/// 默认值，保持历史行为。实际生效值由 [`MessageService::recall_time_limit_secs`]
/// 承载，可经 `[message] recall_time_limit_secs` 配置覆盖；配置为 `0` 表示不限制时效。
pub const DEFAULT_REVOKE_TIME_LIMIT_SECS: i64 = 172800; // 48h

/// 撤回时效判定（纯函数，便于单测）。
///
/// - `limit_secs <= 0`：不限制时效，永远允许（按权限）撤回 → 返回 `true`
/// - `limit_secs > 0`：仅当 `now_ts - msg_ts <= limit_secs` 时允许
///
/// 仅约束"普通发送者撤回自己消息"的场景；群主/管理员豁免在调用方判断。
pub fn recall_allowed_by_time(limit_secs: i64, now_ts: i64, msg_ts: i64) -> bool {
    if limit_secs <= 0 {
        return true;
    }
    now_ts - msg_ts <= limit_secs
}

/// 撤回超时的人类可读错误信息（按秒/分/时自动选择单位）。
fn format_recall_timeout_message(limit_secs: i64) -> String {
    if limit_secs % 3600 == 0 {
        format!("消息发送已超过 {} 小时，无法撤回", limit_secs / 3600)
    } else if limit_secs % 60 == 0 {
        format!("消息发送已超过 {} 分钟，无法撤回", limit_secs / 60)
    } else {
        format!("消息发送已超过 {} 秒，无法撤回", limit_secs)
    }
}

/// 服务端发消息的请求参数
pub struct ServerSendMessageRequest {
    /// 目标频道 ID
    pub channel_id: u64,
    /// 发送者用户 ID（系统消息传 SYSTEM_USER_ID）
    pub sender_id: u64,
    /// 消息内容
    pub content: String,
    /// 消息类型
    pub message_type: ContentMessageType,
    /// 元数据（可选）
    pub metadata: Value,
    /// 频道类型（1=DM, 2=Group）
    pub channel_type: u8,
    /// 需要接收该消息的用户 ID 列表
    pub recipient_user_ids: Vec<u64>,
    /// RP-12 幂等键（资金消息卡片注入用，如 `red_packet:{id}` / `money_transfer:{id}`）。
    /// 普通消息为 None。重复注入返回既有 message_id，不重复落库/推送。
    pub dedup_key: Option<String>,
    /// 服务端给定的媒体引用；`None` 时从 metadata 解析。
    pub attachment_refs_override: Option<Vec<privchat_protocol::MediaRef>>,
}

impl ServerSendMessageRequest {
    fn verify_replay(&self, stored: &Message) -> Result<(), ServerError> {
        if stored.channel_id != self.channel_id
            || stored.sender_id != self.sender_id
            || stored.content != self.content
            || stored.message_type != self.message_type
            || stored.metadata != self.metadata
        {
            return Err(ServerError::Duplicate(
                "dedup_key conflicts with an existing message".into(),
            ));
        }
        Ok(())
    }
}

/// 服务端发消息的结果
pub struct ServerSendMessageResult {
    /// 分配的消息 ID
    pub message_id: u64,
    /// 分配的 pts
    pub pts: u64,
    /// 创建时间（毫秒时间戳）
    pub created_at: i64,
    /// 本次是否真的新建了消息。`false` = 幂等命中，返回的是既有那条。
    ///
    /// 调用方需要这个来区分「转发成功」和「重复请求」——两者都返回消息 id，
    /// 但后者不该再算一次转发。
    pub inserted: bool,
}

/// 撤回成功后的摘要——供 HTTP / RPC 入口层装配响应。
pub struct RevokedMessageSummary {
    pub message_id: u64,
    pub channel_id: u64,
    pub channel_type: u8,
    pub revoker_id: u64,
    /// 撤回事件推送时间戳（毫秒）
    pub revoked_at_ms: i64,
}

pub struct MessageService {
    channel_service: Arc<ChannelService>,
    message_repository: Arc<PgMessageRepository>,
    user_message_index: Arc<UserMessageIndex>,
    offline_queue_service: Arc<OfflineQueueService>,
    unread_count_service: Arc<UnreadCountService>,
    message_history_service: Arc<MessageHistoryService>,
    delivery_service: Arc<crate::service::CommittedTimelineDeliveryService>,
    /// 普通用户撤回时效（秒）。`<= 0` 表示不限制时效。群主/管理员始终不受限。
    recall_time_limit_secs: i64,
}

impl MessageService {
    pub fn new(
        channel_service: Arc<ChannelService>,
        message_repository: Arc<PgMessageRepository>,
        user_message_index: Arc<UserMessageIndex>,
        offline_queue_service: Arc<OfflineQueueService>,
        unread_count_service: Arc<UnreadCountService>,
        message_history_service: Arc<MessageHistoryService>,
        delivery_service: Arc<crate::service::CommittedTimelineDeliveryService>,
    ) -> Self {
        Self {
            channel_service,
            message_repository,
            user_message_index,
            offline_queue_service,
            unread_count_service,
            message_history_service,
            delivery_service,
            recall_time_limit_secs: DEFAULT_REVOKE_TIME_LIMIT_SECS,
        }
    }

    /// 设置普通用户撤回时效（秒）。来自 `[message] recall_time_limit_secs` 配置。
    ///
    /// 传入 `0`（或负数）表示**不限制时效**——普通用户可在任意时间撤回自己的消息。
    pub fn with_recall_time_limit_secs(mut self, secs: i64) -> Self {
        self.recall_time_limit_secs = secs.max(0);
        self
    }

    /// Once-per-relationship ordinary IM; the atomic commit creates its existing dispatch outbox.
    pub async fn send_assistant_welcome(&self, owner: u64, assistant: u64, channel: u64) -> anyhow::Result<ServerSendMessageResult> {
        if crate::service::assistant_direct::owner_channel(self.channel_service.pool(), owner, assistant).await?
            != Some(channel) || !crate::service::FriendService::new(Arc::new(self.channel_service.pool().clone()))
            .try_is_friend(owner, assistant).await? {
            return Err(ServerError::Authorization("assistant friendship required".into()).into());
        }
        self.send_message(ServerSendMessageRequest {
            channel_id: channel,
            sender_id: assistant,
            content: "老板，我是您的私人助理。".into(),
            message_type: ContentMessageType::Text,
            metadata: serde_json::json!({}),
            channel_type: 1,
            recipient_user_ids: vec![owner, assistant],
            dedup_key: Some(format!("assistant-welcome:{assistant}:owner:{owner}:v1")),
            attachment_refs_override: None,
        }).await
    }

    fn prepare_server_message(
        req: &ServerSendMessageRequest,
    ) -> anyhow::Result<(AtomicMessageCommitRequest, Value)> {
        let now = Utc::now();
        let message_id = crate::infra::next_message_id();
        let typed_metadata = MessageMetadata::from_json_value(req.message_type, &req.metadata);
        let attachment_refs = req.attachment_refs_override.clone().unwrap_or_else(|| {
            crate::service::legacy_media_refs::typed_media_refs(typed_metadata.as_ref())
        });
        let canonical_event = CanonicalTimelineEvent::NewMessage(NewMessageEvent {
            message_type: req.message_type,
            payload: MessagePayloadEnvelope {
                content: req.content.clone(),
                metadata: typed_metadata,
                reply_to_message_id: None,
                mentioned_user_ids: Vec::new(),
                message_source: None,
                // 转发副本自带来源：接收方未必读得到源会话，让客户端回头去查
                // 源消息是行不通的（可能在别的会话、可能已被删除、可能无权读）。
                // 页面链接只在服务端发出的消息上：它们能直接打开 App 页面，用户发的不保留。
                links: privchat_protocol::MessageLink::list_from_metadata(&req.metadata),
            },
        });
        let (_, commit_content) = canonical_event
            .to_legacy_commit(req.channel_id, req.channel_type)
            .map_err(|error| anyhow::anyhow!("构造兼容消息投影失败: {error}"))?;
        let message = Message {
            message_id,
            channel_id: req.channel_id,
            sender_id: req.sender_id,
            pts: None,
            local_message_id: None,
            content: req.content.clone(),
            message_type: req.message_type,
            metadata: req.metadata.clone(),
            reply_to_message_id: None,
            created_at: now,
            updated_at: now,
            deleted: false,
            deleted_at: None,
            revoked: false,
            revoked_at: None,
            revoked_by: None,
            // 发送时固定明细截止时间：之后调大配置不会重新开放旧名单（§6.5.4）。
            read_detail_expires_at: None,
        };
        Ok((
            AtomicMessageCommitRequest {
                message,
                dedup_key: req.dedup_key.clone(),
                client_registry_claim: None,
                attachment_refs,
                channel_type: i16::from(req.channel_type),
                event: canonical_event,
                sender_username: None,
            },
            commit_content,
        ))
    }

    /// Persists a group notice with the caller's business mutation. No dispatch before commit.
    pub(crate) async fn persist_group_system_message_in_transaction(
        repository: &PgMessageRepository,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        group_id: u64,
        content: String,
    ) -> anyhow::Result<u64> {
        let (request, _) = Self::prepare_server_message(&ServerSendMessageRequest {
            channel_id: group_id,
            sender_id: crate::config::SYSTEM_USER_ID,
            content,
            message_type: ContentMessageType::System,
            metadata: serde_json::json!({}),
            channel_type: 2,
            recipient_user_ids: Vec::new(),
            dedup_key: None,
            attachment_refs_override: None,
        })?;
        let result = repository
            .create_message_in_transaction(tx, request)
            .await?;
        result.event_id.ok_or_else(|| anyhow::anyhow!("missing group event id"))
    }

    /// 服务端发送消息的完整链路
    ///
    /// 完整流程：
    /// 1. 分配 pts
    /// 2. 写入 DB
    /// 3. 记录 sync commit
    /// 4. 写入 user_message_index
    /// 5. 更新未读计数
    /// 6. 构建 PushMessageRequest
    /// 7. 实时推送 + 离线队列
    /// 8. 更新 last_message
    pub async fn send_message(
        &self,
        req: ServerSendMessageRequest,
    ) -> anyhow::Result<ServerSendMessageResult> {
        self.send_server_message(req, false, None).await
    }

    pub(crate) async fn send_system_as_admin(
        &self,
        req: ServerSendMessageRequest,
    ) -> anyhow::Result<ServerSendMessageResult> {
        self.send_server_message(req, true, None).await
    }

    pub(crate) async fn send_as_admin(
        &self,
        req: ServerSendMessageRequest,
        delegated: Option<u64>,
    ) -> anyhow::Result<ServerSendMessageResult> {
        self.send_server_message(req, false, delegated).await
    }

    async fn send_server_message(
        &self,
        req: ServerSendMessageRequest,
        system_admin: bool,
        delegated: Option<u64>,
    ) -> anyhow::Result<ServerSendMessageResult> {
        let require_role = system_admin && req.sender_id != crate::config::SYSTEM_USER_ID;
        let sender_type = if require_role {
            // The admin handler checked the role. Recheck under the write lock below.
            None
        } else {
            self.channel_service.sender_reads().check(i64::try_from(req.sender_id)?).await?
        };
        let mut assistant_owner = None;
        if delegated.is_some() && sender_type != Some(3) {
            return Err(ServerError::Validation("invalid delegated notice".into()).into());
        }
        if sender_type == Some(3) {
            let owner = req.recipient_user_ids.iter().copied().find(|id| *id != req.sender_id)
                .ok_or_else(|| ServerError::Authorization("assistant reply requires owner recipient".into()))?;
            let pair = self.channel_service.sender_reads().pair(owner, req.sender_id).await?;
            let expected = privchat_logic::identity::system_sender::Pair::Provisioned {
                owner: i64::try_from(owner)?,
                channel: i64::try_from(req.channel_id)?,
            };
            if req.channel_type != 1 || pair != expected || delegated.is_some_and(|id| id != owner)
                || req.recipient_user_ids.iter().any(|id| *id != owner && *id != req.sender_id) {
                return Err(ServerError::Authorization("assistant reply requires provisioned owner Direct".into()).into());
            }
            assistant_owner = Some(owner);
            if !req.dedup_key.as_deref().is_some_and(|key| !key.trim().is_empty()) {
                return Err(ServerError::Validation("assistant reply requires dedup_key".into()).into());
            }
        }
        let (request, commit_content) = Self::prepare_server_message(&req)?;
        let tx_result = if require_role || assistant_owner.is_some() {
            use crate::regional::SenderGuard;
            let guard = assistant_owner.map_or(SenderGuard::System, SenderGuard::Assistant);
            self.message_repository.commit_admin_message(request, guard).await
        } else {
            self.message_repository.create_message_and_commit_atomic(request).await
        }
            .map_err(|error| anyhow::anyhow!("事务化写入服务端消息失败: {error}"))?;
        let message = tx_result.message;
        let message_id = message.message_id;
        let pts = message.pts.unwrap_or(0).max(0) as u64;
        if !tx_result.inserted {
            if sender_type == Some(3) || (system_admin && req.dedup_key.is_some()) {
                req.verify_replay(&message)?;
            }

            return Ok(ServerSendMessageResult {
                message_id: message.message_id,
                pts,
                created_at: message.created_at.timestamp_millis(),
                inserted: false,
            });
        }

        let event_id = tx_result
            .event_id
            .ok_or_else(|| anyhow::anyhow!("inserted message is missing event_id"))?;
        let commit = privchat_protocol::rpc::sync::ServerCommit {
            event_id: Some(event_id),
            pts,
            server_msg_id: message.message_id,
            local_message_id: None,
            channel_id: message.channel_id,
            channel_type: req.channel_type,
            message_type: message.message_type.as_str().to_string(),
            content: commit_content,
            server_timestamp: message.created_at.timestamp_millis(),
            sender_id: message.sender_id,
            sender_info: None,
            event_schema_version: tx_result.event_schema_version,
            canonical_event: tx_result.canonical_event,
        };
        if let Some(sync_service) = get_global_sync_service() {
            if let Err(error) = sync_service.cache_committed_commit(&commit).await {
                warn!(
                    channel_id = message.channel_id,
                    message_id = message.message_id,
                    %error,
                    "cache committed server message failed"
                );
            }
        }

        // 4. 写入 user_message_index + 5. 更新未读计数
        let receivers: Vec<u64> = req
            .recipient_user_ids
            .iter()
            .filter(|uid| **uid != req.sender_id)
            .copied()
            .collect();

        for &uid in &receivers {
            self.user_message_index
                .add_message(uid, pts, message_id)
                .await;
        }

        if !receivers.is_empty() && req.message_type != ContentMessageType::System {
            for &uid in &receivers {
                if let Err(e) = self
                    .unread_count_service
                    .increment(uid, req.channel_id, 1)
                    .await
                {
                    warn!(
                        "⚠️ MessageService: 更新未读计数失败: user_id={}, channel_id={}, error={}",
                        uid, req.channel_id, e
                    );
                }
            }
            if let Err(e) = self
                .channel_service
                .increment_user_channel_unread(req.channel_id, &receivers, 1)
                .await
            {
                warn!(
                    "⚠️ MessageService: 更新 user_channels 未读失败: channel_id={}, error={}",
                    req.channel_id, e
                );
            }
        }

        let delivery = self.delivery_service.clone();
        tokio::spawn(async move {
            if let Err(error) = delivery.dispatch_event(event_id).await {
                warn!(event_id, %error, "immediate server-message dispatch failed; worker will retry");
            }
        });

        self.channel_service.cache_committed_head(req.channel_id, tx_result.head).await;

        info!(
            "✅ MessageService: 消息发送完成 channel_id={}, message_id={}, pts={}, recipients={}",
            req.channel_id,
            message.message_id,
            pts,
            req.recipient_user_ids.len()
        );

        Ok(ServerSendMessageResult {
            message_id: message.message_id,
            pts,
            created_at: message.created_at.timestamp_millis(),
            inserted: true,
        })
    }

    /// 群事件系统消息：以 `SYSTEM_USER_ID` 身份向群里写一条
    /// [`ContentMessageType::System`] 消息，并按 [`send_message`] 的完整链路
    /// （DB → sync commit → 未读 → 推送 → 离线队列 → last_message）分发。
    ///
    /// 用于"X 创建了群聊"、"X 邀请 Y 加入了群聊" 等群生命周期事件。失败仅记 warn，
    /// 不向上传播——业务主流程（建群 / 加成员）不应被系统消息失败打断。
    ///
    /// - `group_id` = `channel_id`（群约定）
    /// - `content` 已由调用方格式化好的最终展示文案
    /// - `metadata` 附带结构化事件信息（`event`/`actor_id`/`target_ids` 等），
    ///   方便客户端将来要做模板化重渲染时回溯
    pub async fn send_group_system_message(
        &self,
        group_id: u64,
        content: String,
        metadata: Value,
    ) -> std::result::Result<(), ServerError> {
        let participants = self
            .channel_service
            .get_channel_participants(group_id)
            .await
            .map_err(|e| ServerError::Database(format!("获取群成员失败: {}", e)))?;
        let recipient_user_ids: Vec<u64> = participants.iter().map(|p| p.user_id).collect();

        let req = ServerSendMessageRequest {
            channel_id: group_id,
            sender_id: crate::config::SYSTEM_USER_ID,
            content,
            message_type: ContentMessageType::System,
            metadata,
            channel_type: 2, // Group
            recipient_user_ids,
            dedup_key: None,
            attachment_refs_override: None,
        };

        self.send_message(req)
            .await
            .map(|_| ())
            .map_err(|e| ServerError::Internal(format!("发送群系统消息失败: {}", e)))
    }

    /// 单聊（DM）事件系统消息：与 [`send_group_system_message`] 同链路，
    /// 但 `channel_type=1`，接收者由调用方传入（DM 双方）。
    ///
    /// 用于"已成为好友"等单聊生命周期事件（SYSTEM_MESSAGE_SPEC §5）。
    /// 失败仅记 warn，不向上传播——业务主流程不应被系统消息失败打断。
    pub async fn send_direct_system_message(
        &self,
        channel_id: u64,
        recipient_user_ids: Vec<u64>,
        content: String,
        metadata: Value,
    ) -> std::result::Result<(), ServerError> {
        let req = ServerSendMessageRequest {
            channel_id,
            sender_id: crate::config::SYSTEM_USER_ID,
            content,
            message_type: ContentMessageType::System,
            metadata,
            channel_type: 1, // Direct
            recipient_user_ids,
            dedup_key: None,
            attachment_refs_override: None,
        };

        self.send_message(req)
            .await
            .map(|_| ())
            .map_err(|e| ServerError::Internal(format!("发送单聊系统消息失败: {}", e)))
    }

    /// RPC 入口——带权限与时限校验的撤回（`rpc/message/revoke.rs` 使用）。
    ///
    /// - 发送者或群主/管理员可撤回
    /// - 普通发送者受 [`DEFAULT_REVOKE_TIME_LIMIT_SECS`] 限制
    /// - 权限通过后进入 [`revoke_message_core`] 执行完整副作用编排
    pub async fn revoke_message_with_auth(
        &self,
        message_id: u64,
        channel_id: u64,
        user_id: u64,
    ) -> std::result::Result<RevokedMessageSummary, ServerError> {
        let message = self
            .message_repository
            .find_by_id(message_id)
            .await
            .map_err(|e| ServerError::Database(format!("查询消息失败: {}", e)))?
            .ok_or_else(|| ServerError::NotFound("消息不存在".to_string()))?;

        if message.channel_id != channel_id {
            return Err(ServerError::NotFound("消息不存在".to_string()));
        }

        if message.revoked {
            return Err(ServerError::Validation("消息已被撤回".to_string()));
        }

        let is_sender = message.sender_id == user_id;
        let is_admin = self
            .channel_service
            .get_channel(&channel_id)
            .await
            .ok()
            .and_then(|ch| ch.members.get(&user_id).map(|m| m.role))
            .map(|role| matches!(role, MemberRole::Owner | MemberRole::Admin))
            .unwrap_or(false);

        if !is_sender && !is_admin {
            return Err(ServerError::Forbidden(
                "只有发送者或群管理员可以撤回消息".to_string(),
            ));
        }

        // 普通发送者受撤回时效限制；群主/管理员不受限。
        // recall_time_limit_secs <= 0 表示不限制时效（配置 [message] recall_time_limit_secs = 0）。
        if is_sender && !is_admin {
            let now_ts = Utc::now().timestamp();
            let msg_ts = message.created_at.timestamp();
            if !recall_allowed_by_time(self.recall_time_limit_secs, now_ts, msg_ts) {
                return Err(ServerError::Validation(format_recall_timeout_message(
                    self.recall_time_limit_secs,
                )));
            }
        }

        self.revoke_message_core(message, user_id).await
    }

    /// Admin 入口——跳过发送者/时限校验，仅做"消息存在且未撤回"前置。
    ///
    /// `admin_revoker_id` 必须是真实管理员上下文的用户 ID，禁止传 0。系统级默认
    /// 使用 [`crate::config::SYSTEM_USER_ID`]。
    pub async fn revoke_message_admin(
        &self,
        message_id: u64,
        admin_revoker_id: u64,
    ) -> std::result::Result<RevokedMessageSummary, ServerError> {
        debug_assert!(
            admin_revoker_id != 0,
            "revoke_message_admin 禁止使用 0 作为 revoker_id，请传入真实管理员或 SYSTEM_USER_ID"
        );

        let message = self
            .message_repository
            .find_by_id(message_id)
            .await
            .map_err(|e| ServerError::Database(format!("查询消息失败: {}", e)))?
            .ok_or_else(|| ServerError::NotFound(format!("消息 {} 不存在", message_id)))?;

        if message.revoked {
            return Err(ServerError::Validation("消息已被撤回".to_string()));
        }

        self.revoke_message_core(message, admin_revoker_id)
            .await
    }

    /// Commit the revoke before running best-effort cache and notification work.
    async fn revoke_message_core(
        &self,
        message: crate::model::message::Message,
        revoker_id: u64,
    ) -> std::result::Result<RevokedMessageSummary, ServerError> {
        let message_id = message.message_id;
        let channel_id = message.channel_id;
        let channel_type = self
            .channel_service
            .get_channel(&channel_id)
            .await?
            .channel_type
            .to_wire_u8();
        let sync_service = get_global_sync_service().ok_or_else(|| {
            ServerError::ServiceUnavailable("Timeline service unavailable".to_string())
        })?;
        let revoked_at_ms = Utc::now().timestamp_millis();
        sync_service
            .append_server_event_commit(
                channel_id,
                channel_type,
                CanonicalTimelineEvent::Revoke(RevokeEvent {
                    target_server_message_id: message_id,
                    revoked_by: revoker_id,
                    revoked_at: revoked_at_ms,
                }),
                revoker_id,
            )
            .await?;

        // 撤回的消息不再占未读角标。这里是两个撤回入口（用户撤回 / admin 撤回）的公共
        // 收口，而两边都先校验过 `message.revoked` 才进来，所以这段每条消息只会跑一次，
        // 不会重复扣。
        //
        // 没有 pts 的消息从未进入过时间线，也就从未被计入谁的未读，跳过。
        if let Some(pts) = message.pts {
            if let Err(e) = self
                .channel_service
                .discount_unread_for_revoked_message(channel_id, pts, message.sender_id)
                .await
            {
                // 角标没扣成不该让撤回失败：消息已经标成撤回了，硬失败只会让客户端重试
                // 一个已经完成的撤回。
                warn!("⚠️ 撤回后扣减未读失败 message_id={}: {}", message_id, e);
            }
        }

        // 2. 发布 MessageRevoked 事件
        if let Some(event_bus) = crate::handler::send_message_handler::get_global_event_bus() {
            let event = crate::domain::events::DomainEvent::MessageRevoked {
                message_id,
                conversation_id: channel_id,
                revoker_id,
                timestamp: Utc::now().timestamp(),
            };
            if let Err(e) = event_bus.publish(event) {
                warn!("⚠️ 发布 MessageRevoked 事件失败: {}", e);
            }
        }

        // 3. 更新内存缓存
        if let Err(e) = self
            .message_history_service
            .revoke_message(&message_id, &revoker_id)
            .await
        {
            match e {
                ServerError::NotFound(_) | ServerError::MessageNotFound(_) => {
                    tracing::debug!(
                        "ℹ️ 内存缓存未命中，跳过撤回状态同步: channel_id={}, message_id={}",
                        channel_id,
                        message_id
                    );
                }
                other => warn!("⚠️ 更新内存缓存失败: {}", other),
            }
        }

        // 5. 清理原消息的旧离线队列项；撤回事件自身由 dispatch outbox
        // 进入在线/离线统一投递，不再由本服务手工 fanout。
        match self
            .channel_service
            .get_channel_participants(channel_id)
            .await
        {
            Ok(participants) => {
                for p in participants {
                    if let Err(e) = self
                        .offline_queue_service
                        .remove_message_by_id(p.user_id, message_id)
                        .await
                    {
                        warn!(
                            "⚠️ 从用户 {} 的离线队列中删除消息 {} 失败: {}",
                            p.user_id, message_id, e
                        );
                    }
                }
            }
            Err(e) => {
                warn!("⚠️ 获取会话参与者失败，离线队列清理跳过: {}", e);
            }
        }

        tracing::debug!("✅ 消息撤回完成: message_id={}", message_id);

        Ok(RevokedMessageSummary {
            message_id,
            channel_id,
            channel_type,
            revoker_id,
            revoked_at_ms,
        })
    }

    // ============================================================
    // admin 只读聚合（ADMIN_PATH_CONVERGENCE_AUDIT §3）
    //
    // admin handler 不得直连 PgMessageRepository —— 下列方法是纯 pass-through + 错误映射,
    // 若未来要加缓存 / 审计 / 限流 hook,都收敛在这里。
    // ============================================================

    pub async fn admin_list_after(
        &self,
        channel: u64,
        after: u64,
        limit: u32,
    ) -> Result<Vec<Value>, ServerError> {
        self.message_repository
            .list_messages_after(channel, after, limit)
            .await
    }

    pub async fn admin_list(
        &self,
        channel_id: Option<u64>,
        user_id: Option<u64>,
        start_time: Option<i64>,
        end_time: Option<i64>,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<Value>, u32), ServerError> {
        self.message_repository
            .list_messages_admin(channel_id, user_id, start_time, end_time, page, page_size)
            .await
            .map_err(|e| ServerError::Database(format!("查询消息列表失败: {}", e)))
    }

    pub async fn admin_get(&self, message_id: u64) -> Result<Option<Value>, ServerError> {
        self.message_repository
            .get_message_admin(message_id)
            .await
            .map_err(|e| ServerError::Database(format!("查询消息详情失败: {}", e)))
    }

    pub async fn admin_search(
        &self,
        keyword: &str,
        channel_id: Option<u64>,
        user_id: Option<u64>,
        message_type: Option<i16>,
        start_time: Option<i64>,
        end_time: Option<i64>,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<Value>, u32), ServerError> {
        MessageRepository::search_messages(
            self.message_repository.as_ref(),
            keyword,
            channel_id,
            user_id,
            message_type,
            start_time,
            end_time,
            page,
            page_size,
        )
        .await
        .map_err(|e| ServerError::Database(format!("搜索消息失败: {}", e)))
    }

    pub async fn admin_stats(&self) -> Result<Value, ServerError> {
        self.message_repository
            .get_message_stats_admin()
            .await
            .map_err(|e| ServerError::Database(format!("获取消息统计失败: {}", e)))
    }
}

#[cfg(test)]
mod recall_time_tests {
    use super::{format_recall_timeout_message, recall_allowed_by_time};

    #[test]
    fn unlimited_when_limit_is_zero() {
        // recall_time_limit_secs = 0 → 永远允许（按权限）撤回，与消息年龄无关
        assert!(recall_allowed_by_time(0, 1_000_000, 0));
        assert!(recall_allowed_by_time(0, i64::MAX, 0));
    }

    #[test]
    fn unlimited_when_limit_is_negative() {
        // 负数归一化为不限制
        assert!(recall_allowed_by_time(-1, 1_000_000, 0));
    }

    #[test]
    fn enforced_when_limit_positive() {
        let limit = 172800; // 48h
                            // 刚好在窗口内 / 边界上 → 允许
        assert!(recall_allowed_by_time(limit, 100 + limit, 100));
        assert!(recall_allowed_by_time(limit, 100, 100));
        // 超过窗口 1 秒 → 拒绝
        assert!(!recall_allowed_by_time(limit, 101 + limit, 100));
    }

    #[test]
    fn timeout_message_picks_unit() {
        assert_eq!(
            format_recall_timeout_message(172800),
            "消息发送已超过 48 小时，无法撤回"
        );
        assert_eq!(
            format_recall_timeout_message(120),
            "消息发送已超过 2 分钟，无法撤回"
        );
        assert_eq!(
            format_recall_timeout_message(45),
            "消息发送已超过 45 秒，无法撤回"
        );
    }
}

#[cfg(test)]
mod page_link_tests {
    use super::{MessageService, ServerSendMessageRequest};
    use privchat_protocol::{CanonicalTimelineEvent, ContentMessageType};

    #[test]
    fn system_notice_retries_require_the_same_message() {
        let mut request = ServerSendMessageRequest {
            channel_id: 8,
            sender_id: 2,
            content: "notice".into(),
            message_type: ContentMessageType::Text,
            metadata: serde_json::json!({"a": 1, "b": true}),
            channel_type: 1,
            recipient_user_ids: vec![3],
            dedup_key: Some("service-notice:2:3:key".into()),
            attachment_refs_override: None,
        };
        let stored = MessageService::prepare_server_message(&request).unwrap().0.message;
        request.metadata = serde_json::json!({"b": true, "a": 1});
        request.verify_replay(&stored).unwrap();
        for change in 0..5 {
            let mut different = stored.clone();
            match change {
                0 => different.channel_id += 1,
                1 => different.sender_id += 1,
                2 => different.content.push('!'),
                3 => different.message_type = ContentMessageType::System,
                _ => different.metadata = serde_json::json!({}),
            }
            assert!(matches!(request.verify_replay(&different), Err(super::ServerError::Duplicate(_))));
        }
    }

    fn links_of(metadata: serde_json::Value) -> Vec<privchat_protocol::MessageLink> {
        let req = ServerSendMessageRequest {
            channel_id: 1,
            sender_id: 2,
            content: "「修复按钮」卡住了".to_string(),
            message_type: ContentMessageType::Text,
            metadata,
            channel_type: 1,
            recipient_user_ids: vec![3],
            dedup_key: None,
            attachment_refs_override: None,
        };
        let (commit, _) = MessageService::prepare_server_message(&req).unwrap();
        match commit.event {
            CanonicalTimelineEvent::NewMessage(event) => event.payload.links,
            other => panic!("unexpected event {other:?}"),
        }
    }

    /// A message the server sends carries its page links to every recipient's push.
    #[test]
    fn server_sent_text_messages_keep_their_page_links() {
        let links = links_of(serde_json::json!({"links": [
            {"text": "修复按钮", "route": "workspace.task", "params": {"work_item_id": "12"}},
            {"text": "", "route": "bad"}
        ]}));
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].route, "workspace.task");
        assert_eq!(links[0].params["work_item_id"], "12");
        assert!(links_of(serde_json::json!({})).is_empty());
    }
}
