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

//! 群入群审批申请仓库（#72A）—— pending 申请持久化到 Postgres，作为真实数据源。
//! ApprovalService 只是内存缓存：启动从这里加载 pending，运行期 write-through。
//! 表结构见 `migrations/012_group_join_requests.sql`。

use crate::error::{Result, ServerError};
use crate::regional::{self, application::Application};
use crate::service::approval_service::{JoinMethod, JoinRequest, JoinRequestStatus};
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use std::sync::Arc;

/// 群审批申请仓库。
#[derive(Clone)]
pub struct ApprovalRepository {
    pub(crate) moderation: Arc<std::sync::OnceLock<privchat_internal::directory_agent::View>>,
    pool: Arc<PgPool>,
}

use privchat_logic::approval::{self, Answer, Read};

impl ApprovalRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self {
            pool,
            moderation: Arc::default(),
        }
    }

    async fn read(&self, query: Read) -> Result<Answer> {
        let Some(view) = self.moderation.get() else {
            return query.execute(&self.pool).await.map_err(regional::failure);
        };
        let remote = privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        };
        let data = query.encode().map_err(regional::failure)?;
        let reply = remote.approval(&data).await.map_err(regional::failure)?;
        query.decode_reply(&reply).map_err(regional::failure)
    }

    async fn list(&self, subject: u64, group: bool) -> Result<Vec<JoinRequest>> {
        let mut cursor = None;
        let mut all = Vec::new();
        loop {
            let query = if group {
                Read::Group(subject, cursor)
            } else {
                Read::History(subject, cursor)
            };
            let Answer::Page(rows, more) = self.read(query).await? else {
                return Err(regional::failure("invalid approval list"));
            };
            cursor = rows
                .last()
                .map(|row| (row.created_at, row.request_id.clone()));
            all.extend(rows);
            if !more {
                return Ok(all);
            }
        }
    }

    pub(crate) async fn regional_create(&self, req: &JoinRequest) -> Result<JoinRequest> {
        let _guard = regional::order().await.map_err(regional::failure)?;
        let qr = match &req.method {
            JoinMethod::QRCode { qr_code_id } => Some(qr_code_id.clone()),
            _ => None,
        };
        let pending = match self
            .read(Read::Pending {
                group: req.group_id,
                user: req.user_id,
                qr,
            })
            .await?
        {
            Answer::Row(row) => row,
            Answer::QrChanged => {
                return Err(ServerError::Validation("群二维码或策略已变更".into()))
            }
            _ => return Err(regional::failure("invalid approval lookup")),
        };
        let now = Utc::now();
        if req.expires_at.is_some_and(|end| end < now) {
            return Err(ServerError::Validation("入群申请已过期".into()));
        }
        if let Some(existing) = pending {
            if existing.expires_at.is_none_or(|end| end >= now) {
                return Ok(existing);
            }
            regional::application::commit(
                Application::Expire {
                    request: existing.request_id,
                    at: now,
                },
                &self.pool,
                self.moderation.get(),
                req.group_id,
                req.user_id,
            )
            .await
            .map_err(regional::failure)?;
        }
        regional::application::commit(
            Application::Create(Box::new(req.clone())),
            &self.pool,
            self.moderation.get(),
            req.group_id,
            req.user_id,
        )
        .await
        .map_err(regional::failure)?;
        Ok(req.clone())
    }

    pub(crate) async fn user_history(&self, user: u64) -> Result<Vec<JoinRequest>> {
        self.list(user, false).await
    }

    pub(crate) async fn expired_ids(&self, now: DateTime<Utc>) -> Result<Vec<String>> {
        match self.read(Read::Expired(now)).await? {
            Answer::Expired(ids) => Ok(ids),
            _ => Err(regional::failure("invalid approval expiry response")),
        }
    }

    /// 插入一条新申请（创建时 status=Pending）。
    pub async fn insert(&self, req: &JoinRequest) -> Result<()> {
        if regional::enabled() {
            let actual = self.regional_create(req).await?;
            if actual.request_id != req.request_id {
                return Err(ServerError::Validation("pending request exists".into()));
            }
            return Ok(());
        }
        approval::insert(&self.pool, req)
            .await
            .map_err(regional::failure)
    }

    /// 更新状态（approve / reject / expire）。写入 handler_id / reject_reason / updated_at。
    pub async fn update_status(
        &self,
        request_id: &str,
        status: JoinRequestStatus,
        handler_id: Option<u64>,
        reject_reason: Option<&str>,
        updated_at: DateTime<Utc>,
    ) -> Result<()> {
        if regional::enabled() {
            if !self
                .update_status_cas_pending(
                    request_id,
                    status,
                    handler_id,
                    reject_reason,
                    updated_at,
                )
                .await?
            {
                return Err(ServerError::Validation(
                    "request is no longer pending".into(),
                ));
            }
            return Ok(());
        }
        approval::update(
            &self.pool,
            request_id,
            status,
            handler_id,
            reject_reason,
            updated_at,
            false,
        )
        .await
        .map_err(regional::failure)?;
        Ok(())
    }

    /// #72A.1 CAS：仅当当前 status=pending(0) 才更新为 [status]；返回是否命中（false = 0 行 = 已被并发/重复处理）。
    /// DB 层裁决，多实例安全 —— 不依赖内存锁。
    pub async fn update_status_cas_pending(
        &self,
        request_id: &str,
        status: JoinRequestStatus,
        handler_id: Option<u64>,
        reject_reason: Option<&str>,
        updated_at: DateTime<Utc>,
    ) -> Result<bool> {
        if regional::enabled() {
            let _guard = regional::order().await.map_err(regional::failure)?;
            let Some(current) = self.get(request_id).await? else {
                return Ok(false);
            };
            if current.status != JoinRequestStatus::Pending {
                return Ok(false);
            }
            let request = request_id.to_owned();
            let at = updated_at;
            let command = match (status, handler_id) {
                (JoinRequestStatus::Rejected, Some(handler)) => Application::Reject {
                    request,
                    handler: handler as i64,
                    reason: reject_reason.map(str::to_owned),
                    at,
                },
                (JoinRequestStatus::Expired, None) => Application::Expire { request, at },
                _ => {
                    return Err(ServerError::Validation(
                        "approval requires atomic membership change".into(),
                    ))
                }
            };
            regional::application::commit(
                command,
                &self.pool,
                self.moderation.get(),
                current.group_id,
                current.user_id,
            )
            .await
            .map_err(regional::failure)?;
            return Ok(true);
        }
        approval::update(
            &self.pool,
            request_id,
            status,
            handler_id,
            reject_reason,
            updated_at,
            true,
        )
        .await
        .map_err(regional::failure)
    }

    pub async fn get(&self, request_id: &str) -> Result<Option<JoinRequest>> {
        match self.read(Read::One(request_id.to_owned())).await? {
            Answer::Row(row) => Ok(row),
            _ => Err(regional::failure("invalid approval record")),
        }
    }

    pub async fn load_all_pending(&self) -> Result<Vec<JoinRequest>> {
        // Regional recovery may still be projecting. No startup cache is authoritative there.
        if regional::enabled() || self.moderation.get().is_some() {
            return Ok(Vec::new());
        }
        approval::load_pending(&self.pool)
            .await
            .map_err(regional::failure)
    }

    pub async fn list_pending_by_group(&self, group_id: u64) -> Result<Vec<JoinRequest>> {
        self.list(group_id, true).await
    }
}
