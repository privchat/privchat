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
//! Lookup and mutations use Logic in both split modes.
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
    pub(crate) writer: Arc<std::sync::OnceLock<privchat_internal::directory_agent::View>>,
    pool: Arc<PgPool>,
}

use privchat_logic::approval::{
    write::{Command, Reply},
    Answer, Read,
};

impl ApprovalRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self {
            pool,
            moderation: Arc::default(),
            writer: Arc::default(),
        }
    }

    async fn read(&self, query: Read) -> Result<Answer> {
        let Some(view) = self.moderation.get().or_else(|| self.writer.get()) else {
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

    async fn list(&self, subject: u64, actor: Option<u64>) -> Result<Vec<JoinRequest>> {
        let mut cursor = None;
        let mut all = Vec::new();
        loop {
            let query = if let Some(actor) = actor {
                Read::Moderated(subject, actor, cursor)
            } else {
                Read::History(subject, cursor)
            };
            let (rows, more) = match self.read(query).await? {
                Answer::Page(rows, more) => (rows, more),
                Answer::Allowed(false) => {
                    return Err(ServerError::Forbidden(
                        "只有群主或管理员可以查看审批列表".into(),
                    ))
                }
                _ => return Err(regional::failure("invalid approval list")),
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

    async fn write(&self, cmd: Command) -> Result<Reply> {
        let reads = privchat_logic::channel::entities::Reads {
            pool: &self.pool,
            remote: self.writer.get().map(|view| {
                privchat_internal::directory_link::moderation::Remote {
                    view,
                    trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
                }
            }),
        };
        reads.change_approval(cmd).await.map_err(regional::failure)
    }
    pub(crate) async fn moderator(&self, group: u64, actor: u64) -> Result<bool> {
        match self.read(Read::Moderator(group, actor)).await? {
            Answer::Allowed(ok) => Ok(ok),
            _ => Err(regional::failure("invalid approval role")),
        }
    }
    pub(crate) async fn create(&self, req: &JoinRequest) -> Result<JoinRequest> {
        if !regional::enabled() {
            return match self.write(Command::Create(req.clone())).await? {
                Reply::Pending(r) => Ok(r),
                _ => Err(regional::failure("invalid application reply")),
            };
        }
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
        self.list(user, None).await
    }

    pub(crate) async fn expired_ids(&self, now: DateTime<Utc>) -> Result<Vec<String>> {
        match self.read(Read::Expired(now)).await? {
            Answer::Expired(ids) => Ok(ids),
            _ => Err(regional::failure("invalid approval expiry response")),
        }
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
        let cmd = match (status, handler_id) {
            (JoinRequestStatus::Rejected, Some(handler)) => Command::Reject {
                request: request_id.into(),
                handler,
                reason: reject_reason.map(str::to_owned),
            },
            (JoinRequestStatus::Expired, None) => Command::Expire(request_id.into()),
            _ => {
                return Err(ServerError::Validation(
                    "approval requires atomic membership change".into(),
                ))
            }
        };
        Ok(matches!(self.write(cmd).await?, Reply::Changed))
    }

    pub async fn get(&self, request_id: &str) -> Result<Option<JoinRequest>> {
        match self.read(Read::One(request_id.to_owned())).await? {
            Answer::Row(row) => Ok(row),
            _ => Err(regional::failure("invalid approval record")),
        }
    }

    pub async fn list_pending_by_group(
        &self,
        group_id: u64,
        actor: u64,
    ) -> Result<Vec<JoinRequest>> {
        self.list(group_id, Some(actor)).await
    }
}
