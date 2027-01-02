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

use anyhow::Result;
use moka::future::Cache;
use privchat_logic::identity::login::history::{Answer, Request, Summary};
use privchat_logic::identity::login::{
    access::{Access, Mode},
    planning,
};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;

pub use privchat_logic::identity::login::{CreateLoginLogRequest, LoginLog};

pub use privchat_logic::identity::login::history::LoginLogQuery;

/// 登录日志仓库
pub struct LoginLogRepository {
    pub(crate) audit: Access,
    /// token_jti → (user_id, device_id) 的本地缓存（L1-only，TTL 30s）
    token_logged_cache: Cache<String, (i64, uuid::Uuid)>,
}

impl LoginLogRepository {
    pub fn new(db_pool: Arc<PgPool>) -> Self {
        Self::with_access(
            Mode::Embedded
                .bind(|| db_pool)
                .expect("embedded login backend"),
        )
    }

    pub(crate) fn with_access(audit: Access) -> Self {
        let token_logged_cache = Cache::builder()
            .max_capacity(10_000)
            .time_to_live(Duration::from_secs(30))
            .build();
        Self {
            audit,
            token_logged_cache,
        }
    }

    pub(crate) fn trace() -> uuid::Uuid {
        crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4)
    }

    /// 创建登录日志
    pub async fn create(&self, req: CreateLoginLogRequest) -> Result<LoginLog> {
        Ok(self.create_once(req, false).await?.0)
    }

    pub(crate) fn queues_notices(&self) -> bool {
        self.audit.writes_remotely()
            || (crate::regional::enabled()
                && std::env::var("PRIVCHAT_RAFT_LOGIN_NOTICES").as_deref() == Ok("1"))
    }

    pub(crate) async fn pending_notices(&self) -> Result<Vec<planning::PendingNotice>> {
        self.audit.pending(Self::trace()).await
    }

    pub(crate) async fn create_once(
        &self,
        req: CreateLoginLogRequest,
        queue_notice: bool,
    ) -> Result<(LoginLog, bool)> {
        let result = if crate::regional::enabled() {
            crate::regional::login::create(self, req, queue_notice && self.queues_notices()).await?
        } else {
            self.audit.create(req, queue_notice, Self::trace()).await?
        };
        self.token_logged_cache
            .insert(
                result.0.token_jti.clone(),
                (result.0.user_id, result.0.device_id),
            )
            .await;
        Ok(result)
    }

    pub(crate) async fn cached_login(&self, token: &str, user: i64, device: uuid::Uuid) -> bool {
        self.token_logged_cache.get(token).await == Some((user, device))
    }

    async fn history(&self, request: Request) -> Result<Answer> {
        self.audit.history(request, Self::trace()).await
    }

    pub async fn admin_page(&self, query: LoginLogQuery) -> Result<(i64, Vec<Summary>)> {
        let Answer::Page { total, logs } = self.history(Request::Page(query)).await? else {
            anyhow::bail!("missing audit page")
        };
        Ok((total, logs))
    }

    pub async fn get_by_id(&self, log_id: i64) -> Result<Option<LoginLog>> {
        let Answer::Detail(row) = self.history(Request::Detail(log_id)).await? else {
            anyhow::bail!("missing audit detail response")
        };
        Ok(row.map(|row| *row))
    }

    pub async fn mark_notification_sent(
        &self,
        log_id: i64,
        method: &str,
        sent_at: i64,
    ) -> Result<()> {
        if crate::regional::enabled() {
            return crate::regional::login::notify(self, log_id, method, sent_at).await;
        }
        self.audit
            .notify(log_id, method, sent_at, Self::trace())
            .await
    }
}
