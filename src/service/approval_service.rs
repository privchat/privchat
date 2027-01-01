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

use crate::regional;
use chrono::{Duration, Utc};
use std::sync::Arc;
use uuid::Uuid;

use crate::error::{Result, ServerError};
use crate::model::channel::{ChannelId, UserId};

pub use privchat_logic::application::{JoinMethod, JoinRequest, JoinRequestStatus};

/// Logic owns pending, resolved and expired requests. Never hydrate a Msg-side index.
pub struct ApprovalService {
    repo: Arc<crate::repository::ApprovalRepository>,
}
impl ApprovalService {
    pub fn new(repo: Arc<crate::repository::ApprovalRepository>) -> Self {
        Self { repo }
    }
    pub async fn create_join_request(
        &self,
        group_id: ChannelId,
        user_id: UserId,
        method: JoinMethod,
        message: Option<String>,
        expire_hours: Option<i64>,
    ) -> Result<JoinRequest> {
        let request_id = Uuid::new_v4().to_string();
        let created_at = Utc::now();
        let expires_at = expire_hours
            .map(|hours| {
                Duration::try_hours(hours)
                    .and_then(|v| created_at.checked_add_signed(v))
                    .ok_or_else(|| ServerError::Validation("invalid expiration".into()))
            })
            .transpose()?;

        let request = JoinRequest {
            request_id,
            group_id,
            user_id,
            method,
            status: JoinRequestStatus::Pending,
            message,
            created_at,
            updated_at: created_at,
            expires_at,
            handler_id: None,
            reject_reason: None,
        };

        self.repo.create(&request).await
    }
    pub async fn get_request(&self, key: &str) -> Result<Option<JoinRequest>> {
        regional::barrier().await.map_err(regional::failure)?;
        self.repo.get(key).await
    }
    pub async fn moderator(&self, group: u64, actor: u64) -> Result<bool> {
        regional::barrier().await.map_err(regional::failure)?;
        self.repo.moderator(group, actor).await
    }
    pub async fn get_pending_requests_by_group(
        &self,
        group: u64,
        actor: u64,
    ) -> Result<Vec<JoinRequest>> {
        let _view = regional::projected_view()
            .await
            .map_err(regional::failure)?;
        let mut rows = self.repo.list_pending_by_group(group, actor).await?;
        let now = Utc::now();
        rows.retain(|r| r.expires_at.is_none_or(|t| t >= now));
        Ok(rows)
    }
    pub async fn get_requests_by_user(&self, user: u64) -> Result<Vec<JoinRequest>> {
        let _view = regional::projected_view()
            .await
            .map_err(regional::failure)?;
        self.repo.user_history(user).await
    }
    pub async fn reject_request(
        &self,
        key: &str,
        handler_id: u64,
        reason: Option<String>,
    ) -> Result<JoinRequest> {
        if !self
            .repo
            .update_status_cas_pending(
                key,
                JoinRequestStatus::Rejected,
                Some(handler_id),
                reason.as_deref(),
                Utc::now(),
            )
            .await?
        {
            return Err(ServerError::Validation(
                "request is no longer pending".into(),
            ));
        }
        self.repo
            .get(key)
            .await?
            .ok_or_else(|| ServerError::NotFound("加群请求不存在".into()))
    }
    pub async fn cleanup_expired_requests(&self) -> Result<usize> {
        regional::barrier().await.map_err(regional::failure)?;
        let now = Utc::now();
        let mut count = 0;
        for key in self.repo.expired_ids(now).await? {
            if self
                .repo
                .update_status_cas_pending(&key, JoinRequestStatus::Expired, None, None, now)
                .await?
            {
                count += 1
            }
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::ApprovalRepository;
    use sqlx::postgres::PgPoolOptions;

    async fn test_service() -> (
        ApprovalService,
        Arc<ApprovalRepository>,
        crate::service::ChannelService,
        u64,
    ) {
        let url = crate::require_test_database_url().expect("requires disposable database");
        let pool = Arc::new(
            PgPoolOptions::new()
                .max_connections(3)
                .connect(&url)
                .await
                .unwrap(),
        );
        let group = 100 + (Uuid::new_v4().as_u128() % 1_000_000_000_000) as u64;
        for id in [group + 1, group + 2] {
            sqlx::query("INSERT INTO privchat_users(user_id,username,qr_key) VALUES($1,$2,$2)")
                .bind(id as i64)
                .bind(format!("a{id}"))
                .execute(&*pool)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO privchat_groups(group_id,name,owner_id,qr_key,join_policy) VALUES($1,'requests',$2,$3,1)").bind(group as i64).bind((group+1) as i64).bind(format!("a{group}")).execute(&*pool).await.unwrap();
        sqlx::query(
            "INSERT INTO privchat_channels(channel_id,channel_type,group_id) VALUES($1,1,$1)",
        )
        .bind(group as i64)
        .execute(&*pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO privchat_group_members(group_id,user_id,role) VALUES($1,$2,0)")
            .bind(group as i64)
            .bind((group + 1) as i64)
            .execute(&*pool)
            .await
            .unwrap();
        let channels = crate::service::ChannelService::new_with_repository(Arc::new(
            crate::repository::PgChannelRepository::new(pool.clone()),
        ));
        let repo = Arc::new(ApprovalRepository::new(pool));
        (ApprovalService::new(repo.clone()), repo, channels, group)
    }

    #[tokio::test]
    async fn test_create_persists_and_survives_restart() {
        let (service, repo, _channels, group) = test_service().await;
        let req = service
            .create_join_request(
                group,
                group + 2,
                JoinMethod::QRCode {
                    qr_code_id: format!("a{group}"),
                },
                Some("我想加入".into()),
                Some(24),
            )
            .await
            .unwrap();
        assert_eq!(req.status, JoinRequestStatus::Pending);

        // 模拟 server 重启：全新 service 从 Logic 查询。
        let fresh = ApprovalService::new(repo.clone());

        let pending = fresh
            .get_pending_requests_by_group(group, group + 1)
            .await
            .unwrap();
        assert_eq!(pending.len(), 1, "重启后 pending 应从 DB 恢复");
        assert_eq!(pending[0].user_id, group + 2);
    }

    #[tokio::test]
    async fn test_approve_persists_and_disappears_after_restart() {
        let (service, repo, _channels, group) = test_service().await;
        let req = service
            .create_join_request(
                group,
                group + 2,
                JoinMethod::QRCode {
                    qr_code_id: format!("a{group}"),
                },
                None,
                None,
            )
            .await
            .unwrap();
        assert!(_channels
            .approve_join_request_in_tx(&req.request_id, group, group + 2, group + 1, Utc::now())
            .await
            .unwrap());
        // 重启后不应再是 pending（DB 已 UPDATE status=approved）。
        let fresh = ApprovalService::new(repo.clone());

        assert_eq!(
            fresh
                .get_pending_requests_by_group(group, group + 1)
                .await
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            repo.get(&req.request_id).await.unwrap().unwrap().status,
            JoinRequestStatus::Approved
        );
    }

    #[tokio::test]
    async fn test_reject_persists_reason() {
        let (service, repo, _channels, group) = test_service().await;
        let req = service
            .create_join_request(
                group,
                group + 2,
                JoinMethod::MemberInvite {
                    inviter_id: (group + 1).to_string(),
                },
                None,
                None,
            )
            .await
            .unwrap();
        let rejected = service
            .reject_request(&req.request_id, group + 1, Some("不符合要求".into()))
            .await
            .unwrap();
        assert_eq!(rejected.status, JoinRequestStatus::Rejected);

        let persisted = repo.get(&req.request_id).await.unwrap().unwrap();
        assert_eq!(persisted.status, JoinRequestStatus::Rejected);
        assert_eq!(persisted.reject_reason, Some("不符合要求".into()));
    }
}
