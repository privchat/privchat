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

//! 用户仓库 - PostgreSQL 实现

use crate::error::DatabaseError;
use crate::regional::account::{db_error, Write as AccountWrite};
use crate::model::user::User;
use crate::rpc::qr::{generate_qr_key, is_qr_key_unique_violation, QR_KEY_MAX_GENERATION_RETRIES};
use sqlx::PgPool;
use std::sync::Arc;

/// 用户仓库 (PostgreSQL 实现)
#[derive(Clone)]
pub struct UserRepository {
    pool: Arc<PgPool>,
    pub(crate) account_writer: Arc<std::sync::OnceLock<privchat_internal::directory_agent::View>>,
}

pub struct RelatedUserSyncEntry {
    pub user: User,
    pub sync_version: u64,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct GroupMemberUserProjection {
    pub user_id: i64,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub user_type: i16,
}

impl UserRepository {
    /// 创建新的用户仓库
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool, account_writer: Arc::default() }
    }

    pub(crate) fn account_operations(&self) -> privchat_logic::channel::entities::Reads<'_> {
        privchat_logic::channel::entities::Reads {
            pool: &self.pool,
            remote: self.account_writer.get().map(|view| privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            }),
        }
    }

    /// 根据ID查找用户
    pub async fn find_by_id(&self, user_id: u64) -> Result<Option<User>, DatabaseError> {
        #[derive(sqlx::FromRow)]
        struct UserRow {
            user_id: i64,
            username: Option<String>,
            password_hash: Option<String>,
            phone: Option<String>,
            email: Option<String>,
            display_name: Option<String>,
            avatar_url: Option<String>,
            user_type: Option<i16>,
            status: Option<i16>,
            privacy_settings: Option<serde_json::Value>,
            created_at: i64,
            updated_at: i64,
            last_active_at: Option<i64>,
            business_system_id: Option<String>,
        }

        let row = sqlx::query_as::<_, UserRow>(
            r#"
            SELECT 
                user_id,
                username,
                password_hash,
                phone,
                email,
                display_name,
                avatar_url,
                user_type,
                status,
                privacy_settings,
                created_at,
                updated_at,
                last_active_at,
                business_system_id
            FROM privchat_users
            WHERE user_id = $1
            "#,
        )
        .bind(user_id as i64)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to query user: {}", e)))?;

        match row {
            Some(r) => Ok(Some(User::from_db_row(
                r.user_id,
                r.username,
                r.password_hash,
                r.phone,
                r.email,
                r.display_name,
                r.avatar_url,
                r.user_type.unwrap_or(0),
                r.status.unwrap_or(0),
                r.privacy_settings
                    .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
                r.created_at,
                r.updated_at,
                r.last_active_at,
                r.business_system_id,
            ))),
            None => Ok(None),
        }
    }

    /// Batch profile projection for a group roster. One roster request must not
    /// degrade into one database query per member.
    pub async fn find_group_member_projections(
        &self,
        user_ids: &[u64],
    ) -> Result<Vec<GroupMemberUserProjection>, DatabaseError> {
        if user_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = user_ids.iter().map(|id| *id as i64).collect::<Vec<_>>();
        sqlx::query_as::<_, GroupMemberUserProjection>(
            r#"
            SELECT
                user_id,
                username,
                display_name,
                avatar_url,
                -- 字面量必须同型：`0` 是 INT4，会把 smallint 列的结果类型抬成 INT4，
                -- 而 sqlx 按声明的 i16 解码 → 运行期 decode 失败。编译和单测都看不见
                -- 这个提升（它发生在 Postgres 侧），只有连真实库才会炸。
                COALESCE(user_type, 0::SMALLINT) AS user_type
            FROM privchat_users
            WHERE user_id = ANY($1::BIGINT[])
            "#,
        )
        .bind(&ids)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| {
            DatabaseError::Database(format!("Failed to batch query group member profiles: {e}"))
        })
    }

    /// 根据用户名查找用户
    pub async fn find_by_username(&self, username: &str) -> Result<Option<User>, DatabaseError> {
        #[derive(sqlx::FromRow)]
        struct UserRow {
            user_id: i64,
            username: Option<String>,
            password_hash: Option<String>,
            phone: Option<String>,
            email: Option<String>,
            display_name: Option<String>,
            avatar_url: Option<String>,
            user_type: Option<i16>,
            status: Option<i16>,
            privacy_settings: Option<serde_json::Value>,
            created_at: i64,
            updated_at: i64,
            last_active_at: Option<i64>,
            business_system_id: Option<String>,
        }

        let row = sqlx::query_as::<_, UserRow>(
            r#"
            SELECT 
                user_id,
                username,
                password_hash,
                phone,
                email,
                display_name,
                avatar_url,
                user_type,
                status,
                privacy_settings,
                created_at,
                updated_at,
                last_active_at,
                business_system_id
            FROM privchat_users
            WHERE LOWER(username) = LOWER($1)
            "#,
        )
        .bind(username)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to query user by username: {}", e)))?;

        match row {
            Some(r) => Ok(Some(User::from_db_row(
                r.user_id,
                r.username,
                r.password_hash,
                r.phone,
                r.email,
                r.display_name,
                r.avatar_url,
                r.user_type.unwrap_or(0),
                r.status.unwrap_or(0),
                r.privacy_settings
                    .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
                r.created_at,
                r.updated_at,
                r.last_active_at,
                r.business_system_id,
            ))),
            None => Ok(None),
        }
    }

    /// 根据手机号查找用户（v1.2 service API 幂等检测用）。
    ///
    /// `phone` 必须是已规范化（trim）后的字符串；不做大小写折叠（手机号本身是数字）。
    pub async fn find_by_phone(&self, phone: &str) -> Result<Option<User>, DatabaseError> {
        #[derive(sqlx::FromRow)]
        struct UserRow {
            user_id: i64,
            username: Option<String>,
            password_hash: Option<String>,
            phone: Option<String>,
            email: Option<String>,
            display_name: Option<String>,
            avatar_url: Option<String>,
            user_type: Option<i16>,
            status: Option<i16>,
            privacy_settings: Option<serde_json::Value>,
            created_at: i64,
            updated_at: i64,
            last_active_at: Option<i64>,
            business_system_id: Option<String>,
        }

        let row = sqlx::query_as::<_, UserRow>(
            r#"
            SELECT
                user_id,
                username,
                password_hash,
                phone,
                email,
                display_name,
                avatar_url,
                user_type,
                status,
                privacy_settings,
                created_at,
                updated_at,
                last_active_at,
                business_system_id
            FROM privchat_users
            WHERE phone = $1
            "#,
        )
        .bind(phone)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to query user by phone: {}", e)))?;

        match row {
            Some(r) => Ok(Some(User::from_db_row(
                r.user_id,
                r.username,
                r.password_hash,
                r.phone,
                r.email,
                r.display_name,
                r.avatar_url,
                r.user_type.unwrap_or(0),
                r.status.unwrap_or(0),
                r.privacy_settings
                    .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
                r.created_at,
                r.updated_at,
                r.last_active_at,
                r.business_system_id,
            ))),
            None => Ok(None),
        }
    }

    /// 根据邮箱查找用户
    pub async fn find_by_email(&self, email: &str) -> Result<Option<User>, DatabaseError> {
        #[derive(sqlx::FromRow)]
        struct UserRow {
            user_id: i64,
            username: Option<String>,
            password_hash: Option<String>,
            phone: Option<String>,
            email: Option<String>,
            display_name: Option<String>,
            avatar_url: Option<String>,
            user_type: Option<i16>,
            status: Option<i16>,
            privacy_settings: Option<serde_json::Value>,
            created_at: i64,
            updated_at: i64,
            last_active_at: Option<i64>,
            business_system_id: Option<String>,
        }

        let row = sqlx::query_as::<_, UserRow>(
            r#"
            SELECT 
                user_id,
                username,
                password_hash,
                phone,
                email,
                display_name,
                avatar_url,
                user_type,
                status,
                privacy_settings,
                created_at,
                updated_at,
                last_active_at,
                business_system_id
            FROM privchat_users
            WHERE LOWER(email) = LOWER($1)
            "#,
        )
        .bind(email)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to query user by email: {}", e)))?;

        match row {
            Some(r) => Ok(Some(User::from_db_row(
                r.user_id,
                r.username,
                r.password_hash,
                r.phone,
                r.email,
                r.display_name,
                r.avatar_url,
                r.user_type.unwrap_or(0),
                r.status.unwrap_or(0),
                r.privacy_settings
                    .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
                r.created_at,
                r.updated_at,
                r.last_active_at,
                r.business_system_id,
            ))),
            None => Ok(None),
        }
    }

    /// 创建用户
    pub async fn create(&self, user: &User) -> Result<User, DatabaseError> {
        self.insert_account(user, None).await
    }

    pub async fn create_with_id(&self, user: &User) -> Result<User, DatabaseError> {
        self.insert_account(user, Some(user.id as i64)).await
    }

    async fn insert_account(&self, user: &User, id: Option<i64>) -> Result<User, DatabaseError> {
        let account = privchat_logic::identity::create::NewAccount {
            id,
            username: user.username.as_deref(),
            password_hash: user.password_hash.as_deref(),
            phone: user.phone.as_deref(),
            email: user.email.as_deref(),
            display_name: user.display_name.as_deref(),
            avatar_url: user.avatar_url.as_deref(),
            user_type: user.user_type,
            status: user.status.to_i16(),
            privacy: &user.privacy_settings,
            created: user.created_at.timestamp_millis(),
            updated: user.updated_at.timestamp_millis(),
            active: user.last_active_at.map(|v| v.timestamp_millis()),
            business: user.business_system_id.as_deref(),
        };
        if let Some(reason) = account.conflict(&self.pool).await
            .map_err(|e| DatabaseError::Database(format!("Failed to check account: {e}")))?
        {
            return Err(DatabaseError::DuplicateEntry(reason));
        }
        let operation = if id.is_some() { "create user with id" } else { "create user" };
        let mut last_err = None;
        for _ in 0..QR_KEY_MAX_GENERATION_RETRIES {
            let qr_key = generate_qr_key();
            let mut write = AccountWrite::begin(&self.pool, None).await.map_err(db_error)?;
            match account.insert(&mut write.tx, &qr_key).await {
                Ok(created) => {
                    write.commit(created).await.map_err(db_error)?;
                    let mut result = user.clone();
                    result.id = created as u64;
                    return Ok(result);
                }
                Err(e) if is_qr_key_unique_violation(&e) => last_err = Some(e),
                Err(e) => {
                    if id.is_none() {
                        if let Some(db) = e.as_database_error().filter(|db| db.is_unique_violation()) {
                            return Err(DatabaseError::DuplicateEntry(
                                db.constraint().unwrap_or("unknown_unique").to_string(),
                            ));
                        }
                    }
                    return Err(DatabaseError::Database(format!("Failed to {operation}: {e}")));
                }
            }
        }
        Err(DatabaseError::Database(format!(
            "Failed to {operation}: exhausted qr_key retries; last={last_err:?}"
        )))
    }

    /// 更新用户
    pub async fn update(&self, user: &User) -> Result<User, DatabaseError> {
        let (
            user_id,
            username,
            password_hash,
            phone,
            email,
            display_name,
            avatar_url,
            user_type,
            status,
            privacy_settings,
            _created_at,
            updated_at,
            last_active_at,
            business_system_id,
        ) = user.to_db_values();

        let mut write = AccountWrite::begin(&self.pool, Some(user_id)).await.map_err(db_error)?;
        let rows_affected = sqlx::query!(
            r#"
            UPDATE privchat_users
            SET
                username = $2,
                password_hash = $3,
                phone = $4,
                email = $5,
                display_name = $6,
                avatar_url = $7,
                user_type = $8,
                status = $9,
                privacy_settings = $10,
                updated_at = $11,
                last_active_at = $12,
                business_system_id = $13
            WHERE user_id = $1
            "#,
            user_id,
            username,
            password_hash,
            phone,
            email,
            display_name,
            avatar_url,
            user_type,
            status,
            serde_json::to_value(&privacy_settings)
                .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
            updated_at,
            last_active_at,
            business_system_id,
        )
        .execute(&mut *write.tx)
        .await
        .map_err(|e| {
            // PostgreSQL 23505 = unique_violation：转 DuplicateEntry，让 service 层透传成 409
            // 主要触发字段：username / phone / email 的 UNIQUE 约束
            if let sqlx::Error::Database(db_err) = &e {
                if db_err.code().as_deref() == Some("23505") {
                    return DatabaseError::DuplicateEntry(
                        db_err.constraint().unwrap_or("unknown_unique").to_string(),
                    );
                }
            }
            DatabaseError::Database(format!("Failed to update user: {}", e))
        })?;

        if rows_affected.rows_affected() == 0 {
            return Err(DatabaseError::NotFound("User not found".to_string()));
        }

        write.commit(user_id).await.map_err(db_error)?;
        Ok(user.clone())
    }

    /// 更新用户最后登录时间
    pub async fn update_last_login(
        &self,
        user_id: u64,
        _timestamp: u64,
    ) -> Result<(), DatabaseError> {
        let now = chrono::Utc::now().timestamp_millis();

        let mut write = AccountWrite::begin(&self.pool, Some(user_id as i64)).await.map_err(db_error)?;
        let rows_affected = sqlx::query(
            r#"
            UPDATE privchat_users
            SET last_active_at = $2, updated_at = $2
            WHERE user_id = $1
            "#,
        )
        .bind(user_id as i64)
        .bind(now)
        .execute(&mut *write.tx)
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to update last login: {}", e)))?;

        if rows_affected.rows_affected() == 0 {
            return Err(DatabaseError::NotFound("User not found".to_string()));
        }

        write.commit(user_id as i64).await.map_err(db_error)?;
        Ok(())
    }

    /// 以单调 sync_version 作为集合型增量 cursor，获取相关用户资料。
    pub async fn find_related_since(
        &self,
        related_user_ids: &[u64],
        since_version: u64,
        limit: u32,
    ) -> Result<Vec<RelatedUserSyncEntry>, DatabaseError> {
        if related_user_ids.is_empty() {
            return Ok(Vec::new());
        }

        #[derive(sqlx::FromRow)]
        struct UserRow {
            user_id: i64,
            username: Option<String>,
            password_hash: Option<String>,
            phone: Option<String>,
            email: Option<String>,
            display_name: Option<String>,
            avatar_url: Option<String>,
            user_type: Option<i16>,
            status: Option<i16>,
            privacy_settings: Option<serde_json::Value>,
            created_at: i64,
            updated_at: i64,
            sync_version: i64,
            last_active_at: Option<i64>,
            business_system_id: Option<String>,
        }

        let ids: Vec<i64> = related_user_ids.iter().map(|id| *id as i64).collect();
        let rows = sqlx::query_as::<_, UserRow>(
            r#"
            SELECT
                user_id,
                username,
                password_hash,
                phone,
                email,
                display_name,
                avatar_url,
                user_type,
                status,
                privacy_settings,
                created_at,
                updated_at,
                sync_version,
                last_active_at,
                business_system_id
            FROM privchat_users
            WHERE user_id = ANY($1::BIGINT[])
              AND sync_version > $2
            ORDER BY sync_version ASC, user_id ASC
            LIMIT $3
            "#,
        )
        .bind(&ids)
        .bind(since_version as i64)
        .bind(limit.clamp(1, 200) as i64)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| {
            DatabaseError::Database(format!("Failed to query related users since: {}", e))
        })?;

        Ok(rows
            .into_iter()
            .map(|r| RelatedUserSyncEntry {
                sync_version: r.sync_version as u64,
                user: User::from_db_row(
                    r.user_id,
                    r.username,
                    r.password_hash,
                    r.phone,
                    r.email,
                    r.display_name,
                    r.avatar_url,
                    r.user_type.unwrap_or(0),
                    r.status.unwrap_or(0),
                    r.privacy_settings
                        .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
                    r.created_at,
                    r.updated_at,
                    r.last_active_at,
                    r.business_system_id,
                ),
            })
            .collect())
    }

    /// 获取所有用户（分页，管理 API）。`user_type=Some(n)` 时按 user_type 过滤。
    pub async fn find_all_paginated(
        &self,
        page: u32,
        page_size: u32,
        user_type: Option<i16>,
    ) -> Result<(Vec<User>, u32), DatabaseError> {
        let offset = (page - 1) * page_size;

        #[derive(sqlx::FromRow)]
        struct UserRow {
            user_id: i64,
            username: Option<String>,
            password_hash: Option<String>,
            phone: Option<String>,
            email: Option<String>,
            display_name: Option<String>,
            avatar_url: Option<String>,
            user_type: Option<i16>,
            status: Option<i16>,
            privacy_settings: Option<serde_json::Value>,
            created_at: i64,
            updated_at: i64,
            last_active_at: Option<i64>,
            business_system_id: Option<String>,
        }

        // user_type 可选过滤；不传时返回所有 type。SQL 用 ($3::int2 IS NULL OR user_type = $3) 简化分支。
        let rows = sqlx::query_as::<_, UserRow>(
            r#"
            SELECT
                user_id,
                username,
                password_hash,
                phone,
                email,
                display_name,
                avatar_url,
                user_type,
                status,
                privacy_settings,
                created_at,
                updated_at,
                last_active_at,
                business_system_id
            FROM privchat_users
            WHERE ($3::int2 IS NULL OR user_type = $3)
            ORDER BY created_at DESC
            LIMIT $1 OFFSET $2
            "#,
        )
        .bind(page_size as i64)
        .bind(offset as i64)
        .bind(user_type)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to query users: {}", e)))?;

        let users: Vec<User> = rows
            .into_iter()
            .map(|r| {
                User::from_db_row(
                    r.user_id,
                    r.username,
                    r.password_hash,
                    r.phone,
                    r.email,
                    r.display_name,
                    r.avatar_url,
                    r.user_type.unwrap_or(0),
                    r.status.unwrap_or(0),
                    r.privacy_settings
                        .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
                    r.created_at,
                    r.updated_at,
                    r.last_active_at,
                    r.business_system_id,
                )
            })
            .collect();

        // 统计总数（与过滤条件一致）
        let total_result: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM privchat_users WHERE ($1::int2 IS NULL OR user_type = $1)",
        )
        .bind(user_type)
        .fetch_one(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to count users: {}", e)))?;

        let total = total_result.0 as u32;

        Ok((users, total))
    }

    /// 获取所有用户
    pub async fn find_all(&self) -> Result<Vec<User>, DatabaseError> {
        #[derive(sqlx::FromRow)]
        struct UserRow {
            user_id: i64,
            username: Option<String>,
            password_hash: Option<String>,
            phone: Option<String>,
            email: Option<String>,
            display_name: Option<String>,
            avatar_url: Option<String>,
            user_type: Option<i16>,
            status: Option<i16>,
            privacy_settings: Option<serde_json::Value>,
            created_at: i64,
            updated_at: i64,
            last_active_at: Option<i64>,
            business_system_id: Option<String>,
        }

        let rows = sqlx::query_as::<_, UserRow>(
            r#"
            SELECT 
                user_id,
                username,
                password_hash,
                phone,
                email,
                display_name,
                avatar_url,
                user_type,
                status,
                privacy_settings,
                created_at,
                updated_at,
                last_active_at,
                business_system_id
            FROM privchat_users
            ORDER BY created_at DESC
            "#,
        )
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to query users: {}", e)))?;

        Ok(rows
            .into_iter()
            .map(|r| {
                User::from_db_row(
                    r.user_id,
                    r.username,
                    r.password_hash,
                    r.phone,
                    r.email,
                    r.display_name,
                    r.avatar_url,
                    r.user_type.unwrap_or(0),
                    r.status.unwrap_or(0),
                    r.privacy_settings
                        .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
                    r.created_at,
                    r.updated_at,
                    r.last_active_at,
                    r.business_system_id,
                )
            })
            .collect())
    }

    /// 搜索用户
    pub async fn search(&self, query: &str) -> Result<Vec<User>, DatabaseError> {
        let search_pattern = format!("%{}%", query);

        #[derive(sqlx::FromRow)]
        struct UserRow {
            user_id: i64,
            username: Option<String>,
            password_hash: Option<String>,
            phone: Option<String>,
            email: Option<String>,
            display_name: Option<String>,
            avatar_url: Option<String>,
            user_type: Option<i16>,
            status: Option<i16>,
            privacy_settings: Option<serde_json::Value>,
            created_at: i64,
            updated_at: i64,
            last_active_at: Option<i64>,
            business_system_id: Option<String>,
        }

        let rows = sqlx::query_as::<_, UserRow>(
            r#"
            SELECT 
                user_id,
                username,
                password_hash,
                phone,
                email,
                display_name,
                avatar_url,
                user_type,
                status,
                privacy_settings,
                created_at,
                updated_at,
                last_active_at,
                business_system_id
            FROM privchat_users
            WHERE 
                LOWER(username) LIKE LOWER($1)
                OR LOWER(display_name) LIKE LOWER($1)
            ORDER BY created_at DESC
            LIMIT 50
            "#,
        )
        .bind(search_pattern)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to search users: {}", e)))?;

        Ok(rows
            .into_iter()
            .map(|r| {
                User::from_db_row(
                    r.user_id,
                    r.username,
                    r.password_hash,
                    r.phone,
                    r.email,
                    r.display_name,
                    r.avatar_url,
                    r.user_type.unwrap_or(0),
                    r.status.unwrap_or(0),
                    r.privacy_settings
                        .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
                    r.created_at,
                    r.updated_at,
                    r.last_active_at,
                    r.business_system_id,
                )
            })
            .collect())
    }

    /// 获取用户数量
    pub async fn count(&self) -> Result<usize, DatabaseError> {
        let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM privchat_users")
            .fetch_one(self.pool.as_ref())
            .await
            .map_err(|e| DatabaseError::Database(format!("Failed to count users: {}", e)))?;

        Ok(row.0 as usize)
    }

    /// 检查用户是否存在
    pub async fn exists(&self, user_id: u64) -> Result<bool, DatabaseError> {
        let row: Option<(i32,)> = sqlx::query_as("SELECT 1 FROM privchat_users WHERE user_id = $1")
            .bind(user_id as i64)
            .fetch_optional(self.pool.as_ref())
            .await
            .map_err(|e| {
                DatabaseError::Database(format!("Failed to check user existence: {}", e))
            })?;

        Ok(row.is_some())
    }

    /// 删除用户（管理 API）
    ///
    /// 注意：这里使用软删除，将用户状态设置为禁用
    pub async fn delete(&self, user_id: u64) -> Result<(), DatabaseError> {
        // 使用软删除：将用户状态设置为禁用（status = 2）
        let mut write = AccountWrite::begin(&self.pool, Some(user_id as i64)).await.map_err(db_error)?;
        sqlx::query!(
            r#"
            UPDATE privchat_users
            SET status = 2, updated_at = $1
            WHERE user_id = $2
            "#,
            chrono::Utc::now().timestamp_millis(),
            user_id as i64,
        )
        .execute(&mut *write.tx)
        .await
        .map_err(|e| DatabaseError::Database(format!("Failed to delete user: {}", e)))?;

        write.commit(user_id as i64).await.map_err(db_error)?;
        Ok(())
    }
}
