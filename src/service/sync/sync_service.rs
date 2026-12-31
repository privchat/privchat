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

/// Phase 8: pts-Based 同步服务（完整实现版本）
///
/// 职责：
/// - 处理客户端提交命令（sync/submit）
/// - 提供差异拉取（sync/get_difference）
/// - 管理 pts 分配和间隙检测
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;
use tracing::{debug, warn};

use super::{ChannelPtsDao, ClientMsgRegistryDao, CommitLogDao, SyncCache};
use crate::error::Result;
use crate::model::message::Message;
use crate::model::pts::PtsGenerator;
use crate::repository::{
    AtomicMessageCommitRequest, AtomicTimelineEventRequest, ClientRegistryClaim,
    PgMessageRepository,
};
use crate::service::{ChannelService, CommittedTimelineDeliveryService, UnreadCountService};

// 重新导出协议类型
use privchat_protocol::rpc::sync::{
    BatchGetChannelPtsRequest, BatchGetChannelPtsResponse, ChannelPtsInfo, ClientSubmitRequest,
    ClientSubmitResponse, GetChannelPtsRequest, GetChannelPtsResponse, GetDifferenceRequest,
    GetDifferenceResponse, SenderInfo, ServerCommit, ServerDecision,
};
use privchat_protocol::{CanonicalTimelineEvent, ContentMessageType, MessageMetadata};

const UNREAD_BATCH_QUEUE_CAPACITY: usize = 4_096;
const UNREAD_BATCH_INTERVAL: Duration = Duration::from_millis(100);
const POST_COMMIT_CACHE_QUEUE_CAPACITY: usize = 4_096;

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
                                match channel_service
                                    .increment_user_channel_unread(channel_id, &user_ids, count.min(i32::MAX as u64) as i32)
                                    .await
                                {
                                    Ok(()) => {
                                        if let Err(error) = unread_count_service
                                            .increment_for_channel_members(channel_id, &user_ids, count)
                                            .await
                                        {
                                            // Redis/L1 unread state is a rebuildable acceleration layer;
                                            // the DB projection above remains authoritative.
                                            warn!(channel_id, %error, "batched unread cache update failed");
                                        }
                                    }
                                    Err(error) => {
                                        warn!(channel_id, %error, "batched unread DB update failed; retaining batch for retry");
                                        merge_unread_increment(
                                            &mut pending,
                                            UnreadIncrement { channel_id, user_ids, count },
                                        );
                                    }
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
            .send(UnreadResolveRequest {
                channel_id,
                sender_id,
                count,
            })
            .await
        {
            warn!(channel_id, %error, "post-commit unread queue unavailable");
        }
    }
}

#[derive(Clone)]
struct PostCommitCacheWriter {
    tx: mpsc::Sender<ServerCommit>,
}

impl PostCommitCacheWriter {
    fn new(cache: Arc<SyncCache>) -> Self {
        let (tx, mut rx) = mpsc::channel::<ServerCommit>(POST_COMMIT_CACHE_QUEUE_CAPACITY);
        tokio::spawn(async move {
            while let Some(commit) = rx.recv().await {
                if let Err(error) = cache.cache_pts(commit.channel_id, commit.pts).await {
                    warn!(
                        channel_id = commit.channel_id,
                        %error,
                        "post-commit pts cache update failed"
                    );
                }
                if let Err(error) = cache.cache_commit(&commit).await {
                    warn!(
                        event_id = commit.event_id,
                        %error,
                        "post-commit timeline cache update failed"
                    );
                }
            }
        });
        Self { tx }
    }

    fn enqueue(&self, commit: ServerCommit) {
        if let Err(error) = self.tx.try_send(commit) {
            warn!(%error, "post-commit cache queue unavailable");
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
    fn committed(message: &Message, local_message_id: u64, has_gap: bool, server_pts: u64, inserted: bool) -> Self {
        let pts = message.pts.unwrap_or_default().max(0) as u64;
        Self {
            response: ClientSubmitResponse {
                decision: ServerDecision::Accepted,
                pts: Some(pts),
                server_msg_id: Some(message.message_id),
                server_timestamp: message.created_at.timestamp_millis(),
                local_message_id,
                has_gap,
                current_pts: if inserted { server_pts } else { server_pts.max(pts) },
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
    /// pts 生成器（内存中维护）
    pts_generator: Arc<PtsGenerator>,

    /// Commit Log DAO
    commit_dao: Arc<CommitLogDao>,

    /// Channel pts DAO
    pts_dao: Arc<ChannelPtsDao>,

    /// 客户端消息号注册表 DAO
    registry_dao: Arc<ClientMsgRegistryDao>,

    /// Redis 缓存
    cache: Arc<SyncCache>,

    /// 频道服务（获取成员列表）
    channel_service: Arc<ChannelService>,

    unread_increment_batcher: UnreadIncrementBatcher,
    post_commit_cache_writer: PostCommitCacheWriter,

    /// Canonical message/commit/outbox transaction boundary.
    message_repository: Arc<PgMessageRepository>,
    delivery_service: Arc<CommittedTimelineDeliveryService>,
}

impl SyncService {
    /// 创建同步服务
    pub fn new(
        pts_generator: Arc<PtsGenerator>,
        commit_dao: Arc<CommitLogDao>,
        pts_dao: Arc<ChannelPtsDao>,
        registry_dao: Arc<ClientMsgRegistryDao>,
        cache: Arc<SyncCache>,
        channel_service: Arc<ChannelService>,
        unread_count_service: Arc<UnreadCountService>,
        message_repository: Arc<PgMessageRepository>,
        delivery_service: Arc<CommittedTimelineDeliveryService>,
    ) -> Self {
        let unread_increment_batcher =
            UnreadIncrementBatcher::new(channel_service.clone(), unread_count_service.clone());
        let post_commit_cache_writer = PostCommitCacheWriter::new(cache.clone());
        Self {
            pts_generator,
            commit_dao,
            pts_dao,
            registry_dao,
            cache,
            channel_service,
            unread_increment_batcher,
            post_commit_cache_writer,
            message_repository,
            delivery_service,
        }
    }

    /// Queue the shared unread projection pipeline after an authoritative
    /// message commit. Every message ingress must use this path so the DB
    /// baseline and the Redis acceleration layer cannot diverge.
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
        if let Err(error) = self.cache_committed_commit(&commit).await {
            tracing::warn!(channel_id, %error, "failed to refresh committed timeline cache");
        }
        if let Some(event_id) = commit.event_id {
            let delivery = self.delivery_service.clone();
            tokio::spawn(async move {
                if let Err(error) = delivery.dispatch_event(event_id).await {
                    tracing::warn!(event_id, %error, "immediate timeline dispatch failed; worker will retry");
                }
            });
        }
        Ok(commit)
    }

    /// 为既有业务消息分配下一个可用 pts（以数据库为准）
    ///
    /// 用于发送链路先写业务消息、后写同步 commit 的场景，
    /// 避免进程重启后仅依赖内存计数器导致 pts 回退。
    pub async fn allocate_next_pts(&self, channel_id: u64) -> Result<u64> {
        let pts = self.pts_dao.allocate_pts(channel_id).await?;
        self.pts_generator.set_pts(channel_id, pts).await;
        self.cache.cache_pts(channel_id, pts).await?;
        Ok(pts)
    }

    /// DB 事务已经提交 commit 后，仅刷新本进程内存 pts 与 Redis sync cache。
    ///
    /// 普通发送链路会在同一个 DB transaction 内完成消息写入、pts 分配和 commit log 写入；
    /// 这里不能再次写 commit，否则会重复写入 timeline event。
    pub async fn cache_committed_commit(&self, commit: &ServerCommit) -> Result<()> {
        self.pts_generator
            .set_pts(commit.channel_id, commit.pts)
            .await;
        self.cache.cache_pts(commit.channel_id, commit.pts).await?;
        self.cache.cache_commit(commit).await?;
        Ok(())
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
        crate::service::legacy_media_refs::typed_media_refs(metadata)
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

    /// 处理客户端提交命令 ⭐
    ///
    /// RPC: sync/submit
    ///
    /// 流程：
    /// 1. 幂等性检查（local_message_id 去重）
    /// 2. 权限验证
    /// 3. 获取服务器当前 pts
    /// 4. 检测间隙
    /// 5. 分配新的 pts（数据库原子操作）
    /// 6. 生成 server_msg_id
    /// 7. 构造 ServerCommit
    /// 8. 保存到数据库（Commit Log）
    /// 9. 缓存到 Redis
    /// 10. 投递已提交 timeline event（在线连接或离线队列）
    /// 11. 返回同步响应
    /// 12. 返回响应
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
        //    值请求共享一行 → 第一条后全部被误判重、静默丢消息）。真正的 exactly-once 由下方
        //    commit_dao.allocate_commit_and_claim 的**事务内 claim** 保证（并发/崩溃兜底）。
        if req.local_message_id == 0 {
            return Ok(None);
        }
        if !crate::regional::enabled() {
            let Some((channel, kind, receipt)) = self.registry_dao
                .lookup_claim(sender_id, device_id, req.local_message_id).await? else {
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

    fn replay_response(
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

        // Raft allocates exactly one PTS under the channel guard. Its
        // predecessor is authoritative even if another writer committed
        // between authentication and proposal. Never cache a pre-write head.
        let previous = if crate::regional::enabled() {
            None
        } else if let Some(cached) = self.cache.get_pts_from_cache(req.channel_id).await? {
            Some(cached)
        } else {
            let pts = self.pts_dao.get_current_pts(req.channel_id).await?;
            self.cache.cache_pts(req.channel_id, pts).await?;
            Some(pts)
        };

        // 6. 生成 server_msg_id（使用 snowflake）并构造权威消息投影。
        let server_msg_id = self.generate_msg_id().await;
        let now = chrono::Utc::now();
        let (message, attachment_refs, canonical_event) =
            Self::message_from_submit(&req, sender_id, server_msg_id, now)?;
        let (_, commit_content) = canonical_event
            .to_legacy_commit(req.channel_id, req.channel_type)
            .map_err(|error| {
                crate::error::ServerError::Protocol(format!(
                    "sync/submit legacy projection failed: {error}"
                ))
            })?;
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
        let new_pts = message.pts.unwrap_or(0).max(0) as u64;
        let (server_pts, has_gap) =
            submit_watermark(previous, new_pts, tx_result.inserted, req.last_pts);
        if has_gap {
            warn!("检测到 pts 间隙: channel_id={}, client_pts={}, server_pts={}, gap={}",
                  req.channel_id, req.last_pts, server_pts, server_pts - req.last_pts);
        }
        let outcome = SubmitOutcome::committed(
            &message, req.local_message_id, has_gap, server_pts, tx_result.inserted,
        );
        if !tx_result.inserted {
            return Ok(outcome);
        }

        self.channel_service.cache_committed_head(message.channel_id, tx_result.head).await;
        let commit = ServerCommit {
            event_id: tx_result.event_id,
            pts: new_pts,
            server_msg_id: message.message_id,
            local_message_id: message.local_message_id,
            channel_id: message.channel_id,
            channel_type: req.channel_type,
            message_type: message.message_type.as_str().to_string(),
            content: commit_content,
            server_timestamp: message.created_at.timestamp_millis(),
            sender_id,
            sender_info: self.get_sender_info(sender_id).await.ok(),
            event_schema_version: tx_result.event_schema_version,
            canonical_event: tx_result.canonical_event,
        };

        // 同步到内存 PtsGenerator（可选，提高性能）
        self.pts_generator.set_pts(req.channel_id, new_pts).await;

        // PostgreSQL commit_log + message projection + dispatch outbox are the
        // authority. Redis is a rebuildable acceleration layer and must not
        // delay or fail a request after the authoritative transaction commits.
        self.post_commit_cache_writer.enqueue(commit.clone());
        if let Some(event_id) = commit.event_id {
            let delivery = self.delivery_service.clone();
            tokio::spawn(async move {
                if let Err(error) = delivery.dispatch_event(event_id).await {
                    tracing::warn!(event_id, %error, "immediate sync/submit dispatch failed; worker will retry");
                }
            });
        }

        // Delivery tracing is diagnostic state, not part of submit durability.
        {
            use crate::infra::delivery_trace::{global_trace_store, stages};
            let store = global_trace_store();
            let message_id = message.message_id;
            let channel_id = req.channel_id;
            tokio::spawn(async move {
                store.begin_trace(message_id, channel_id, sender_id).await;
                store
                    .record(message_id, stages::COMMITTED, format!("pts={}", new_pts))
                    .await;
            });
        }

        // Unread is a derived projection. Resolve membership and enqueue its
        // durable-DB-first batch after returning the authoritative commit.
        self.enqueue_unread_increment(req.channel_id, sender_id, 1)
            .await;

        // (registry 已在步骤 8 的原子事务内 claim —— 不再单独 register，杜绝「commit 后 register 前
        //  崩溃 → 重试产生重复消息」的窗口。)

        debug!(
            "✅ 命令已提交: local_message_id={}, pts={}, server_msg_id={}, has_gap={}",
            req.local_message_id, new_pts, message.message_id, has_gap
        );

        Ok(outcome)
    }

    /// RPC: sync/get_difference
    pub async fn handle_get_difference(
        &self,
        req: GetDifferenceRequest,
    ) -> Result<GetDifferenceResponse> {
        load_difference_page(&self.pts_dao, &self.commit_dao, &self.cache, &req).await
    }

    pub(crate) async fn handle_difference_with_tail(
        &self,
        req: GetDifferenceRequest,
        tail: Option<crate::regional::DifferenceTail>,
    ) -> Result<GetDifferenceResponse> {
        let Some(tail) = tail else {
            return self.handle_get_difference(req).await;
        };
        use crate::error::ServerError;
        let target = tail.target;
        let limit = req.limit.unwrap_or(100).clamp(1, 100);
        let mut commits = self
            .commit_dao
            .query_page(
                req.channel_id,
                req.last_pts,
                limit + 1,
                Some((target, tail.commits)),
            )
            .await?;
        let end = continuous_page_end(&req, &commits);
        if end.is_none() || req.last_pts > target || (commits.is_empty() && req.last_pts < target) {
            tracing::error!(
                channel_id = req.channel_id,
                "conflicting or incomplete journal difference"
            );
            return Err(ServerError::ServiceUnavailable(
                "inconsistent timeline".into(),
            ));
        }
        commits.truncate(limit as usize);
        let end = commits.last().map_or(req.last_pts, |c| c.pts);
        Ok(GetDifferenceResponse {
            commits,
            current_pts: target.max(end),
            has_more: end < target,
        })
    }

    /// 处理获取频道 pts 请求 ⭐
    ///
    /// RPC: sync/get_channel_pts
    pub async fn handle_get_channel_pts(
        &self,
        req: GetChannelPtsRequest,
    ) -> Result<GetChannelPtsResponse> {
        let current_pts = self.pts_dao.get_current_pts(req.channel_id).await?;

        debug!(
            "获取频道 pts: channel_id={}, channel_type={}, pts={}",
            req.channel_id, req.channel_type, current_pts
        );

        Ok(GetChannelPtsResponse { current_pts })
    }

    /// 处理批量获取频道 pts 请求 ⭐
    ///
    /// RPC: sync/batch_get_channel_pts
    pub async fn handle_batch_get_channel_pts(
        &self,
        req: BatchGetChannelPtsRequest,
    ) -> Result<BatchGetChannelPtsResponse> {
        let mut channel_pts_list = Vec::new();
        let mut channel_type_map = std::collections::HashMap::new();

        // 批量查询（优化：可以使用一次数据库查询）
        let channels: Vec<u64> = req
            .channels
            .iter()
            .map(|c| {
                channel_type_map.insert(c.channel_id, c.channel_type);
                c.channel_id
            })
            .collect();

        let pts_results = self.pts_dao.batch_get_current_pts(channels).await?;

        for (channel_id, current_pts) in pts_results {
            channel_pts_list.push(ChannelPtsInfo {
                channel_id,
                channel_type: channel_type_map.get(&channel_id).copied().unwrap_or(0),
                current_pts,
            });
        }

        debug!("批量获取 {} 个频道的 pts", channel_pts_list.len());

        Ok(BatchGetChannelPtsResponse {
            channel_pts_map: channel_pts_list,
        })
    }

    // ============================================================
    // 辅助方法
    // ============================================================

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

fn submit_watermark(
    previous: Option<u64>,
    assigned: u64,
    inserted: bool,
    client_pts: u64,
) -> (u64, bool) {
    let head = match previous {
        Some(standalone) => standalone,
        None if inserted => assigned.saturating_sub(1),
        // A duplicate racing the registry lookup uses the original receipt.
        None => return (assigned, false),
    };
    (head, client_pts < head.saturating_sub(1))
}

fn continuous_page_end(req: &GetDifferenceRequest, commits: &[ServerCommit]) -> Option<u64> {
    commits.iter().try_fold(req.last_pts, |previous, commit| {
        (previous.checked_add(1) == Some(commit.pts)
            && commit.channel_id == req.channel_id
            && commit.channel_type == req.channel_type)
            .then_some(commit.pts)
    })
}

async fn load_difference_page(
    pts_dao: &ChannelPtsDao,
    commit_dao: &CommitLogDao,
    cache: &SyncCache,
    req: &GetDifferenceRequest,
) -> Result<GetDifferenceResponse> {
    use crate::error::ServerError;

    let limit = req.limit.unwrap_or(100).max(1);
    let current_pts = pts_dao.get_current_pts(req.channel_id).await?;
    if req.last_pts > current_pts {
        return Err(ServerError::ChannelResyncRequired(format!(
            "client last_pts {} is ahead of server current_pts {} for channel {}",
            req.last_pts, current_pts, req.channel_id
        )));
    }

    let cached = if req.last_pts == current_pts {
        None
    } else {
        match cache.query_commits_from_cache(req.channel_id, req.last_pts, limit).await {
            Ok(page) => page,
            Err(error) => {
                warn!(channel_id = req.channel_id, %error, "difference cache unavailable; using PostgreSQL");
                None
            }
        }
    };
    let commits = match cached {
        Some(page)
            if !page.is_empty()
                && continuous_page_end(req, &page).is_some_and(|end| end <= current_pts) =>
        {
            page
        }
        _ if req.last_pts == current_pts => Vec::new(),
        _ => commit_dao.query_commits(req.channel_id, req.last_pts, limit).await?,
    };

    if current_pts > req.last_pts
        && commits.first().is_none_or(|first| Some(first.pts) != req.last_pts.checked_add(1))
    {
        if commit_dao.has_commit_at_or_before(req.channel_id, req.last_pts).await? {
            warn!(channel_id = req.channel_id, last_pts = req.last_pts, "gap inside retained timeline");
            return Err(ServerError::ServiceUnavailable("Gap inside retained timeline".into()));
        }
        return Err(ServerError::ChannelResyncRequired(format!(
            "message history window unavailable: channel={} last_pts={} current_pts={}",
            req.channel_id, req.last_pts, current_pts
        )));
    }
    let end = continuous_page_end(req, &commits).ok_or_else(|| {
        warn!(channel_id = req.channel_id, last_pts = req.last_pts, "invalid authoritative difference page");
        ServerError::ServiceUnavailable("Invalid authoritative difference page".into())
    })?;
    // PostgreSQL can commit between its watermark read and its page query.
    let current_pts = current_pts.max(end);
    Ok(GetDifferenceResponse {
        commits,
        current_pts,
        has_more: end < current_pts,
    })
}

#[cfg(test)]
mod tests {

    use super::{merge_unread_increment, UnreadIncrement};
    use std::collections::HashMap;

    #[test]
    fn submit_gap_uses_the_head_before_allocation_and_preserves_retries() {
        use super::submit_watermark;
        assert_eq!(submit_watermark(None, 1, true, 0), (0, false));
        assert_eq!(submit_watermark(None, 42, true, 40), (41, false));
        assert_eq!(submit_watermark(None, 42, true, 39), (41, true));
        assert_eq!(submit_watermark(None, 42, false, 0), (42, false));
        assert_eq!(submit_watermark(Some(40), 42, true, 39), (40, false));
        assert_eq!(submit_watermark(Some(44), 42, false, 40), (44, true));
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
        let fresh = SubmitOutcome::committed(&message, 123, false, 8, true);
        assert_eq!(fresh.inserted_kind, Some(ContentMessageType::Text));
        assert_eq!(fresh.response.current_pts, 8);
        let duplicate = SubmitOutcome::committed(&message, 123, false, 8, false);
        assert_eq!(duplicate.response.current_pts, 9);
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

    #[tokio::test]
    #[ignore = "requires isolated PostgreSQL and Redis"]
    async fn difference_recovers_a_missing_cached_revoke_from_postgres() {
        use super::*;
        use crate::infra::{redis::RedisClient, Database};

        let url = crate::require_test_database_url().expect("isolated PostgreSQL required");
        let db = Arc::new(Database::new(&url).await.unwrap());
        let redis_url = std::env::var("PRIVCHAT_TEST_REDIS_URL").expect("isolated Redis required");
        let redis = Arc::new(RedisClient::new(&crate::config::RedisConfig {
            url: redis_url,
            pool_size: 2,
            min_idle: 1,
            connection_timeout_secs: 3,
            command_timeout_ms: 3000,
            idle_timeout_secs: 30,
        }).await.unwrap());
        let cache = SyncCache::new(redis.clone());
        let dao = CommitLogDao::new(db.clone());
        let pts_dao = ChannelPtsDao::new(db.clone());
        let channel_id = 987_678_321u64;
        let sender = 987_678_322i64;
        let key = format!("commit_log:{channel_id}");
        redis.del(&key).await.unwrap();
        sqlx::query("DELETE FROM privchat_commit_log WHERE channel_id = $1")
            .bind(channel_id as i64).execute(db.pool()).await.unwrap();
        sqlx::query("INSERT INTO privchat_users (user_id, username, display_name, qr_key) VALUES ($1, 'gap-test', 'Gap Test', 'gap-test') ON CONFLICT (user_id) DO NOTHING")
            .bind(sender).execute(db.pool()).await.unwrap();
        sqlx::query("INSERT INTO privchat_channel_pts (channel_id, current_pts, created_at, updated_at) VALUES ($1, 103, 0, 0) ON CONFLICT (channel_id) DO UPDATE SET current_pts = 103")
            .bind(channel_id as i64).execute(db.pool()).await.unwrap();

        for pts in [101, 102, 103] {
            let commit = ServerCommit {
                event_id: None, pts, server_msg_id: pts, local_message_id: None,
                channel_id, channel_type: 1, sender_id: sender as u64, sender_info: None,
                message_type: if pts == 102 { "message.revoke" } else { "text" }.into(),
                content: if pts == 102 {
                    serde_json::json!({"message_id": 101, "revoked_by": sender, "revoke": true})
                } else {
                    serde_json::json!({"content": "message"})
                },
                server_timestamp: 1000, event_schema_version: None, canonical_event: None,
            };
            dao.save_commit(&commit).await.unwrap();
            if pts != 102 {
                cache.cache_commit(&commit).await.unwrap();
            }
        }
        cache.cache_pts(channel_id, 101).await.unwrap();
        let cached = cache.query_commits_from_cache(channel_id, 100, 200).await.unwrap().unwrap();
        assert_eq!(cached.iter().map(|c| c.pts).collect::<Vec<_>>(), [101, 103]);
        let req = GetDifferenceRequest { channel_id, channel_type: 1, last_pts: 100, limit: Some(200) };
        let page = load_difference_page(&pts_dao, &dao, &cache, &req).await.unwrap();
        assert_eq!(page.commits.iter().map(|c| c.pts).collect::<Vec<_>>(), [101, 102, 103]);
        assert!(matches!(page.commits[1].resolve_canonical_event().event, Some(CanonicalTimelineEvent::Revoke(_))));
        assert!(!page.has_more);
        // Redis may survive a PostgreSQL restore. It cannot move the server watermark.
        cache.cache_commit(&page.commits[1]).await.unwrap();
        let mut future = page.commits[2].clone();
        future.pts = 104;
        future.server_msg_id = 104;
        cache.cache_commit(&future).await.unwrap();
        let restored = load_difference_page(&pts_dao, &dao, &cache, &req).await.unwrap();
        assert_eq!(restored.current_pts, 103);
        assert_eq!(restored.commits.last().unwrap().pts, 103);
        redis.del(&key).await.unwrap();
        for commit in [&page.commits[0], &page.commits[2]] {
            cache.cache_commit(commit).await.unwrap();
        }

        sqlx::query("DELETE FROM privchat_commit_log WHERE channel_id = $1 AND pts = 102")
            .bind(channel_id as i64).execute(db.pool()).await.unwrap();
        assert!(matches!(
            load_difference_page(&pts_dao, &dao, &cache, &req).await,
            Err(crate::error::ServerError::ServiceUnavailable(_))
        ));
        let next_page = GetDifferenceRequest { last_pts: 101, ..req };
        assert!(matches!(
            load_difference_page(&pts_dao, &dao, &cache, &next_page).await,
            Err(crate::error::ServerError::ServiceUnavailable(_))
        ));
        redis.del(&key).await.unwrap();
        sqlx::query("DELETE FROM privchat_commit_log WHERE channel_id = $1")
            .bind(channel_id as i64).execute(db.pool()).await.unwrap();
        sqlx::query("DELETE FROM privchat_channel_pts WHERE channel_id = $1")
            .bind(channel_id as i64).execute(db.pool()).await.unwrap();
        sqlx::query("DELETE FROM privchat_users WHERE user_id = $1")
            .bind(sender).execute(db.pool()).await.unwrap();
    }

    #[tokio::test]
    async fn test_idempotency() {
        // 测试幂等性
    }

    #[tokio::test]
    async fn test_gap_detection() {
        // 测试间隙检测
    }
}
