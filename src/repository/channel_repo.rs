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

    /// 创建会话（通用方法）
    async fn create(&self, channel: &Channel) -> Result<Channel, DatabaseError>;

    /// 创建或获取私聊会话。返回 (会话, 是否本次新创建)。
    /// source/source_id 与添加好友规范一致，仅在新创建时写入 DB。
    async fn create_or_get_direct_channel(
        &self,
        user1_id: u64,
        user2_id: u64,
        source: Option<&str>,
        source_id: Option<&str>,
    ) -> Result<(Channel, bool), DatabaseError>;

    /// 创建群聊会话
    async fn create_group_channel(&self, group_id: u64) -> Result<Channel, DatabaseError>;

    /// 更新会话
    async fn update(&self, channel: &Channel) -> Result<Channel, DatabaseError>;

    /// 删除会话
    async fn delete(&self, channel_id: u64) -> Result<(), DatabaseError>;

    /// 获取会话参与者
    async fn get_participants(
        &self,
        channel_id: u64,
    ) -> Result<Vec<crate::model::ChannelParticipant>, DatabaseError>;

    /// 按用户从 DB 查询其参与且未退出的会话 ID 列表（用于服务重启后恢复会话列表）
    async fn list_channel_ids_by_user(&self, user_id: u64) -> Result<Vec<u64>, DatabaseError>;

    /// 添加参与者到数据库
    async fn add_participant(
        &self,
        channel_id: u64,
        user_id: u64,
        role: crate::model::channel::MemberRole,
    ) -> Result<(), DatabaseError>;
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
        Self { pool, direct_view: Default::default() }
    }

    /// 获取数据库连接池（用于直接执行 SQL）
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

impl ChannelRepository for PgChannelRepository {
    /// 根据ID查找会话
    async fn find_by_id(&self, channel_id: u64) -> Result<Option<Channel>, DatabaseError> {
        #[derive(sqlx::FromRow)]
        struct ChannelRow {
            channel_id: i64, // PostgreSQL BIGINT
            channel_type: i16,
            direct_user1_id: Option<i64>, // PostgreSQL BIGINT
            direct_user2_id: Option<i64>, // PostgreSQL BIGINT
            group_id: Option<i64>,        // PostgreSQL BIGINT
            last_message_id: Option<i64>, // PostgreSQL BIGINT
            last_message_at: Option<i64>,
            message_count: i64,
            created_at: i64,
            updated_at: i64,
            sync_version: i64,
        }

        let row = sqlx::query_as::<_, ChannelRow>(
            r#"
            SELECT 
                channel_id,
                channel_type,
                direct_user1_id,
                direct_user2_id,
                group_id,
                last_message_id,
                last_message_at,
                message_count,
                created_at,
                updated_at,
                sync_version
            FROM privchat_channels
            WHERE channel_id = $1
            "#,
        )
        .bind(channel_id as i64) // PostgreSQL BIGINT
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to query channel: {}", e)))?;

        match row {
            Some(r) => Ok(Some(Channel::from_db_row(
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
            ))),
            None => Ok(None),
        }
    }

    /// 创建会话（通用方法）
    async fn create(&self, channel: &Channel) -> Result<Channel, DatabaseError> {
        let (
            channel_id,
            channel_type,
            direct_user1_id,
            direct_user2_id,
            group_id,
            last_message_id,
            last_message_at,
            message_count,
            created_at,
            updated_at,
        ) = channel.to_db_values();

        tracing::info!(
            "🔧 [ChannelRepo] create() 开始: channel_id={}, type={}, user1={:?}, user2={:?}",
            channel_id,
            channel_type,
            direct_user1_id,
            direct_user2_id
        );

        // 如果 channel_id 为 0，说明需要数据库自动生成（BIGSERIAL）
        let actual_conv_id = if channel_id == 0 {
            tracing::info!("🔧 [ChannelRepo] 使用数据库自增ID");
            let row = sqlx::query_as::<_, (i64,)>(
                r#"
                INSERT INTO privchat_channels (
                    channel_type, direct_user1_id, direct_user2_id,
                    group_id, last_message_id, last_message_at, message_count,
                    created_at, updated_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                RETURNING channel_id
                "#,
            )
            .bind(channel_type)
            .bind(direct_user1_id)
            .bind(direct_user2_id)
            .bind(group_id)
            .bind(last_message_id)
            .bind(last_message_at)
            .bind(message_count)
            .bind(created_at)
            .bind(updated_at)
            .fetch_one(self.pool.as_ref())
            .await
            .map_err(|e| {
                tracing::error!("❌ [ChannelRepo] 数据库插入失败: {}", e);
                DatabaseError::Database(format!("Failed to create channel: {}", e))
            })?;

            let id = row.0 as u64;
            tracing::info!("✅ [ChannelRepo] 数据库插入成功，返回ID: {}", id);
            id
        } else {
            tracing::info!("🔧 [ChannelRepo] 使用指定ID: {}", channel_id);
            // 指定 channel_id 的写入绝不覆盖已有行:历史上这里是
            // ON CONFLICT DO UPDATE,群创建撞上已有 DM channel 时会把 DM
            // 行改写成群(会话劫持)。现在冲突时只允许幂等命中
            // (同 type 同 group_id 的重放),否则显式报错。
            let res = sqlx::query(
                r#"
                INSERT INTO privchat_channels (
                    channel_id, channel_type, direct_user1_id, direct_user2_id,
                    group_id, last_message_id, last_message_at, message_count,
                    created_at, updated_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
                ON CONFLICT (channel_id) DO NOTHING
                "#,
            )
            .bind(channel_id as i64)
            .bind(channel_type)
            .bind(direct_user1_id)
            .bind(direct_user2_id)
            .bind(group_id)
            .bind(last_message_id)
            .bind(last_message_at)
            .bind(message_count)
            .bind(created_at)
            .bind(updated_at)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| DatabaseError::Database(format!("Failed to create channel: {}", e)))?;

            if res.rows_affected() == 0 {
                let existing = self.find_by_id(channel_id as u64).await?;
                match existing {
                    Some(ch)
                        if ch.channel_type == channel.channel_type
                            && ch.group_id == channel.group_id =>
                    {
                        tracing::info!(
                            "ℹ️ [ChannelRepo] channel {} 已存在且形态一致，幂等返回",
                            channel_id
                        );
                        return Ok(ch);
                    }
                    _ => {
                        tracing::error!(
                            "❌ [ChannelRepo] channel_id {} 已被其他会话占用，拒绝覆盖",
                            channel_id
                        );
                        return Err(DatabaseError::Database(format!(
                            "channel_id {} already taken by another conversation",
                            channel_id
                        )));
                    }
                }
            }

            channel_id as u64
        };

        // 返回创建的会话
        self.find_by_id(actual_conv_id).await.and_then(|opt| {
            opt.ok_or_else(|| {
                DatabaseError::NotFound("Channel not found after creation".to_string())
            })
        })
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

        if crate::regional::enabled() {
            let (row, created) = crate::regional::direct::get_or_create(
                self.pool.as_ref(), self.direct_view.get(), left, right, source, source_id,
            )
            .await
            .map_err(|e| DatabaseError::Database(format!("regional direct channel: {e}")))?;
            let channel = Channel::from_db_row(
                row.channel_id, 0, Some(row.direct_user1_id), Some(row.direct_user2_id),
                None, row.last_message_id, row.last_message_at, row.message_count,
                row.created_at, row.updated_at, row.sync_version,
            );
            return Ok((channel, created));
        }

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DatabaseError::Database(format!("Failed to begin tx: {}", e)))?;

        // 使用事务级 advisory lock，避免并发创建同一对私聊会话导致重复 channel。
        let lock_key: i64 = ((left as i64) << 32) ^ ((right as i64) & 0xFFFF_FFFF);
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(lock_key)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                DatabaseError::Database(format!("Failed to acquire direct-channel lock: {}", e))
            })?;

        // 先尝试查找已存在的会话（两个方向都要检查）
        let existing = sqlx::query_as::<_, (i64,)>(
            r#"
            SELECT channel_id
            FROM privchat_channels
            WHERE channel_type = 0
            AND (
                (direct_user1_id = $1 AND direct_user2_id = $2)
                OR (direct_user1_id = $2 AND direct_user2_id = $1)
            )
            LIMIT 1
            "#,
        )
        .bind(left as i64)
        .bind(right as i64)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to query existing channel: {}", e)))?;

        if let Some((conv_id,)) = existing {
            tx.commit()
                .await
                .map_err(|e| DatabaseError::Database(format!("Failed to commit tx: {}", e)))?;
            // 返回已存在的会话（非本次创建）
            let ch = self.find_by_id(conv_id as u64).await.and_then(|opt| {
                opt.ok_or_else(|| DatabaseError::NotFound("Channel not found".to_string()))
            })?;
            return Ok((ch, false));
        }

        // 创建新会话 - channel_id 由数据库自动生成（BIGSERIAL），写入来源
        // 使用 ON CONFLICT DO NOTHING 兜底：若唯一部分索引已有记录，则不写入，
        // 下面回退到按 (left, right) / (right, left) 反查已存在行。
        let now = chrono::Utc::now().timestamp_millis();

        let inserted = sqlx::query_as::<_, (i64,)>(
            r#"
            INSERT INTO privchat_channels (
                channel_type, direct_user1_id, direct_user2_id,
                create_source, create_source_id,
                created_at, updated_at
            )
            VALUES (0, $1, $2, $3, $4, $5, $5)
            ON CONFLICT DO NOTHING
            RETURNING channel_id
            "#,
        )
        .bind(left as i64)
        .bind(right as i64)
        .bind(source)
        .bind(source_id)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to create channel: {}", e)))?;

        let conv_id_u64 = match inserted {
            Some((id,)) => id as u64,
            None => {
                // 并发窗口下另一个事务抢先插入，按规范化方向回查
                let existing = sqlx::query_as::<_, (i64,)>(
                    r#"
                    SELECT channel_id
                    FROM privchat_channels
                    WHERE channel_type = 0
                      AND (
                          (direct_user1_id = $1 AND direct_user2_id = $2)
                          OR (direct_user1_id = $2 AND direct_user2_id = $1)
                      )
                    LIMIT 1
                    "#,
                )
                .bind(left as i64)
                .bind(right as i64)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| {
                    DatabaseError::Database(format!(
                        "Failed to re-query channel after conflict: {}",
                        e
                    ))
                })?;

                match existing {
                    Some((id,)) => {
                        tx.commit().await.map_err(|e| {
                            DatabaseError::Database(format!("Failed to commit tx: {}", e))
                        })?;
                        let ch = self.find_by_id(id as u64).await.and_then(|opt| {
                            opt.ok_or_else(|| {
                                DatabaseError::NotFound("Channel not found".to_string())
                            })
                        })?;
                        return Ok((ch, false));
                    }
                    None => {
                        return Err(DatabaseError::Database(
                            "INSERT returned no row but no existing direct channel found"
                                .to_string(),
                        ));
                    }
                }
            }
        };

        // 创建参与者记录
        sqlx::query(
            r#"
            INSERT INTO privchat_channel_participants (
                channel_id, user_id, role, joined_at
            )
            VALUES ($1, $2, 2, $3), ($1, $4, 2, $3)
            ON CONFLICT DO NOTHING
            "#,
        )
        .bind(conv_id_u64 as i64)
        .bind(user1_id as i64)
        .bind(now)
        .bind(user2_id as i64)
        .execute(&mut *tx)
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to create participants: {}", e)))?;

        tx.commit()
            .await
            .map_err(|e| DatabaseError::Database(format!("Failed to commit tx: {}", e)))?;

        let ch = self.find_by_id(conv_id_u64).await.and_then(|opt| {
            opt.ok_or_else(|| {
                DatabaseError::NotFound("Channel not found after creation".to_string())
            })
        })?;
        Ok((ch, true))
    }

    /// 创建群聊会话
    async fn create_group_channel(&self, group_id: u64) -> Result<Channel, DatabaseError> {
        // 检查是否已存在
        let existing = sqlx::query_as::<_, (i64,)>(
            "SELECT channel_id FROM privchat_channels WHERE group_id = $1 AND channel_type = 1 LIMIT 1"
        )
        .bind(group_id as i64)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to query existing group channel: {}", e)))?;

        if let Some((conv_id,)) = existing {
            return self.find_by_id(conv_id as u64).await.and_then(|opt| {
                opt.ok_or_else(|| DatabaseError::NotFound("Channel not found".to_string()))
            });
        }

        // 创建新会话 - channel_id 由数据库自动生成（BIGSERIAL）
        let now = chrono::Utc::now().timestamp_millis();

        let conv_id = sqlx::query_as::<_, (i64,)>(
            r#"
            INSERT INTO privchat_channels (
                channel_type, group_id,
                created_at, updated_at
            )
            VALUES (1, $1, $2, $2)
            RETURNING channel_id
            "#,
        )
        .bind(group_id as i64)
        .bind(now)
        .fetch_one(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to create group channel: {}", e)))?;

        // 返回创建的会话
        self.find_by_id(conv_id.0 as u64).await.and_then(|opt| {
            opt.ok_or_else(|| {
                DatabaseError::NotFound("Channel not found after creation".to_string())
            })
        })
    }

    /// 更新会话
    async fn update(&self, channel: &Channel) -> Result<Channel, DatabaseError> {
        let (
            conv_id,
            conv_type,
            direct_user1_id,
            direct_user2_id,
            group_id,
            last_message_id,
            last_message_at,
            message_count,
            _created_at,
            updated_at,
        ) = channel.to_db_values();

        let rows_affected = sqlx::query(
            r#"
            UPDATE privchat_channels
            SET 
                channel_type = $2,
                direct_user1_id = $3,
                direct_user2_id = $4,
                group_id = $5,
                last_message_id = $6,
                last_message_at = $7,
                message_count = $8,
                updated_at = $9
            WHERE channel_id = $1
            "#,
        )
        .bind(conv_id)
        .bind(conv_type)
        .bind(direct_user1_id)
        .bind(direct_user2_id)
        .bind(group_id)
        .bind(last_message_id)
        .bind(last_message_at)
        .bind(message_count)
        .bind(updated_at)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to update channel: {}", e)))?;

        if rows_affected.rows_affected() == 0 {
            return Err(DatabaseError::NotFound("Channel not found".to_string()));
        }

        Ok(channel.clone())
    }

    /// 删除会话
    async fn delete(&self, channel_id: u64) -> Result<(), DatabaseError> {
        let rows_affected = sqlx::query("DELETE FROM privchat_channels WHERE channel_id = $1")
            .bind(channel_id as i64)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| DatabaseError::Database(format!("Failed to delete channel: {}", e)))?;

        if rows_affected.rows_affected() == 0 {
            return Err(DatabaseError::NotFound("Channel not found".to_string()));
        }

        Ok(())
    }

    /// 获取会话参与者
    async fn get_participants(
        &self,
        channel_id: u64,
    ) -> Result<Vec<crate::model::ChannelParticipant>, DatabaseError> {
        #[derive(sqlx::FromRow)]
        struct ParticipantRow {
            channel_id: i64, // PostgreSQL BIGINT
            user_id: i64,    // PostgreSQL BIGINT
            role: i16,
            nickname: Option<String>,
            permissions: Option<serde_json::Value>,
            mute_until: Option<i64>,
            joined_at: i64,
            left_at: Option<i64>,
        }

        let rows = sqlx::query_as::<_, ParticipantRow>(
            r#"
            SELECT 
                channel_id,
                user_id,
                role,
                nickname,
                permissions,
                mute_until,
                joined_at,
                left_at
            FROM privchat_channel_participants
            WHERE channel_id = $1 AND left_at IS NULL
            ORDER BY joined_at ASC
            "#,
        )
        .bind(channel_id as i64)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to query participants: {}", e)))?;

        Ok(rows
            .into_iter()
            .map(|r| {
                crate::model::ChannelParticipant::from_db_row(
                    r.channel_id,
                    r.user_id,
                    r.role,
                    r.nickname,
                    r.permissions
                        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
                    r.mute_until,
                    r.joined_at,
                    r.left_at,
                )
            })
            .collect())
    }

    /// 按用户从 DB 查询其参与且未退出的会话 ID 列表
    async fn list_channel_ids_by_user(&self, user_id: u64) -> Result<Vec<u64>, DatabaseError> {
        let rows = sqlx::query_as::<_, (i64,)>(
            r#"
            SELECT DISTINCT channel_id
            FROM privchat_channel_participants
            WHERE user_id = $1 AND left_at IS NULL
            ORDER BY channel_id ASC
            "#,
        )
        .bind(user_id as i64)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| {
            DatabaseError::Database(format!("Failed to list channel ids by user: {}", e))
        })?;
        Ok(rows.into_iter().map(|(id,)| id as u64).collect())
    }

    /// 添加参与者到数据库
    async fn add_participant(
        &self,
        channel_id: u64,
        user_id: u64,
        role: crate::model::channel::MemberRole,
    ) -> Result<(), DatabaseError> {
        let now = chrono::Utc::now().timestamp_millis();

        sqlx::query(
            r#"
            INSERT INTO privchat_channel_participants (
                channel_id, user_id, role, joined_at
            )
            VALUES ($1, $2, $3, $4)
            ON CONFLICT (channel_id, user_id) DO UPDATE SET
                role = EXCLUDED.role,
                left_at = NULL
            "#,
        )
        .bind(channel_id as i64)
        .bind(user_id as i64)
        .bind(role as i16)
        .bind(now)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to add participant: {}", e)))?;

        // 开一段成员区间（READ_STATUS_SPEC §6.5.3）。
        //
        // 上面那条 upsert 在重新入群时把 left_at 清空、joined_at 改写，所以它只保留
        // **当前**这段关系；多次进出的历史会被覆盖掉。而「这条消息发出时你在不在群里」
        // 恰恰需要历史。区间表按 pts 记录，与消息同一把尺子。
        //
        // 已有未关闭区间时不重复开——重复调用 add_participant 不该造出多段。
        sqlx::query(
            r#"
            INSERT INTO privchat_channel_membership_interval (channel_id, user_id, joined_pts)
            SELECT $1, $2, COALESCE(
                (SELECT current_pts FROM privchat_channel_pts WHERE channel_id = $1), 0
            )
            WHERE NOT EXISTS (
                SELECT 1 FROM privchat_channel_membership_interval
                WHERE channel_id = $1 AND user_id = $2 AND left_pts IS NULL
            )
            "#,
        )
        .bind(channel_id as i64)
        .bind(user_id as i64)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to open membership interval: {}", e)))?;

        Ok(())
    }
}
