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

//! 会话仓库 - PostgreSQL 实现

use crate::error::DatabaseError;
use crate::model::Channel;
use sqlx::PgPool;
use std::sync::Arc;

/// 会话仓库 trait
pub trait ChannelRepository: Send + Sync {
    /// 根据ID查找会话
    async fn find_by_id(&self, channel_id: u64) -> Result<Option<Channel>, DatabaseError>;

    /// 创建或获取私聊会话。返回 (会话, 是否本次新创建)。
    /// source/source_id 与添加好友规范一致，仅在新创建时写入 DB。
    async fn create_or_get_direct_channel(
        &self,
        user1_id: u64,
        user2_id: u64,
        source: Option<&str>,
        source_id: Option<&str>,
    ) -> Result<(Channel, bool), DatabaseError>;
}

/// 会话仓库 (PostgreSQL 实现)
#[derive(Clone)]
pub struct PgChannelRepository {
    pub(crate) direct_view: Arc<std::sync::OnceLock<privchat_internal::directory_agent::View>>,
    pool: Arc<PgPool>,
}

impl PgChannelRepository {
    /// 创建新的会话仓库
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self {
            pool,
            direct_view: Default::default(),
        }
    }

    /// 获取数据库连接池（用于直接执行 SQL）
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

impl ChannelRepository for PgChannelRepository {
    /// 根据ID查找会话
    async fn find_by_id(&self, channel_id: u64) -> Result<Option<Channel>, DatabaseError> {
        use privchat_logic::channel::snapshot;
        let id = i64::try_from(channel_id).map_err(|e| DatabaseError::Database(e.to_string()))?;
        let value = if let Some(view) = self.direct_view.get() {
            let remote = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            snapshot::remote(&remote, id, None).await
        } else {
            snapshot::load(&self.pool, id, None).await
        }
        .map_err(|e| DatabaseError::Database(format!("channel snapshot: {e}")))?;
        Ok(value.map(|v| {
            let r = v.head;
            Channel::from_db_row(
                r.channel_id,
                r.channel_type,
                r.direct_user1_id,
                r.direct_user2_id,
                r.group_id,
                r.last_message_id,
                r.last_message_at,
                r.message_count,
                r.created_at,
                r.updated_at,
                r.sync_version,
            )
        }))
    }

    /// 创建或获取私聊会话
    async fn create_or_get_direct_channel(
        &self,
        user1_id: u64,
        user2_id: u64,
        source: Option<&str>,
        source_id: Option<&str>,
    ) -> Result<(Channel, bool), DatabaseError> {
        let (left, right) = if user1_id <= user2_id {
            (user1_id, user2_id)
        } else {
            (user2_id, user1_id)
        };

        use privchat_logic::channel::DirectRow;
        let (row, created) = if crate::regional::enabled() {
            crate::regional::direct::get_or_create(
                self.pool.as_ref(),
                self.direct_view.get(),
                left,
                right,
                source,
                source_id,
            )
            .await
        } else if let Some(view) = self.direct_view.get() {
            let remote = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            DirectRow::open_remote(&remote, left as i64, right as i64, source, source_id).await
        } else {
            DirectRow::open(
                self.pool.as_ref(),
                left as i64,
                right as i64,
                source,
                source_id,
            )
            .await
        }
        .map_err(|e| DatabaseError::Database(format!("open Direct: {e}")))?;
        let channel = Channel::from_db_row(
            row.channel_id,
            0,
            Some(row.direct_user1_id),
            Some(row.direct_user2_id),
            None,
            row.last_message_id,
            row.last_message_at,
            row.message_count,
            row.created_at,
            row.updated_at,
            row.sync_version,
        );
        Ok((channel, created))
    }
}
