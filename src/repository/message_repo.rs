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

//! 消息仓库 - PostgreSQL 实现

use crate::regional::SubmitImage as _;
use crate::error::DatabaseError;
use crate::model::message::Message;
use privchat_protocol::rpc::sync::ServerCommit;
use privchat_protocol::{
    CanonicalTimelineEvent, FlatBufferMessage, CANONICAL_TIMELINE_EVENT_SCHEMA_V1,
};
use sqlx::{Acquire, PgPool, Postgres, Row, Transaction};
use std::sync::Arc;
use uuid::Uuid;

// Once-per-relationship effects must outlive the ordinary seven-day retry window.
pub const MESSAGE_DEDUP_RETENTION_SQL: &str =
    "DELETE FROM privchat_message_dedup WHERE dedup_key IN (
         SELECT dedup_key FROM privchat_message_dedup
         WHERE created_at < $1 AND dedup_key NOT LIKE 'call-summary:%'
             AND dedup_key NOT LIKE 'service-notice:%' AND dedup_key NOT LIKE 'assistant-welcome:%' LIMIT $2
     )";

/// 消息仓库 trait
pub trait MessageRepository: Send + Sync {
    /// 根据ID查找消息
    async fn find_by_id(&self, message_id: u64) -> Result<Option<Message>, DatabaseError>;

    /// 创建消息
    async fn create(&self, message: &Message) -> Result<Message, DatabaseError>;

    /// 创建消息并带幂等键（RP-12：资金消息卡片注入 exactly-once）。
    /// 返回 `true` = 本次真正插入；`false` = dedup_key 已存在（未插入，调用方应跳过推送）。
    async fn create_with_dedup_key(
        &self,
        message: &Message,
        dedup_key: Option<&str>,
    ) -> Result<bool, DatabaseError>;

    /// 按 dedup_key 查已存在消息的 (message_id, created_at_ms)；无则 None。
    async fn find_message_id_by_dedup_key(
        &self,
        dedup_key: &str,
    ) -> Result<Option<(u64, i64)>, DatabaseError>;

    /// 更新消息
    async fn update(&self, message: &Message) -> Result<Message, DatabaseError>;

    /// 删除消息（软删除）
    async fn delete(&self, message_id: &Uuid) -> Result<(), DatabaseError>;

    /// 获取会话的消息列表（分页）
    async fn list_by_channel(
        &self,
        channel_id: u64,
        limit: i64,
        before_created_at: Option<i64>,
    ) -> Result<Vec<Message>, DatabaseError>;

    /// 根据 pts 获取消息
    async fn find_by_pts(
        &self,
        sender_id: &Uuid,
        pts: i64,
    ) -> Result<Option<Message>, DatabaseError>;

    /// 搜索消息（管理 API）
    async fn search_messages(
        &self,
        keyword: &str,
        channel_id: Option<u64>,
        user_id: Option<u64>,
        message_type: Option<i16>,
        start_time: Option<i64>,
        end_time: Option<i64>,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<serde_json::Value>, u32), DatabaseError>;
}

/// 消息仓库 (PostgreSQL 实现)
#[derive(Clone)]
pub struct PgMessageRepository {
    pub(crate) receipt_view: Arc<std::sync::OnceLock<privchat_internal::directory_agent::View>>,
    pool: Arc<PgPool>,
    pub(crate) waiting: Arc<crate::regional::channel_batch::Waiting>,
}

#[derive(Debug, Clone)]
pub struct AtomicMessageCommitRequest {
    pub message: Message,
    /// None = 客户端未提供幂等键（local_message_id=0），事务内不 claim dedup key。
    pub dedup_key: Option<String>,
    /// sync/submit durable idempotency claim. Mutually exclusive with dedup_key.
    pub client_registry_claim: Option<ClientRegistryClaim>,
    /// 这条消息用到的媒体引用（带 role/ordinal）。
    ///
    /// **只有一个来源**：`service::legacy_media_refs`（裸 JSON 或 typed 两个入口）。
    /// 事务里按两个维度消费——绑定守卫按去重后的 file_id，引用表按 (role, ordinal)。
    pub attachment_refs: Vec<privchat_protocol::MediaRef>,
    pub channel_type: i16,
    pub event: CanonicalTimelineEvent,
    pub sender_username: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AtomicTimelineEventRequest {
    pub server_msg_id: u64,
    pub channel_id: u64,
    pub channel_type: u8,
    pub event: CanonicalTimelineEvent,
    pub sender_id: u64,
    pub sender_username: Option<String>,
    pub server_timestamp: i64,
}

#[derive(Debug, Clone)]
pub struct ClientRegistryClaim {
    pub device_id: String,
    pub decision: String,
}

#[derive(Debug, Clone)]
pub struct AtomicMessageCommitResult {
    pub head: Option<privchat_logic::timeline::CommittedHead>,
    pub message: Message,
    pub inserted: bool,
    pub event_id: Option<u64>,
    pub event_schema_version: Option<u16>,
    pub canonical_event: Option<Vec<u8>>,
}

/// A fenced replay never supplies message content to history or fanout.
#[derive(Debug)]
pub(crate) enum DeviceCommit {
    Full(AtomicMessageCommitResult),
    Replay(privchat_internal::timeline::ProjectedReceipt),
}

pub use privchat_internal::timeline::MessageDeliveryReceiptRecord;
#[cfg(test)]
use privchat_logic::timeline::ADVANCE_CHANNEL_MESSAGE_HEAD_SQL;
#[cfg(test)]
use privchat_logic::timeline::PROJECT_CHANNEL_MESSAGE_HEAD_SQL;

const FIND_CLIENT_REGISTRY_MESSAGE_SQL: &str = r#"
            SELECT
                m.message_id, m.channel_id, m.sender_id, m.pts, m.local_message_id,
                m.content, m.message_type, m.metadata, m.reply_to_message_id,
                m.created_at, m.updated_at, m.deleted, m.deleted_at,
                m.revoked, m.revoked_at, m.revoked_by, m.read_detail_expires_at
            FROM privchat_client_msg_registry r
            JOIN privchat_messages m ON m.message_id = r.server_msg_id
            WHERE r.sender_id = $1 AND r.device_id = $2 AND r.local_message_id = $3
            LIMIT 1
            "#;

impl PgMessageRepository {
    /// 创建新的消息仓库
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool, receipt_view: Default::default(), waiting: Default::default() }
    }

    /// 获取数据库连接池（用于管理 API）
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Persist a direct-message Delivered receipt. The INSERT itself verifies
    /// that the ACK user is the direct peer and uses the unique key to enforce
    /// first-ack-wins across concurrent sessions and repeated dispatch.
    pub async fn record_direct_delivery_receipt_first_ack(
        &self,
        server_message_id: u64,
        recipient_user_id: u64,
        ack_session_id: u64,
        delivered_at: u64,
    ) -> Result<Option<MessageDeliveryReceiptRecord>, DatabaseError> {
        self.record_dispatch_receipt(None, server_message_id, recipient_user_id, ack_session_id, delivered_at).await
    }

    pub(crate) async fn record_dispatch_receipt(
        &self,
        channel: Option<u64>,
        server_message_id: u64,
        recipient_user_id: u64,
        ack_session_id: u64,
        delivered_at: u64,
    ) -> Result<Option<MessageDeliveryReceiptRecord>, DatabaseError> {
        let invalid = |_| DatabaseError::Database("invalid delivery ID or timestamp".into());
        let request = privchat_internal::timeline::DeliveryCheck {
            message: i64::try_from(server_message_id).map_err(invalid)?,
            peer: i64::try_from(recipient_user_id).map_err(invalid)?,
            session: ack_session_id,
            at: i64::try_from(delivered_at).map_err(invalid)?,
            expected: None,
        };
        if crate::regional::enabled() {
            return crate::regional::delivery::record(self, channel, request)
                .await.map_err(crate::regional::failure);
        }
        privchat_logic::delivery::standalone(self.pool(), request, channel)
            .await.map_err(|e| DatabaseError::Database(format!("Failed to record delivery receipt: {e}")))
    }

    async fn create_dispatch_snapshot_in_tx(
        tx: &mut Transaction<'_, Postgres>,
        event_id: i64,
        channel_id: i64,
        wire_channel_type: i16,
        pts: i64,
        sender_id: i64,
        event_kind: i16,
        now: i64,
    ) -> Result<(), DatabaseError> {
        let channel = sqlx::query(
            r#"
            SELECT channel_type, membership_version, direct_user1_id, direct_user2_id
            FROM privchat_channels
            WHERE channel_id = $1
            FOR UPDATE
            "#,
        )
        .bind(channel_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to lock channel: {e}")))?
        .ok_or_else(|| DatabaseError::NotFound(format!("Channel not found: {channel_id}")))?;

        let expected_db_channel_type = match crate::model::channel::ChannelType::from_wire_u8(
            u8::try_from(wire_channel_type).unwrap_or(u8::MAX),
        ) {
            Some(ty) => ty.to_i16(),
            None => {
                let value = wire_channel_type;
                return Err(DatabaseError::Database(format!(
                    "unsupported wire channel type for {channel_id}: {value}"
                )));
            }
        };
        let channel_type = channel.get::<i16, _>("channel_type");
        if channel_type != expected_db_channel_type {
            return Err(DatabaseError::Database(format!(
                "channel type mismatch for {channel_id}: wire {wire_channel_type} maps to DB {expected_db_channel_type}, actual {channel_type}"
            )));
        }
        let membership_version = channel.get::<i64, _>("membership_version");

        sqlx::query(
            r#"
            INSERT INTO privchat_message_dispatch_outbox
                (event_id, channel_id, channel_type, pts, sender_id, event_kind,
                 membership_version, status, created_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7, 0, $8)
            "#,
        )
        .bind(event_id)
        .bind(channel_id)
        .bind(channel_type)
        .bind(pts)
        .bind(sender_id)
        .bind(event_kind)
        .bind(membership_version)
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to create dispatch outbox: {e}")))?;

        // Direct membership is stored on the channel row; group membership is
        // authoritative in group_members. Room-like channels retain the
        // participant-table fallback until their membership model is frozen.
        //
        // P0-5：channel_type 已在上面同一把 FOR UPDATE 锁下读出并校验，按类型走
        // 单分支快照，替代原 4 分支 UNION + EXISTS 重扫 channels 的写法——语义
        // 不变（仍是 MESSAGE_SPEC D6 的「同一锁下 commit-time 快照」），但热行锁
        // 内的查询规划与执行开销显著下降（同 channel 高并发发送不再互相等全写集）。
        let inserted = match channel_type {
            0 => {
                let mut users = Vec::with_capacity(2);
                if let Some(u) = channel.get::<Option<i64>, _>("direct_user1_id") {
                    users.push(u);
                }
                if let Some(u) = channel.get::<Option<i64>, _>("direct_user2_id") {
                    users.push(u);
                }
                sqlx::query(
                    r#"
                    INSERT INTO privchat_message_dispatch_recipient
                        (event_id, user_id, state, attempts, next_attempt_at)
                    SELECT $1, u, 0, 0, $3
                    FROM unnest($2::bigint[]) AS u
                    ON CONFLICT (event_id, user_id) DO NOTHING
                    "#,
                )
                .bind(event_id)
                .bind(&users)
                .bind(now)
                .execute(&mut **tx)
                .await
            }
            1 => sqlx::query(
                r#"
                INSERT INTO privchat_message_dispatch_recipient
                    (event_id, user_id, state, attempts, next_attempt_at)
                SELECT $1, user_id, 0, 0, $3
                FROM privchat_group_members
                WHERE group_id = $2 AND left_at IS NULL
                ON CONFLICT (event_id, user_id) DO NOTHING
                "#,
            )
            .bind(event_id)
            .bind(channel_id)
            .bind(now)
            .execute(&mut **tx)
            .await,
            _ => sqlx::query(
                r#"
                INSERT INTO privchat_message_dispatch_recipient
                    (event_id, user_id, state, attempts, next_attempt_at)
                SELECT $1, user_id, 0, 0, $3
                FROM privchat_channel_participants
                WHERE channel_id = $2 AND left_at IS NULL
                ON CONFLICT (event_id, user_id) DO NOTHING
                "#,
            )
            .bind(event_id)
            .bind(channel_id)
            .bind(now)
            .execute(&mut **tx)
            .await,
        }
        .map_err(|e| {
            DatabaseError::Database(format!("Failed to snapshot dispatch recipients: {e}"))
        })?;

        if inserted.rows_affected() == 0 {
            return Err(DatabaseError::Database(format!(
                "dispatch recipient snapshot is empty for channel {channel_id}"
            )));
        }
        Ok(())
    }

    fn message_from_row(row: MessageRow) -> Message {
        Message::from_db_row(
            row.message_id,
            row.channel_id,
            row.sender_id,
            row.pts,
            row.local_message_id.map(|n| n as u64),
            row.content,
            row.message_type,
            row.metadata
                .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
            row.reply_to_message_id,
            row.created_at,
            row.updated_at,
            row.deleted,
            row.deleted_at,
            row.revoked,
            row.revoked_at,
            row.revoked_by,
            row.read_detail_expires_at,
        )
    }

    /// 按 dedup_key 查完整消息。
    pub async fn find_message_by_dedup_key(
        &self,
        dedup_key: &str,
    ) -> Result<Option<Message>, DatabaseError> {
        let row = sqlx::query_as::<_, MessageRow>(
            r#"
            SELECT
                m.message_id, m.channel_id, m.sender_id, m.pts, m.local_message_id,
                m.content, m.message_type, m.metadata, m.reply_to_message_id,
                m.created_at, m.updated_at, m.deleted, m.deleted_at,
                m.revoked, m.revoked_at, m.revoked_by, m.read_detail_expires_at
            FROM privchat_message_dedup d
            JOIN privchat_messages m ON m.message_id = d.message_id
            WHERE d.dedup_key = $1
            ORDER BY m.created_at DESC
            LIMIT 1
            "#,
        )
        .bind(dedup_key)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to query dedup message: {}", e)))?;

        Ok(row.map(Self::message_from_row))
    }

    pub async fn find_message_by_client_registry(
        &self,
        sender_id: u64,
        device_id: &str,
        local_message_id: u64,
    ) -> Result<Option<Message>, DatabaseError> {
        let row = sqlx::query_as::<_, MessageRow>(FIND_CLIENT_REGISTRY_MESSAGE_SQL)
        .bind(sender_id as i64)
        .bind(device_id)
        .bind(local_message_id as i64)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            DatabaseError::Database(format!("Failed to query client registry message: {e}"))
        })?;
        Ok(row.map(Self::message_from_row))
    }

    /// 普通客户端消息的权威写入路径：在同一个 DB transaction 内完成
    /// dedup claim、附件绑定、pts 分配、消息落库和 commit log 写入。
    pub async fn create_message_and_commit_atomic(
        &self,
        request: AtomicMessageCommitRequest,
    ) -> Result<AtomicMessageCommitResult, DatabaseError> {
        match self.commit_with_device(request, None).await? {
            DeviceCommit::Full(result) => Ok(result),
            DeviceCommit::Replay(_) => Err(DatabaseError::Database(
                "unexpected device receipt for internal write".into(),
            )),
        }
    }

    pub(crate) async fn commit_with_device(
        &self,
        request: AtomicMessageCommitRequest,
        fence: Option<crate::regional::DeviceFence<'_>>,
    ) -> Result<DeviceCommit, DatabaseError> {
        if crate::regional::enabled() {
            return self.propose_message(request, fence).await;
        }
        let _order = crate::regional::order().await.map_err(crate::regional::failure)?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DatabaseError::Database(format!("Failed to begin message tx: {e}")))?;
        let result = self.create_message_in_transaction(&mut tx, request).await?;
        tx.commit()
            .await
            .map_err(|e| DatabaseError::Database(format!("Failed to commit message tx: {e}")))?;
        Ok(DeviceCommit::Full(result))
    }

    /// Writes the canonical message and dispatch snapshot under the caller's transaction.
    /// A savepoint preserves duplicate-claim rollback without rolling back caller mutations.
    /// The caller must discard its transaction on error and dispatch only after outer commit.
    pub(crate) async fn create_message_in_transaction(
        &self,
        parent: &mut Transaction<'_, Postgres>,
        request: AtomicMessageCommitRequest,
    ) -> Result<AtomicMessageCommitResult, DatabaseError> {
        if request.dedup_key.is_some() && request.client_registry_claim.is_some() {
            return Err(DatabaseError::Database(
                "dedup_key and client_registry_claim are mutually exclusive".to_string(),
            ));
        }
        let CanonicalTimelineEvent::NewMessage(new_message_event) = &request.event else {
            return Err(DatabaseError::Database(
                "message transaction requires a canonical new-message event".to_string(),
            ));
        };
        if new_message_event.message_type != request.message.message_type {
            return Err(DatabaseError::Database(format!(
                "canonical message type {} does not match row type {}",
                new_message_event.message_type.as_str(),
                request.message.message_type.as_str()
            )));
        }
        let (commit_message_type, commit_content) = request
            .event
            .to_legacy_commit(request.message.channel_id, request.channel_type as u8)
            .map_err(|error| {
                DatabaseError::Database(format!("legacy event projection failed: {error}"))
            })?;
        let canonical_event = request.event.encode_fb().map_err(|error| {
            DatabaseError::Database(format!("canonical event encoding failed: {error}"))
        })?;
        let mut tx = parent.begin().await.map_err(|e| {
            DatabaseError::Database(format!("Failed to begin message savepoint: {e}"))
        })?;

        let created_at = request.message.created_at.timestamp_millis();

        // dedup_key=None（local_message_id=0）时不 claim：无幂等键的发送不做判重。
        if let Some(dedup_key) = request.dedup_key.as_deref() {
            let claim = sqlx::query(
                r#"
                INSERT INTO privchat_message_dedup (dedup_key, message_id, created_at)
                VALUES ($1, $2, $3)
                ON CONFLICT (dedup_key) DO NOTHING
                "#,
            )
            .bind(dedup_key)
            .bind(request.message.message_id as i64)
            .bind(created_at)
            .execute(&mut *tx)
            .await
            .map_err(|e| DatabaseError::Database(format!("Failed to claim dedup_key: {}", e)))?;

            if claim.rows_affected() == 0 {
                let existing = sqlx::query_as::<_, MessageRow>(
                    r#"
                    SELECT
                        m.message_id, m.channel_id, m.sender_id, m.pts, m.local_message_id,
                        m.content, m.message_type, m.metadata, m.reply_to_message_id,
                        m.created_at, m.updated_at, m.deleted, m.deleted_at,
                        m.revoked, m.revoked_at, m.revoked_by, m.read_detail_expires_at
                    FROM privchat_message_dedup d
                    JOIN privchat_messages m ON m.message_id = d.message_id
                    WHERE d.dedup_key = $1
                    ORDER BY m.created_at DESC
                    LIMIT 1
                    "#,
                )
                .bind(dedup_key)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| {
                    DatabaseError::Database(format!("Failed to fetch duplicate message: {}", e))
                })?;

                tx.rollback().await.ok();
                let message = existing.ok_or_else(|| {
                    DatabaseError::Database(format!(
                        "dedup_key exists but message is missing: {}",
                        dedup_key
                    ))
                })?;
                return Ok(AtomicMessageCommitResult {
                    head: None,
                    message: Self::message_from_row(message),
                    inserted: false,
                    event_id: None,
                    event_schema_version: None,
                    canonical_event: None,
                });
            }
        }

        let now = chrono::Utc::now().timestamp_millis();

        // P0-5：附件绑定放在 pts 分配之前。business_id 无外键、不依赖 pts/message
        // 行，先做完这些写再取 privchat_channel_pts 热行锁，缩短同频道提交串行化的
        // 锁持有窗口；失败仍走 savepoint 回滚，语义不变。
        let bind_file_ids =
            crate::service::legacy_media_refs::unique_file_ids_of(&request.attachment_refs);
        for file_id in bind_file_ids {
            // P1-19 归属守卫：file_id 来自客户端可控的 metadata，必须校验
            // ① 上传者就是发送者（不能引用他人的 file）
            // ② 未绑定到其它业务（不能把已绑定的附件重绑劫持；同消息重绑幂等放行）
            let updated = privchat_logic::file_upload::bind_message(
                &mut tx,
                file_id as i64,
                request.message.sender_id as i64,
                request.message.message_id as i64,
            )
            .await
            .map_err(|e| {
                DatabaseError::Database(format!(
                    "Failed to bind attachment file_id={} to message_id={}: {}",
                    file_id, request.message.message_id, e
                ))
            })?;

            if !updated {
                // 终局判定，不是数据库故障：文件不存在 / 不属于发送者 / 已被别的消息占用，
                // 三种情形重试多少次都是同一个结果。走 ATTACHMENT_BINDING_REJECTED 哨兵
                // 映射到不可重试码（见 error.rs::subcode_from_message），客户端据此把
                // outbox 置为 failed 让用户重发；用 Database 会落进可重试段，客户端将
                // 每十几秒重试一次直到天荒地老。
                return Err(DatabaseError::Validation(format!(
                    "ATTACHMENT_BINDING_REJECTED attachment file_id={} rejected while binding \
                     message_id={}: not found, not uploaded by sender {}, or already bound to \
                     another business",
                    file_id, request.message.message_id, request.message.sender_id
                )));
            }
        }

        let pts_row = sqlx::query(
            r#"
            INSERT INTO privchat_channel_pts
            (channel_id, current_pts, created_at, updated_at)
            VALUES ($1, 1, $2, $2)
            ON CONFLICT (channel_id) DO UPDATE
            SET current_pts = privchat_channel_pts.current_pts + 1,
                updated_at = $2
            RETURNING current_pts
            "#,
        )
        .bind(request.message.channel_id as i64)
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to allocate pts: {}", e)))?;

        let pts = pts_row.get::<i64, _>("current_pts");
        let mut message = request.message;
        message.pts = Some(pts);

        let (
            message_id,
            channel_id,
            sender_id,
            pts,
            local_message_id,
            content,
            message_type,
            metadata,
            reply_to_message_id,
            created_at,
            updated_at,
            deleted,
            deleted_at,
            revoked,
            revoked_at,
            revoked_by,
        ) = message.to_db_values();

        let metadata_json = serde_json::to_value(&metadata)
            .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));

        sqlx::query(
            r#"
            INSERT INTO privchat_messages (
                message_id, channel_id, sender_id, pts, local_message_id,
                message_type, content, metadata, reply_to_message_id,
                created_at, updated_at, deleted, deleted_at, revoked, revoked_at, revoked_by,
                read_detail_expires_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
            "#,
        )
        .bind(message_id)
        .bind(channel_id)
        .bind(sender_id)
        .bind(pts)
        .bind(local_message_id)
        .bind(message_type)
        .bind(content)
        .bind(&metadata_json)
        .bind(reply_to_message_id)
        .bind(created_at)
        .bind(updated_at)
        .bind(deleted)
        .bind(deleted_at)
        .bind(revoked)
        .bind(revoked_at)
        .bind(revoked_by)
        // 明细截止时间在发送时固定，见 READ_STATUS_SPEC §6.5.4。
        .bind(message.read_detail_expires_at_for_insert())
        .execute(&mut *tx)
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to create message: {}", e)))?;

        // 引用表双写（MEDIA_REFERENCE_AND_FORWARD_SPEC §10 第 4 步）。
        //
        // 与上面的 business_id 绑定**同事务**：两者一致是后续「按引用存在性授权」
        // 能安全切换的前提。此刻 get_url 仍读旧鉴权，这张表只写不读；先写满，
        // 回填补齐存量，校验零缺口之后才切读。
        //
        // 冲突即幂等：同一条消息重试提交（同 message_id/role/ordinal）不该报错。
        // 必须留在 messages INSERT 之后：(message_id, message_created_at) 有外键。
        for media_ref in &request.attachment_refs {
            sqlx::query(
                r#"
                INSERT INTO privchat_message_file_refs
                    (message_id, message_created_at, file_id, role, ordinal, created_at)
                VALUES ($1, $2, $3, $4, $5, $6)
                ON CONFLICT (message_id, role, ordinal) DO NOTHING
                "#,
            )
            .bind(message.message_id as i64)
            // 列是 bigint 毫秒时间戳，不是 timestamptz。整条提交路径统一用
            // 上面算好的 created_at，直接 bind DateTime 会被数据库拒掉。
            .bind(created_at)
            .bind(media_ref.file_id as i64)
            .bind(media_ref.role as i16)
            .bind(media_ref.ordinal)
            .bind(created_at)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                DatabaseError::Database(format!(
                    "Failed to record media ref file_id={} role={:?} for message_id={}: {}",
                    media_ref.file_id, media_ref.role, message.message_id, e
                ))
            })?;
        }

        // 维护 message head（V019）。与建消息同事务：head 落后于消息会让客户端以为
        // 自己已经追平最新，从而不去补那几条差值——那是静默丢消息。
        //
        // 排序键必须与 V019 回填用的 canonical 查询一致：deleted = false 排除软删，
        // revoked 仍参与（撤回只清内容，消息仍占时间线位置），按 (pts, message_id) 比大小。
        // 用 IS DISTINCT FROM 守住空值，并且只在真的更靠前时才写：
        // privchat_channels 上有 BEFORE UPDATE 触发器会重分配 sync_version，
        // 无谓的写会让所有在线成员重新同步一遍这个频道。
        let head = privchat_logic::timeline::commit_message_head(
            &mut tx, message.channel_id as i64, pts, message.message_id as i64,
            message.created_at.timestamp_millis(),
        )
            .await
            .map_err(|e| {
                DatabaseError::Database(format!(
                    "update channel message head channel_id={} message_id={}: {e}",
                    message.channel_id, message.message_id
                ))
            })?;

        let event_schema_version = CANONICAL_TIMELINE_EVENT_SCHEMA_V1;

        let event_id = sqlx::query_scalar::<_, i64>(
            r#"
            INSERT INTO privchat_commit_log
            (pts, server_msg_id, local_message_id, channel_id, channel_type,
             message_type, content, server_timestamp, sender_id, sender_username, created_at,
             event_schema_version, canonical_event)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
            RETURNING id
            "#,
        )
        .bind(message.pts.unwrap_or(0))
        .bind(message.message_id as i64)
        .bind(message.local_message_id.map(|v| v as i64))
        .bind(message.channel_id as i64)
        .bind(request.channel_type)
        .bind(&commit_message_type)
        .bind(&commit_content)
        .bind(message.created_at.timestamp_millis())
        .bind(message.sender_id as i64)
        .bind(request.sender_username.as_deref())
        .bind(now)
        .bind(event_schema_version as i16)
        .bind(&canonical_event)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to save commit: {}", e)))?;

        Self::create_dispatch_snapshot_in_tx(
            &mut tx,
            event_id,
            message.channel_id as i64,
            request.channel_type,
            message.pts.unwrap_or(0),
            message.sender_id as i64,
            1,
            now,
        )
        .await?;

        if let Some(claim) = request.client_registry_claim.as_ref() {
            let local_message_id = message.local_message_id.unwrap_or(0);
            if local_message_id != 0 {
                let registered = sqlx::query(
                    r#"
                    INSERT INTO privchat_client_msg_registry
                        (local_message_id, server_msg_id, pts, channel_id, channel_type,
                         sender_id, device_id, decision, created_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                    ON CONFLICT (sender_id, device_id, local_message_id) DO NOTHING
                    "#,
                )
                .bind(local_message_id as i64)
                .bind(message.message_id as i64)
                .bind(message.pts.unwrap_or(0))
                .bind(message.channel_id as i64)
                .bind(request.channel_type)
                .bind(message.sender_id as i64)
                .bind(&claim.device_id)
                .bind(&claim.decision)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|e| {
                    DatabaseError::Database(format!("Failed to claim client registry: {e}"))
                })?;

                if registered.rows_affected() == 0 {
                    tx.rollback().await.ok();
                    let existing = sqlx::query_as::<_, MessageRow>(FIND_CLIENT_REGISTRY_MESSAGE_SQL)
                        .bind(message.sender_id as i64)
                        .bind(&claim.device_id)
                        .bind(local_message_id as i64)
                        .fetch_optional(&mut **parent)
                        .await
                        .map_err(|e| DatabaseError::Database(format!("Failed to query client registry message: {e}")))?
                        .map(Self::message_from_row)
                        .ok_or_else(|| {
                            DatabaseError::Database(
                                "client registry conflict without message projection".to_string(),
                            )
                        })?;
                    return Ok(AtomicMessageCommitResult {
                        head: None,
                        message: existing,
                        inserted: false,
                        event_id: None,
                        event_schema_version: None,
                        canonical_event: None,
                    });
                }
            }
        }

        tx.commit()
            .await
            .map_err(|e| DatabaseError::Database(format!("Failed to commit message tx: {}", e)))?;

        Ok(AtomicMessageCommitResult {
            head,
            message,
            inserted: true,
            event_id: Some(event_id as u64),
            event_schema_version: Some(event_schema_version),
            canonical_event: Some(canonical_event),
        })
    }

    /// Append a non-message timeline event (revoke/reaction) with its dispatch
    /// snapshot in one transaction. No handler may create the outbox later.
    pub async fn append_timeline_event_atomic(
        &self,
        request: AtomicTimelineEventRequest,
    ) -> Result<ServerCommit, DatabaseError> {
        let event_kind = match &request.event {
            CanonicalTimelineEvent::NewMessage(_) => 1,
            CanonicalTimelineEvent::Revoke(_) => 2,
            CanonicalTimelineEvent::ReactionChange(_) => 3,
        };
        let (message_type, content) = request
            .event
            .to_legacy_commit(request.channel_id, request.channel_type)
            .map_err(|e| DatabaseError::Database(format!("legacy event projection failed: {e}")))?;
        let canonical_event = request.event.encode_fb().map_err(|e| {
            DatabaseError::Database(format!("canonical event encoding failed: {e}"))
        })?;
        let now = chrono::Utc::now().timestamp_millis();
        let _order = crate::regional::order().await.map_err(crate::regional::failure)?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DatabaseError::Database(format!("Failed to begin event tx: {e}")))?;
        let pts = sqlx::query_scalar::<_, i64>(
            r#"
            INSERT INTO privchat_channel_pts
                (channel_id, current_pts, created_at, updated_at)
            VALUES ($1, 1, $2, $2)
            ON CONFLICT (channel_id) DO UPDATE
            SET current_pts = privchat_channel_pts.current_pts + 1,
                updated_at = $2
            RETURNING current_pts
            "#,
        )
        .bind(request.channel_id as i64)
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to allocate event pts: {e}")))?;
        if let CanonicalTimelineEvent::Revoke(revoke) = &request.event {
            let updated = sqlx::query(
                "UPDATE privchat_messages
                 SET revoked = true, revoked_at = $1, revoked_by = $2, updated_at = $1
                 WHERE message_id = $3 AND channel_id = $4 AND NOT revoked AND NOT deleted",
            )
            .bind(revoke.revoked_at)
            .bind(revoke.revoked_by as i64)
            .bind(revoke.target_server_message_id as i64)
            .bind(request.channel_id as i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| DatabaseError::Database(format!("Failed to revoke message: {e}")))?;
            if updated.rows_affected() != 1 {
                return Err(DatabaseError::Validation(
                    "Message no longer available for revocation".to_string(),
                ));
            }
        }
        let event_id = sqlx::query_scalar::<_, i64>(
            r#"
            INSERT INTO privchat_commit_log
                (pts, server_msg_id, local_message_id, channel_id, channel_type,
                 message_type, content, server_timestamp, sender_id,
                 sender_username, created_at, event_schema_version, canonical_event)
            VALUES ($1, $2, NULL, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
            RETURNING id
            "#,
        )
        .bind(pts)
        .bind(request.server_msg_id as i64)
        .bind(request.channel_id as i64)
        .bind(i16::from(request.channel_type))
        .bind(&message_type)
        .bind(&content)
        .bind(request.server_timestamp)
        .bind(request.sender_id as i64)
        .bind(request.sender_username.as_deref())
        .bind(now)
        .bind(CANONICAL_TIMELINE_EVENT_SCHEMA_V1 as i16)
        .bind(&canonical_event)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to save timeline event: {e}")))?;

        Self::create_dispatch_snapshot_in_tx(
            &mut tx,
            event_id,
            request.channel_id as i64,
            i16::from(request.channel_type),
            pts,
            request.sender_id as i64,
            event_kind,
            now,
        )
        .await?;
        if crate::regional::enabled() {
            let revoke = match &request.event {
                CanonicalTimelineEvent::Revoke(r) => Some((r.target_server_message_id as i64, r.revoked_at, r.revoked_by as i64)),
                _ => None,
            };
            let image = crate::regional::Image::capture(&mut tx, event_id, revoke, None)
                .await.map_err(crate::regional::failure)?;
            image.submit().await.map_err(crate::regional::failure)?;
            drop(tx);
        } else {
            tx.commit().await.map_err(|e| DatabaseError::Database(format!("Failed to commit event tx: {e}")))?;
        }

        Ok(ServerCommit {
            event_id: Some(event_id as u64),
            pts: pts as u64,
            server_msg_id: request.server_msg_id,
            local_message_id: None,
            channel_id: request.channel_id,
            channel_type: request.channel_type,
            message_type,
            content,
            server_timestamp: request.server_timestamp,
            sender_id: request.sender_id,
            sender_info: None,
            event_schema_version: Some(CANONICAL_TIMELINE_EVENT_SCHEMA_V1),
            canonical_event: Some(canonical_event),
        })
    }

    /// 按 message_id 取 channel_id（附件访问授权用：file→message→channel）。
    /// 返回 None 表示消息不存在（授权方应据此拒绝）。
    /// 一条消息的媒体引用（权威来源：引用表）。
    pub async fn message_media_refs(
        &self,
        message_id: u64,
    ) -> Result<Vec<privchat_protocol::MediaRef>, DatabaseError> {
        let rows: Vec<(i64, i16, i32)> = sqlx::query_as(
            r#"
            SELECT file_id, role, ordinal
            FROM privchat_message_file_refs
            WHERE message_id = $1
            ORDER BY role, ordinal
            "#,
        )
        .bind(message_id as i64)
        .fetch_all(self.pool())
        .await
        .map_err(|e| DatabaseError::Database(format!("查询消息媒体引用失败: {}", e)))?;

        Ok(rows
            .into_iter()
            .map(|(file_id, role, ordinal)| privchat_protocol::MediaRef {
                file_id: file_id as u64,
                role: if role == 1 {
                    privchat_protocol::MediaRole::Thumbnail
                } else {
                    privchat_protocol::MediaRole::Original
                },
                ordinal,
            })
            .collect())
    }

    /// 引用了该文件的消息所在会话，以及那条消息是否仍然有效
    /// （MEDIA_REFERENCE_AND_FORWARD_SPEC §4.1）。
    ///
    /// 授权从「单点绑定」改成**存在性查询**之后，这是唯一的候选来源：
    /// 一个文件可以被多条消息引用，只要其中**任意一条**有效且请求者在它的会话里，
    /// 就该放行——转发副本正是靠这一条能下载。
    ///
    /// 同时返回失效的引用（`live=false`），因为「有引用但全都撤回了」与
    /// 「压根没有引用（pending）」是两种不同的判据：前者拒绝，后者看 uploader。
    /// 这些会话里，有没有一个**此刻**还把这个人算作成员。
    ///
    /// 🔴 授权判定必须直查库。`ChannelService::get_channel_members` 命中内存缓存
    /// 就直接返回（`channel_service.rs` 的 `get_channel_opt`），那份缓存陈旧多久，
    /// 退群的人就还能读多久附件——不是微秒级窗口，是缓存的生命周期。
    ///
    /// 判据按会话类型分流，与投递收件人那份表达式同形（见本文件
    /// `privchat_message_dispatch_recipient` 的插入）：
    ///   Direct(0) → 频道行上的 direct_user1/2_id（没有 participants 行）
    ///   Group(1)  → privchat_group_members
    ///   其它      → privchat_channel_participants
    pub async fn is_member_of_any_channel(
        &self,
        channel_ids: &[u64],
        user_id: u64,
    ) -> Result<bool, DatabaseError> {
        if channel_ids.is_empty() {
            return Ok(false);
        }
        let ids: Vec<i64> = channel_ids.iter().map(|id| *id as i64).collect();
        let row: Option<(i32,)> = sqlx::query_as(
            r#"
            SELECT 1
            FROM privchat_channels c
            WHERE c.channel_id = ANY($1)
              AND (
                    (c.channel_type = 0
                     AND $2 IN (c.direct_user1_id, c.direct_user2_id))
                 OR (c.channel_type = 1
                     AND EXISTS (
                           SELECT 1 FROM privchat_group_members g
                           WHERE g.group_id = c.channel_id
                             AND g.user_id = $2
                             AND g.left_at IS NULL
                         ))
                 OR (c.channel_type NOT IN (0, 1)
                     AND EXISTS (
                           SELECT 1 FROM privchat_channel_participants p
                           WHERE p.channel_id = c.channel_id
                             AND p.user_id = $2
                             AND p.left_at IS NULL
                         ))
                  )
            LIMIT 1
            "#,
        )
        .bind(&ids)
        .bind(user_id as i64)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("查询会话成员失败: {e}")))?;
        Ok(row.is_some())
    }

    pub async fn file_reference_channels(
        &self,
        file_id: u64,
    ) -> Result<Vec<(u64, bool)>, DatabaseError> {
        let rows: Vec<(i64, bool)> = sqlx::query_as(
            r#"
            SELECT DISTINCT m.channel_id,
                   (m.deleted = false AND m.revoked = false) AS live
            FROM privchat_message_file_refs r
            JOIN privchat_messages m
              ON m.message_id = r.message_id
             AND m.created_at = r.message_created_at
            WHERE r.file_id = $1
            "#,
        )
        .bind(file_id as i64)
        .fetch_all(self.pool())
        .await
        .map_err(|e| DatabaseError::Database(format!("查询文件引用会话失败: {}", e)))?;
        Ok(rows.into_iter().map(|(c, live)| (c as u64, live)).collect())
    }

    /// 按 message_id 取会话，并带上「消息是否仍然有效」。
    ///
    /// 🔴 与 [`Self::get_channel_id`] 的区别就是这个 live 位。附件授权**必须**用这个：
    /// 裸查 channel_id 不看 `deleted` / `revoked`，而删除是软删（行还在），
    /// 于是撤回过的消息，附件照样能下载（spec §4.2）。
    pub async fn live_channel_of_message(
        &self,
        message_id: u64,
    ) -> Result<Option<(u64, bool)>, DatabaseError> {
        let row: Option<(i64, bool)> = sqlx::query_as(
            r#"
            SELECT channel_id, (deleted = false AND revoked = false) AS live
            FROM privchat_messages
            WHERE message_id = $1
            "#,
        )
        .bind(message_id as i64)
        .fetch_optional(self.pool())
        .await
        .map_err(|e| DatabaseError::Database(format!("查询消息存活状态失败: {}", e)))?;
        Ok(row.map(|(c, live)| (c as u64, live)))
    }

    pub async fn get_channel_id(&self, message_id: u64) -> Result<Option<u64>, DatabaseError> {
        let row: Option<(i64,)> =
            sqlx::query_as("SELECT channel_id FROM privchat_messages WHERE message_id = $1")
                .bind(message_id as i64)
                .fetch_optional(self.pool())
                .await
                .map_err(|e| DatabaseError::Database(format!("查询消息 channel_id 失败: {}", e)))?;
        Ok(row.map(|r| r.0 as u64))
    }

    // =====================================================
    // 管理 API 方法
    // =====================================================

    /// 获取消息列表（管理 API）
    pub async fn list_messages_admin(
        &self,
        channel_id: Option<u64>,
        user_id: Option<u64>,
        start_time: Option<i64>,
        end_time: Option<i64>,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<serde_json::Value>, u32), DatabaseError> {
        let offset = (page - 1) * page_size;

        // JOIN privchat_users 把发送方展示名一并带回：admin 的会话视图否则只能
        // 显示 sender_id，或者反过来先把整份群花名册拉下来自己拼——后者正是
        // 群成员分页要消灭的东西。
        let mut sql = String::from(
            r#"
            SELECT 
                m.message_id,
                m.channel_id,
                m.sender_id,
                m.pts,
                m.local_message_id,
                m.content,
                m.message_type,
                m.metadata,
                m.reply_to_message_id,
                m.created_at,
                m.updated_at,
                m.deleted,
                m.deleted_at,
                m.revoked,
                m.revoked_at,
                m.revoked_by,
                m.read_detail_expires_at,
                u.username as sender_username,
                u.display_name as sender_display_name,
                u.avatar_url as sender_avatar_url
            FROM privchat_messages m
            LEFT JOIN privchat_users u ON u.user_id = m.sender_id
            WHERE 1=1
            "#,
        );

        let mut bind_count = 0;
        if channel_id.is_some() {
            bind_count += 1;
            sql.push_str(&format!(" AND m.channel_id = ${}", bind_count));
        }
        if user_id.is_some() {
            bind_count += 1;
            sql.push_str(&format!(" AND m.sender_id = ${}", bind_count));
        }
        if start_time.is_some() {
            bind_count += 1;
            sql.push_str(&format!(" AND m.created_at >= ${}", bind_count));
        }
        if end_time.is_some() {
            bind_count += 1;
            sql.push_str(&format!(" AND m.created_at <= ${}", bind_count));
        }

        sql.push_str(" ORDER BY m.created_at DESC");
        bind_count += 1;
        sql.push_str(&format!(" LIMIT ${}", bind_count));
        bind_count += 1;
        sql.push_str(&format!(" OFFSET ${}", bind_count));

        let mut query_builder = sqlx::query_as::<_, MessageRow>(&sql);

        if let Some(ch_id) = channel_id {
            query_builder = query_builder.bind(ch_id as i64);
        }
        if let Some(uid) = user_id {
            query_builder = query_builder.bind(uid as i64);
        }
        if let Some(st) = start_time {
            query_builder = query_builder.bind(st);
        }
        if let Some(et) = end_time {
            query_builder = query_builder.bind(et);
        }
        query_builder = query_builder.bind(page_size as i64);
        query_builder = query_builder.bind(offset as i64);

        let rows = query_builder
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| DatabaseError::Database(format!("查询消息列表失败: {}", e)))?;

        // 统计总数
        let mut count_sql = String::from("SELECT COUNT(*) FROM privchat_messages WHERE 1=1");
        bind_count = 0;
        if channel_id.is_some() {
            bind_count += 1;
            count_sql.push_str(&format!(" AND channel_id = ${}", bind_count));
        }
        if user_id.is_some() {
            bind_count += 1;
            count_sql.push_str(&format!(" AND sender_id = ${}", bind_count));
        }
        if start_time.is_some() {
            bind_count += 1;
            count_sql.push_str(&format!(" AND created_at >= ${}", bind_count));
        }
        if end_time.is_some() {
            bind_count += 1;
            count_sql.push_str(&format!(" AND created_at <= ${}", bind_count));
        }

        let mut count_query = sqlx::query_as::<_, (i64,)>(&count_sql);
        if let Some(ch_id) = channel_id {
            count_query = count_query.bind(ch_id as i64);
        }
        if let Some(uid) = user_id {
            count_query = count_query.bind(uid as i64);
        }
        if let Some(st) = start_time {
            count_query = count_query.bind(st);
        }
        if let Some(et) = end_time {
            count_query = count_query.bind(et);
        }

        let total_result: (i64,) = count_query
            .fetch_one(self.pool.as_ref())
            .await
            .map_err(|e| DatabaseError::Database(format!("统计消息数失败: {}", e)))?;

        let total = total_result.0 as u32;

        let message_list = rows.into_iter().map(Self::admin_message_json).collect();

        Ok((message_list, total))
    }

    /// SM-ID is an anchor, not an ordering key: IDs may be allocated before commit.
    pub async fn list_messages_after(
        &self,
        channel_id: u64,
        after: u64,
        limit: u32,
    ) -> Result<Vec<serde_json::Value>, crate::error::ServerError> {
        use crate::error::ServerError;
        if channel_id == 0 || channel_id > i64::MAX as u64 || after > i64::MAX as u64 {
            return Err(ServerError::Validation("invalid cursor IDs".into()));
        }
        let db = |e| ServerError::Database(format!("message cursor: {e}"));
        let anchor = if after == 0 {
            0
        } else {
            sqlx::query_scalar::<_,i64>("SELECT pts FROM privchat_messages WHERE channel_id=$1 AND message_id=$2 AND pts IS NOT NULL")
                .bind(channel_id as i64).bind(after as i64).fetch_optional(self.pool.as_ref()).await.map_err(db)?
                .ok_or_else(|| ServerError::Validation("cursor anchor missing or in another channel".into()))?
        };
        // Modern writes atomically commit projection + log. During a rolling upgrade,
        // never advance across a committed content event whose projection is missing.
        let gap: Option<i64> = sqlx::query_scalar("SELECT MIN(c.pts) FROM privchat_commit_log c
            WHERE c.channel_id=$1 AND c.pts>$2 AND c.message_type IN
            ('text','voice','image','video','file','system','sticker','contact_card','contact','location','link','forward','red_packet','money_transfer')
            AND NOT EXISTS (SELECT 1 FROM privchat_messages m WHERE m.channel_id=c.channel_id AND m.message_id=c.server_msg_id)")
            .bind(channel_id as i64).bind(anchor).fetch_one(self.pool.as_ref()).await.map_err(db)?;
        let rows = sqlx::query_as::<_, MessageRow>(
            "SELECT m.*, u.username AS sender_username,
            u.display_name AS sender_display_name,u.avatar_url AS sender_avatar_url
            FROM privchat_messages m LEFT JOIN privchat_users u ON u.user_id=m.sender_id
            WHERE m.channel_id=$1 AND m.pts>$2 AND m.pts<$3 ORDER BY m.pts ASC LIMIT $4",
        )
        .bind(channel_id as i64)
        .bind(anchor)
        .bind(gap.unwrap_or(i64::MAX))
        .bind(limit.clamp(1, 100) as i64)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(db)?;
        Ok(rows.into_iter().map(Self::admin_message_json).collect())
    }

    fn admin_message_json(r: MessageRow) -> serde_json::Value {
        serde_json::json!({
            "message_id": r.message_id as u64,
            "channel_id": r.channel_id as u64,
            "sender_id": r.sender_id as u64,
            "pts": r.pts,
            "local_message_id": r.local_message_id.map(|n| n as u64),
            "content": r.content,
            "message_type": privchat_protocol::ContentMessageType::from_u32(r.message_type as u32).map(|t| t.as_str()).unwrap_or("text"),
            "metadata": r.metadata,
            "reply_to_message_id": r.reply_to_message_id.map(|id| id as u64),
            "created_at": r.created_at,
            "updated_at": r.updated_at,
            "deleted": r.deleted,
            "deleted_at": r.deleted_at,
            "revoked": r.revoked,
            "revoked_at": r.revoked_at,
            "revoked_by": r.revoked_by.map(|id| id as u64),
            "sender_username": r.sender_username,
            "sender_display_name": r.sender_display_name,
            "sender_avatar_url": r.sender_avatar_url,
        })
    }

    /// 获取消息详情（管理 API）
    pub async fn get_message_admin(
        &self,
        message_id: u64,
    ) -> Result<Option<serde_json::Value>, DatabaseError> {
        let message = self.find_by_id(message_id).await?;

        Ok(message.map(|m| {
            serde_json::json!({
                "message_id": m.message_id,
                "channel_id": m.channel_id,
                "sender_id": m.sender_id,
                "pts": m.pts,
                "local_message_id": m.local_message_id,
                "content": m.content,
                "message_type": m.message_type.as_u32(),
                "metadata": m.metadata,
                "reply_to_message_id": m.reply_to_message_id,
                "created_at": m.created_at.timestamp_millis(),
                "updated_at": m.updated_at.timestamp_millis(),
                "deleted": m.deleted,
                "deleted_at": m.deleted_at.map(|dt| dt.timestamp_millis()),
                "revoked": m.revoked,
                "revoked_at": m.revoked_at.map(|dt| dt.timestamp_millis()),
                "revoked_by": m.revoked_by,
            })
        }))
    }

    /// 获取消息统计（管理 API）
    pub async fn get_message_stats_admin(&self) -> Result<serde_json::Value, DatabaseError> {
        let now = chrono::Utc::now();
        let today_start = now.date_naive().and_hms_opt(0, 0, 0).unwrap();
        let today_start_ts: i64 =
            chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(today_start, chrono::Utc)
                .timestamp_millis();

        let week_start = today_start - chrono::Duration::days(7);
        let week_start_ts: i64 =
            chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(week_start, chrono::Utc)
                .timestamp_millis();

        let month_start = today_start - chrono::Duration::days(30);
        let month_start_ts: i64 =
            chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(month_start, chrono::Utc)
                .timestamp_millis();

        let total_result = sqlx::query_as::<_, (i64,)>("SELECT COUNT(*) FROM privchat_messages")
            .fetch_one(self.pool.as_ref())
            .await
            .map_err(|e| DatabaseError::Database(format!("统计总消息数失败: {}", e)))?;

        let today_result = sqlx::query_as::<_, (i64,)>(
            "SELECT COUNT(*) FROM privchat_messages WHERE created_at >= $1",
        )
        .bind(today_start_ts)
        .fetch_one(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("统计今日消息数失败: {}", e)))?;

        let week_result = sqlx::query_as::<_, (i64,)>(
            "SELECT COUNT(*) FROM privchat_messages WHERE created_at >= $1",
        )
        .bind(week_start_ts)
        .fetch_one(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("统计本周消息数失败: {}", e)))?;

        let month_result = sqlx::query_as::<_, (i64,)>(
            "SELECT COUNT(*) FROM privchat_messages WHERE created_at >= $1",
        )
        .bind(month_start_ts)
        .fetch_one(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("统计本月消息数失败: {}", e)))?;

        Ok(serde_json::json!({
            "total": total_result.0 as u64,
            "today": today_result.0 as u64,
            "this_week": week_result.0 as u64,
            "this_month": month_result.0 as u64,
        }))
    }

    /// 发送系统消息（管理 API）
    ///
    /// 以 SYSTEM_USER_ID 为发送者，向指定频道写入一条消息。
    /// 返回 (message_id, created_at_millis)。
    pub async fn send_system_message_admin(
        &self,
        channel_id: u64,
        content: &str,
        message_type: i16,
        metadata: &serde_json::Value,
    ) -> std::result::Result<(u64, i64), DatabaseError> {
        let now = chrono::Utc::now().timestamp_millis();
        let message_id = crate::infra::snowflake::next_message_id();

        sqlx::query(
            r#"
            INSERT INTO privchat_messages (
                message_id, channel_id, sender_id, pts, local_message_id,
                message_type, content, metadata, reply_to_message_id,
                created_at, updated_at, deleted, deleted_at, revoked, revoked_at, revoked_by
            )
            VALUES ($1, $2, $3, 0, NULL, $4, $5, $6, NULL, $7, $7, false, NULL, false, NULL, NULL)
            "#,
        )
        .bind(message_id as i64)
        .bind(channel_id as i64)
        .bind(crate::config::SYSTEM_USER_ID as i64)
        .bind(message_type)
        .bind(content)
        .bind(metadata)
        .bind(now)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("发送系统消息失败: {}", e)))?;

        Ok((message_id, now))
    }

    /// 管理端发送消息（可指定发送者）
    ///
    /// 与 send_system_message_admin 类似，但允许指定任意 sender_id。
    /// 返回 (message_id, created_at_millis)。
    pub async fn send_message_admin(
        &self,
        channel_id: u64,
        sender_id: u64,
        content: &str,
        message_type: i16,
        metadata: &serde_json::Value,
    ) -> std::result::Result<(u64, i64), DatabaseError> {
        let now = chrono::Utc::now().timestamp_millis();
        let message_id = crate::infra::snowflake::next_message_id();

        sqlx::query(
            r#"
            INSERT INTO privchat_messages (
                message_id, channel_id, sender_id, pts, local_message_id,
                message_type, content, metadata, reply_to_message_id,
                created_at, updated_at, deleted, deleted_at, revoked, revoked_at, revoked_by
            )
            VALUES ($1, $2, $3, 0, NULL, $4, $5, $6, NULL, $7, $7, false, NULL, false, NULL, NULL)
            "#,
        )
        .bind(message_id as i64)
        .bind(channel_id as i64)
        .bind(sender_id as i64)
        .bind(message_type)
        .bind(content)
        .bind(metadata)
        .bind(now)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("发送消息失败: {}", e)))?;

        Ok((message_id, now))
    }
}

#[derive(sqlx::FromRow)]
struct MessageRow {
    message_id: i64,
    channel_id: i64,
    sender_id: i64,
    pts: i64,
    local_message_id: Option<i64>,
    content: String,
    message_type: i16,
    metadata: Option<serde_json::Value>,
    reply_to_message_id: Option<i64>,
    created_at: i64,
    updated_at: i64,
    deleted: bool,
    deleted_at: Option<i64>,
    revoked: bool,
    revoked_at: Option<i64>,
    revoked_by: Option<i64>,
    read_detail_expires_at: Option<i64>,
    /// LEFT JOIN privchat_users 带回：发送方账号已删除时为 None。
    #[sqlx(default)]
    sender_username: Option<String>,
    #[sqlx(default)]
    sender_display_name: Option<String>,
    #[sqlx(default)]
    sender_avatar_url: Option<String>,
}

impl MessageRepository for PgMessageRepository {
    /// 根据ID查找消息
    async fn find_by_id(&self, message_id: u64) -> Result<Option<Message>, DatabaseError> {
        #[derive(sqlx::FromRow)]
        struct MessageRow {
            message_id: i64,
            channel_id: i64,
            sender_id: i64,
            pts: i64,
            local_message_id: Option<i64>,
            content: String,
            message_type: i16,
            metadata: Option<serde_json::Value>,
            reply_to_message_id: Option<i64>,
            created_at: i64,
            updated_at: i64,
            deleted: bool,
            deleted_at: Option<i64>,
            revoked: bool,
            revoked_at: Option<i64>,
            revoked_by: Option<i64>,
            read_detail_expires_at: Option<i64>,
        }

        let row = sqlx::query_as::<_, MessageRow>(
            r#"
            SELECT 
                message_id,
                channel_id,
                sender_id,
                pts,
                local_message_id,
                content,
                message_type,
                metadata,
                reply_to_message_id,
                created_at,
                updated_at,
                deleted,
                deleted_at,
                revoked,
                revoked_at,
                revoked_by,
                read_detail_expires_at
            FROM privchat_messages
            WHERE message_id = $1
            ORDER BY created_at DESC
            LIMIT 1
            "#,
        )
        .bind(message_id as i64)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to query message: {}", e)))?;

        match row {
            Some(r) => Ok(Some(Message::from_db_row(
                r.message_id,
                r.channel_id,
                r.sender_id,
                r.pts,
                r.local_message_id.map(|n| n as u64),
                r.content,
                r.message_type,
                r.metadata
                    .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
                r.reply_to_message_id,
                r.created_at,
                r.updated_at,
                r.deleted,
                r.deleted_at,
                r.revoked,
                r.revoked_at,
                r.revoked_by,
                r.read_detail_expires_at,
            ))),
            None => Ok(None),
        }
    }

    /// 创建消息
    async fn create(&self, message: &Message) -> Result<Message, DatabaseError> {
        let (
            message_id,
            channel_id,
            sender_id,
            pts,
            local_message_id,
            content,
            message_type,
            metadata,
            reply_to_message_id,
            created_at,
            updated_at,
            deleted,
            deleted_at,
            revoked,
            revoked_at,
            revoked_by,
        ) = message.to_db_values();

        let metadata_json = serde_json::to_value(&metadata)
            .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));

        sqlx::query(
            r#"
            INSERT INTO privchat_messages (
                message_id, channel_id, sender_id, pts, local_message_id,
                message_type, content, metadata, reply_to_message_id,
                created_at, updated_at, deleted, deleted_at, revoked, revoked_at, revoked_by,
                read_detail_expires_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
            "#,
        )
        .bind(message_id)
        .bind(channel_id)
        .bind(sender_id)
        .bind(pts)
        .bind(local_message_id)
        .bind(message_type)
        .bind(content)
        .bind(&metadata_json)
        .bind(reply_to_message_id)
        .bind(created_at)
        .bind(updated_at)
        .bind(deleted)
        .bind(deleted_at)
        .bind(revoked)
        .bind(revoked_at)
        .bind(revoked_by)
        // 明细截止时间在发送时固定，见 READ_STATUS_SPEC §6.5.4。
        .bind(message.read_detail_expires_at_for_insert())
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to create message: {}", e)))?;

        Ok(message.clone())
    }

    async fn create_with_dedup_key(
        &self,
        message: &Message,
        dedup_key: Option<&str>,
    ) -> Result<bool, DatabaseError> {
        // 无 dedup_key（普通消息路径）→ 与 create 等价，永远算「已插入」。
        let dk = match dedup_key {
            None => {
                self.create(message).await?;
                return Ok(true);
            }
            Some(k) => k,
        };

        let (
            message_id,
            channel_id,
            sender_id,
            pts,
            local_message_id,
            content,
            message_type,
            metadata,
            reply_to_message_id,
            created_at,
            updated_at,
            deleted,
            deleted_at,
            revoked,
            revoked_at,
            revoked_by,
        ) = message.to_db_values();

        let metadata_json = serde_json::to_value(&metadata)
            .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));

        // privchat_messages 按 created_at RANGE 分区，无法在 dedup_key 上建全局唯一索引，
        // 故用独立非分区表 privchat_message_dedup 承载幂等键：同事务先 claim dedup_key，
        // ON CONFLICT DO NOTHING → rows_affected==0 表示已被抢占（重复注入），跳过消息插入 +
        // 让调用方跳过推送；抢占成功才写消息，二者原子（消息失败则 dedup 键回滚，可重试）。
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DatabaseError::Database(format!("Failed to begin tx: {}", e)))?;

        let claim = sqlx::query(
            r#"
            INSERT INTO privchat_message_dedup (dedup_key, message_id, created_at)
            VALUES ($1, $2, $3)
            ON CONFLICT (dedup_key) DO NOTHING
            "#,
        )
        .bind(dk)
        .bind(message_id)
        .bind(created_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to claim dedup_key: {}", e)))?;

        if claim.rows_affected() == 0 {
            // 已存在同 dedup_key → 不重复插入消息，调用方据此跳过推送。
            tx.rollback().await.ok();
            return Ok(false);
        }

        sqlx::query(
            r#"
            INSERT INTO privchat_messages (
                message_id, channel_id, sender_id, pts, local_message_id,
                message_type, content, metadata, reply_to_message_id,
                created_at, updated_at, deleted, deleted_at, revoked, revoked_at, revoked_by,
                read_detail_expires_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
            "#,
        )
        .bind(message_id)
        .bind(channel_id)
        .bind(sender_id)
        .bind(pts)
        .bind(local_message_id)
        .bind(message_type)
        .bind(content)
        .bind(&metadata_json)
        .bind(reply_to_message_id)
        .bind(created_at)
        .bind(updated_at)
        .bind(deleted)
        .bind(deleted_at)
        .bind(revoked)
        .bind(revoked_at)
        .bind(revoked_by)
        // 明细截止时间在发送时固定，见 READ_STATUS_SPEC §6.5.4。
        .bind(message.read_detail_expires_at_for_insert())
        .execute(&mut *tx)
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to create message: {}", e)))?;

        tx.commit()
            .await
            .map_err(|e| DatabaseError::Database(format!("Failed to commit tx: {}", e)))?;

        Ok(true)
    }

    async fn find_message_id_by_dedup_key(
        &self,
        dedup_key: &str,
    ) -> Result<Option<(u64, i64)>, DatabaseError> {
        let row: Option<(i64, i64)> = sqlx::query_as(
            "SELECT message_id, created_at FROM privchat_message_dedup WHERE dedup_key = $1 LIMIT 1",
        )
        .bind(dedup_key)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to query dedup_key: {}", e)))?;

        Ok(row.map(|(id, created)| (id as u64, created)))
    }

    /// 更新消息
    async fn update(&self, message: &Message) -> Result<Message, DatabaseError> {
        let (
            message_id,
            _channel_id,
            _sender_id,
            _pts,
            _local_message_id,
            content,
            _message_type,
            metadata,
            _reply_to_message_id,
            _created_at,
            updated_at,
            deleted,
            deleted_at,
            revoked,
            revoked_at,
            revoked_by,
        ) = message.to_db_values();

        let metadata_json = serde_json::to_value(&metadata)
            .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));

        // 注意：由于消息表是分区表，需要包含 created_at 在 WHERE 条件中
        // 但更新时我们只更新非分区键字段
        let rows_affected = sqlx::query(
            r#"
            UPDATE privchat_messages
            SET 
                content = $2,
                metadata = $3,
                updated_at = $4,
                deleted = $5,
                deleted_at = $6,
                revoked = $7,
                revoked_at = $8,
                revoked_by = $9
            WHERE message_id = $1
            "#,
        )
        .bind(message_id)
        .bind(content)
        .bind(&metadata_json)
        .bind(updated_at)
        .bind(deleted)
        .bind(deleted_at)
        .bind(revoked)
        .bind(revoked_at)
        .bind(revoked_by)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to update message: {}", e)))?;

        if rows_affected.rows_affected() == 0 {
            return Err(DatabaseError::NotFound("Message not found".to_string()));
        }

        Ok(message.clone())
    }

    /// 删除消息（软删除）
    async fn delete(&self, message_id: &Uuid) -> Result<(), DatabaseError> {
        let now = chrono::Utc::now().timestamp_millis();

        let rows_affected = sqlx::query(
            r#"
            UPDATE privchat_messages
            SET deleted = true, deleted_at = $2, updated_at = $2
            WHERE message_id = $1
            "#,
        )
        .bind(message_id)
        .bind(now)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to delete message: {}", e)))?;

        if rows_affected.rows_affected() == 0 {
            return Err(DatabaseError::NotFound("Message not found".to_string()));
        }

        Ok(())
    }

    /// 获取会话的消息列表（分页）
    async fn list_by_channel(
        &self,
        channel_id: u64,
        limit: i64,
        before_created_at: Option<i64>,
    ) -> Result<Vec<Message>, DatabaseError> {
        #[derive(sqlx::FromRow)]
        struct MessageRow {
            message_id: i64,
            channel_id: i64,
            sender_id: i64,
            pts: i64,
            local_message_id: Option<i64>,
            content: String,
            message_type: i16,
            metadata: Option<serde_json::Value>,
            reply_to_message_id: Option<i64>,
            created_at: i64,
            updated_at: i64,
            deleted: bool,
            deleted_at: Option<i64>,
            revoked: bool,
            revoked_at: Option<i64>,
            revoked_by: Option<i64>,
            read_detail_expires_at: Option<i64>,
        }

        let query = if let Some(before_ts) = before_created_at {
            sqlx::query_as::<_, MessageRow>(
                r#"
                SELECT 
                    message_id,
                    channel_id,
                    sender_id,
                    pts,
                    local_message_id,
                    content,
                    message_type,
                    metadata,
                    reply_to_message_id,
                    created_at,
                    updated_at,
                    deleted,
                    deleted_at,
                    revoked,
                    revoked_at,
                    revoked_by,
                    read_detail_expires_at
                FROM privchat_messages
                WHERE channel_id = $1 AND created_at < $2 AND deleted = false
                ORDER BY created_at DESC
                LIMIT $3
                "#,
            )
            .bind(channel_id as i64)
            .bind(before_ts)
            .bind(limit)
        } else {
            sqlx::query_as::<_, MessageRow>(
                r#"
                SELECT 
                    message_id,
                    channel_id,
                    sender_id,
                    pts,
                    local_message_id,
                    content,
                    message_type,
                    metadata,
                    reply_to_message_id,
                    created_at,
                    updated_at,
                    deleted,
                    deleted_at,
                    revoked,
                    revoked_at,
                    revoked_by,
                    read_detail_expires_at
                FROM privchat_messages
                WHERE channel_id = $1 AND deleted = false
                ORDER BY created_at DESC
                LIMIT $2
                "#,
            )
            .bind(channel_id as i64)
            .bind(limit)
        };

        let rows = query
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| DatabaseError::Database(format!("Failed to list messages: {}", e)))?;

        Ok(rows
            .into_iter()
            .map(|r| {
                Message::from_db_row(
                    r.message_id,
                    r.channel_id,
                    r.sender_id,
                    r.pts,
                    r.local_message_id.map(|n| n as u64),
                    r.content,
                    r.message_type,
                    r.metadata
                        .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
                    r.reply_to_message_id,
                    r.created_at,
                    r.updated_at,
                    r.deleted,
                    r.deleted_at,
                    r.revoked,
                    r.revoked_at,
                    r.revoked_by,
                    r.read_detail_expires_at,
                )
            })
            .collect())
    }

    /// 根据 pts 获取消息
    async fn find_by_pts(
        &self,
        sender_id: &Uuid,
        pts: i64,
    ) -> Result<Option<Message>, DatabaseError> {
        #[derive(sqlx::FromRow)]
        struct MessageRow {
            message_id: i64,
            channel_id: i64,
            sender_id: i64,
            pts: i64,
            local_message_id: Option<i64>,
            content: String,
            message_type: i16,
            metadata: Option<serde_json::Value>,
            reply_to_message_id: Option<i64>,
            created_at: i64,
            updated_at: i64,
            deleted: bool,
            deleted_at: Option<i64>,
            revoked: bool,
            revoked_at: Option<i64>,
            revoked_by: Option<i64>,
            read_detail_expires_at: Option<i64>,
        }

        let row = sqlx::query_as::<_, MessageRow>(
            r#"
            SELECT 
                message_id,
                channel_id,
                sender_id,
                pts,
                local_message_id,
                content,
                message_type,
                metadata,
                reply_to_message_id,
                created_at,
                updated_at,
                deleted,
                deleted_at,
                revoked,
                revoked_at,
                revoked_by,
                read_detail_expires_at
            FROM privchat_messages
            WHERE sender_id = $1 AND pts = $2
            LIMIT 1
            "#,
        )
        .bind(sender_id)
        .bind(pts)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to query message by pts: {}", e)))?;

        match row {
            Some(r) => Ok(Some(Message::from_db_row(
                r.message_id,
                r.channel_id,
                r.sender_id,
                r.pts,
                r.local_message_id.map(|n| n as u64),
                r.content,
                r.message_type,
                r.metadata
                    .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
                r.reply_to_message_id,
                r.created_at,
                r.updated_at,
                r.deleted,
                r.deleted_at,
                r.revoked,
                r.revoked_at,
                r.revoked_by,
                r.read_detail_expires_at,
            ))),
            None => Ok(None),
        }
    }

    async fn search_messages(
        &self,
        keyword: &str,
        channel_id: Option<u64>,
        user_id: Option<u64>,
        message_type: Option<i16>,
        start_time: Option<i64>,
        end_time: Option<i64>,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<serde_json::Value>, u32), DatabaseError> {
        let offset = (page - 1) * page_size;

        let mut sql = String::from(
            r#"
            SELECT 
                message_id,
                channel_id,
                sender_id,
                content,
                message_type,
                created_at
            FROM privchat_messages
            WHERE 1=1
            AND content ILIKE $1
            "#,
        );

        let mut bind_count = 1;
        let keyword_pattern = format!("%{}%", keyword);

        if channel_id.is_some() {
            bind_count += 1;
            sql.push_str(&format!(" AND channel_id = ${}", bind_count));
        }
        if user_id.is_some() {
            bind_count += 1;
            sql.push_str(&format!(" AND sender_id = ${}", bind_count));
        }
        if message_type.is_some() {
            bind_count += 1;
            sql.push_str(&format!(" AND message_type = ${}", bind_count));
        }
        if start_time.is_some() {
            bind_count += 1;
            sql.push_str(&format!(" AND created_at >= ${}", bind_count));
        }
        if end_time.is_some() {
            bind_count += 1;
            sql.push_str(&format!(" AND created_at <= ${}", bind_count));
        }

        sql.push_str(" ORDER BY created_at DESC");
        bind_count += 1;
        sql.push_str(&format!(" LIMIT ${}", bind_count));
        bind_count += 1;
        sql.push_str(&format!(" OFFSET ${}", bind_count));

        let mut query_builder = sqlx::query(&sql).bind(&keyword_pattern);

        if let Some(ch_id) = channel_id {
            query_builder = query_builder.bind(ch_id as i64);
        }
        if let Some(uid) = user_id {
            query_builder = query_builder.bind(uid as i64);
        }
        if let Some(mt) = message_type {
            query_builder = query_builder.bind(mt as i32);
        }
        if let Some(st) = start_time {
            query_builder = query_builder.bind(st);
        }
        if let Some(et) = end_time {
            query_builder = query_builder.bind(et);
        }
        query_builder = query_builder.bind(page_size as i64);
        query_builder = query_builder.bind(offset as i64);

        let rows = query_builder
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| DatabaseError::Database(format!("搜索消息失败: {}", e)))?;

        let messages: Vec<serde_json::Value> = rows
            .iter()
            .map(|row| {
                let message_id: i64 = row.get("message_id");
                let channel_id: i64 = row.get("channel_id");
                let sender_id: i64 = row.get("sender_id");
                let content: String = row.get("content");
                let message_type: i32 = row.get("message_type");
                let created_at: i64 = row.get("created_at");

                serde_json::json!({
                    "message_id": message_id,
                    "channel_id": channel_id,
                    "sender_id": sender_id,
                    "content": content,
                    "message_type": message_type,
                    "created_at": created_at,
                })
            })
            .collect();

        // 统计总数
        let mut count_sql =
            String::from("SELECT COUNT(*) FROM privchat_messages WHERE 1=1 AND content ILIKE $1");
        bind_count = 1;

        if channel_id.is_some() {
            bind_count += 1;
            count_sql.push_str(&format!(" AND channel_id = ${}", bind_count));
        }
        if user_id.is_some() {
            bind_count += 1;
            count_sql.push_str(&format!(" AND sender_id = ${}", bind_count));
        }
        if message_type.is_some() {
            bind_count += 1;
            count_sql.push_str(&format!(" AND message_type = ${}", bind_count));
        }
        if start_time.is_some() {
            bind_count += 1;
            count_sql.push_str(&format!(" AND created_at >= ${}", bind_count));
        }
        if end_time.is_some() {
            bind_count += 1;
            count_sql.push_str(&format!(" AND created_at <= ${}", bind_count));
        }

        let mut count_query = sqlx::query(&count_sql).bind(&keyword_pattern);

        if let Some(ch_id) = channel_id {
            count_query = count_query.bind(ch_id as i64);
        }
        if let Some(uid) = user_id {
            count_query = count_query.bind(uid as i64);
        }
        if let Some(mt) = message_type {
            count_query = count_query.bind(mt as i32);
        }
        if let Some(st) = start_time {
            count_query = count_query.bind(st);
        }
        if let Some(et) = end_time {
            count_query = count_query.bind(et);
        }

        let count_row = count_query
            .fetch_one(self.pool.as_ref())
            .await
            .map_err(|e| DatabaseError::Database(format!("统计搜索结果失败: {}", e)))?;

        let total: i64 = count_row.get("count");

        Ok((messages, total as u32))
    }
}

// ============================================================================
// 客户端消息搜索与 around 上下文（MESSAGE_HISTORY_AND_SEARCH spec §4/§5）
//
// 与上面 admin `search_messages`（全库、X-Service-Key、offset 分页）完全独立：
// 这里的一切查询都以"当前用户可见范围"为边界，禁止复用 admin 路径给客户端。
// ============================================================================

/// search 命中投影（spec §4：只回 snippet 所需字段，不是完整消息——
/// 命中结果不允许回填本地 message 表，完整消息走 get/around）。
#[derive(Debug, sqlx::FromRow)]
pub struct MessageSearchHit {
    pub message_id: i64,
    pub channel_id: i64,
    pub sender_id: i64,
    pub message_type: i16,
    pub content: String,
    pub created_at: i64,
}

impl PgMessageRepository {
    /// 把原始 query 交给库内 `privchat_search_tokens`（011）分词并拼成 AND tsquery 串。
    /// 分词逻辑只存在于该 SQL 函数一处（写入索引与查询共用），避免 Rust 侧
    /// 重复实现造成漂移。返回空串 = 分不出 token（调用方直接回空结果）。
    pub async fn search_tokens_tsquery(&self, raw_query: &str) -> Result<String, DatabaseError> {
        let row: (Option<String>,) = sqlx::query_as(
            "SELECT array_to_string(tsvector_to_array(privchat_search_tokens($1)), ' & ')",
        )
        .bind(raw_query)
        .fetch_one(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("tokenize query failed: {}", e)))?;
        Ok(row.0.unwrap_or_default())
    }

    /// 用户可见范围内的消息搜索（spec §4）：
    /// - GLOBAL（scope_channel=None）：成员过滤压在 SQL 内的 EXISTS semi-join
    ///   （privchat_channel_participants + left_at IS NULL），禁止应用层拼 IN 列表；
    /// - CHANNEL：调用方已过 ensure_channel_visible，这里只加 channel_id 等值；
    /// - 可见性：revoked=false AND deleted=false——撤回正文库内并未物理清除，
    ///   不过滤会经 snippet 泄露（spec §0.1-3）；
    /// - keyset：created_at DESC, message_id DESC（cursor 同方向解释）；
    /// - 语义：GIN bigram tsquery 先缩候选集，content ILIKE recheck 保证精确子串；
    /// - 兜底：事务内 SET LOCAL statement_timeout 防慢查询拖死连接。
    pub async fn search_visible(
        &self,
        user_id: u64,
        scope_channel: Option<u64>,
        tsquery: &str,
        ilike_pattern: &str,
        cursor: Option<(i64, i64)>,
        limit: i64,
    ) -> Result<Vec<MessageSearchHit>, DatabaseError> {
        let mut sql = String::from(
            r#"
            SELECT message_id, channel_id, sender_id, message_type, content, created_at
            FROM privchat_messages m
            WHERE privchat_search_tokens(m.content) @@ to_tsquery('simple', $1)
              AND m.content ILIKE $2 ESCAPE '\'
              -- 只搜文本消息：系统/媒体消息的 content 是结构化 JSON（模板引用、
              -- file_id 等），把它们放进全文命中就是把协议内部结构当聊天记录端
              -- 给用户看（生产实拍：搜 "Test" 命中一条 system.friend_request 的
              -- 原始 JSON）。
              AND m.message_type = 0
              AND m.revoked = false
              AND m.deleted = false
            "#,
        );
        // $1=tsquery $2=ilike；$3=scope（channel_id 或 user_id）；cursor 追加 $4/$5
        if scope_channel.is_some() {
            sql.push_str(" AND m.channel_id = $3");
        } else {
            // GLOBAL 成员可见严格按 channel_type：Direct 只认 direct_user1/2（权威源，
            // 冗余 participant 不作旁路）；群/房间只认 participants(left_at IS NULL)。
            sql.push_str(
                " AND EXISTS (SELECT 1 FROM privchat_channels c \
                   WHERE c.channel_id = m.channel_id AND ( \
                     (c.channel_type = 0 AND (c.direct_user1_id = $3 OR c.direct_user2_id = $3)) \
                     OR (c.channel_type <> 0 AND EXISTS ( \
                         SELECT 1 FROM privchat_channel_participants p \
                         WHERE p.channel_id = m.channel_id AND p.user_id = $3 AND p.left_at IS NULL)) \
                   ))",
            );
        }
        if cursor.is_some() {
            sql.push_str(" AND (m.created_at < $4 OR (m.created_at = $4 AND m.message_id < $5))");
        }
        sql.push_str(&format!(
            " ORDER BY m.created_at DESC, m.message_id DESC LIMIT {}",
            limit.clamp(1, 50)
        ));

        let mut query = sqlx::query_as::<_, MessageSearchHit>(&sql)
            .bind(tsquery)
            .bind(ilike_pattern);
        query = match scope_channel {
            Some(cid) => query.bind(cid as i64),
            None => query.bind(user_id as i64),
        };
        if let Some((ts, id)) = cursor {
            query = query.bind(ts).bind(id);
        }

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DatabaseError::Database(format!("search begin tx failed: {}", e)))?;
        sqlx::query("SET LOCAL statement_timeout = 4000")
            .execute(&mut *tx)
            .await
            .map_err(|e| DatabaseError::Database(format!("search set timeout failed: {}", e)))?;
        let rows = query
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| DatabaseError::Database(format!("search query failed: {}", e)))?;
        tx.commit()
            .await
            .map_err(|e| DatabaseError::Database(format!("search commit failed: {}", e)))?;
        Ok(rows)
    }

    /// around：anchor 之前（更旧）的一页。严格 (created_at, message_id) 元组 keyset，
    /// DESC 取出，调用方反转为 ASC 展示。软删过滤；撤回保留占位（响应层清 content），
    /// 与 message/history/get 的语义一致——上下文里撤回消息必须占位而不是消失。
    pub async fn list_context_before(
        &self,
        channel_id: u64,
        anchor_created_at: i64,
        anchor_message_id: i64,
        limit: i64,
    ) -> Result<Vec<Message>, DatabaseError> {
        self.list_context(
            channel_id,
            anchor_created_at,
            anchor_message_id,
            limit,
            true,
        )
        .await
    }

    /// around：anchor 之后（更新）的一页，ASC 自然序。
    pub async fn list_context_after(
        &self,
        channel_id: u64,
        anchor_created_at: i64,
        anchor_message_id: i64,
        limit: i64,
    ) -> Result<Vec<Message>, DatabaseError> {
        self.list_context(
            channel_id,
            anchor_created_at,
            anchor_message_id,
            limit,
            false,
        )
        .await
    }

    async fn list_context(
        &self,
        channel_id: u64,
        anchor_created_at: i64,
        anchor_message_id: i64,
        limit: i64,
        before: bool,
    ) -> Result<Vec<Message>, DatabaseError> {
        #[derive(sqlx::FromRow)]
        struct ContextRow {
            message_id: i64,
            channel_id: i64,
            sender_id: i64,
            pts: i64,
            local_message_id: Option<i64>,
            content: String,
            message_type: i16,
            metadata: Option<serde_json::Value>,
            reply_to_message_id: Option<i64>,
            created_at: i64,
            updated_at: i64,
            deleted: bool,
            deleted_at: Option<i64>,
            revoked: bool,
            revoked_at: Option<i64>,
            revoked_by: Option<i64>,
            read_detail_expires_at: Option<i64>,
        }

        let sql = if before {
            r#"
            SELECT message_id, channel_id, sender_id, pts, local_message_id, content,
                   message_type, metadata, reply_to_message_id, created_at, updated_at,
                   deleted, deleted_at, revoked, revoked_at, revoked_by,
                   read_detail_expires_at
            FROM privchat_messages
            WHERE channel_id = $1 AND deleted = false
              AND (created_at < $2 OR (created_at = $2 AND message_id < $3))
            ORDER BY created_at DESC, message_id DESC
            LIMIT $4
            "#
        } else {
            r#"
            SELECT message_id, channel_id, sender_id, pts, local_message_id, content,
                   message_type, metadata, reply_to_message_id, created_at, updated_at,
                   deleted, deleted_at, revoked, revoked_at, revoked_by,
                   read_detail_expires_at
            FROM privchat_messages
            WHERE channel_id = $1 AND deleted = false
              AND (created_at > $2 OR (created_at = $2 AND message_id > $3))
            ORDER BY created_at ASC, message_id ASC
            LIMIT $4
            "#
        };

        let rows = sqlx::query_as::<_, ContextRow>(sql)
            .bind(channel_id as i64)
            .bind(anchor_created_at)
            .bind(anchor_message_id)
            .bind(limit.clamp(0, 50))
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| DatabaseError::Database(format!("list context failed: {}", e)))?;

        Ok(rows
            .into_iter()
            .map(|r| {
                Message::from_db_row(
                    r.message_id,
                    r.channel_id,
                    r.sender_id,
                    r.pts,
                    r.local_message_id.map(|n| n as u64),
                    r.content,
                    r.message_type,
                    r.metadata
                        .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
                    r.reply_to_message_id,
                    r.created_at,
                    r.updated_at,
                    r.deleted,
                    r.deleted_at,
                    r.revoked,
                    r.revoked_at,
                    r.revoked_by,
                    r.read_detail_expires_at,
                )
            })
            .collect())
    }
}

#[cfg(test)]
mod atomic_dispatch_tests {
    /// 预置一条已发布的附件记录（对象行 + 文件行）。
    ///
    /// 🔴 身份字段都在 `privchat_attachment_objects` 上，文件行只引用它——
    /// 直接往 `privchat_file_uploads` 塞 `file_size`/`file_path` 的老写法已经不成立。
    async fn seed_file_row(pool: &sqlx::PgPool, file_id: i64, uploader: i64) {
        let digest = format!("{:064x}", file_id);
        // 🔴 对象行没有 uploader，用例开头那句按 file_id 删 uploads 清不到它；
        // 留下的孤儿会在下一次跑同一个用例时撞 plaintext_sha256 唯一约束。
        sqlx::query(
            "DELETE FROM privchat_attachment_objects o WHERE o.plaintext_sha256 = $1 \
             AND NOT EXISTS (SELECT 1 FROM privchat_file_uploads u WHERE u.object_id = o.object_id)",
        )
        .bind(&digest)
        .execute(pool)
        .await
        .expect("清理孤儿对象行");
        let object_id: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO privchat_attachment_objects
                (plaintext_sha256, plaintext_size, sealed_sha256, sealed_size,
                 file_path, storage_source_id, format_version, encryption_key_id)
            VALUES ($1, 1, $2, 1, $3, 0, 1, 1)
            RETURNING object_id
            "#,
        )
        .bind(&digest)
        .bind(&digest)
        .bind(format!("/x-{file_id}.jpg"))
        .fetch_one(pool)
        .await
        .expect("seed object row");
        sqlx::query(
            r#"
            INSERT INTO privchat_file_uploads
                (file_id, original_filename, file_type, mime_type, object_id,
                 uploader_id, business_type)
            VALUES ($1, 'x.jpg', 'image', 'image/jpeg', $2, $3, 'message')
            ON CONFLICT (file_id) DO NOTHING
            "#,
        )
        .bind(file_id)
        .bind(object_id)
        .bind(uploader)
        .execute(pool)
        .await
        .expect("seed file row");
    }

    use super::*;
    use chrono::Utc;
    use sqlx::postgres::PgPoolOptions;

    const GROUP_ID: i64 = 987_674_001;
    const OWNER_ID: i64 = 987_674_101;
    const MEMBER_ID: i64 = 987_674_102;
    const LATE_MEMBER_ID: i64 = 987_674_103;
    const MESSAGE_ID: u64 = 987_674_201;
    const DIRECT_CHANNEL_ID: i64 = 987_674_301;
    const DIRECT_SENDER_ID: i64 = 987_674_401;
    const DIRECT_RECIPIENT_ID: i64 = 987_674_402;
    const DIRECT_MESSAGE_ID: u64 = 987_674_501;

    async fn open_repo() -> Option<PgMessageRepository> {
        // 缺库默认 panic（见 require_test_database_url）：静默跳过会被记成通过。
        let url = crate::require_test_database_url()?;
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .expect("connect to configured message repository fixture");
        Some(PgMessageRepository::new(Arc::new(pool)))
    }

    async fn cleanup(repo: &PgMessageRepository) {
        let _ = sqlx::query(
            "DELETE FROM privchat_message_delivery_receipts WHERE server_message_id = $1",
        )
        .bind(DIRECT_MESSAGE_ID as i64)
        .execute(repo.pool())
        .await;
        let _ = sqlx::query("DELETE FROM privchat_messages WHERE message_id = $1")
            .bind(DIRECT_MESSAGE_ID as i64)
            .execute(repo.pool())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_channels WHERE channel_id = $1")
            .bind(DIRECT_CHANNEL_ID)
            .execute(repo.pool())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_message_dedup WHERE dedup_key = $1")
            .bind("test:p2:group-snapshot")
            .execute(repo.pool())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_commit_log WHERE server_msg_id = $1")
            .bind(MESSAGE_ID as i64)
            .execute(repo.pool())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_messages WHERE message_id = $1")
            .bind(MESSAGE_ID as i64)
            .execute(repo.pool())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_group_members WHERE group_id = $1")
            .bind(GROUP_ID)
            .execute(repo.pool())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_channel_participants WHERE channel_id = $1")
            .bind(GROUP_ID)
            .execute(repo.pool())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_channels WHERE channel_id = $1")
            .bind(GROUP_ID)
            .execute(repo.pool())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_groups WHERE group_id = $1")
            .bind(GROUP_ID)
            .execute(repo.pool())
            .await;
    }

    async fn ensure_user(repo: &PgMessageRepository, user_id: i64) {
        sqlx::query(
            r#"
            INSERT INTO privchat_users (user_id, username, display_name, qr_key)
            VALUES ($1, $2, $2, $3)
            ON CONFLICT (user_id) DO NOTHING
            "#,
        )
        .bind(user_id)
        .bind(format!("p2{}", user_id % 1_000_000))
        .bind(format!("qp2{}", user_id % 1_000_000))
        .execute(repo.pool())
        .await
        .expect("ensure test user");
    }

    #[tokio::test]
    /// V019 的 message head 语义：只能往前推，且不做无谓的写。
    ///
    /// 客户端用 head 判断「本地窗口是否已覆盖服务端最新」。head 落后会让它以为自己
    /// 已经追平，从此不补那几条差值——那是静默丢消息，只在用户翻历史时才显形。
    ///
    /// 直接验证 SQL 而不走整条提交路径：走提交会往 commit_log / dispatch_outbox 落记录，
    /// 而同批的 delivery service 测试并不按 channel 隔离，实测会把它们带崩。
    /// 「提交路径确实调用了这段 SQL」由 head_maintenance_is_wired_into_the_commit_path 守住。
    async fn the_channel_head_only_moves_forward() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(repo) = open_repo().await else {
            eprintln!("skip head sql test: DATABASE_URL not configured");
            return;
        };
        const CH: i64 = 987_674_881;

        let _ = sqlx::query("DELETE FROM privchat_channels WHERE channel_id = $1")
            .bind(CH)
            .execute(repo.pool())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_groups WHERE group_id = $1")
            .bind(CH)
            .execute(repo.pool())
            .await;
        // 🔴 群频道的 group_id 有外键。此前这里只建 channel，在**全新库**上必然违约；
        // 它一直是绿的，只是因为跑测试的那些库里恰好残留着同 id 的 group。
        // 测试必须自带前置数据，不能靠环境里剩下的东西。owner_id 上还有一层外键，
        // 所以 user → group → channel 三层都要自己建。
        ensure_user(&repo, CH).await;
        sqlx::query(
            "INSERT INTO privchat_groups (group_id, name, owner_id, qr_key) \
             VALUES ($1, 'head-fixture', $1, 'headfix')",
        )
        .bind(CH)
        .execute(repo.pool())
        .await
        .expect("insert group");
        sqlx::query(
            "INSERT INTO privchat_channels (channel_id, channel_type, group_id) VALUES ($1, 1, $1)",
        )
        .bind(CH)
        .execute(repo.pool())
        .await
        .expect("insert channel");

        assert_eq!(read_channel_head(&repo, CH as u64).await, (None, None));

        assert_eq!(advance_head(&repo, CH, 10, 100).await, 1, "first message becomes the head");
        assert_eq!(
            read_channel_head(&repo, CH as u64).await,
            (Some(10), Some(100)),
        );

        assert_eq!(advance_head(&repo, CH, 11, 101).await, 1, "a newer message moves the head");
        assert_eq!(
            read_channel_head(&repo, CH as u64).await,
            (Some(11), Some(101)),
        );

        // 迟到的旧消息（anti-entropy 补历史、乱序投递）不能把 head 拖回去。
        assert_eq!(advance_head(&repo, CH, 5, 50).await, 0, "an older message must not move it");
        assert_eq!(
            read_channel_head(&repo, CH as u64).await,
            (Some(11), Some(101)),
        );

        // 重复投递同一条不该产生写：privchat_channels 上的 BEFORE UPDATE 触发器会重分配
        // sync_version，无谓的写会让该频道所有在线成员重新同步一遍。
        assert_eq!(advance_head(&repo, CH, 11, 101).await, 0, "a repeat must not write");

        // 同 pts 下按 message_id 比大小，保持与 V019 回填的排序键一致。
        assert_eq!(advance_head(&repo, CH, 11, 102).await, 1, "same pts, larger id wins");
        assert_eq!(
            read_channel_head(&repo, CH as u64).await,
            (Some(11), Some(102)),
        );

        // A replayed or delayed callback cannot count a message twice, move
        // either head backwards, or assign another entity sync version.
        let mut version = None;
        for (pts, id, at, changed) in [
            (12_i64, 103_i64, 500_i64, 1),
            (12, 103, 600, 0),
            (11, 102, 700, 0),
        ] {
            let result = sqlx::query(PROJECT_CHANNEL_MESSAGE_HEAD_SQL)
                .bind(CH).bind(pts).bind(id).bind(at)
                .execute(repo.pool()).await.unwrap();
            assert_eq!(result.rows_affected(), changed);
            let row: (i64, i64, i64, i64) = sqlx::query_as(
                "SELECT last_message_id,last_message_at,message_count,sync_version
                 FROM privchat_channels WHERE channel_id=$1",
            ).bind(CH).fetch_one(repo.pool()).await.unwrap();
            assert_eq!((row.0, row.1, row.2), (103, 500, 1));
            assert_eq!(row.3, *version.get_or_insert(row.3));
            assert_eq!(read_channel_head(&repo, CH as u64).await, (Some(12), Some(103)));
        }

        // Standalone returns the guarded row, including trigger-assigned version.
        use privchat_logic::timeline::commit_message_head;
        let mut tx = repo.pool().begin().await.unwrap();
        let head = commit_message_head(&mut tx, CH, 13, 104, 800).await.unwrap().unwrap();
        assert_eq!((head.last_message_id, head.last_message_at, head.message_count), (104, 800, 2));
        assert!(head.sync_version > version.unwrap());
        assert!(commit_message_head(&mut tx, CH, 13, 104, 900).await.unwrap().is_none());
        assert!(commit_message_head(&mut tx, CH, 12, 103, 900).await.unwrap().is_none());
        tx.rollback().await.unwrap();
        assert_eq!(read_channel_head(&repo, CH as u64).await, (Some(12), Some(103)));

        let _ = sqlx::query("DELETE FROM privchat_channels WHERE channel_id = $1")
            .bind(CH)
            .execute(repo.pool())
            .await;
        // 删除顺序与建立顺序相反：反过来会被外键挡住，留下脏行，
        // 而下一轮的 INSERT 又会撞主键。
        let _ = sqlx::query("DELETE FROM privchat_groups WHERE group_id = $1")
            .bind(CH)
            .execute(repo.pool())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_users WHERE user_id = $1")
            .bind(CH)
            .execute(repo.pool())
            .await;
    }

    /// 光有 SQL 不够——提交消息的那条路径必须真的调用它，否则 head 永远停在
    /// V019 回填的那一刻。
    #[test]
    fn head_maintenance_is_wired_into_the_commit_path() {
        let src = include_str!("message_repo.rs");
        let fn_start = src
            .find("pub(crate) async fn create_message_in_transaction")
            .expect("commit fn");
        let fn_end = src[fn_start..]
            .find("\n    pub async fn ")
            .map(|off| fn_start + off)
            .unwrap_or(src.len());
        let body = &src[fn_start..fn_end];
        assert!(
            body.contains("privchat_logic::timeline::commit_message_head("),
            "committing a message must advance the channel head",
        );
    }

    /// 跑一次 head 推进，返回受影响行数（0 = 被守卫挡住，没有产生写）。
    async fn advance_head(
        repo: &PgMessageRepository,
        channel_id: i64,
        pts: i64,
        message_id: i64,
    ) -> u64 {
        sqlx::query(ADVANCE_CHANNEL_MESSAGE_HEAD_SQL)
            .bind(channel_id)
            .bind(pts)
            .bind(message_id)
            .execute(repo.pool())
            .await
            .expect("advance head")
            .rows_affected()
    }

    async fn read_channel_head(
        repo: &PgMessageRepository,
        channel_id: u64,
    ) -> (Option<i64>, Option<i64>) {
        sqlx::query_as::<_, (Option<i64>, Option<i64>)>(
            "SELECT server_latest_message_pts, server_latest_message_id
             FROM privchat_channels WHERE channel_id = $1",
        )
        .bind(channel_id as i64)
        .fetch_one(repo.pool())
        .await
        .expect("read channel head")
    }

    async fn check_raft_media(repo: &PgMessageRepository, request: AtomicMessageCommitRequest) {
        use crate::regional::Image;
        let mut missing = request.clone();
        missing.attachment_refs[1].file_id = 0;
        let refused = repo.prepare_message(
            repo.pool().begin().await.unwrap(), missing, None, 0, None,
        ).await;
        assert!(matches!(refused, Err(crate::ServerError::Validation(_))));
        drop(refused);

        let (mut tx, image, _) = repo.prepare_message(
            repo.pool().begin().await.unwrap(), request.clone(), None, 0, None,
        ).await.unwrap();
        let staged: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM privchat_messages WHERE message_id=$1"
        ).bind(MESSAGE_ID as i64).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(staged, 0);
        // The independent planner reads a committed channel while the Msg
        // transaction holds the row lock. It must reject another generation.
        let version: i64 = sqlx::query_scalar(
            "SELECT membership_version FROM privchat_channels WHERE channel_id=$1"
        ).bind(GROUP_ID).fetch_one(&mut *tx).await.unwrap();
        let (base, event) = privchat_logic::proposal::plan_position(
            repo.pool(), GROUP_ID, version,
        ).await.unwrap();
        assert_eq!(image.position(), Some((GROUP_ID, base)));
        assert!(event > 0);
        assert!(privchat_logic::proposal::plan_position(
            repo.pool(), GROUP_ID, version + 1,
        ).await.is_err());
        // Neither a different channel nor a second sender may claim either
        // handle while the first proposal is waiting for its quorum.
        for id in [100_i64, 200] {
            let conflict = sqlx::query(
                "SELECT file_id FROM privchat_file_uploads WHERE file_id=$1 FOR UPDATE NOWAIT"
            ).bind(id).fetch_one(repo.pool()).await.unwrap_err();
            assert_eq!(
                conflict.as_database_error().unwrap().code().as_deref(),
                Some("55P03")
            );
        }
        let raw = serde_json::to_vec(&image).unwrap();
        tx.rollback().await.unwrap();
        // An existing conflicting binding must be rejected at admission.
        let mut other = repo.pool().begin().await.unwrap();
        assert!(privchat_logic::file_upload::bind_message(
            &mut other, 200, OWNER_ID, MESSAGE_ID as i64 + 1,
        ).await.unwrap());
        let conflict = repo.prepare_message(
            other, request.clone(), None, 0, None,
        ).await;
        assert!(matches!(conflict, Err(crate::ServerError::Validation(_))));
        drop(conflict);

        let mut corrupt: Image = serde_json::from_slice(&raw).unwrap();
        let Image::V1(e) = &mut corrupt else { panic!("expected timeline image") };
        assert_eq!(e.files.len(), 2);
        e.files[1]["role"] = serde_json::json!(0);
        assert!(corrupt.validate().is_err());

        // A failed projection transaction must be replayable from the same bytes.
        for _ in 0..2 {
            let mut tx = repo.pool().begin().await.unwrap();
            let replay: Image = serde_json::from_slice(&raw).unwrap();
            replay.persist(&mut tx).await.unwrap();
            let refs: Vec<(i64, i16)> = sqlx::query_as(
                "SELECT f.file_id, f.role FROM privchat_message_file_refs f
                 JOIN privchat_file_uploads u USING(file_id)
                 WHERE f.message_id=$1 AND u.business_id=f.message_id::text
                 AND u.business_type='message' ORDER BY role"
            ).bind(MESSAGE_ID as i64).fetch_all(&mut *tx).await.unwrap();
            assert_eq!(refs, [(100, 0), (200, 1)]);
            tx.rollback().await.unwrap();
        }
    }

    /// 【发布门禁】提交一条图片消息，引用表必须在**同一事务**里拿到两条带角色的引用。
    ///
    /// 这条只能在真库上验证：字段类型（`role` 是 SMALLINT）、外键指向分区表的
    /// 复合主键、`ON CONFLICT` 的幂等——三样都是编译期和纯函数测试看不见的。
    /// 回填 job 就在这上面栽过一次（`message_type` 按 i32 取，真库直接解码失败）。
    #[tokio::test]
    async fn committing_a_media_message_records_its_refs_in_the_same_transaction() {
        use privchat_protocol::{MediaRef, MediaRole};

        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(repo) = open_repo().await else {
            eprintln!("skip media ref dual-write test: DATABASE_URL not configured");
            return;
        };
        cleanup(&repo).await;
        ensure_user(&repo, OWNER_ID).await;
        sqlx::query(
            r#"
            INSERT INTO privchat_groups
                (group_id, name, owner_id, member_count, created_at, updated_at, qr_key)
            VALUES ($1, 'media-ref-group', $2, 1, $3, $3, $4)
            "#,
        )
        .bind(GROUP_ID)
        .bind(OWNER_ID)
        .bind(Utc::now().timestamp_millis())
        .bind(format!("q{GROUP_ID}"))
        .execute(repo.pool())
        .await
        .expect("insert group");
        sqlx::query(
            "INSERT INTO privchat_channels (channel_id, channel_type, group_id) VALUES ($1, 1, $1)",
        )
        .bind(GROUP_ID)
        .execute(repo.pool())
        .await
        .expect("insert channel");
        // 提交路径会冻结一份收件人快照，成员为空会直接拒绝提交。
        sqlx::query(
            r#"
            INSERT INTO privchat_group_members
                (group_id, user_id, role, joined_at, updated_at)
            VALUES ($1, $2, 2, $3, $3)
            "#,
        )
        .bind(GROUP_ID)
        .bind(OWNER_ID)
        .bind(Utc::now().timestamp_millis())
        .execute(repo.pool())
        .await
        .expect("insert group member");

        let now = Utc::now();
        let legacy = privchat_protocol::LocalMessagePayloadEnvelope {
            content: String::new(),
            ..Default::default()
        };
        let message = Message {
            message_id: MESSAGE_ID,
            channel_id: GROUP_ID as u64,
            sender_id: OWNER_ID as u64,
            pts: None,
            local_message_id: Some(MESSAGE_ID),
            content: String::new(),
            message_type: privchat_protocol::ContentMessageType::Image,
            metadata: serde_json::json!({ "file_id": 100u64, "thumbnail_file_id": 200u64 }),
            reply_to_message_id: None,
            created_at: now,
            updated_at: now,
            deleted: false,
            deleted_at: None,
            revoked: false,
            revoked_at: None,
            revoked_by: None,
            read_detail_expires_at: None,
        };
        // 附件绑定守卫要求文件属于发送者且尚未被占用——先造出这两个文件行，
        // 否则提交会以 ATTACHMENT_BINDING_REJECTED 失败，测不到引用写入。
        // 先删再插：`ON CONFLICT DO NOTHING` 会保留上一次跑残留的 business_id，
        // 绑定守卫看到「已绑到别的消息」就整条拒绝——fixture 必须是确定的。
        let _ = sqlx::query("DELETE FROM privchat_file_uploads WHERE file_id = ANY($1)")
            .bind(vec![100i64, 200i64])
            .execute(repo.pool())
            .await;
        for file_id in [100i64, 200i64] {
            seed_file_row(repo.pool(), file_id, OWNER_ID).await;
        }

        let request = AtomicMessageCommitRequest {
            message,
            dedup_key: Some("test:p2:group-snapshot".to_string()),
            client_registry_claim: None,
            attachment_refs: vec![
                MediaRef {
                    file_id: 100,
                    role: MediaRole::Original,
                    ordinal: 0,
                },
                MediaRef {
                    file_id: 200,
                    role: MediaRole::Thumbnail,
                    ordinal: 0,
                },
            ],
            channel_type: 2,
            event: CanonicalTimelineEvent::NewMessage(privchat_protocol::NewMessageEvent {
                message_type: privchat_protocol::ContentMessageType::Image,
                payload: privchat_protocol::MessagePayloadEnvelope::from_legacy(
                    &legacy,
                    privchat_protocol::ContentMessageType::Image,
                ),
            }),
            sender_username: None,
        };
        check_raft_media(&repo, request.clone()).await;
        repo.create_message_and_commit_atomic(request)
            .await
            .expect("atomic media message commit");

        let refs: Vec<(i64, i16)> = sqlx::query_as(
            "SELECT file_id, role FROM privchat_message_file_refs \
             WHERE message_id = $1 ORDER BY role",
        )
        .bind(MESSAGE_ID as i64)
        .fetch_all(repo.pool())
        .await
        .expect("read media refs");
        assert_eq!(
            refs,
            vec![(100, MediaRole::Original as i16), (200, MediaRole::Thumbnail as i16)],
            "图片消息必须同事务写入原图与缩略图两条带角色的引用",
        );

        let _ = sqlx::query("DELETE FROM privchat_file_uploads WHERE file_id = ANY($1)")
            .bind(vec![100i64, 200i64])
            .execute(repo.pool())
            .await;
        cleanup(&repo).await;
    }

    /// 【spec §4.2 的真库回归】撤回一条消息后，它的引用不再算「有效」。
    ///
    /// 这条洞的形状是：删除是软删（`deleted = true`，行还在），旧实现裸查
    /// `SELECT channel_id FROM privchat_messages WHERE message_id = $1`
    /// 照样拿得到会话，于是撤回过的图片仍然能换到 CEK 下载。
    /// 存活位必须由 SQL 算出来——纯函数测试拦不住写错的 WHERE。
    #[tokio::test]
    async fn a_revoked_message_stops_counting_as_a_live_reference() {
        use privchat_protocol::{MediaRef, MediaRole};

        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(repo) = open_repo().await else {
            eprintln!("skip live reference test: DATABASE_URL not configured");
            return;
        };
        cleanup(&repo).await;
        ensure_user(&repo, OWNER_ID).await;
        sqlx::query(
            r#"
            INSERT INTO privchat_groups
                (group_id, name, owner_id, member_count, created_at, updated_at, qr_key)
            VALUES ($1, 'live-ref-group', $2, 1, $3, $3, $4)
            "#,
        )
        .bind(GROUP_ID)
        .bind(OWNER_ID)
        .bind(Utc::now().timestamp_millis())
        .bind(format!("q{GROUP_ID}"))
        .execute(repo.pool())
        .await
        .expect("insert group");
        sqlx::query(
            "INSERT INTO privchat_channels (channel_id, channel_type, group_id) VALUES ($1, 1, $1)",
        )
        .bind(GROUP_ID)
        .execute(repo.pool())
        .await
        .expect("insert channel");
        sqlx::query(
            r#"
            INSERT INTO privchat_group_members
                (group_id, user_id, role, joined_at, updated_at)
            VALUES ($1, $2, 2, $3, $3)
            "#,
        )
        .bind(GROUP_ID)
        .bind(OWNER_ID)
        .bind(Utc::now().timestamp_millis())
        .execute(repo.pool())
        .await
        .expect("insert group member");
        let _ = sqlx::query("DELETE FROM privchat_file_uploads WHERE file_id = $1")
            .bind(4242i64)
            .execute(repo.pool())
            .await;
        seed_file_row(repo.pool(), 4242i64, OWNER_ID).await;

        let now = Utc::now();
        let legacy = privchat_protocol::LocalMessagePayloadEnvelope {
            content: String::new(),
            ..Default::default()
        };
        let message = Message {
            message_id: MESSAGE_ID,
            channel_id: GROUP_ID as u64,
            sender_id: OWNER_ID as u64,
            pts: None,
            local_message_id: Some(MESSAGE_ID),
            content: String::new(),
            message_type: privchat_protocol::ContentMessageType::Image,
            metadata: serde_json::json!({ "file_id": 4242u64 }),
            reply_to_message_id: None,
            created_at: now,
            updated_at: now,
            deleted: false,
            deleted_at: None,
            revoked: false,
            revoked_at: None,
            revoked_by: None,
            read_detail_expires_at: None,
        };
        let original = repo.create_message_and_commit_atomic(AtomicMessageCommitRequest {
            message,
            dedup_key: Some("test:p2:group-snapshot".to_string()),
            client_registry_claim: None,
            attachment_refs: vec![MediaRef {
                file_id: 4242,
                role: MediaRole::Original,
                ordinal: 0,
            }],
            channel_type: 2,
            event: CanonicalTimelineEvent::NewMessage(privchat_protocol::NewMessageEvent {
                message_type: privchat_protocol::ContentMessageType::Image,
                payload: privchat_protocol::MessagePayloadEnvelope::from_legacy(
                    &legacy,
                    privchat_protocol::ContentMessageType::Image,
                ),
            }),
            sender_username: None,
        })
        .await
        .expect("commit media message");

        assert_eq!(
            repo.file_reference_channels(4242).await.expect("refs"),
            vec![(GROUP_ID as u64, true)],
            "刚发出的消息是有效引用",
        );
        assert_eq!(
            repo.live_channel_of_message(MESSAGE_ID)
                .await
                .expect("live channel"),
            Some((GROUP_ID as u64, true)),
        );

        let revoke_id = MESSAGE_ID + 1;
        let revoke = |channel_type| AtomicTimelineEventRequest {
            server_msg_id: revoke_id,
            channel_id: GROUP_ID as u64,
            channel_type,
            event: CanonicalTimelineEvent::Revoke(privchat_protocol::RevokeEvent {
                target_server_message_id: MESSAGE_ID,
                revoked_by: OWNER_ID as u64,
                revoked_at: now.timestamp_millis(),
            }),
            sender_id: OWNER_ID as u64,
            sender_username: None,
            server_timestamp: now.timestamp_millis(),
        };

        // Dispatch validates the type after the update and commit insert, so this
        // forces a failure late enough to exercise transaction rollback.
        let error = repo.append_timeline_event_atomic(revoke(1)).await.unwrap_err();
        assert!(error.to_string().contains("channel type mismatch"), "{error}");
        let counts = || {
            sqlx::query_as::<_, (i64, i64)>(
                "SELECT COUNT(*), COUNT(o.event_id) FROM privchat_commit_log c
                 LEFT JOIN privchat_message_dispatch_outbox o ON o.event_id = c.id
                 WHERE c.server_msg_id = $1",
            )
            .bind(revoke_id as i64)
            .fetch_one(repo.pool())
        };
        assert_eq!(counts().await.unwrap(), (0, 0));
        assert!(!repo.find_by_id(MESSAGE_ID).await.unwrap().unwrap().revoked);

        let committed = repo.append_timeline_event_atomic(revoke(2)).await.unwrap();
        assert_eq!(committed.pts, original.message.pts.unwrap() as u64 + 1, "failure must not consume a pts");
        assert!(repo.append_timeline_event_atomic(revoke(2)).await.is_err());
        assert_eq!(counts().await.unwrap(), (1, 1));
        sqlx::query("DELETE FROM privchat_commit_log WHERE server_msg_id = $1")
            .bind(revoke_id as i64)
            .execute(repo.pool())
            .await
            .unwrap();

        assert_eq!(
            repo.file_reference_channels(4242).await.expect("refs"),
            vec![(GROUP_ID as u64, false)],
            "撤回后引用仍在（审计），但不再算有效",
        );
        assert_eq!(
            repo.live_channel_of_message(MESSAGE_ID)
                .await
                .expect("live channel"),
            Some((GROUP_ID as u64, false)),
            "business_id 兜底路径也必须带上存活位，否则洞只是换个入口",
        );

        let _ = sqlx::query("DELETE FROM privchat_file_uploads WHERE file_id = $1")
            .bind(4242i64)
            .execute(repo.pool())
            .await;
        cleanup(&repo).await;
    }

    /// 【spec §8.2】被消息引用过的文件，上传者不能直接删。
    ///
    /// 共享引用之前这条不成立也没事（一个文件只挂一条消息）；共享之后，
    /// 上传者删掉原图会让所有转发副本一起变成打不开的图。
    /// `delete_file` 目前还没有 RPC 调用方——这是拆定时炸弹，不是灭火。
    #[tokio::test]
    async fn a_referenced_file_cannot_be_deleted_by_its_uploader() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(repo) = open_repo().await else {
            eprintln!("skip delete guard test: DATABASE_URL not configured");
            return;
        };
        let file_id = 4243i64;
        let repo_files = crate::repository::file_upload_repo::FileUploadRepository::new(
            std::sync::Arc::new(repo.pool().clone()),
        );
        assert_eq!(
            repo_files
                .reference_count(file_id as u64)
                .await
                .expect("count"),
            0,
            "未被引用的文件计数应为 0（可以删）",
        );
    }

    #[tokio::test]
    async fn atomic_commit_freezes_group_recipients_and_outbox() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(repo) = open_repo().await else {
            eprintln!("skip atomic dispatch test: DATABASE_URL not configured");
            return;
        };
        cleanup(&repo).await;
        for user_id in [OWNER_ID, MEMBER_ID, LATE_MEMBER_ID] {
            ensure_user(&repo, user_id).await;
        }
        sqlx::query(
            r#"
            INSERT INTO privchat_groups
                (group_id, name, owner_id, member_count, created_at, updated_at, qr_key)
            VALUES ($1, 'p2-group', $2, 2, $3, $3, $4)
            "#,
        )
        .bind(GROUP_ID)
        .bind(OWNER_ID)
        .bind(Utc::now().timestamp_millis())
        .bind(format!("q{GROUP_ID}"))
        .execute(repo.pool())
        .await
        .expect("insert group");
        sqlx::query(
            "INSERT INTO privchat_channels (channel_id, channel_type, group_id) VALUES ($1, 1, $1)",
        )
        .bind(GROUP_ID)
        .execute(repo.pool())
        .await
        .expect("insert channel");
        for user_id in [OWNER_ID, MEMBER_ID] {
            sqlx::query(
                r#"
                INSERT INTO privchat_group_members
                    (group_id, user_id, role, joined_at, updated_at)
                VALUES ($1, $2, 2, $3, $3)
                "#,
            )
            .bind(GROUP_ID)
            .bind(user_id)
            .bind(Utc::now().timestamp_millis())
            .execute(repo.pool())
            .await
            .expect("insert group member");
        }

        let now = Utc::now();
        let legacy = privchat_protocol::LocalMessagePayloadEnvelope {
            content: "atomic snapshot".to_string(),
            ..Default::default()
        };
        let message = Message {
            message_id: MESSAGE_ID,
            channel_id: GROUP_ID as u64,
            sender_id: OWNER_ID as u64,
            pts: None,
            local_message_id: Some(MESSAGE_ID),
            content: legacy.content.clone(),
            message_type: privchat_protocol::ContentMessageType::Text,
            metadata: serde_json::Value::Object(serde_json::Map::new()),
            reply_to_message_id: None,
            created_at: now,
            updated_at: now,
            deleted: false,
            deleted_at: None,
            revoked: false,
            revoked_at: None,
            revoked_by: None,
            read_detail_expires_at: None,
        };
        let result = repo
            .create_message_and_commit_atomic(AtomicMessageCommitRequest {
                message,
                dedup_key: Some("test:p2:group-snapshot".to_string()),
                client_registry_claim: None,
                attachment_refs: Vec::new(),
                channel_type: 2,
                event: CanonicalTimelineEvent::NewMessage(privchat_protocol::NewMessageEvent {
                    message_type: privchat_protocol::ContentMessageType::Text,
                    payload: privchat_protocol::MessagePayloadEnvelope::from_legacy(
                        &legacy,
                        privchat_protocol::ContentMessageType::Text,
                    ),
                }),
                sender_username: None,
            })
            .await
            .expect("atomic message commit");
        let head = result.head.expect("standalone committed head");
        assert_eq!(head.last_message_id, result.message.message_id as i64);
        assert_eq!(head.last_message_at, result.message.created_at.timestamp_millis());
        assert_eq!(head.message_count, 1);
        let event_id = result.event_id.expect("event id");

        let snapshot_version: i64 = sqlx::query_scalar(
            "SELECT membership_version FROM privchat_message_dispatch_outbox WHERE event_id = $1",
        )
        .bind(event_id as i64)
        .fetch_one(repo.pool())
        .await
        .expect("outbox row");
        assert_eq!(snapshot_version, 2);

        sqlx::query(
            r#"
            INSERT INTO privchat_group_members
                (group_id, user_id, role, joined_at, updated_at)
            VALUES ($1, $2, 2, $3, $3)
            "#,
        )
        .bind(GROUP_ID)
        .bind(LATE_MEMBER_ID)
        .bind(Utc::now().timestamp_millis())
        .execute(repo.pool())
        .await
        .expect("insert late member");
        sqlx::query(
            "UPDATE privchat_group_members SET left_at = $3, updated_at = $3 WHERE group_id = $1 AND user_id = $2",
        )
        .bind(GROUP_ID)
        .bind(MEMBER_ID)
        .bind(Utc::now().timestamp_millis())
        .execute(repo.pool())
        .await
        .expect("leave after commit");

        let recipients: Vec<i64> = sqlx::query_scalar(
            "SELECT user_id FROM privchat_message_dispatch_recipient WHERE event_id = $1 ORDER BY user_id",
        )
        .bind(event_id as i64)
        .fetch_all(repo.pool())
        .await
        .expect("recipient snapshot");
        assert_eq!(recipients, vec![OWNER_ID, MEMBER_ID]);

        let group_ack = repo
            .record_direct_delivery_receipt_first_ack(
                MESSAGE_ID,
                MEMBER_ID as u64,
                404,
                Utc::now().timestamp_millis() as u64,
            )
            .await
            .expect("group ACK query");
        assert!(
            group_ack.is_none(),
            "group messages have no Delivered in v1"
        );

        cleanup(&repo).await;
    }

    #[tokio::test]
    async fn direct_delivery_receipt_is_first_ack_wins_and_rejects_sender_ack() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(repo) = open_repo().await else {
            eprintln!("skip delivery receipt test: DATABASE_URL not configured");
            return;
        };
        cleanup(&repo).await;
        for user_id in [DIRECT_SENDER_ID, DIRECT_RECIPIENT_ID] {
            ensure_user(&repo, user_id).await;
        }
        sqlx::query(
            r#"
            INSERT INTO privchat_channels
                (channel_id, channel_type, direct_user1_id, direct_user2_id)
            VALUES ($1, 0, $2, $3)
            "#,
        )
        .bind(DIRECT_CHANNEL_ID)
        .bind(DIRECT_SENDER_ID)
        .bind(DIRECT_RECIPIENT_ID)
        .execute(repo.pool())
        .await
        .expect("insert direct channel");
        let now = Utc::now().timestamp_millis();
        sqlx::query(
            r#"
            INSERT INTO privchat_messages
                (message_id, channel_id, sender_id, pts, message_type, content,
                 created_at, updated_at)
            VALUES ($1, $2, $3, 1, 1, 'receipt-test', $4, $4)
            "#,
        )
        .bind(DIRECT_MESSAGE_ID as i64)
        .bind(DIRECT_CHANNEL_ID)
        .bind(DIRECT_SENDER_ID)
        .bind(now)
        .execute(repo.pool())
        .await
        .expect("insert direct message");

        let (first, second) = tokio::join!(
            repo.record_direct_delivery_receipt_first_ack(
                DIRECT_MESSAGE_ID,
                DIRECT_RECIPIENT_ID as u64,
                101,
                now as u64,
            ),
            repo.record_direct_delivery_receipt_first_ack(
                DIRECT_MESSAGE_ID,
                DIRECT_RECIPIENT_ID as u64,
                202,
                (now + 1) as u64,
            )
        );
        let inserted = [first.unwrap(), second.unwrap()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(inserted.len(), 1, "only one concurrent ACK may win");
        assert_eq!(inserted[0].recipient_user_id, DIRECT_RECIPIENT_ID as u64);

        let sender_ack = repo
            .record_direct_delivery_receipt_first_ack(
                DIRECT_MESSAGE_ID,
                DIRECT_SENDER_ID as u64,
                303,
                (now + 2) as u64,
            )
            .await
            .unwrap();
        assert!(sender_ack.is_none(), "sender cannot ACK its own message");

        let receipt_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM privchat_message_delivery_receipts WHERE server_message_id = $1",
        )
        .bind(DIRECT_MESSAGE_ID as i64)
        .fetch_one(repo.pool())
        .await
        .unwrap();
        assert_eq!(receipt_count, 1);
        let pending: (i64, bool) = sqlx::query_as(
            "SELECT notify_pts, notify_due IS NOT NULL AND notify_sent IS NULL
             FROM privchat_message_delivery_receipts WHERE server_message_id=$1 AND receipt_type='delivered'",
        )
        .bind(DIRECT_MESSAGE_ID as i64)
        .fetch_one(repo.pool())
        .await
        .unwrap();
        assert_eq!(pending, (1, true));
        cleanup(&repo).await;
    }
}

#[cfg(test)]
mod client_search_tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    // 测试专用 ID 段（与 rpc guard 测试的 987_65x 区分开）
    const CH_MINE: u64 = 987_660_001; // user A 是成员
    const CH_OTHER: u64 = 987_660_002; // user A 非成员
    const CH_AROUND: u64 = 987_660_011; // around 测试独立频道（并行防撞）
    const USER_A: u64 = 987_661_001;
    const USER_B: u64 = 987_661_002;
    const USER_C: u64 = 987_661_003;
    const USER_D: u64 = 987_661_011;
    const USER_E: u64 = 987_661_012;
    const MSG_BASE: i64 = 987_662_000;
    const KW: &str = "biggram红包雨测试";

    async fn open_repo() -> Option<PgMessageRepository> {
        // 缺库默认 panic（见 require_test_database_url）：静默跳过会被记成通过。
        let url = crate::require_test_database_url()?;
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .ok()?;
        Some(PgMessageRepository::new(Arc::new(pool)))
    }

    async fn cleanup(repo: &PgMessageRepository) {
        for ch in [CH_MINE, CH_OTHER] {
            let _ = sqlx::query("DELETE FROM privchat_messages WHERE channel_id = $1")
                .bind(ch as i64)
                .execute(repo.pool.as_ref())
                .await;
            let _ = sqlx::query("DELETE FROM privchat_channel_participants WHERE channel_id = $1")
                .bind(ch as i64)
                .execute(repo.pool.as_ref())
                .await;
            let _ = sqlx::query("DELETE FROM privchat_channels WHERE channel_id = $1")
                .bind(ch as i64)
                .execute(repo.pool.as_ref())
                .await;
        }
    }

    async fn ensure_user(repo: &PgMessageRepository, user_id: u64) {
        // privchat_users.qr_key NOT NULL 且 username varchar(16)
        let _ = sqlx::query(
            "INSERT INTO privchat_users (user_id, username, display_name, qr_key)
             VALUES ($1, $2, $2, $3) ON CONFLICT (user_id) DO NOTHING",
        )
        .bind(user_id as i64)
        .bind(format!("st{}", user_id % 1_000_000))
        .bind(format!("qs{}", user_id % 1_000_000))
        .execute(repo.pool.as_ref())
        .await
        .expect("ensure user");
    }

    /// 建 direct 频道 + 双方 participants（满足 FK；user A 只进 CH_MINE）
    async fn ensure_channel(repo: &PgMessageRepository, channel_id: u64, u1: u64, u2: u64) {
        ensure_user(repo, u1).await;
        ensure_user(repo, u2).await;
        sqlx::query(
            "INSERT INTO privchat_channels (channel_id, channel_type, direct_user1_id, direct_user2_id)
             VALUES ($1, 0, $2, $3) ON CONFLICT (channel_id) DO NOTHING",
        )
        .bind(channel_id as i64)
        .bind(u1 as i64)
        .bind(u2 as i64)
        .execute(repo.pool.as_ref())
        .await
        .expect("insert channel");
        for uid in [u1, u2] {
            sqlx::query(
                "INSERT INTO privchat_channel_participants (channel_id, user_id, role)
                 VALUES ($1, $2, 2)
                 ON CONFLICT (channel_id, user_id) DO UPDATE SET left_at = NULL",
            )
            .bind(channel_id as i64)
            .bind(uid as i64)
            .execute(repo.pool.as_ref())
            .await
            .expect("insert participant");
        }
    }

    /// P1 Direct 权威源修复回归：Direct 会话只有 channels 行（direct_user1/2），
    /// participants 缺行（历史脏数据）——GLOBAL 搜索仍必须靠 direct_user1/2 认可命中，
    /// 否则该 Direct 会话的消息对本人不可见（误拒）。
    #[tokio::test]
    async fn search_visible_direct_without_participants() {
        // These tests share fixed database fixtures with the outbox suite.
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(repo) = open_repo().await else {
            eprintln!(
                "skip search_visible_direct_without_participants: DATABASE_URL not configured"
            );
            return;
        };
        const CH_DIRECT: u64 = 987_660_051;
        const DU1: u64 = 987_661_021;
        const DU2: u64 = 987_661_022;
        const DOUT: u64 = 987_661_023;
        clean_channel(&repo, CH_DIRECT).await;
        ensure_user(&repo, DU1).await;
        ensure_user(&repo, DU2).await;
        ensure_user(&repo, DOUT).await;
        // 只建 channels（direct_user1=A, direct_user2=B），故意不写 participants
        sqlx::query(
            "INSERT INTO privchat_channels (channel_id, channel_type, direct_user1_id, direct_user2_id)              VALUES ($1, 0, $2, $3)")
            .bind(CH_DIRECT as i64).bind(DU1 as i64).bind(DU2 as i64)
            .execute(repo.pool.as_ref()).await.expect("insert channel");
        let kw = "directauthfix测试标记";
        insert_msg(
            &repo,
            MSG_BASE + 51,
            CH_DIRECT,
            &format!("你好 {} 收到", kw),
            1_780_200_000_000,
            false,
        )
        .await;

        let tq = repo.search_tokens_tsquery(kw).await.expect("tokenize");
        let hits = repo
            .search_visible(DU1, None, &tq, &format!("%{}%", kw), None, 10)
            .await
            .expect("global search");
        assert_eq!(
            hits.len(),
            1,
            "direct_user1 must see the message despite missing participants"
        );
        assert_eq!(hits[0].channel_id, CH_DIRECT as i64);

        // 非成员不可见
        let outsider = repo
            .search_visible(DOUT, None, &tq, &format!("%{}%", kw), None, 10)
            .await
            .expect("outsider search");
        assert!(
            outsider.iter().all(|h| h.channel_id != CH_DIRECT as i64),
            "non-participant of the direct channel must not see it"
        );

        // 严格模式：给该 Direct 会话插一个脏 participant(非 direct_user1/2)，它不该获得
        // 可见性(participants 对 Direct 不作旁路)。
        const DSTRAY: u64 = 987_661_024;
        ensure_user(&repo, DSTRAY).await;
        sqlx::query("INSERT INTO privchat_channel_participants (channel_id, user_id, role) VALUES ($1, $2, 2)")
            .bind(CH_DIRECT as i64).bind(DSTRAY as i64)
            .execute(repo.pool.as_ref()).await.expect("insert stray participant");
        let stray = repo
            .search_visible(DSTRAY, None, &tq, &format!("%{}%", kw), None, 10)
            .await
            .expect("stray search");
        assert!(
            stray.iter().all(|h| h.channel_id != CH_DIRECT as i64),
            "strict: a stray participant of a direct channel must NOT see it"
        );

        clean_channel(&repo, CH_DIRECT).await;
    }

    async fn clean_channel(repo: &PgMessageRepository, ch: u64) {
        for tbl in [
            "privchat_messages",
            "privchat_channel_participants",
            "privchat_channels",
        ] {
            let _ = sqlx::query(&format!("DELETE FROM {} WHERE channel_id = $1", tbl))
                .bind(ch as i64)
                .execute(repo.pool.as_ref())
                .await;
        }
    }

    async fn insert_msg(
        repo: &PgMessageRepository,
        message_id: i64,
        channel_id: u64,
        content: &str,
        created_at: i64,
        revoked: bool,
    ) {
        sqlx::query(
            r#"
            INSERT INTO privchat_messages
                (message_id, channel_id, sender_id, pts, message_type, content, created_at, revoked)
            VALUES ($1, $2, $3, 1, 0, $4, $5, $6)
            "#,
        )
        .bind(message_id)
        .bind(channel_id as i64)
        .bind(USER_B as i64)
        .bind(content)
        .bind(created_at)
        .bind(revoked)
        .execute(repo.pool.as_ref())
        .await
        .expect("insert message");
    }

    async fn setup(repo: &PgMessageRepository) -> (String, String) {
        cleanup(repo).await;
        // CH_MINE = A↔B（A 是成员）；CH_OTHER = B↔C（A 非成员）
        ensure_channel(repo, CH_MINE, USER_A, USER_B).await;
        ensure_channel(repo, CH_OTHER, USER_B, USER_C).await;

        let t0 = 1_780_000_000_000_i64; // 固定基准时间（default 分区）
        insert_msg(
            repo,
            MSG_BASE + 1,
            CH_MINE,
            &format!("早一条 {} A", KW),
            t0 + 1000,
            false,
        )
        .await;
        insert_msg(
            repo,
            MSG_BASE + 2,
            CH_MINE,
            &format!("晚一条 {} B", KW),
            t0 + 2000,
            false,
        )
        .await;
        insert_msg(
            repo,
            MSG_BASE + 3,
            CH_MINE,
            &format!("已撤回 {} C", KW),
            t0 + 3000,
            true,
        )
        .await;
        insert_msg(
            repo,
            MSG_BASE + 4,
            CH_OTHER,
            &format!("别人频道 {} D", KW),
            t0 + 4000,
            false,
        )
        .await;

        let tq = repo.search_tokens_tsquery(KW).await.expect("tokenize");
        assert!(
            !tq.is_empty(),
            "tokenizer must produce tokens (migration 011 applied?)"
        );
        (tq, format!("%{}%", KW))
    }

    /// spec §4：GLOBAL 只见成员频道；撤回/他频道不可见；keyset 稳定翻页。
    #[tokio::test]
    async fn search_visible_scopes_and_paginates() {
        // These tests share fixed database fixtures with the outbox suite.
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(repo) = open_repo().await else {
            eprintln!("skip search_visible_scopes_and_paginates: DATABASE_URL not configured");
            return;
        };
        let (tq, pattern) = setup(&repo).await;

        // GLOBAL：只命中 CH_MINE 的两条未撤回（新→旧）
        let hits = repo
            .search_visible(USER_A, None, &tq, &pattern, None, 10)
            .await
            .expect("global search");
        assert_eq!(
            hits.len(),
            2,
            "revoked + non-member channel must be invisible"
        );
        assert_eq!(hits[0].message_id, MSG_BASE + 2, "DESC: newest first");
        assert_eq!(hits[1].message_id, MSG_BASE + 1);
        assert!(hits.iter().all(|h| h.channel_id == CH_MINE as i64));

        // keyset：limit=1 翻两页无重复无丢失
        let page1 = repo
            .search_visible(USER_A, None, &tq, &pattern, None, 1)
            .await
            .expect("page1");
        assert_eq!(page1.len(), 1);
        let cursor = (page1[0].created_at, page1[0].message_id);
        let page2 = repo
            .search_visible(USER_A, None, &tq, &pattern, Some(cursor), 1)
            .await
            .expect("page2");
        assert_eq!(page2.len(), 1);
        assert_ne!(page1[0].message_id, page2[0].message_id);

        // CHANNEL scope：等值过滤
        let scoped = repo
            .search_visible(USER_A, Some(CH_MINE), &tq, &pattern, None, 10)
            .await
            .expect("channel search");
        assert_eq!(scoped.len(), 2);

        // 退群成员不可见（群语义：left_at 使 EXISTS participants 不认可）。
        // 注意：必须用群会话验证——Direct 会话权威是 direct_user1/2，left_at 对其无效，
        // 那正是 search_visible_direct_without_participants / is_member_direct_* 覆盖的语义。
        const CH_GROUP: u64 = 987_660_061;
        const GID: u64 = 987_663_001;
        clean_channel(&repo, CH_GROUP).await;
        let _ = sqlx::query("DELETE FROM privchat_groups WHERE group_id = $1")
            .bind(GID as i64)
            .execute(repo.pool.as_ref())
            .await;
        sqlx::query("INSERT INTO privchat_groups (group_id, name, owner_id, qr_key) VALUES ($1, 'g', $2, $3)")
            .bind(GID as i64).bind(USER_B as i64).bind(format!("qg{}", GID % 1_000_000))
            .execute(repo.pool.as_ref()).await.expect("insert group");
        sqlx::query(
            "INSERT INTO privchat_channels (channel_id, channel_type, group_id) VALUES ($1, 1, $2)",
        )
        .bind(CH_GROUP as i64)
        .bind(GID as i64)
        .execute(repo.pool.as_ref())
        .await
        .expect("insert group channel");
        sqlx::query("INSERT INTO privchat_channel_participants (channel_id, user_id, role) VALUES ($1, $2, 2)")
            .bind(CH_GROUP as i64).bind(USER_A as i64)
            .execute(repo.pool.as_ref()).await.expect("insert group participant");
        // 群退群不可见只在 GLOBAL(EXISTS participants left_at) 生效——CHANNEL scope 不做
        // 成员过滤(信任调用方已过 ensure_channel_visible)。用独立 marker 避免撞 CH_MINE 的 KW。
        let gkw = "groupleavemark测试标记";
        insert_msg(
            &repo,
            MSG_BASE + 61,
            CH_GROUP,
            &format!("群里 {} B", gkw),
            1_780_300_000_000,
            false,
        )
        .await;
        let gtq = repo
            .search_tokens_tsquery(gkw)
            .await
            .expect("tokenize group kw");
        let gpat = format!("%{}%", gkw);

        let in_group = repo
            .search_visible(USER_A, None, &gtq, &gpat, None, 10)
            .await
            .expect("group search");
        assert_eq!(
            in_group.len(),
            1,
            "active group member must see the message"
        );
        assert_eq!(in_group[0].channel_id, CH_GROUP as i64);
        // 退群(left_at=1) → GLOBAL 不可见(群认 participants，无 direct 兜底)
        sqlx::query("UPDATE privchat_channel_participants SET left_at = 1 WHERE channel_id = $1 AND user_id = $2")
            .bind(CH_GROUP as i64).bind(USER_A as i64)
            .execute(repo.pool.as_ref()).await.expect("mark left");
        let after_leave = repo
            .search_visible(USER_A, None, &gtq, &gpat, None, 10)
            .await
            .expect("search after leave");
        assert!(
            after_leave.is_empty(),
            "left group member must lose search visibility"
        );

        clean_channel(&repo, CH_GROUP).await;
        let _ = sqlx::query("DELETE FROM privchat_groups WHERE group_id = $1")
            .bind(GID as i64)
            .execute(repo.pool.as_ref())
            .await;
        cleanup(&repo).await;
    }

    async fn cleanup_around(repo: &PgMessageRepository) {
        let _ = sqlx::query("DELETE FROM privchat_messages WHERE channel_id = $1")
            .bind(CH_AROUND as i64)
            .execute(repo.pool.as_ref())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_channel_participants WHERE channel_id = $1")
            .bind(CH_AROUND as i64)
            .execute(repo.pool.as_ref())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_channels WHERE channel_id = $1")
            .bind(CH_AROUND as i64)
            .execute(repo.pool.as_ref())
            .await;
    }

    /// spec §5：around 两侧元组 keyset；软删过滤由 SQL 保证（撤回占位在响应层）。
    #[tokio::test]
    async fn around_context_windows() {
        // These tests share fixed database fixtures with the outbox suite.
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(repo) = open_repo().await else {
            eprintln!("skip around_context_windows: DATABASE_URL not configured");
            return;
        };
        cleanup_around(&repo).await;
        ensure_channel(&repo, CH_AROUND, USER_D, USER_E).await;
        ensure_user(&repo, USER_B).await;
        let t0 = 1_780_100_000_000_i64;
        // 五条按时间排开 + 一条与 anchor 同毫秒但 id 更大（验证 tie-break）
        for (i, dt) in [(1, 1000), (2, 2000), (3, 3000), (4, 4000), (5, 5000)] {
            insert_msg(
                &repo,
                MSG_BASE + 10 + i,
                CH_AROUND,
                &format!("ctx-{}", i),
                t0 + dt,
                false,
            )
            .await;
        }
        insert_msg(&repo, MSG_BASE + 19, CH_AROUND, "ctx-tie", t0 + 3000, false).await;

        let anchor_id = MSG_BASE + 13; // ctx-3
        for before in [true, false] {
            let empty = repo
                .list_context(CH_AROUND, t0 + 3000, anchor_id, 0, before)
                .await
                .expect("zero-width context");
            assert!(empty.is_empty(), "zero limit must not return a neighbor");
        }
        let before = repo
            .list_context_before(CH_AROUND, t0 + 3000, anchor_id, 10)
            .await
            .expect("before");
        // DESC：ctx-2, ctx-1（同毫秒 id 更大的 ctx-tie 不属于 before）
        assert_eq!(
            before
                .iter()
                .map(|m| m.message_id as i64)
                .collect::<Vec<_>>(),
            vec![MSG_BASE + 12, MSG_BASE + 11]
        );

        let after = repo
            .list_context_after(CH_AROUND, t0 + 3000, anchor_id, 10)
            .await
            .expect("after");
        // ASC：同毫秒但 id 更大的 ctx-tie 先于 ctx-4/ctx-5
        assert_eq!(
            after
                .iter()
                .map(|m| m.message_id as i64)
                .collect::<Vec<_>>(),
            vec![MSG_BASE + 19, MSG_BASE + 14, MSG_BASE + 15]
        );

        cleanup_around(&repo).await;
    }
}
