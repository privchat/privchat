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

//! PostgreSQL message transaction shared by embedded and split services.
//! The caller owns the outer transaction and the writer fence.
use crate::message::Message;
use privchat_protocol::rpc::sync::ServerCommit;
use privchat_protocol::{
    CanonicalTimelineEvent, FlatBufferMessage, MediaRef, CANONICAL_TIMELINE_EVENT_SCHEMA_V1,
};
use sqlx::{Acquire, PgPool, Postgres, Row, Transaction};

#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    #[error("Device session changed")]
    SessionChanged,
    #[error("{0}")]
    Database(String),
    #[error("{0}")]
    Validation(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Authorization(String),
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

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ClientRegistryClaim {
    pub device_id: String,
    pub decision: String,
}

#[derive(Debug, Clone)]
pub struct AtomicMessageCommitResult {
    pub head: Option<crate::timeline::CommittedHead>,
    pub message: Message,
    pub inserted: bool,
    pub event_id: Option<u64>,
    pub event_schema_version: Option<u16>,
    pub canonical_event: Option<Vec<u8>>,
}

#[derive(sqlx::FromRow)]
pub struct MessageRow {
    pub message_id: i64,
    pub channel_id: i64,
    pub sender_id: i64,
    pub pts: i64,
    pub local_message_id: Option<i64>,
    pub content: String,
    pub message_type: i16,
    pub metadata: Option<serde_json::Value>,
    pub reply_to_message_id: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    pub deleted: bool,
    pub deleted_at: Option<i64>,
    pub revoked: bool,
    pub revoked_at: Option<i64>,
    pub revoked_by: Option<i64>,
    pub read_detail_expires_at: Option<i64>,
    /// LEFT JOIN privchat_users 带回：发送方账号已删除时为 None。
    #[sqlx(default)]
    pub sender_username: Option<String>,
    #[sqlx(default)]
    pub sender_display_name: Option<String>,
    #[sqlx(default)]
    pub sender_avatar_url: Option<String>,
}

#[derive(sqlx::FromRow)]
struct RegistryMessage {
    registry_kind: i16,
    #[sqlx(flatten)]
    row: MessageRow,
}

const FIND_CLIENT_REGISTRY_MESSAGE_SQL: &str = r#"
            SELECT r.channel_type AS registry_kind,
                m.message_id, m.channel_id, m.sender_id, m.pts, m.local_message_id,
                m.content, m.message_type, m.metadata, m.reply_to_message_id,
                m.created_at, m.updated_at, m.deleted, m.deleted_at,
                m.revoked, m.revoked_at, m.revoked_by, m.read_detail_expires_at
            FROM privchat_client_msg_registry r
            JOIN privchat_messages m ON m.message_id = r.server_msg_id
            WHERE r.sender_id = $1 AND r.device_id = $2 AND r.local_message_id = $3
            LIMIT 1
            "#;

/// 一组引用去重后的 file_id。绑定守卫按「文件」算，引用表按「角色」算。
pub fn unique_file_ids_of(refs: &[MediaRef]) -> Vec<u64> {
    let mut ids: Vec<u64> = refs.iter().map(|r| r.file_id).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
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
    badge: bool,
) -> Result<(), CommitError> {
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
    .map_err(|e| CommitError::Database(format!("Failed to lock channel: {e}")))?
    .ok_or_else(|| CommitError::NotFound(format!("Channel not found: {channel_id}")))?;

    let expected_db_channel_type = match crate::channel::ChannelType::from_wire_u8(
        u8::try_from(wire_channel_type).unwrap_or(u8::MAX),
    ) {
        Some(ty) => ty.to_i16(),
        None => {
            let value = wire_channel_type;
            return Err(CommitError::Database(format!(
                "unsupported wire channel type for {channel_id}: {value}"
            )));
        }
    };
    let channel_type = channel.get::<i16, _>("channel_type");
    if channel_type != expected_db_channel_type {
        return Err(CommitError::Database(format!(
            "channel type mismatch for {channel_id}: wire {wire_channel_type} maps to DB {expected_db_channel_type}, actual {channel_type}"
        )));
    }
    let membership_version = channel.get::<i64, _>("membership_version");

    // Keep the membership query in a fresh statement after FOR UPDATE.
    // RETURNING ties every recipient to the inserted outbox row. A suppressed
    // insert produces zero recipients and fails the transaction below.
    macro_rules! snapshot {
        ($members:literal) => {
            sqlx::query_as::<_, (i64, i64, i64)>(concat!(
                r#"
                WITH pending AS (
                    INSERT INTO privchat_message_dispatch_outbox
                        (event_id, channel_id, channel_type, pts, sender_id, event_kind,
                         membership_version, status, created_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, 0, $8)
                    RETURNING event_id
                ), recipients AS (
                INSERT INTO privchat_message_dispatch_recipient
                    (event_id, user_id, state, attempts, next_attempt_at)
                SELECT pending.event_id, members.user_id, 0, 0, $8
                FROM pending CROSS JOIN ("#,
                $members,
                r#") AS members
                ON CONFLICT (event_id, user_id) DO NOTHING
                RETURNING user_id
                ), badges AS (
                    INSERT INTO privchat_user_channels AS uc
                        (user_id,channel_id,unread_count,is_pinned,is_muted,updated_at)
                    SELECT user_id,$2,1,false,false,$8 FROM recipients
                    WHERE $9 AND user_id<>$5 ORDER BY user_id
                    ON CONFLICT (user_id,channel_id) DO UPDATE SET
                        unread_count=COALESCE(uc.unread_count,0)+1,updated_at=excluded.updated_at
                    RETURNING user_id
                )
                SELECT count(*),count(*) FILTER (WHERE $9 AND user_id<>$5),
                       (SELECT count(*) FROM badges) FROM recipients
                "#
            ))
            .bind(event_id)
            .bind(channel_id)
            .bind(channel_type)
            .bind(pts)
            .bind(sender_id)
            .bind(event_kind)
            .bind(membership_version)
            .bind(now)
            .bind(badge)
        };
    }

    // Direct membership is stored on the channel row; group membership is
    // authoritative in group_members. Room-like channels retain the
    // participant-table fallback until their membership model is frozen.
    //
    // P0-5：channel_type 已在上面同一把 FOR UPDATE 锁下读出并校验，按类型走
    // 单分支快照，替代原 4 分支 UNION + EXISTS 重扫 channels 的写法——语义
    // 不变（仍是 MESSAGE_SPEC D6 的「同一锁下 commit-time 快照」），但热行锁
    // 内的查询规划与执行开销显著下降（同 channel 高并发发送不再互相等全写集）。
    let (inserted, expected, updated) = match channel_type {
        0 => {
            let mut users = Vec::with_capacity(2);
            if let Some(u) = channel.get::<Option<i64>, _>("direct_user1_id") {
                users.push(u);
            }
            if let Some(u) = channel.get::<Option<i64>, _>("direct_user2_id") {
                users.push(u);
            }
            snapshot!("SELECT unnest($10::bigint[]) AS user_id")
                .bind(&users)
                .fetch_one(&mut **tx)
                .await
        }
        1 => snapshot!(
            "SELECT user_id FROM privchat_group_members WHERE group_id = $2 AND left_at IS NULL"
        )
        .fetch_one(&mut **tx)
        .await,
        _ => snapshot!(
            "SELECT user_id FROM privchat_channel_participants WHERE channel_id = $2 AND left_at IS NULL"
        )
        .fetch_one(&mut **tx)
        .await,
    }
    .map_err(|e| CommitError::Database(format!("Failed to snapshot dispatch recipients: {e}")))?;

    if updated != expected {
        return Err(CommitError::Database(format!("incomplete unread projection for channel {channel_id}")));
    }
    if inserted == 0 {
        return Err(CommitError::Database(format!(
            "dispatch recipient snapshot is empty for channel {channel_id}"
        )));
    }
    Ok(())
}

pub(crate) fn message_from_row(row: MessageRow) -> Message {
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
    pool: &PgPool,
    dedup_key: &str,
) -> Result<Option<Message>, CommitError> {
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
    .fetch_optional(pool)
    .await
    .map_err(|e| CommitError::Database(format!("Failed to query dedup message: {}", e)))?;

    Ok(row.map(message_from_row))
}

pub async fn find_message_by_client_registry(
    pool: &PgPool,
    sender_id: u64,
    device_id: &str,
    local_message_id: u64,
) -> Result<Option<Message>, CommitError> {
    let row = sqlx::query_as::<_, MessageRow>(FIND_CLIENT_REGISTRY_MESSAGE_SQL)
        .bind(sender_id as i64)
        .bind(device_id)
        .bind(local_message_id as i64)
        .fetch_optional(pool)
        .await
        .map_err(|e| {
            CommitError::Database(format!("Failed to query client registry message: {e}"))
        })?;
    Ok(row.map(message_from_row))
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub enum SenderGuard {
    Device(uuid::Uuid, i64),
    System,
    Assistant(u64),
}

impl SenderGuard {
    pub async fn lock(
        self,
        tx: &mut Transaction<'_, Postgres>,
        sender: u64,
        channel: u64,
    ) -> Result<(), CommitError> {
        use crate::identity::system_sender;
        let allowed = match self {
            Self::Device(device, version) => {
                if version <= 0
                    || !crate::proposal::session_active(tx, sender as i64, device, version)
                        .await
                        .map_err(|e| {
                            CommitError::Database(format!("device admission failed: {e}"))
                        })?
                {
                    return Err(CommitError::SessionChanged);
                }
                return Ok(());
            }
            Self::System => system_sender::lock_authorized(tx, sender).await,
            Self::Assistant(owner) => {
                system_sender::lock_assistant(tx, owner, sender, channel).await
            }
        }
        .map_err(|e| CommitError::Database(format!("sender admission failed: {e}")))?;
        if !allowed {
            return Err(CommitError::Authorization(
                "sender authorization changed".into(),
            ));
        }
        Ok(())
    }
}

/// The standalone transaction returns only after the outbox is durable.
/// Regional planning uses the caller-owned transaction below instead.
pub async fn standalone(
    pool: &PgPool,
    request: AtomicMessageCommitRequest,
    guard: Option<SenderGuard>,
) -> Result<AtomicMessageCommitResult, CommitError> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| CommitError::Database(format!("Failed to begin message tx: {e}")))?;
    let result = guarded_commit(&mut tx, request, guard).await?;
    tx.commit()
        .await
        .map_err(|e| CommitError::Database(format!("Failed to commit message tx: {e}")))?;
    Ok(result)
}

pub mod revoke;
#[cfg(feature = "directory-link")]
pub mod wire;

async fn guarded_commit(
    tx: &mut Transaction<'_, Postgres>,
    request: AtomicMessageCommitRequest,
    guard: Option<SenderGuard>,
) -> Result<AtomicMessageCommitResult, CommitError> {
    if let Some(guard) = guard {
        if let (SenderGuard::Device(device, _), Some(claim)) =
            (guard, &request.client_registry_claim)
        {
            if crate::identity::device_id::parse_canonical(&claim.device_id) != Some(device) {
                return Err(CommitError::SessionChanged);
            }
        }
        // FOR SHARE lasts through commit, including duplicate resolution inside the savepoint.
        guard
            .lock(
                tx,
                request.message.sender_id,
                request.message.channel_id,
            )
            .await?;
    }
    create_message_in_transaction(tx, request).await
}

/// Writes the canonical message and dispatch snapshot under the caller's transaction.
/// A savepoint preserves duplicate-claim rollback without rolling back caller mutations.
/// The caller must discard its transaction on error and dispatch only after outer commit.
pub async fn create_message_in_transaction(
    parent: &mut Transaction<'_, Postgres>,
    request: AtomicMessageCommitRequest,
) -> Result<AtomicMessageCommitResult, CommitError> {
    if request.dedup_key.is_some() && request.client_registry_claim.is_some() {
        return Err(CommitError::Database(
            "dedup_key and client_registry_claim are mutually exclusive".to_string(),
        ));
    }
    let CanonicalTimelineEvent::NewMessage(new_message_event) = &request.event else {
        return Err(CommitError::Database(
            "message transaction requires a canonical new-message event".to_string(),
        ));
    };
    if new_message_event.message_type != request.message.message_type {
        return Err(CommitError::Database(format!(
            "canonical message type {} does not match row type {}",
            new_message_event.message_type.as_str(),
            request.message.message_type.as_str()
        )));
    }
    let (commit_message_type, commit_content) = request
        .event
        .to_legacy_commit(request.message.channel_id, request.channel_type as u8)
        .map_err(|error| {
            CommitError::Database(format!("legacy event projection failed: {error}"))
        })?;
    let canonical_event = request.event.encode_fb().map_err(|error| {
        CommitError::Database(format!("canonical event encoding failed: {error}"))
    })?;
    let mut tx = parent
        .begin()
        .await
        .map_err(|e| CommitError::Database(format!("Failed to begin message savepoint: {e}")))?;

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
        .map_err(|e| CommitError::Database(format!("Failed to claim dedup_key: {}", e)))?;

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
                CommitError::Database(format!("Failed to fetch duplicate message: {}", e))
            })?;

            tx.rollback().await.map_err(|e| {
                CommitError::Database(format!("Failed to roll back duplicate send: {e}"))
            })?;
            let message = existing.ok_or_else(|| {
                CommitError::Database(format!(
                    "dedup_key exists but message is missing: {}",
                    dedup_key
                ))
            })?;
            if message.channel_id != request.message.channel_id as i64
                || message.sender_id != request.message.sender_id as i64
            {
                return Err(CommitError::Validation(
                    "dedup key belongs to another timeline".into(),
                ));
            }
            return Ok(AtomicMessageCommitResult {
                head: None,
                message: message_from_row(message),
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
    let bind_file_ids = unique_file_ids_of(&request.attachment_refs);
    for file_id in bind_file_ids {
        // P1-19 归属守卫：file_id 来自客户端可控的 metadata，必须校验
        // ① 上传者就是发送者（不能引用他人的 file）
        // ② 未绑定到其它业务（不能把已绑定的附件重绑劫持；同消息重绑幂等放行）
        let updated = crate::file_upload::bind_message(
            &mut tx,
            file_id as i64,
            request.message.sender_id as i64,
            request.message.message_id as i64,
        )
        .await
        .map_err(|e| {
            CommitError::Database(format!(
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
            return Err(CommitError::Validation(format!(
                "ATTACHMENT_BINDING_REJECTED attachment file_id={} rejected while binding \
                 message_id={}: not found, not uploaded by sender {}, or already bound to \
                 another business",
                file_id, request.message.message_id, request.message.sender_id
            )));
        }
    }

    let mut message = request.message;

    let (
        message_id,
        channel_id,
        sender_id,
        _incoming_pts,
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

    // Prepare content before taking the hot PTS lock. Never use a supplied
    // PTS for a new message. The upsert also handles concurrent first sends.
    let pts = sqlx::query_scalar::<_, i64>(
        r#"
        WITH allocated AS (
            INSERT INTO privchat_channel_pts (channel_id, current_pts, created_at, updated_at)
            VALUES ($2, 1, $4, $4)
            ON CONFLICT (channel_id) DO UPDATE
            SET current_pts = privchat_channel_pts.current_pts + 1, updated_at = $4
            RETURNING current_pts
        )
        INSERT INTO privchat_messages (
            message_id, channel_id, sender_id, pts, local_message_id,
            message_type, content, metadata, reply_to_message_id,
            created_at, updated_at, deleted, deleted_at, revoked, revoked_at, revoked_by,
            read_detail_expires_at
        )
        SELECT $1, $2, $3, current_pts, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17
        FROM allocated
        RETURNING pts
        "#,
    )
    .bind(message_id)
    .bind(channel_id)
    .bind(sender_id)
    .bind(now)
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
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| CommitError::Database(format!("Failed to create message: {}", e)))?;

    message.pts = Some(pts);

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
            CommitError::Database(format!(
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
    let head = crate::timeline::commit_message_head(
        &mut tx,
        message.channel_id as i64,
        pts,
        message.message_id as i64,
        message.created_at.timestamp_millis(),
    )
    .await
    .map_err(|e| {
        CommitError::Database(format!(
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
    .map_err(|e| CommitError::Database(format!("Failed to save commit: {}", e)))?;

    create_dispatch_snapshot_in_tx(
        &mut tx,
        event_id,
        message.channel_id as i64,
        request.channel_type,
        message.pts.unwrap_or(0),
        message.sender_id as i64,
        1,
        now,
        !message.is_system_message(),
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
            .map_err(|e| CommitError::Database(format!("Failed to claim client registry: {e}")))?;

            if registered.rows_affected() == 0 {
                tx.rollback().await.map_err(|e| {
                    CommitError::Database(format!("Failed to roll back duplicate submit: {e}"))
                })?;
                let existing =
                    sqlx::query_as::<_, RegistryMessage>(FIND_CLIENT_REGISTRY_MESSAGE_SQL)
                        .bind(message.sender_id as i64)
                        .bind(&claim.device_id)
                        .bind(local_message_id as i64)
                        .fetch_optional(&mut **parent)
                        .await
                        .map_err(|e| {
                            CommitError::Database(format!(
                                "Failed to query client registry message: {e}"
                            ))
                        })?
                        .ok_or_else(|| {
                            CommitError::Database(
                                "client registry conflict without message projection".to_string(),
                            )
                        })?;
                let kind = existing.registry_kind;
                let existing = message_from_row(existing.row);
                if kind != request.channel_type
                    || existing.channel_id != message.channel_id
                    || existing.sender_id != message.sender_id
                {
                    return Err(CommitError::Validation(
                        "client claim belongs to another timeline".into(),
                    ));
                }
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
        .map_err(|e| CommitError::Database(format!("Failed to commit message tx: {}", e)))?;

    Ok(AtomicMessageCommitResult {
        head,
        message,
        inserted: true,
        event_id: Some(event_id as u64),
        event_schema_version: Some(event_schema_version),
        canonical_event: Some(canonical_event),
    })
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

async fn allocate_pts(
    tx: &mut Transaction<'_, Postgres>,
    channel: i64,
    now: i64,
) -> Result<i64, CommitError> {
    sqlx::query_scalar::<_, i64>(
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
    .bind(channel)
    .bind(now)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| CommitError::Database(format!("Failed to allocate event pts: {e}")))
}

/// Append the mutation and its delivery snapshot before any Raft capture.
/// Neither the event ID nor its PTS can be published until the caller commits.
pub async fn append_event(
    tx: &mut Transaction<'_, Postgres>,
    request: &AtomicTimelineEventRequest,
) -> Result<ServerCommit, CommitError> {
    if matches!(&request.event, CanonicalTimelineEvent::Revoke(_)) {
        return Err(CommitError::Authorization("revoke requires an authorized command".into()));
    }
    append_mutation(tx, request, true).await
}

/// The caller discards this transaction after capturing the Raft command.
/// Badge changes are applied only by the committed timeline projector.
pub async fn plan_event(
    tx: &mut Transaction<'_, Postgres>,
    request: &AtomicTimelineEventRequest,
) -> Result<ServerCommit, CommitError> {
    if matches!(&request.event, CanonicalTimelineEvent::Revoke(_)) {
        return Err(CommitError::Authorization("revoke requires an authorized command".into()));
    }
    append_mutation(tx, request, false).await
}

async fn append_mutation(
    tx: &mut Transaction<'_, Postgres>,
    request: &AtomicTimelineEventRequest,
    persist_badge: bool,
) -> Result<ServerCommit, CommitError> {
    let event_kind = match &request.event {
        CanonicalTimelineEvent::NewMessage(_) => 1,
        CanonicalTimelineEvent::Revoke(_) => 2,
        CanonicalTimelineEvent::ReactionChange(_) => 3,
    };
    let (message_type, content) = request
        .event
        .to_legacy_commit(request.channel_id, request.channel_type)
        .map_err(|e| CommitError::Database(format!("legacy event projection failed: {e}")))?;
    let canonical_event = request
        .event
        .encode_fb()
        .map_err(|e| CommitError::Database(format!("canonical event encoding failed: {e}")))?;
    let now = chrono::Utc::now().timestamp_millis();
    let pts = allocate_pts(tx, request.channel_id as i64, now).await?;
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
        .execute(&mut **tx)
        .await
        .map_err(|e| CommitError::Database(format!("Failed to revoke message: {e}")))?;
        if updated.rows_affected() != 1 {
            return Err(CommitError::Validation(
                "Message no longer available for revocation".to_string(),
            ));
        }
        if persist_badge {
            crate::timeline::discount_revoked(tx, revoke.target_server_message_id as i64,
                request.channel_id as i64, revoke.revoked_at,
                privchat_protocol::ContentMessageType::System.as_u32() as i16)
                .await.map_err(|e| CommitError::Database(format!("Failed to discount revoked badge: {e}")))?;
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
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| CommitError::Database(format!("Failed to save timeline event: {e}")))?;

    create_dispatch_snapshot_in_tx(
        tx,
        event_id,
        request.channel_id as i64,
        i16::from(request.channel_type),
        pts,
        request.sender_id as i64,
        event_kind,
        now,
        false,
    )
    .await?;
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
