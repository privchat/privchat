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
use privchat_logic::identity::login::{planning, standalone};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;

pub use privchat_logic::identity::login::{CreateLoginLogRequest, LoginLog};

pub use privchat_logic::identity::login::history::LoginLogQuery;

/// 登录日志仓库
pub struct LoginLogRepository {
    db_pool: Arc<PgPool>,
    pub(crate) writer: std::sync::OnceLock<privchat_internal::directory_agent::View>,
    pub(crate) history_view: std::sync::OnceLock<privchat_internal::directory_agent::View>,
    pub(crate) planner: std::sync::OnceLock<privchat_internal::directory_agent::View>,
    /// token_jti → (user_id, device_id) 的本地缓存（L1-only，TTL 30s）
    token_logged_cache: Cache<String, (i64, uuid::Uuid)>,
}

impl LoginLogRepository {
    pub fn new(db_pool: Arc<PgPool>) -> Self {
        let token_logged_cache = Cache::builder()
            .max_capacity(10_000)
            .time_to_live(Duration::from_secs(30))
            .build();
        Self {
            db_pool,
            writer: Default::default(),
            history_view: Default::default(),
            planner: Default::default(),
            token_logged_cache,
        }
    }

    /// 获取数据库连接池（用于管理 API）
    pub fn pool(&self) -> &PgPool {
        &self.db_pool
    }

    /// 创建登录日志
    pub async fn create(&self, req: CreateLoginLogRequest) -> Result<LoginLog> {
        Ok(self.create_once(req, false).await?.0)
    }

    async fn write_remote(
        view: &privchat_internal::directory_agent::View,
        request: planning::Request,
    ) -> Result<planning::Reply> {
        let remote = privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        };
        let reply = remote.login_write(&request.encode()?).await?;
        request.decode_reply(&reply)
    }

    pub(crate) fn queues_notices(&self) -> bool {
        self.writer.get().is_some() || (crate::regional::enabled()
            && std::env::var("PRIVCHAT_RAFT_LOGIN_NOTICES").as_deref() == Ok("1"))
    }

    pub(crate) async fn pending_notices(&self) -> Result<Vec<planning::PendingNotice>> {
        let request = planning::Request::ClaimNotices;
        let reply = if let Some(view) = self.writer.get() {
            Self::write_remote(view, request).await?
        } else if let Some(view) = self.planner.get() {
            let link = privchat_internal::directory_link::moderation::Remote {
                view, trace: uuid::Uuid::new_v4(),
            };
            request.decode_reply(&link.login_claim().await?)?
        } else {
            request.decode_reply(&planning::claim_notices(&self.db_pool).await?)?
        };
        let planning::Reply::Notices(rows) = reply else {
            anyhow::bail!("missing login notices")
        };
        Ok(rows)
    }

    pub(crate) async fn create_once(
        &self,
        req: CreateLoginLogRequest,
        queue_notice: bool,
    ) -> Result<(LoginLog, bool)> {
        let result = if crate::regional::enabled() {
            crate::regional::login::create(self, req, queue_notice && self.queues_notices()).await?
        } else if let Some(view) = self.writer.get() {
            let request = if queue_notice {
                planning::Request::QueueLogin(Box::new(req))
            } else {
                planning::Request::Create(Box::new(req))
            };
            let planning::Reply::Login { row, created } = Self::write_remote(view, request).await?
            else {
                anyhow::bail!("missing login write response")
            };
            (*row, created)
        } else {
            standalone::create(&self.db_pool, req).await?
        };
        self.token_logged_cache
            .insert(
                result.0.token_jti.clone(),
                (result.0.user_id, result.0.device_id),
            )
            .await;
        Ok(result)
    }

    /// 同一 user × device 是否已经登录过其他 token（用于判定是否首次设备登录）。
    ///
    /// refresh access token 时新 token 的 jti 是新的，但 device_id 不变。如果发现该
    /// (user_id, device_id) 已经有任意 login_log 记录（含正在记录的当前条），就视为
    /// 非首次登录——不发"您的账号在 xxx 设备登录了"系统提醒。
    pub async fn has_prior_device_login(
        &self,
        user_id: i64,
        device_id: uuid::Uuid,
    ) -> Result<bool> {
        standalone::prior_device(&self.db_pool, user_id, device_id).await
    }

    /// 检查 token 是否已被记录（防止重复记录）
    /// 带本地缓存（L1-only, TTL 30s），减少 DB 查询
    pub async fn is_token_logged(&self, token_jti: &str) -> Result<bool> {
        // L1 缓存命中
        if self.token_logged_cache.get(token_jti).await.is_some() {
            return Ok(true);
        }

        let owner = standalone::token_owner(&self.db_pool, token_jti).await?;
        if let Some(owner) = owner {
            self.token_logged_cache
                .insert(token_jti.to_string(), owner)
                .await;
        }
        Ok(owner.is_some())
    }

    pub(crate) async fn cached_login(&self, token: &str, user: i64, device: uuid::Uuid) -> bool {
        self.token_logged_cache.get(token).await == Some((user, device))
    }

    /// 获取用户的登录日志
    pub async fn get_user_logs(&self, query: LoginLogQuery) -> Result<Vec<LoginLog>> {
        query.rows(&self.db_pool).await
    }

    pub async fn count_user_logs(&self, query: &LoginLogQuery) -> Result<i64> {
        query.count(&self.db_pool).await
    }

    async fn history(&self, request: Request) -> Result<Answer> {
        let Some(view) = self.history_view.get().or(self.planner.get()) else {
            return request.execute(&self.db_pool).await;
        };
        let remote = privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        };
        let reply = remote.login_history(&request.encode()?).await?;
        request.decode_reply(&reply)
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
        if let Some(view) = self.writer.get() {
            let request = planning::Request::Notify {
                id: log_id,
                method: method.into(),
                at: sent_at,
            };
            Self::write_remote(view, request).await?;
            return Ok(());
        }
        standalone::notify(&self.db_pool, log_id, method, sent_at).await
    }

    /// 获取最近的登录 IP（用于判断是否为新 IP）
    pub async fn get_recent_login_ips(&self, user_id: i64, days: i32) -> Result<Vec<String>> {
        let since = chrono::Utc::now().timestamp_millis() - (days as i64 * 24 * 3600 * 1000);

        standalone::recent_ips(&self.db_pool, user_id, since).await
    }

    /// 获取可疑登录（用于安全监控）
    pub async fn get_suspicious_logins(&self, limit: i64) -> Result<Vec<LoginLog>> {
        standalone::suspicious(&self.db_pool, limit).await
    }
}
