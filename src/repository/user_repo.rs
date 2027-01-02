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

//! 用户仓库 - Logic 适配器

use crate::error::DatabaseError;
use crate::model::user::User;
use crate::regional::account::db_error;
use privchat_logic::identity::account::admin::{Action, Command, Patch, Reply, Updated};
use sqlx::PgPool;
use std::sync::Arc;

/// 用户仓库
#[derive(Clone)]
pub struct UserRepository {
    pool: Arc<PgPool>,
    pub(crate) account_writer: Arc<std::sync::OnceLock<privchat_internal::directory_agent::View>>,
}

pub struct RelatedUserSyncEntry {
    pub user: User,
    pub sync_version: u64,
}

pub use privchat_logic::identity::account::read::Member as GroupMemberUserProjection;
use privchat_logic::identity::account::read::{Answer, Query, Row};

fn user(r: Row) -> Result<User, DatabaseError> {
    let privacy = serde_json::from_str(&r.privacy).map_err(|e| db_error(e.into()))?;
    Ok(User::from_db_row(
        r.user_id,
        r.username,
        None,
        r.phone,
        r.email,
        r.display_name,
        r.avatar_url,
        r.user_type,
        r.status,
        privacy,
        r.created_at,
        r.updated_at,
        r.last_active_at,
        r.business_system_id,
    ))
}

fn unexpected() -> DatabaseError {
    DatabaseError::Database("unexpected Logic account reply".into())
}

impl UserRepository {
    /// 创建新的用户仓库
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self {
            pool,
            account_writer: Arc::default(),
        }
    }

    pub(crate) fn account_operations(&self) -> privchat_logic::channel::entities::Reads<'_> {
        privchat_logic::channel::entities::Reads {
            pool: &self.pool,
            remote: self.account_writer.get().map(|view| {
                privchat_internal::directory_link::moderation::Remote {
                    view,
                    trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
                }
            }),
        }
    }

    async fn query(&self, q: Query) -> Result<Answer, DatabaseError> {
        self.account_operations()
            .accounts(q)
            .await
            .map_err(db_error)
    }

    async fn one(&self, q: Query) -> Result<Option<User>, DatabaseError> {
        let Answer::Rows(mut rows) = self.query(q).await? else {
            return Err(unexpected());
        };
        rows.pop().map(user).transpose()
    }
    pub async fn find_by_id(&self, user_id: u64) -> Result<Option<User>, DatabaseError> {
        self.one(Query::Id(user_id as i64)).await
    }
    pub async fn find_by_username(&self, username: &str) -> Result<Option<User>, DatabaseError> {
        self.one(Query::Username(username.into())).await
    }
    pub async fn find_by_email(&self, email: &str) -> Result<Option<User>, DatabaseError> {
        self.one(Query::Email(email.into())).await
    }
    pub async fn find_by_phone(&self, phone: &str) -> Result<Option<User>, DatabaseError> {
        self.one(Query::Phone(phone.into())).await
    }

    pub async fn find_group_member_projections(
        &self,
        user_ids: &[u64],
    ) -> Result<Vec<GroupMemberUserProjection>, DatabaseError> {
        let mut ids: Vec<_> = user_ids.iter().map(|i| *i as i64).collect();
        ids.sort_unstable();
        ids.dedup();
        let mut rows = Vec::with_capacity(ids.len());
        for batch in ids.chunks(200) {
            let Answer::Members(page) = self.query(Query::Members(batch.to_vec())).await? else {
                return Err(unexpected());
            };
            rows.extend(page);
        }
        Ok(rows)
    }

    /// 创建用户
    pub async fn create(&self, user: &User) -> Result<User, DatabaseError> {
        self.insert_account(user, None).await
    }

    pub async fn create_with_id(&self, user: &User) -> Result<User, DatabaseError> {
        self.insert_account(user, Some(user.id as i64)).await
    }

    async fn insert_account(&self, user: &User, id: Option<i64>) -> Result<User, DatabaseError> {
        use crate::regional::{self, SubmitImage};
        use privchat_logic::identity::create::Outcome;
        let account = privchat_logic::identity::create::NewAccount {
            id,
            username: user.username.clone(),
            password_hash: user.password_hash.clone(),
            phone: user.phone.clone(),
            email: user.email.clone(),
            display_name: user.display_name.clone(),
            avatar_url: user.avatar_url.clone(),
            user_type: user.user_type,
            status: user.status.to_i16(),
            privacy: user.privacy_settings.to_string(),
            created: user.created_at.timestamp_millis(),
            updated: user.updated_at.timestamp_millis(),
            active: user.last_active_at.map(|v| v.timestamp_millis()),
            business: user.business_system_id.clone(),
        };
        let order = regional::order().await.map_err(db_error)?;
        let outcome = self
            .account_operations()
            .create_account(account, order.is_some())
            .await
            .map_err(db_error)?;
        match outcome {
            Outcome::Duplicate(reason) => Err(DatabaseError::DuplicateEntry(reason)),
            Outcome::Created(created, change) => {
                if let Some(delta) = change {
                    regional::Image::Account(Box::new(delta))
                        .submit_projected()
                        .await
                        .map_err(db_error)?;
                }
                let mut result = user.clone();
                result.id = created as u64;
                Ok(result)
            }
        }
    }

    async fn administer(
        &self,
        user_id: u64,
        action: Action,
    ) -> Result<Box<Updated>, DatabaseError> {
        use crate::regional::{self, SubmitImage};
        let order = regional::order().await.map_err(db_error)?;
        let cmd = Command {
            user: user_id as i64,
            action,
        };
        let (reply, delta) = self
            .account_operations()
            .administer(cmd, order.is_some())
            .await
            .map_err(db_error)?;
        if let Some(delta) = delta {
            regional::Image::Account(Box::new(delta))
                .submit_projected()
                .await
                .map_err(db_error)?;
        }
        match reply {
            Reply::Missing => Err(DatabaseError::NotFound("User not found".into())),
            Reply::Duplicate(key) => Err(DatabaseError::DuplicateEntry(key)),
            Reply::Applied(row) => Ok(row),
        }
    }

    pub async fn patch_account(&self, user_id: u64, patch: Patch) -> Result<User, DatabaseError> {
        let row = self.administer(user_id, Action::Edit(patch)).await?;
        let privacy = serde_json::from_str(&row.privacy).map_err(|e| db_error(e.into()))?;
        Ok(User::from_db_row(
            row.user_id,
            row.username,
            None,
            row.phone,
            row.email,
            row.display_name,
            row.avatar_url,
            row.user_type,
            row.status,
            privacy,
            row.created_at,
            row.updated_at,
            row.last_active_at,
            row.business_system_id,
        ))
    }

    pub async fn set_status(&self, user_id: u64, status: i16) -> Result<i16, DatabaseError> {
        let patch = Patch {
            status: Some(status),
            ..Default::default()
        };
        Ok(self
            .administer(user_id, Action::Edit(patch))
            .await?
            .previous_status)
    }

    pub async fn update_last_login(
        &self,
        user_id: u64,
        _timestamp: u64,
    ) -> Result<(), DatabaseError> {
        self.administer(user_id, Action::Touch).await.map(|_| ())
    }

    pub async fn find_related_since(
        &self,
        related_user_ids: &[u64],
        since_version: u64,
        limit: u32,
    ) -> Result<Vec<RelatedUserSyncEntry>, DatabaseError> {
        if related_user_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = related_user_ids.iter().map(|i| *i as i64).collect();
        let q = Query::Related(ids, since_version as i64, limit.clamp(1, 200));
        let Answer::Rows(rows) = self.query(q).await? else {
            return Err(unexpected());
        };
        rows.into_iter()
            .map(|r| {
                Ok(RelatedUserSyncEntry {
                    sync_version: r.sync_version as u64,
                    user: user(r)?,
                })
            })
            .collect()
    }
    pub async fn page(
        &self,
        page: u32,
        size: u32,
        kind: Option<i16>,
        status: Option<i16>,
        search: Option<String>,
    ) -> Result<(Vec<User>, u32), DatabaseError> {
        let Answer::Page(rows, n) = self
            .query(Query::Page {
                page,
                size,
                kind,
                status,
                search,
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok((rows.into_iter().map(user).collect::<Result<_, _>>()?, n))
    }
    pub async fn find_all_paginated(
        &self,
        page: u32,
        page_size: u32,
        user_type: Option<i16>,
    ) -> Result<(Vec<User>, u32), DatabaseError> {
        self.page(page, page_size, user_type, None, None).await
    }
    pub async fn search(&self, query: &str) -> Result<Vec<User>, DatabaseError> {
        Ok(self.page(1, 50, None, None, Some(query.into())).await?.0)
    }
    pub async fn count(&self) -> Result<usize, DatabaseError> {
        let Answer::Count(n) = self.query(Query::Count).await? else {
            return Err(unexpected());
        };
        n.try_into().map_err(|_| unexpected())
    }
    pub async fn exists(&self, user_id: u64) -> Result<bool, DatabaseError> {
        let Answer::Exists(yes) = self.query(Query::Exists(user_id as i64)).await? else {
            return Err(unexpected());
        };
        Ok(yes)
    }

    /// 删除用户（管理 API）
    ///
    /// 注意：这里使用软删除，将用户状态设置为禁用
    pub async fn delete(&self, user_id: u64) -> Result<(), DatabaseError> {
        self.set_status(user_id, 2).await.map(|_| ())
    }
}
