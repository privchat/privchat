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

// Logic owns durable commits and authorized difference reads.
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;
use tracing::{debug, warn};

use super::ClientMsgRegistryDao;
use crate::error::Result;
use crate::model::message::Message;
use crate::repository::{
    AtomicMessageCommitRequest, AtomicTimelineEventRequest, ClientRegistryClaim,
    PgMessageRepository,
};
use crate::service::{ChannelService, CommittedTimelineDeliveryService, UnreadCountService};

// 重新导出协议类型
use privchat_protocol::rpc::sync::{
    ClientSubmitRequest, ClientSubmitResponse, SenderInfo, ServerCommit, ServerDecision,
};
use privchat_protocol::{CanonicalTimelineEvent, ContentMessageType, MessageMetadata};

const UNREAD_BATCH_QUEUE_CAPACITY: usize = 4_096;
const UNREAD_BATCH_INTERVAL: Duration = Duration::from_millis(100);

struct UnreadResolveRequest {
    channel_id: u64,
    sender_id: u64,
    count: u64,
}

struct UnreadIncrement {
    channel_id: u64,
    user_ids: Vec<u64>,
    count: u64,
}

#[derive(Clone)]
struct UnreadIncrementBatcher {
    tx: mpsc::Sender<UnreadResolveRequest>,
}

impl UnreadIncrementBatcher {
    fn new(
        channel_service: Arc<ChannelService>,
        unread_count_service: Arc<UnreadCountService>,
    ) -> Self {
        let (tx, mut rx) = mpsc::channel::<UnreadResolveRequest>(UNREAD_BATCH_QUEUE_CAPACITY);
        tokio::spawn(async move {
            let mut pending: HashMap<u64, HashMap<u64, u64>> = HashMap::new();
            let mut ticker = tokio::time::interval(UNREAD_BATCH_INTERVAL);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    item = rx.recv() => match item {
                        Some(item) => match channel_service.get_channel_members(&item.channel_id).await {
                            Ok(members) => {
                                let user_ids = members
                                    .into_iter()
                                    .map(|member| member.user_id)
                                    .filter(|user_id| *user_id != item.sender_id)
                                    .collect();
                                merge_unread_increment(
                                    &mut pending,
                                    UnreadIncrement {
                                        channel_id: item.channel_id,
                                        user_ids,
                                        count: item.count,
                                    },
                                );
                            }
                            Err(error) => warn!(
                                channel_id = item.channel_id,
                                %error,
                                "post-commit unread membership resolution failed"
                            ),
                        },
                        None => break,
                    },
                    _ = ticker.tick(), if !pending.is_empty() => {
                        let batch = std::mem::take(&mut pending);
                        for (channel_id, user_counts) in batch {
                            let mut by_count: HashMap<u64, Vec<u64>> = HashMap::new();
                            for (user_id, count) in user_counts {
                                by_count.entry(count).or_default().push(user_id);
                            }
                            for (count, user_ids) in by_count {
                                if let Err(error) = unread_count_service
                                    .increment_for_channel_members(channel_id, &user_ids, count)
                                    .await
                                {
                                    warn!(channel_id, %error, "batched unread cache update failed");
                                }
                            }
                        }
                    }
                }
            }
        });
        Self { tx }
    }

    async fn enqueue(&self, channel_id: u64, sender_id: u64, count: u64) {
        if let Err(error) = self
            .tx
            .try_send(UnreadResolveRequest {
                channel_id,
                sender_id,
                count,
            })
        {
            warn!(channel_id, %error, "post-commit unread queue unavailable");
        }
    }
}

fn merge_unread_increment(pending: &mut HashMap<u64, HashMap<u64, u64>>, item: UnreadIncrement) {
    let channel = pending.entry(item.channel_id).or_default();
    for user_id in item.user_ids {
        channel
            .entry(user_id)
            .and_modify(|count| *count = count.saturating_add(item.count))
            .or_insert(item.count);
    }
}

/// Local bookkeeping only. A receipt can be Accepted even on a replay.
/// Only the caller that inserted the message may advance the cached head
/// or dispatch an external Direct notification.
pub(crate) struct SubmitOutcome {
    pub response: ClientSubmitResponse,
    pub inserted_kind: Option<ContentMessageType>,
}

impl SubmitOutcome {
    fn committed(message: &Message, local_message_id: u64, client_pts: u64, inserted: bool) -> Self {
        let pts = message.pts.unwrap_or_default().max(0) as u64;
        let (current_pts, has_gap) = submit_watermark(pts, inserted, client_pts);
        Self {
            response: ClientSubmitResponse {
                decision: ServerDecision::Accepted,
                pts: Some(pts),
                server_msg_id: Some(message.message_id),
                server_timestamp: message.created_at.timestamp_millis(),
                local_message_id,
                has_gap,
                current_pts,
            },
            inserted_kind: inserted.then_some(message.message_type),
        }
    }

    fn replay(response: ClientSubmitResponse) -> Self {
        Self { response, inserted_kind: None }
    }
}

/// 同步服务（完整版本）⭐
pub struct SyncService {
    /// 客户端消息号注册表 DAO
    registry_dao: Arc<ClientMsgRegistryDao>,

    /// 频道服务（获取成员列表）
    channel_service: Arc<ChannelService>,

    unread_increment_batcher: UnreadIncrementBatcher,

    /// Canonical message/commit/outbox transaction boundary.
    message_repository: Arc<PgMessageRepository>,
    delivery_service: Arc<CommittedTimelineDeliveryService>,
}

impl SyncService {
    /// 创建同步服务
    pub fn new(
        registry_dao: Arc<ClientMsgRegistryDao>,
        channel_service: Arc<ChannelService>,
        unread_count_service: Arc<UnreadCountService>,
        message_repository: Arc<PgMessageRepository>,
        delivery_service: Arc<CommittedTimelineDeliveryService>,
    ) -> Self {
        let unread_increment_batcher =
            UnreadIncrementBatcher::new(channel_service.clone(), unread_count_service.clone());
        Self {
            registry_dao,
            channel_service,
            unread_increment_batcher,
            message_repository,
            delivery_service,
        }
    }

    /// Cache only. Logic owns the durable badge and its frozen recipients.
    pub async fn enqueue_unread_increment(&self, channel_id: u64, sender_id: u64, count: u64) {
        self.unread_increment_batcher
            .enqueue(channel_id, sender_id, count)
            .await;
    }

    pub async fn append_server_event_commit(
        &self,
        channel_id: u64,
        channel_type: u8,
        event: CanonicalTimelineEvent,
        sender_id: u64,
    ) -> Result<ServerCommit> {
        let commit = self
            .message_repository
            .append_timeline_event_atomic(AtomicTimelineEventRequest {
                server_msg_id: self.generate_msg_id().await,
                channel_id,
                channel_type,
                event,
                sender_id,
                sender_username: self
                    .get_sender_info(sender_id)
                    .await
                    .ok()
                    .map(|v| v.username),
                server_timestamp: chrono::Utc::now().timestamp_millis(),
            })
            .await
            .map_err(|e| match e {
                crate::error::DatabaseError::Validation(message) => {
                    crate::error::ServerError::Validation(message)
                }
                other => crate::error::ServerError::Database(other.to_string()),
            })?;
        if let Some(event_id) = commit.event_id {
            self.delivery_service.schedule_event(event_id);
        }
        Ok(commit)
    }

    fn normalize_submit_content_type(command_type: &str) -> ContentMessageType {
        match command_type.trim().to_ascii_lowercase().as_str() {
            "audio" => ContentMessageType::File,
            "contactcard" | "card" => ContentMessageType::ContactCard,
            "url" => ContentMessageType::Link,
            value => ContentMessageType::from_str(value).unwrap_or(ContentMessageType::Text),
        }
    }

    fn attachment_refs(
        metadata: Option<&MessageMetadata>,
    ) -> Vec<privchat_protocol::MediaRef> {
        privchat_logic::legacy_media_refs::typed_media_refs(metadata)
    }

    fn message_from_submit(
        req: &ClientSubmitRequest,
        sender_id: u64,
        server_message_id: u64,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(Message, Vec<privchat_protocol::MediaRef>, CanonicalTimelineEvent)> {
        let content_type = Self::normalize_submit_content_type(&req.command_type);
        let event = CanonicalTimelineEvent::from_legacy(
            content_type.as_str(),
            &req.payload,
            server_message_id,
            sender_id,
            now.timestamp_millis(),
        )
        .map_err(|error| {
            crate::error::ServerError::Validation(format!(
                "invalid sync/submit message payload: {error}"
            ))
        })?
        .ok_or_else(|| {
            crate::error::ServerError::Validation(
                "sync/submit supports only canonical new-message commands".to_string(),
            )
        })?;
        let CanonicalTimelineEvent::NewMessage(event) = event else {
            return Err(crate::error::ServerError::Validation(
                "sync/submit mutation commands require their dedicated RPC".to_string(),
            ));
        };

        let attachment_refs = Self::attachment_refs(event.payload.metadata.as_ref());
        let metadata = event
            .payload
            .metadata
            .as_ref()
            .map(MessageMetadata::to_inner_json_value)
            .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));
        let message = Message {
            message_id: server_message_id,
            channel_id: req.channel_id,
            sender_id,
            pts: None,
            local_message_id: Some(req.local_message_id),
            content: event.payload.content.clone(),
            message_type: event.message_type,
            metadata,
            reply_to_message_id: event.payload.reply_to_message_id,
            created_at: now,
            updated_at: now,
            deleted: false,
            deleted_at: None,
            revoked: false,
            revoked_at: None,
            revoked_by: None,
            read_detail_expires_at: None,
        };
        Ok((
            message,
            attachment_refs,
            CanonicalTimelineEvent::NewMessage(event),
        ))
    }

    // ============================================================
    // RPC 处理方法
    // ============================================================

    /// sync/submit 共用消息提交事务。仅首次插入调度投递，重试返回原回执。
    pub async fn handle_client_submit(
        &self,
        req: ClientSubmitRequest,
        sender_id: u64,  // 从 JWT token 中提取
        device_id: &str, // 从认证会话提取（CODEX-8：幂等命名空间的 device 维度，服务端权威）
    ) -> Result<ClientSubmitResponse> {
        Ok(self.submit_with_session(req, sender_id, device_id, None).await?.response)
    }

    pub(crate) async fn projected_receipt(
        &self,
        req: &ClientSubmitRequest,
        sender_id: u64,
        device_id: &str,
        version: Option<i64>,
    ) -> Result<Option<ClientSubmitResponse>> {
        // 1. 幂等性快路径检查（CODEX-8：(sender, device, local_message_id) 三元组）。
        //    local_message_id=0 = 协议约定「无幂等键」，不参与 dedup（否则同 sender+device 的所有 0
        //    值请求共享一行 → 第一条后全部被误判重、静默丢消息）。最终判重由消息事务完成。
        if req.local_message_id == 0 {
            return Ok(None);
        }
        if !crate::regional::enabled() {
            let Some((channel, kind, receipt)) = self.registry_dao
                .lookup_claim(sender_id, device_id, req.local_message_id, self.message_repository.commit_view.get()).await? else {
                return Ok(None);
            };
            if let Some(version) = version {
                crate::regional::DeviceFence { device: device_id, version }
                    .check_receipt(&self.message_repository, sender_id).await?;
            }
            if channel as u64 != req.channel_id || kind != i16::from(req.channel_type) {
                return Err(crate::error::ServerError::Validation(
                    "client claim belongs to another timeline".into(),
                ));
            }
            return Ok(Some(receipt));
        }

        let read = || self.message_repository.projected_claim(sender_id, device_id, req.local_message_id);
        let Some(row) = read().await? else {
            crate::regional::submit_view::note_absent(
                req.channel_id, sender_id, device_id, req.local_message_id,
            );
            return Ok(None);
        };
        // Hits must survive a fresh barrier and device check. Do not grant
        // a new write if the claim disappears or changes while acquiring ORDER.
        let _order = crate::regional::order().await.map_err(crate::regional::failure)?;
        let version = version.ok_or_else(|| crate::error::ServerError::Unauthorized(
            "Authenticated session required".into()))?;
        crate::regional::DeviceFence { device: device_id, version }
            .check_receipt(&self.message_repository, sender_id).await?;
        if row.channel as u64 != req.channel_id || row.kind != req.channel_type {
            return Err(crate::error::ServerError::Validation(
                "client claim belongs to another timeline".into(),
            ));
        }
        if read().await? != Some(row) {
            return Err(crate::error::ServerError::Validation("client claim conflict".into()));
        }
        Ok(Some(Self::replay_response(row, req.local_message_id)))
    }

    pub(super) fn replay_response(
        row: privchat_internal::timeline::ProjectedReceipt,
        local_message_id: u64,
    ) -> ClientSubmitResponse {
        use privchat_internal::timeline::ReceiptDecision;
        let decision = match row.decision {
            ReceiptDecision::Accepted => ServerDecision::Accepted,
            ReceiptDecision::Transformed => ServerDecision::Transformed {
                reason: "Server transformed the message".into(),
            },
            ReceiptDecision::Rejected => ServerDecision::Rejected {
                reason: "Message was rejected".into(),
            },
        };
        ClientSubmitResponse {
            decision,
            pts: Some(row.pts as u64),
            server_msg_id: Some(row.message as u64),
            server_timestamp: row.timestamp,
            local_message_id,
            has_gap: false,
            current_pts: row.pts as u64,
        }
    }

    pub(crate) async fn submit_with_session(
        &self,
        req: ClientSubmitRequest,
        sender_id: u64,
        device_id: &str,
        version: Option<i64>,
    ) -> Result<SubmitOutcome> {
        if crate::regional::enabled() && version.is_none() {
            return Err(crate::error::ServerError::Unauthorized("Authenticated session required".into()));
        }
        debug!(
            "收到客户端提交: local_message_id={}, channel_id={}, channel_type={}",
            req.local_message_id, req.channel_id, req.channel_type
        );

        // Regional ingress has already checked receipts before send policy.
        // The atomic commit still checks the claim under the channel lock.
        if !crate::regional::enabled() {
            if let Some(receipt) = self.projected_receipt(&req, sender_id, device_id, version).await? {
                return Ok(SubmitOutcome::replay(receipt));
            }
        }

        // 6. 生成 server_msg_id（使用 snowflake）并构造权威消息投影。
        let server_msg_id = self.generate_msg_id().await;
        let now = chrono::Utc::now();
        let (message, attachment_refs, canonical_event) =
            Self::message_from_submit(&req, sender_id, server_msg_id, now)?;
        let tx_result = self
            .message_repository
            .commit_with_device(AtomicMessageCommitRequest {
                message,
                dedup_key: None,
                client_registry_claim: Some(ClientRegistryClaim {
                    device_id: device_id.to_string(),
                    decision: "accepted".to_string(),
                }),
                attachment_refs,
                channel_type: i16::from(req.channel_type),
                event: canonical_event,
                sender_username: None,
            }, version.map(|version| crate::regional::DeviceFence { device: device_id, version }))
            .await?;

        use crate::repository::message_repo::DeviceCommit;
        let tx_result = match tx_result {
            DeviceCommit::Full(result) => result,
            DeviceCommit::Replay(row) => {
                return Ok(SubmitOutcome::replay(Self::replay_response(row, req.local_message_id)));
            }
        };
        let message = tx_result.message;
        let outcome = SubmitOutcome::committed(
            &message, req.local_message_id, req.last_pts, tx_result.inserted,
        );
        let new_pts = outcome.response.pts.unwrap_or_default();
        let has_gap = outcome.response.has_gap;
        if has_gap {
            let server_pts = outcome.response.current_pts;
            warn!("检测到 pts 间隙: channel_id={}, client_pts={}, server_pts={}, gap={}",
                  req.channel_id, req.last_pts, server_pts, server_pts - req.last_pts);
        }
        if !tx_result.inserted {
            return Ok(outcome);
        }

        self.channel_service.cache_committed_head(message.channel_id, tx_result.head).await;
        // Publish diagnostics before immediate fanout without waiting for readers.
        crate::infra::delivery_trace::global_trace_store().try_commit(
            message.message_id, req.channel_id, sender_id, new_pts,
        );
        if let Some(event_id) = tx_result.event_id {
            self.delivery_service.schedule_event(event_id);
        }

        if !message.is_system_message() {
            self.enqueue_unread_increment(req.channel_id, sender_id, 1).await;
        }

        // (registry 已在步骤 8 的原子事务内 claim —— 不再单独 register，杜绝「commit 后 register 前
        //  崩溃 → 重试产生重复消息」的窗口。)

        debug!(
            "✅ 命令已提交: local_message_id={}, pts={}, server_msg_id={}, has_gap={}",
            req.local_message_id, new_pts, message.message_id, has_gap
        );

        Ok(outcome)
    }

    /// 生成消息 ID（使用 snowflake）
    async fn generate_msg_id(&self) -> u64 {
        use crate::infra::snowflake::next_message_id;
        next_message_id()
    }

    /// 获取发送者信息
    async fn get_sender_info(&self, sender_id: u64) -> Result<SenderInfo> {
        // 简化实现：返回基本信息
        // TODO: 后续可以从 user_repository 查询完整用户信息
        Ok(SenderInfo {
            user_id: sender_id,
            username: format!("user_{}", sender_id),
            nickname: None,
            avatar_url: None,
        })
    }
}

fn submit_watermark(assigned: u64, inserted: bool, client_pts: u64) -> (u64, bool) {
    if !inserted {
        // A duplicate racing the registry lookup uses the original receipt.
        return (assigned, false);
    }
    // Both Logic and Raft allocate one PTS per insert. A pre-write cache
    // lookup can miss a concurrent commit between admission and allocation.
    let head = assigned.saturating_sub(1);
    (head, client_pts < head.saturating_sub(1))
}

#[cfg(test)]
mod tests {

    use super::{merge_unread_increment, UnreadIncrement};
    use std::collections::HashMap;

    #[test]
    fn submit_gap_uses_the_head_before_allocation_and_preserves_retries() {
        use super::submit_watermark;
        assert_eq!(submit_watermark(1, true, 0), (0, false));
        assert_eq!(submit_watermark(42, true, 40), (41, false));
        assert_eq!(submit_watermark(42, true, 39), (41, true));
        assert_eq!(submit_watermark(42, false, 0), (42, false));
        // Two writers started from the same client cursor.
        assert_eq!(submit_watermark(41, true, 39), (40, false));
        assert_eq!(submit_watermark(42, false, 44), (42, false));
        assert_eq!(submit_watermark(u64::MAX, true, u64::MAX), (u64::MAX - 1, false));
    }

    #[test]
    fn unread_batch_merges_by_channel_and_user_without_losing_counts() {
        let mut pending = HashMap::new();
        merge_unread_increment(
            &mut pending,
            UnreadIncrement {
                channel_id: 7,
                user_ids: vec![10, 11],
                count: 1,
            },
        );
        merge_unread_increment(
            &mut pending,
            UnreadIncrement {
                channel_id: 7,
                user_ids: vec![10, 12],
                count: 2,
            },
        );
        merge_unread_increment(
            &mut pending,
            UnreadIncrement {
                channel_id: 8,
                user_ids: vec![10],
                count: 4,
            },
        );

        assert_eq!(pending[&7][&10], 3);
        assert_eq!(pending[&7][&11], 1);
        assert_eq!(pending[&7][&12], 2);
        assert_eq!(pending[&8][&10], 4);
    }

    #[test]
    fn accepted_replays_keep_the_receipt_without_repeating_submit_effects() {
        use super::*;
        let request = ClientSubmitRequest {
            local_message_id: 123, channel_id: 7, channel_type: 1, last_pts: 8,
            command_type: "text".into(), payload: serde_json::json!({"content":"hello"}),
            client_timestamp: 10, device_id: None,
        };
        let (mut message, _, _) =
            SyncService::message_from_submit(&request, 2, 45, chrono::Utc::now()).unwrap();
        message.pts = Some(9);
        let fresh = SubmitOutcome::committed(&message, 123, 8, true);
        assert_eq!(fresh.inserted_kind, Some(ContentMessageType::Text));
        assert_eq!(fresh.response.current_pts, 8);
        assert!(!fresh.response.has_gap);
        let lagging = SubmitOutcome::committed(&message, 123, 6, true);
        assert_eq!(lagging.response.current_pts, 8);
        assert!(lagging.response.has_gap);
        let duplicate = SubmitOutcome::committed(&message, 123, 6, false);
        assert_eq!(duplicate.response.current_pts, 9);
        assert!(!duplicate.response.has_gap);
        let replay = SubmitOutcome::replay(fresh.response);
        for result in [duplicate, replay] {
            assert!(result.inserted_kind.is_none());
            assert!(matches!(result.response.decision, ServerDecision::Accepted));
            assert_eq!(result.response.server_msg_id, Some(45));
            assert_eq!(result.response.pts, Some(9));
            assert_eq!(result.response.server_timestamp, message.created_at.timestamp_millis());
            assert_eq!(result.response.local_message_id, 123);
        }
    }

}
