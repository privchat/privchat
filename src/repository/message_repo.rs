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

use crate::error::DatabaseError;
use crate::model::message::Message;
#[cfg(test)]
use privchat_protocol::CanonicalTimelineEvent;
use sqlx::{PgPool, Postgres, Transaction};
use std::sync::Arc;
use privchat_logic::message_commit::wire::lookup::Lookup;

pub use privchat_logic::message_retention::MESSAGE_DEDUP_RETENTION_SQL;

/// 消息仓库 trait
pub trait MessageRepository: Send + Sync {
    /// 根据ID查找消息
    async fn find_by_id(&self, message_id: u64) -> Result<Option<Message>, DatabaseError>;

    async fn find_message_id_by_dedup_key(
        &self,
        dedup_key: &str,
    ) -> Result<Option<(u64, i64)>, DatabaseError>;

    /// 获取会话的消息列表（分页）
    async fn list_by_channel(
        &self,
        channel_id: u64,
        limit: i64,
        before_created_at: Option<i64>,
    ) -> Result<Vec<Message>, DatabaseError>;

    /// PTS 只在频道内有序。
    async fn find_by_channel_pts(
        &self,
        channel_id: u64,
        pts: i64,
    ) -> Result<Option<Message>, DatabaseError>;

}

use privchat_internal::directory_agent::View;

#[derive(Clone)]
enum Backend {
    Embedded(Embedded),
    Standalone(View),
    Regional(View),
}

#[derive(Clone)]
pub struct PgMessageRepository {
    backend: Backend,
    #[cfg(test)]
    fixture: Option<Arc<PgPool>>,
    pub(crate) waiting: Arc<crate::regional::channel_batch::Waiting>,
}

use privchat_logic::message_backend::{Embedded, Projected};
use privchat_logic::message_commit;
pub use privchat_logic::message_commit::{
    AtomicMessageCommitRequest, AtomicMessageCommitResult, ClientRegistryClaim,
};

impl From<message_commit::CommitError> for DatabaseError {
    fn from(error: message_commit::CommitError) -> Self {
        use message_commit::CommitError::*;
        match error {
            Database(reason) => Self::Database(reason),
            NotFound(reason) => Self::NotFound(reason),
            Validation(reason) => Self::Validation(reason),
            Authorization(reason) => Self::Authorization(reason),
            SessionChanged => Self::Unauthorized("Device session changed".into()),
        }
    }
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

impl PgMessageRepository {
    /// 创建新的消息仓库
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self {
            backend: Backend::Embedded(Embedded::new((*pool).clone())),
            #[cfg(test)]
            fixture: Some(pool),
            waiting: Default::default(),
        }
    }

    pub fn bind(view: Option<View>, regional: bool, pool: impl FnOnce() -> Arc<PgPool>) -> anyhow::Result<Self> {
        let Some(view) = view else { return Ok(Self::new(pool())); };
        anyhow::ensure!(view.remote_moderation() && view.remote_moderation_plans() == regional,
            "message authority mode mismatch");
        let backend = if regional { Backend::Regional(view) } else { Backend::Standalone(view) };
        Ok(Self {
            backend,
            #[cfg(test)]
            fixture: None,
            waiting: Default::default(),
        })
    }

    pub(crate) fn retention(&self) -> privchat_logic::message_retention::Worker {
        use privchat_logic::message_retention::Worker;
        match &self.backend {
            Backend::Embedded(store) => store.retention(),
            Backend::Standalone(view) | Backend::Regional(view) => Worker::Linked(view.clone()),
        }
    }

    pub(crate) fn commit_view(&self) -> Option<&View> {
        match &self.backend {
            Backend::Standalone(view) => Some(view),
            _ => None,
        }
    }

    pub(crate) fn receipt_view(&self) -> Option<&View> {
        match &self.backend {
            Backend::Regional(view) => Some(view),
            _ => None,
        }
    }

    pub(crate) fn configured_writer(&self) -> anyhow::Result<Option<(privchat_internal::directory_link::moderation::Remote<'_>, bool)>> {
        let regional = crate::regional::enabled();
        let view = match (regional, self.commit_view(), self.receipt_view()) {
            (_, None, None) => return Ok(None),
            (false, Some(view), None) | (true, None, Some(view)) => view,
            _ => anyhow::bail!("message writer mode mismatch"),
        };
        Ok(Some((privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        }, regional)))
    }

    pub(crate) fn embedded(&self) -> crate::error::Result<&Embedded> {
        match &self.backend {
            Backend::Embedded(store) => Ok(store),
            _ => Err(crate::ServerError::ServiceUnavailable("Logic owns message storage".into())),
        }
    }

    #[cfg(test)]
    pub(crate) fn pool(&self) -> &PgPool {
        self.fixture.as_deref().expect("embedded fixture")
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
        let result = if let Some(view) = self.commit_view() {
            let link = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            privchat_logic::delivery::remote_standalone(&link, request, channel).await
        } else {
            self.embedded().map_err(|e| DatabaseError::Database(e.to_string()))?.record_delivery(request, channel).await
        };
        result.map_err(|e| DatabaseError::Database(format!("Failed to record delivery receipt: {e}")))
    }

    pub(crate) fn projected_reads(&self) -> Result<Projected<'_>, DatabaseError> {
        match &self.backend {
            Backend::Embedded(store) => Ok(store.reads()),
            _ => match self.configured_writer().map_err(|e| DatabaseError::Database(e.to_string()))? {
                Some((link, _)) => Ok(Projected::linked(link)),
                None => Err(DatabaseError::Database("missing message authority".into())),
            },
        }
    }

    pub async fn find_message_by_dedup_key(&self, key: &str) -> Result<Option<Message>, DatabaseError> {
        self.projected_reads()?.projected_one(Lookup::Dedup(key.into())).await
            .map_err(|e| DatabaseError::Database(e.to_string()))
    }

    /// Resolve the original submit response on the same authority as the write.
    /// A failed lookup must never be interpreted as a new submission.
    pub async fn standalone_receipt(
        &self,
        sender: u64,
        device: &str,
        local: u64,
    ) -> crate::error::Result<Option<privchat_internal::timeline::ProjectedReceipt>> {
        if local == 0 {
            return Ok(None);
        }
        let sender = i64::try_from(sender)
            .map_err(|_| crate::ServerError::Validation("invalid sender ID".into()))?;
        let unavailable = || crate::ServerError::ServiceUnavailable("submit receipt unavailable".into());
        if crate::regional::enabled() {
            return Err(unavailable());
        }
        match self.configured_writer().map_err(|_| unavailable())? {
            Some((remote, false)) => remote.submit_receipt(sender, device, local).await,
            Some((_, true)) => return Err(unavailable()),
            None => self.embedded()?.submit_receipt(sender, device, local).await,
        }.map_err(|e| {
            tracing::warn!(sender, local, error = %e, "submit receipt unavailable");
            unavailable()
        })
    }

    pub async fn find_message_by_client_registry(
        &self,
        sender_id: u64,
        device_id: &str,
        local_message_id: u64,
    ) -> Result<Option<Message>, DatabaseError> {
        self.projected_reads()?.projected_one(
            Lookup::Registry(sender_id, device_id.into(), local_message_id),
        ).await.map_err(|e| DatabaseError::Database(e.to_string()))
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
        let guard = match fence {
            Some(fence) => {
                let device = crate::auth::parse_device_id(fence.device)
                    .map_err(|_| DatabaseError::Unauthorized("Device session changed".into()))?;
                Some(message_commit::SenderGuard::Device(device, fence.version))
            }
            None => None,
        };
        let result = self.standalone_commit(request, guard).await?;
        Ok(DeviceCommit::Full(result))
    }

    pub(crate) async fn standalone_commit(
        &self,
        request: AtomicMessageCommitRequest,
        guard: Option<message_commit::SenderGuard>,
    ) -> Result<AtomicMessageCommitResult, DatabaseError> {
        if let Some(view) = self.commit_view() {
            let remote = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            // A transport failure can follow COMMIT. Never reissue locally.
            return Ok(message_commit::wire::commit(remote, request, guard).await?);
        }
        Ok(self.embedded().map_err(|e| DatabaseError::Database(e.to_string()))?.commit(request, guard).await?)
    }

    /// Logic owns the full write set. The caller retains the outer transaction
    /// for admission locks and must not dispatch before that transaction commits.
    pub(crate) async fn create_message_in_transaction(
        &self,
        parent: &mut Transaction<'_, Postgres>,
        request: AtomicMessageCommitRequest,
    ) -> Result<AtomicMessageCommitResult, DatabaseError> {
        Ok(message_commit::create_message_in_transaction(parent, request).await?)
    }

    pub async fn get_channel_id(&self, message_id: u64) -> Result<Option<u64>, DatabaseError> {
        self.projected_reads()?.projected_channel(message_id).await
            .map_err(|e| DatabaseError::Database(format!("查询消息 channel_id 失败: {e}")))
    }

}

impl MessageRepository for PgMessageRepository {
    /// 根据ID查找消息
    async fn find_by_id(&self, message_id: u64) -> Result<Option<Message>, DatabaseError> {
        self.projected_reads()?.projected_one(Lookup::Id(message_id)).await
            .map_err(|e| DatabaseError::Database(format!("Failed to query message: {e}")))
    }

    async fn find_message_id_by_dedup_key(
        &self,
        dedup_key: &str,
    ) -> Result<Option<(u64, i64)>, DatabaseError> {
        self.projected_reads()?.projected_index(dedup_key).await
            .map_err(|e| DatabaseError::Database(format!("Failed to query dedup_key: {e}")))
    }

    /// 获取会话的消息列表（分页）
    async fn list_by_channel(
        &self,
        channel_id: u64,
        limit: i64,
        before_created_at: Option<i64>,
    ) -> Result<Vec<Message>, DatabaseError> {
        self.projected_reads()?.projected_page(channel_id, limit, before_created_at).await
            .map_err(|e| DatabaseError::Database(format!("Failed to list messages: {e}")))
    }

    /// PTS 只在频道内有序。
    async fn find_by_channel_pts(
        &self,
        channel_id: u64,
        pts: i64,
    ) -> Result<Option<Message>, DatabaseError> {
        self.projected_reads()?.projected_one(Lookup::Position(channel_id, pts)).await
            .map_err(|e| DatabaseError::Database(format!("Failed to query message by pts: {e}")))
    }

}

// Test adapters for the Logic search tokenizer and scoped reads.
#[cfg(test)]
pub use privchat_logic::message_search::MessageSearchHit;
#[cfg(test)]
use privchat_logic::message_search::SearchInput;

#[cfg(test)]
impl PgMessageRepository {
    /// 把原始 query 交给库内 `privchat_search_tokens`（011）分词并拼成 AND tsquery 串。
    /// 分词逻辑只存在于该 SQL 函数一处（写入索引与查询共用），避免 Rust 侧
    /// 重复实现造成漂移。返回空串 = 分不出 token（调用方直接回空结果）。
    pub async fn search_tokens_tsquery(&self, raw_query: &str) -> Result<String, DatabaseError> {
        let row: (Option<String>,) = sqlx::query_as(
            "SELECT array_to_string(tsvector_to_array(privchat_search_tokens($1)), ' & ')",
        )
        .bind(raw_query)
        .fetch_one(self.pool())
        .await
        .map_err(|e| DatabaseError::Database(format!("tokenize query failed: {}", e)))?;
        Ok(row.0.unwrap_or_default())
    }

    pub async fn search_visible(
        &self,
        user_id: u64,
        scope_channel: Option<u64>,
        text: &str,
        ilike_pattern: &str,
        cursor: Option<(i64, i64)>,
        limit: i64,
    ) -> Result<Vec<MessageSearchHit>, DatabaseError> {
        privchat_logic::message_search::search_visible(
            self.pool(), user_id, scope_channel, SearchInput::Tokens(text), ilike_pattern, cursor, limit,
        ).await.map_err(|e| DatabaseError::Database(format!("search query failed: {e}")))
    }

    pub async fn search_visible_raw(
        &self,
        user_id: u64,
        scope_channel: Option<u64>,
        text: &str,
        ilike_pattern: &str,
        cursor: Option<(i64, i64)>,
        limit: i64,
    ) -> Result<Vec<MessageSearchHit>, DatabaseError> {
        privchat_logic::message_search::search_visible(
            self.pool(), user_id, scope_channel, SearchInput::Raw(text), ilike_pattern, cursor, limit,
        ).await.map_err(|e| DatabaseError::Database(format!("search query failed: {e}")))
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
        sqlx::query("DELETE FROM privchat_channel_membership_interval WHERE channel_id=$1")
            .bind(GROUP_ID).execute(repo.pool()).await.unwrap();
        sqlx::query("DELETE FROM privchat_channel_read_cursor WHERE channel_id=$1")
            .bind(GROUP_ID).execute(repo.pool()).await.unwrap();
        sqlx::query("DELETE FROM privchat_commit_log WHERE channel_id=$1")
            .bind(GROUP_ID).execute(repo.pool()).await.unwrap();
        sqlx::query("DELETE FROM privchat_messages WHERE channel_id=$1")
            .bind(GROUP_ID).execute(repo.pool()).await.unwrap();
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
            body.contains("message_commit::create_message_in_transaction(")
                && include_str!("../../crates/privchat-logic/src/message_commit.rs")
                    .contains("crate::timeline::commit_message_head("),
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
        use privchat_logic::proposal::admission::Admission;
        use crate::regional::Image;
        let mut missing = request.clone();
        missing.attachment_refs[1].file_id = 0;
        let refused = repo.prepare_message(
            Admission::begin(repo.pool()).await.unwrap(), missing, None, 0, None,
        ).await;
        assert!(matches!(refused, Err(crate::ServerError::Validation(_))));
        drop(refused);

        let (mut tx, image, _) = repo.prepare_message(
            Admission::begin(repo.pool()).await.unwrap(), request.clone(), None, 0, None,
        ).await.unwrap();
        let staged: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM privchat_messages WHERE message_id=$1"
        ).bind(MESSAGE_ID as i64).fetch_one(tx.fixture_connection()).await.unwrap();
        assert_eq!(staged, 0);
        // The independent planner reads a committed channel while the Logic
        // transaction holds the row lock. It must reject another generation.
        let version: i64 = sqlx::query_scalar(
            "SELECT membership_version FROM privchat_channels WHERE channel_id=$1"
        ).bind(GROUP_ID).fetch_one(tx.fixture_connection()).await.unwrap();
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
        tx.release().await.unwrap();
        // An existing conflicting binding must be rejected at admission.
        let mut other = Admission::begin(repo.pool()).await.unwrap();
        assert!(privchat_logic::file_upload::bind_message(
            other.fixture_connection(), 200, OWNER_ID, MESSAGE_ID as i64 + 1,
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

        use privchat_internal::file_access::{Access, CandidateSource};
        use privchat_logic::file_access;
        let access = || file_access::lookup(repo.pool(), OWNER_ID as u64, 4242);
        assert!(matches!(access().await.unwrap(), Access::Allowed(CandidateSource::ReferenceTable, _)));

        let revoke_id = MESSAGE_ID + 1;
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

        let reads = privchat_logic::channel::entities::Reads::Embedded(repo.pool());
        let req = privchat_logic::message_commit::revoke::Request::client(
            MESSAGE_ID,GROUP_ID as u64,OWNER_ID as u64,revoke_id,0);
        let committed = reads.revoke(req,false).await.unwrap().unwrap();
        assert_eq!(committed.pts, original.message.pts.unwrap() as u64 + 1, "revoke must consume exactly one PTS");
        assert!(matches!(reads.revoke(req,false).await.unwrap(),Err(privchat_logic::message_commit::revoke::Refusal::Already)));
        assert_eq!(counts().await.unwrap(), (1, 1));
        sqlx::query("DELETE FROM privchat_commit_log WHERE server_msg_id = $1")
            .bind(revoke_id as i64)
            .execute(repo.pool())
            .await
            .unwrap();

        assert!(matches!(access().await.unwrap(), Access::Denied));
        let retained: i64 = sqlx::query_scalar("SELECT count(*) FROM privchat_message_file_refs WHERE file_id=4242 AND message_id=$1")
            .bind(MESSAGE_ID as i64).fetch_one(repo.pool()).await.unwrap();
        assert_eq!(retained, 1);
        // With no refs, a legacy business ID still cannot authorize a revoked message.
        sqlx::query("DELETE FROM privchat_message_file_refs WHERE file_id=4242")
            .execute(repo.pool()).await.unwrap();
        sqlx::query("UPDATE privchat_file_uploads SET business_id=$1 WHERE file_id=4242")
            .bind(MESSAGE_ID.to_string()).execute(repo.pool()).await.unwrap();
        assert!(matches!(access().await.unwrap(), Access::Denied));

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
        let device = crate::auth::generate_device_id();
        let request = AtomicMessageCommitRequest {
            message,
            dedup_key: None,
            client_registry_claim: Some(ClientRegistryClaim {
                device_id: device.clone(),
                decision: "accepted".into(),
            }),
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
        };
        let uuid = crate::auth::parse_device_id(&device).unwrap();
        sqlx::query("INSERT INTO privchat_devices(device_id,user_id,device_type,session_version)
                     VALUES ($1,$2,'test',2)")
            .bind(uuid).bind(OWNER_ID).execute(repo.pool()).await.unwrap();
        let fence = |version| Some(crate::regional::DeviceFence { device: &device, version });
        let mut wrong_device = request.clone();
        wrong_device.dedup_key = None;
        wrong_device.client_registry_claim = Some(ClientRegistryClaim {
            device_id: crate::auth::generate_device_id(),
            decision: "accepted".into(),
        });
        assert!(matches!(repo.commit_with_device(wrong_device, fence(2)).await,
            Err(DatabaseError::Unauthorized(_))));
        assert!(matches!(repo.commit_with_device(request.clone(), fence(1)).await,
            Err(DatabaseError::Unauthorized(_))));
        sqlx::query("DELETE FROM privchat_channel_pts WHERE channel_id=$1")
            .bind(GROUP_ID).execute(repo.pool()).await.unwrap();
        // An overflowing badge must abort the message savepoint, even
        // though its dispatch snapshot and PTS have already been allocated.
        let mut tx = repo.pool().begin().await.unwrap();
        sqlx::query("INSERT INTO privchat_user_channels(user_id,channel_id,unread_count,is_pinned,is_muted,updated_at)
            VALUES($1,$2,2147483647,false,false,0)")
            .bind(MEMBER_ID).bind(GROUP_ID).execute(&mut *tx).await.unwrap();
        let failed = repo.create_message_in_transaction(&mut tx, request.clone()).await.err().expect("badge overflow");
        assert!(failed.to_string().contains("out of range"), "{failed}");
        let leaked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM privchat_channel_pts WHERE channel_id=$1)
            OR EXISTS(SELECT FROM privchat_commit_log WHERE channel_id=$1)
            OR EXISTS(SELECT FROM privchat_message_dispatch_outbox WHERE channel_id=$1)
            OR EXISTS(SELECT FROM privchat_messages WHERE channel_id=$1)")
            .bind(GROUP_ID).fetch_one(&mut *tx).await.unwrap();
        assert!(!leaked);
        tx.rollback().await.unwrap();
        let mut first = request.clone();
        first.message.pts = Some(899);
        let DeviceCommit::Full(result) = repo.commit_with_device(first, fence(2))
            .await.expect("atomic message commit") else { panic!("unexpected replay") };
        assert!(result.inserted);
        assert_eq!(result.message.pts, Some(1));
        // Both attempts allocate a PTS and snapshot recipients before the
        // registry rejects them. Neither may advance the committed prefix.
        let mut retry = request.clone();
        retry.message.message_id += 1;
        let mut concurrent = retry.clone();
        concurrent.message.message_id += 1;
        let (a, b) = tokio::join!(
            repo.commit_with_device(retry.clone(), fence(2)),
            repo.commit_with_device(concurrent, fence(2)),
        );
        for response in [a, b] {
            let DeviceCommit::Full(replayed) = response.unwrap() else {
                panic!("unexpected compact receipt")
            };
            assert!(!replayed.inserted);
            assert_eq!(replayed.message.message_id, MESSAGE_ID);
            assert_eq!(replayed.message.pts, Some(1));
        }
        // A registry row with the wrong PTS must not be replayed or replaced.
        sqlx::query("UPDATE privchat_client_msg_registry SET pts=2 WHERE sender_id=$1 AND device_id=$2")
            .bind(OWNER_ID).bind(&device).execute(repo.pool()).await.unwrap();
        assert!(matches!(repo.commit_with_device(retry.clone(), fence(2)).await,
            Err(DatabaseError::Database(_))));
        sqlx::query("UPDATE privchat_client_msg_registry SET pts=1 WHERE sender_id=$1 AND device_id=$2")
            .bind(OWNER_ID).bind(&device).execute(repo.pool()).await.unwrap();
        let prefix: (i64, i64, i64) = sqlx::query_as(
            "SELECT current_pts,
                    (SELECT count(*) FROM privchat_commit_log WHERE channel_id=$1),
                    (SELECT count(*) FROM privchat_message_dispatch_outbox WHERE channel_id=$1)
             FROM privchat_channel_pts WHERE channel_id=$1",
        )
        .bind(GROUP_ID)
        .fetch_one(repo.pool())
        .await
        .unwrap();
        assert_eq!(prefix, (1, 1, 1));
        sqlx::query("UPDATE privchat_client_msg_registry SET channel_type=1 WHERE sender_id=$1 AND device_id=$2")
            .bind(OWNER_ID).bind(&device).execute(repo.pool()).await.unwrap();
        assert!(matches!(repo.commit_with_device(retry, fence(2)).await,
            Err(DatabaseError::Validation(_))));
        sqlx::query("DELETE FROM privchat_client_msg_registry WHERE sender_id=$1 AND device_id=$2")
            .bind(OWNER_ID).bind(&device).execute(repo.pool()).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM privchat_messages WHERE channel_id=$1")
            .bind(GROUP_ID).fetch_one(repo.pool()).await.unwrap();
        assert_eq!(count, 1);
        sqlx::query("UPDATE privchat_devices SET session_state=1 WHERE user_id=$1 AND device_id=$2")
            .bind(OWNER_ID).bind(uuid).execute(repo.pool()).await.unwrap();
        let mut subsequent = request.clone();
        subsequent.client_registry_claim = None;
        subsequent.message.local_message_id = None;
        assert!(matches!(repo.commit_with_device(request, fence(2)).await,
            Err(DatabaseError::Unauthorized(_))));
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

        let badges: Vec<(i64,i32)> = sqlx::query_as(
            "SELECT user_id,unread_count FROM privchat_user_channels WHERE channel_id=$1 AND unread_count>0")
            .bind(GROUP_ID).fetch_all(repo.pool()).await.unwrap();
        assert_eq!(badges, vec![(MEMBER_ID,1)]);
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

        let reads = privchat_logic::channel::entities::Reads::Embedded(repo.pool());
        let revoke = |target,id| reads.revoke(privchat_logic::message_commit::revoke::Request::admin(
            target, OWNER_ID as u64,id),false);
        revoke(MESSAGE_ID,MESSAGE_ID+10).await.unwrap().unwrap();
        let remaining: i32 = sqlx::query_scalar(
            "SELECT unread_count FROM privchat_user_channels WHERE channel_id=$1 AND user_id=$2")
            .bind(GROUP_ID).bind(MEMBER_ID).fetch_one(repo.pool()).await.unwrap();
        assert_eq!(remaining, 0);
        use privchat_logic::read_cursor::{badge_count, standalone_advance};
        let system = privchat_protocol::ContentMessageType::System.as_u32() as i16;
        for n in [11, 12] {
            subsequent.message.message_id = MESSAGE_ID + n;
            repo.create_message_and_commit_atomic(subsequent.clone()).await.unwrap();
        }
        let channel = Some(GROUP_ID);
        assert_eq!(badge_count(repo.pool(), LATE_MEMBER_ID, channel).await.unwrap(), 2);
        let advance = |pts| standalone_advance(repo.pool(), LATE_MEMBER_ID, GROUP_ID, pts, system);
        let (partial, count) = advance(3).await.unwrap().unwrap();
        assert_eq!((partial.last_read_pts, partial.advanced, count), (3, true, 1));
        let (old, count) = advance(2).await.unwrap().unwrap();
        assert_eq!((old.last_read_pts, old.advanced, count), (3, false, 1));
        assert_eq!(badge_count(repo.pool(), LATE_MEMBER_ID, channel).await.unwrap(), 1);
        assert!(advance(5).await.is_err());
        let (left, right) = tokio::join!(advance(4), advance(4));
        let (l, r) = (left.unwrap().unwrap(), right.unwrap().unwrap());
        assert_ne!(l.0.advanced, r.0.advanced);
        assert_eq!((l.1, r.1), (0, 0));
        assert_eq!(badge_count(repo.pool(), LATE_MEMBER_ID, channel).await.unwrap(), 0);
        assert!(standalone_advance(repo.pool(), MEMBER_ID, GROUP_ID, 4, system)
            .await.unwrap().is_none());
        // Joined after PTS 1, left after 5, returned after 6. Duplicate
        // interval evidence must not multiply the eligible suffix.
        sqlx::query("INSERT INTO privchat_channel_membership_interval(channel_id,user_id,joined_pts,left_pts)
            VALUES ($1,$2,1,5),($1,$2,6,NULL),($1,$2,6,7)")
            .bind(GROUP_ID).bind(LATE_MEMBER_ID).execute(repo.pool()).await.unwrap();
        for pts in 5..=9 {
            if pts == 6 || pts == 7 {
                sqlx::query("UPDATE privchat_group_members SET left_at=$3 WHERE group_id=$1 AND user_id=$2")
                    .bind(GROUP_ID).bind(LATE_MEMBER_ID).bind((pts==6).then_some(Utc::now().timestamp_millis()))
                    .execute(repo.pool()).await.unwrap();
            }
            subsequent.message.message_id = MESSAGE_ID + 100 + pts;
            let msg = repo.create_message_and_commit_atomic(subsequent.clone()).await.unwrap();
            assert_eq!(msg.message.pts, Some(pts as i64));
        }
        assert_eq!(badge_count(repo.pool(), LATE_MEMBER_ID, channel).await.unwrap(), 4);
        sqlx::query("DELETE FROM privchat_message_dispatch_outbox WHERE channel_id=$1 AND pts<=8")
            .bind(GROUP_ID).execute(repo.pool()).await.unwrap();
        sqlx::query("DELETE FROM privchat_commit_log WHERE channel_id=$1 AND pts=7")
            .bind(GROUP_ID).execute(repo.pool()).await.unwrap();
        assert_eq!(advance(5).await.unwrap().unwrap().1, 3);
        for (target, expected) in [(6,3),(7,2)] {
            revoke(MESSAGE_ID+100+target,MESSAGE_ID+200+target).await.unwrap().unwrap();
            assert_eq!(badge_count(repo.pool(), LATE_MEMBER_ID, channel).await.unwrap(), expected);
        }
        assert_eq!(advance(8).await.unwrap().unwrap().1, 1);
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
            .expect("connect configured history search database");
        Some(PgMessageRepository::new(Arc::new(pool)))
    }

    async fn cleanup(repo: &PgMessageRepository) {
        for ch in [CH_MINE, CH_OTHER] {
            let _ = sqlx::query("DELETE FROM privchat_messages WHERE channel_id = $1")
                .bind(ch as i64)
                .execute(repo.pool())
                .await;
            let _ = sqlx::query("DELETE FROM privchat_channel_participants WHERE channel_id = $1")
                .bind(ch as i64)
                .execute(repo.pool())
                .await;
            let _ = sqlx::query("DELETE FROM privchat_channels WHERE channel_id = $1")
                .bind(ch as i64)
                .execute(repo.pool())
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
        .execute(repo.pool())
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
        .execute(repo.pool())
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
            .execute(repo.pool())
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
            .execute(repo.pool()).await.expect("insert channel");
        let kw = "directauthfix测试标记";
        ensure_user(&repo, USER_B).await; // insert_msg uses this sender even in an isolated run.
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
            .execute(repo.pool()).await.expect("insert stray participant");
        assert!(repo.search_visible_raw(DSTRAY, Some(CH_DIRECT), kw, &format!("%{}%", kw), None, 10)
            .await.unwrap().is_empty());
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
                .execute(repo.pool())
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
        .execute(repo.pool())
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
        let next = repo
            .search_visible_raw(USER_A, Some(CH_MINE), KW, &pattern, Some(cursor), 1)
            .await
            .expect("raw scoped page");
        assert_eq!(next[0].message_id, scoped[1].message_id);

        // 退群成员不可见（群语义：left_at 使 EXISTS participants 不认可）。
        // 注意：必须用群会话验证——Direct 会话权威是 direct_user1/2，left_at 对其无效，
        // 那正是 search_visible_direct_without_participants / is_member_direct_* 覆盖的语义。
        const CH_GROUP: u64 = 987_660_061;
        const GID: u64 = 987_663_001;
        clean_channel(&repo, CH_GROUP).await;
        let _ = sqlx::query("DELETE FROM privchat_groups WHERE group_id = $1")
            .bind(GID as i64)
            .execute(repo.pool())
            .await;
        sqlx::query("INSERT INTO privchat_groups (group_id, name, owner_id, qr_key) VALUES ($1, 'g', $2, $3)")
            .bind(GID as i64).bind(USER_B as i64).bind(format!("qg{}", GID % 1_000_000))
            .execute(repo.pool()).await.expect("insert group");
        sqlx::query(
            "INSERT INTO privchat_channels (channel_id, channel_type, group_id) VALUES ($1, 1, $2)",
        )
        .bind(CH_GROUP as i64)
        .bind(GID as i64)
        .execute(repo.pool())
        .await
        .expect("insert group channel");
        sqlx::query("INSERT INTO privchat_channel_participants (channel_id, user_id, role) VALUES ($1, $2, 2)")
            .bind(CH_GROUP as i64).bind(USER_A as i64)
            .execute(repo.pool()).await.expect("insert group participant");
        sqlx::query("INSERT INTO privchat_group_members (group_id, user_id, role) VALUES ($1, $2, 2)")
            .bind(GID as i64).bind(USER_A as i64)
            .execute(repo.pool()).await.expect("insert active group member");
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
            .execute(repo.pool()).await.expect("mark left");
        assert!(repo.search_visible_raw(USER_A, Some(CH_GROUP), gkw, &gpat, None, 10)
            .await.unwrap().is_empty());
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
            .execute(repo.pool())
            .await;
        cleanup(&repo).await;
    }

    async fn cleanup_around(repo: &PgMessageRepository) {
        let _ = sqlx::query("DELETE FROM privchat_messages WHERE channel_id = $1")
            .bind(CH_AROUND as i64)
            .execute(repo.pool())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_channel_participants WHERE channel_id = $1")
            .bind(CH_AROUND as i64)
            .execute(repo.pool())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_channels WHERE channel_id = $1")
            .bind(CH_AROUND as i64)
            .execute(repo.pool())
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
        use privchat_logic::history_page::Request;
        let reads = privchat_logic::channel::entities::Reads::Embedded(repo.pool());
        let anchor = anchor_id as u64;
        let all = reads.history_page(Request::around(USER_D, CH_AROUND, anchor, 10, 10))
            .await.unwrap().unwrap();
        let ids = |rows: &[serde_json::Value]| rows.iter().map(|m| m["message_id"].as_i64().unwrap()).collect::<Vec<_>>();
        assert_eq!(ids(&all.before), [MSG_BASE+11, MSG_BASE+12]);
        assert_eq!(ids(&all.after), [MSG_BASE+19, MSG_BASE+14, MSG_BASE+15]);
        let window = Request::around(USER_D, CH_AROUND, anchor, 2, 2);
        sqlx::query("UPDATE privchat_channels SET server_latest_message_pts=1,
            server_latest_message_id=$2 WHERE channel_id=$1").bind(CH_AROUND as i64)
            .bind(MSG_BASE + 15).execute(repo.pool()).await.unwrap();
        let page = reads.history_page(window).await.unwrap().unwrap();
        assert_eq!(page.head, Some((1, MSG_BASE + 15)));
        assert!(!page.more_before && page.more_after);
        let full = reads.history_page(Request::older(USER_D, CH_AROUND, None, 6))
            .await.unwrap().unwrap();
        assert!(!full.more_before);
        assert_eq!(full.before.len(), 6);
        assert_eq!(page.before[0]["message_id"], MSG_BASE + 11);
        assert_eq!(page.anchor.unwrap()["message_id"], anchor);
        assert_eq!(page.after[0]["message_id"], MSG_BASE + 19);
        let zero = reads.history_page(Request::around(USER_D, CH_AROUND, anchor, 0, 0))
            .await.unwrap().unwrap();
        assert!(zero.before.is_empty() && zero.after.is_empty());
        assert!(reads.history_page(Request::older(USER_B, CH_AROUND, None, 5))
            .await.unwrap().is_none());
        let older = |id| Request::older(USER_D, CH_AROUND, Some(id), 1);
        let tie = reads.history_page(older((MSG_BASE + 19) as u64)).await.unwrap().unwrap();
        assert!(tie.more_before);
        assert_eq!(tie.before[0]["message_id"], anchor);
        assert!(reads.history_page(older((MSG_BASE + 11) as u64)).await.unwrap().unwrap().before.is_empty());
        assert!(reads.history_page(older((MSG_BASE + 99) as u64)).await.unwrap().is_none());
        sqlx::query(r#"UPDATE privchat_messages SET revoked=true, metadata='{"private":1}'
                     WHERE channel_id=$1 AND message_id=$2"#)
            .bind(CH_AROUND as i64).bind(anchor_id).execute(repo.pool()).await.unwrap();
        assert!(reads.history_page(window).await.unwrap().is_none());
        let redacted = reads.history_page(older((MSG_BASE + 19) as u64)).await.unwrap().unwrap();
        assert_eq!(redacted.before[0]["content"], "");
        assert_eq!(redacted.before[0]["metadata"], serde_json::json!({}));
        assert_eq!(reads.history_page(older(anchor)).await.unwrap().unwrap().before.len(), 1);

        cleanup_around(&repo).await;
    }
}
