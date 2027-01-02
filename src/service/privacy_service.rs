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

use crate::error::{Result, ServerError};
use crate::infra::CacheManager;
pub use privchat_logic::privacy::PrivacySettingsUpdate;
use crate::model::privacy::{UserDetailSource, UserPrivacySettings};
use crate::service::ChannelService;
use crate::service::FriendService;
use chrono::Utc;
use std::sync::Arc;

use privchat_logic::privacy::detail;
pub use detail::DetailAccessVerdict;

/// 隐私和权限验证服务
/// 维护期停写开关：`PRIVCHAT_PRIVACY_WRITES_FROZEN=1`。
///
/// ⚠️ **对 Redis→DB 那次割接帮不上忙**：线上跑的旧 binary 里没有这个开关。
/// 那次割接按 `PRIVACY_SETTINGS_CUTOVER_SOP` 方案甲执行（完全停掉旧服务）。
/// 它留在这里是为了以后再需要停写窗口时不用改代码。
///
/// 返回**可重试**错误码（`ServiceUnavailable`）。终局错误码会让客户端把这次修改
/// 当作被拒绝而丢弃，窗口期的用户操作就真没了——那跟不做停写一样糟。
///
/// 只读一次：窗口靠重启进出，不做热切换（热切换会造出「一半请求写、一半请求拒」
/// 的中间态，正是这个开关要消灭的东西）。
fn privacy_writes_frozen() -> bool {
    static FROZEN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FROZEN.get_or_init(|| {
        matches!(
            std::env::var("PRIVCHAT_PRIVACY_WRITES_FROZEN").as_deref(),
            Ok("1") | Ok("true")
        )
    })
}

pub struct PrivacyService {
    cache_manager: Arc<CacheManager>,
    channel_service: Arc<ChannelService>,
    friend_service: Arc<FriendService>,
    qrcode_service: Arc<crate::service::QRCodeService>,

}

impl PrivacyService {
    pub fn new(
        cache_manager: Arc<CacheManager>,
        channel_service: Arc<ChannelService>,
        friend_service: Arc<FriendService>,
        qrcode_service: Arc<crate::service::QRCodeService>,
    ) -> Self {
        Self {
            cache_manager,
            channel_service,
            friend_service,
            qrcode_service,
        }
    }

    /// A missing row uses the search query's default. An unavailable primary never does.
    pub async fn platform_username_searchable(&self) -> Result<bool> {
        let _view = crate::regional::projected_view().await.map_err(crate::regional::failure)?;
        let reads = self.channel_service.entity_reads();
        reads.platform_username_searchable().await.map_err(|e| {
            if reads.remote().is_some() {
                ServerError::ServiceUnavailable("Logic platform policy unavailable".into())
            } else {
                ServerError::Database(format!("read platform privacy setting: {e}"))
            }
        })
    }

    pub async fn set_platform_username_searchable(&self, enabled: bool) -> Result<()> {
        use crate::regional::{self, SubmitImage as _};
        let order = regional::order().await.map_err(regional::failure)?;
        if order.is_some() {
            return regional::Image::PlatformSearch { enabled, at: Utc::now().timestamp_millis() }
                .submit_projected().await.map_err(regional::failure);
        }
        let reads = self.channel_service.entity_reads();
        reads.set_platform_username_searchable(enabled).await.map_err(|e| {
            if reads.remote().is_some() {
                ServerError::ServiceUnavailable("Logic platform writer unavailable".into())
            } else {
                ServerError::Database(format!("persist platform privacy setting: {e}"))
            }
        })
    }

    /// 评估查看用户资料的权限(PROFILE_VISIBILITY §2.5)。
    ///
    /// 两层语义分离:
    ///   - **来源真伪**不通过 → Err(拒绝整个 detail 请求);
    ///   - **加好友权限**(群策略/个人「添加我的方式」开关)不通过 →
    ///     仍可查看公开投影,只是 verdict.can_add_friend=false + deny_reason。
    ///
    /// username_unlocked 仅在 by_username 精确搜索来源(D1)或好友关系下为 true。
    pub async fn evaluate_detail_access(
        &self,
        searcher_id: u64,
        target_id: u64,
        source: UserDetailSource,
    ) -> Result<DetailAccessVerdict> {
        let friend = searcher_id != target_id
            && self.friend_service.try_is_friend(searcher_id, target_id).await?;
        self.detail_access_with_friendship(searcher_id, target_id, source, friend).await
    }

    pub(crate) async fn detail_access_with_friendship(
        &self,
        searcher_id: u64,
        target_id: u64,
        source: UserDetailSource,
        friend: bool,
    ) -> Result<DetailAccessVerdict> {
        // 本人查本人:无需任何来源。此前会走到下面的好友判定,得出「你不是你自己的好友」
        // 而整体拒绝(生产实测 876 次/天),自查必须最先放行。
        detail::Policy(self).decide(searcher_id, target_id, source, friend).await
    }

    /// 兼容入口:仅裁决"能否查看"(来源真伪)。旧调用点使用。
    pub async fn validate_detail_access(
        &self,
        searcher_id: u64,
        target_id: u64,
        source: UserDetailSource,
    ) -> Result<()> {
        self.evaluate_detail_access(searcher_id, target_id, source)
            .await
            .map(|_| ())
    }

    /// 获取或创建默认隐私设置
    /// 读用户隐私设置。**直读数据库，不走任何缓存。**
    ///
    /// 🔴 为什么不缓存：这是发送授权的判据。缓存一旦引入，就要回答
    /// 「另一个实例什么时候看到新值」——而删共享 key 管不住别的实例的进程内
    /// 缓存，做对需要 Pub/Sub 或版本号那一整套。为一次数据库往返引入分布式
    /// 一致性机制不划算；而做不对的后果是用户关掉「接收非好友消息」之后，
    /// 在另一台机器上继续收到陌生人消息。
    ///
    /// 要加缓存的前提是先有失效广播，并且有一个**用真 Redis 双实例**跑的测试
    /// （用 `CacheConfig::default()` 的测试证明不了任何跨实例行为——那里
    /// `redis=None`，根本没有共享缓存）。
    pub async fn get_or_create_privacy_settings(
        &self,
        user_id: u64,
    ) -> Result<UserPrivacySettings> {
        let _view = crate::regional::projected_view().await.map_err(crate::regional::failure)?;
        let reads = self.channel_service.entity_reads();
        reads.privacy_settings(user_id).await.map_err(|e| {
            if reads.remote().is_some() {
                ServerError::ServiceUnavailable("Logic privacy read unavailable".into())
            } else {
                ServerError::Database(format!("查询隐私设置失败: {e}"))
            }
        })
    }

    /// 更新隐私设置
    /// 更新隐私设置。**事务内 patch → 解析 → 提交。**
    ///
    /// 🔴 解析放在提交之前：写进去的东西如果解析不出来，事务直接回滚，
    /// 不会留下一行「已落库但没人能读」的脏数据。
    ///
    /// 也不再先读一遍旧值：那一次读的结果随后会被整份覆盖（编译器都报了
    /// unused assignment），白多一次往返；更糟的是已知字段损坏时，
    /// 读会先报错，于是用户**连改回正确值都做不到**。
    pub async fn update_privacy_settings(
        &self,
        user_id: u64,
        updates: PrivacySettingsUpdate,
    ) -> Result<UserPrivacySettings> {
        // 割接停写窗口（PRIVACY_SETTINGS_CUTOVER_SOP 路线 B 的 B1）。
        //
        // 🔴 必须是**可重试**错误码：返回终局失败会让客户端把这次修改当作被拒绝而丢弃，
        // 窗口期的用户操作就真没了——那跟不做停写一样糟。
        if privacy_writes_frozen() {
            return Err(ServerError::ServiceUnavailable(
                "隐私设置正在维护，请稍后重试".to_string(),
            ));
        }

        let reads = self.channel_service.entity_reads();
        let mut settings = crate::regional::account::update_privacy(&reads, user_id, updates)
            .await
            .map_err(|e| {
                if reads.remote().is_none() {
                    ServerError::Database(format!("写入隐私设置失败: {e}"))
                } else if crate::regional::enabled() {
                    ServerError::ServiceUnavailable("Logic privacy plan unavailable".into())
                } else {
                    ServerError::ServiceUnavailable("Logic privacy writer unavailable".into())
                }
            })?
            .ok_or_else(|| ServerError::NotFound(format!("用户 {user_id} 不存在")))?;
        if reads.remote().is_none() {
            settings.updated_at = Utc::now();
        }
        Ok(settings)
    }
}

impl detail::Evidence for PrivacyService {
    type Error = ServerError;

    fn forbidden(message: String) -> ServerError {
        ServerError::Forbidden(message)
    }

    fn missing(message: String) -> ServerError {
        ServerError::NotFound(message)
    }

    async fn settings(&self, user: u64) -> Result<UserPrivacySettings> {
        self.get_or_create_privacy_settings(user).await
    }

    async fn search(&self, id: u64) -> Result<Option<detail::Search>> {
        Ok(self.cache_manager.get_search_record(id).await?.map(|record| detail::Search {
            searcher_id: record.searcher_id,
            target_id: record.target_id,
            hit_by: record.hit_by,
            expires_at: record.expires_at,
        }))
    }

    async fn card(&self, id: u64) -> Result<Option<detail::Card>> {
        Ok(self.cache_manager.get_card_share(id).await?.map(|record| detail::Card {
            receiver_id: record.receiver_id,
            target_user_id: record.target_user_id,
            used: record.used,
        }))
    }

    async fn qr(&self, key: &str) -> Option<detail::Qr> {
        self.qrcode_service.get(key).await.map(|record| detail::Qr {
            revoked: record.revoked,
            expire_at: record.expire_at,
            user_card: record.qr_type == crate::model::qrcode::QRType::User,
            target_id: record.target_id,
        })
    }

    async fn conversation(&self, id: u64, viewer: u64, target: u64) -> Result<detail::Conversation> {
        let channel = self.channel_service.get_channel(&id).await?;
        Ok(detail::Conversation {
            group: channel.channel_type == crate::model::channel::ChannelType::Group,
            viewer_member: channel.members.contains_key(&viewer),
            target_member: channel.members.contains_key(&target),
        })
    }

    async fn group(&self, id: u64, viewer: u64, target: u64) -> Result<Option<bool>> {
        self.channel_service.entity_reads().group_friendship(id, viewer, target).await
            .map_err(|_| ServerError::ServiceUnavailable("group membership unavailable".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CacheConfig;
    use crate::model::channel::{ChannelType, CreateChannelRequest};
    use crate::repository::PgChannelRepository;
    use crate::rpc::qr::generate_qr_key;
    use sqlx::postgres::PgPoolOptions;

    /// A1 验收门禁（PROFILE_VISIBILITY §2.5）。
    ///
    /// 背景：`conversation` 来源过去**完全没有成员校验**，任何已认证用户传一个任意
    /// channel_id 就能拿到任意人的公开投影；而 `group` 来源一直是双向校验的。
    /// 另外 self 查询会走到好友判定得出「你不是你自己的好友」而整体被拒。
    /// 安全门禁不能靠「没数据库就跳过」显示绿色:CI 里设 `PRIVCHAT_REQUIRE_DB=1`,
    /// 数据库不可用时**直接失败**,而不是静默 skip 出一个假绿。
    async fn open_service() -> Option<PrivacyService> {
        open_service_with_qrcode(test_qrcode_service()).await
    }

    async fn open_service_with_qrcode(
        qrcode_service: Arc<crate::service::QRCodeService>,
    ) -> Option<PrivacyService> {
        let require_db = std::env::var("PRIVCHAT_REQUIRE_DB").ok().as_deref() == Some("1");
        let url = match std::env::var("PRIVCHAT_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
        {
            Ok(u) => u,
            Err(_) if require_db => {
                panic!("PRIVCHAT_REQUIRE_DB=1 但没有配置 DATABASE_URL:权限门禁测试必须真跑")
            }
            Err(_) => return None,
        };
        let pool = match PgPoolOptions::new().max_connections(4).connect(&url).await {
            Ok(p) => Arc::new(p),
            Err(e) if require_db => panic!("PRIVCHAT_REQUIRE_DB=1 但连不上数据库: {e}"),
            Err(_) => return None,
        };
        let cache = Arc::new(CacheManager::new(CacheConfig::default()).await.ok()?);
        let channel_service = Arc::new(ChannelService::new_with_repository(Arc::new(
            PgChannelRepository::new(pool.clone()),
        )));
        let friend_service = Arc::new(FriendService::new(pool));
        Some(PrivacyService::new(cache, channel_service, friend_service, qrcode_service))
    }

    /// 空的二维码服务：这些用例都不走扫码来源，只是构造 PrivacyService 需要它。
    fn test_qrcode_service() -> Arc<crate::service::QRCodeService> {
        Arc::new(crate::service::QRCodeService::new())
    }

    /// 指向不存在的数据库：任何 DB 访问都会失败。用于证明权限判定**不会把数据库
    /// 故障降级成「不是好友 / 没有权限」**。
    async fn broken_service() -> PrivacyService {
        let pool = Arc::new(
            PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(std::time::Duration::from_millis(300))
                .connect_lazy("postgres://nobody:nobody@127.0.0.1:1/nonexistent")
                .expect("lazy pool"),
        );
        let cache = Arc::new(
            CacheManager::new(CacheConfig::default())
                .await
                .expect("cache"),
        );
        let channel_service = Arc::new(ChannelService::new_with_repository(Arc::new(
            PgChannelRepository::new(pool.clone()),
        )));
        let friend_service = Arc::new(FriendService::new(pool));
        PrivacyService::new(cache, channel_service, friend_service, test_qrcode_service())
    }

    #[tokio::test]
    async fn failed_platform_read_never_installs_a_permissive_default() {
        let svc = broken_service().await;
        assert!(svc.platform_username_searchable().await.is_err());
        assert!(svc.platform_username_searchable().await.is_err());
    }

    async fn issue_user_qr(
        qrcode: &crate::service::QRCodeService,
        target_id: u64,
    ) -> String {
        qrcode
            .generate(
                crate::model::qrcode::QRType::User,
                target_id.to_string(),
                target_id.to_string(),
                crate::model::qrcode::QRKeyOptions::default(),
            )
            .await
            .expect("generate qr")
            .qr_key
    }

    /// 不存在的 qr_key 不能当来源用。
    ///
    /// 这条曾经是**整个扫码路径都不校验**：apply 只要 body 里带个 `qrcode` 字段
    /// （内容随便写）就跳过全部来源验证，报一个来源就能无视对方隐私设置加任何人。
    #[tokio::test]
    async fn an_unknown_qr_key_is_not_a_valid_source() {
        let qrcode = Arc::new(crate::service::QRCodeService::new());
        let Some(svc) = open_service_with_qrcode(qrcode).await else {
            return;
        };
        let verdict = svc
            .evaluate_detail_access(
                1001,
                1002,
                UserDetailSource::Qrcode {
                    qr_key: "totally-made-up".to_string(),
                },
            )
            .await;
        assert!(
            matches!(verdict, Err(ServerError::Forbidden(_))),
            "伪造的 qr_key 被放行了: {verdict:?}"
        );
    }

    /// 二维码必须指向本次要看的那个人。
    ///
    /// 少了这一步，任何一个有效的 qr_key（比如自己的）都能被拿去看任意人的资料。
    #[tokio::test]
    async fn a_qr_key_for_someone_else_is_rejected() {
        let qrcode = Arc::new(crate::service::QRCodeService::new());
        // 这是 2003 的码，却拿去看 1002。
        let qr_key = issue_user_qr(&qrcode, 2003).await;
        let Some(svc) = open_service_with_qrcode(qrcode).await else {
            return;
        };
        let verdict = svc
            .evaluate_detail_access(1001, 1002, UserDetailSource::Qrcode { qr_key })
            .await;
        assert!(
            matches!(verdict, Err(ServerError::Forbidden(_))),
            "别人的二维码被当成了这个人的来源: {verdict:?}"
        );
    }

    /// 群码 / 登录码不是个人名片，不能当加好友的来源。
    #[tokio::test]
    async fn a_group_qr_key_is_not_a_person() {
        let qrcode = Arc::new(crate::service::QRCodeService::new());
        let qr_key = qrcode
            .generate(
                crate::model::qrcode::QRType::Group,
                1002.to_string(),
                9.to_string(),
                crate::model::qrcode::QRKeyOptions::default(),
            )
            .await
            .expect("generate group qr")
            .qr_key;
        let Some(svc) = open_service_with_qrcode(qrcode).await else {
            return;
        };
        let verdict = svc
            .evaluate_detail_access(1001, 1002, UserDetailSource::Qrcode { qr_key })
            .await;
        assert!(
            matches!(verdict, Err(ServerError::Forbidden(_))),
            "群二维码被当成了个人名片: {verdict:?}"
        );
    }

    /// 已撤销的码立刻失效——用户「换一张二维码」就是为了让旧的不再好使。
    #[tokio::test]
    async fn a_revoked_qr_key_stops_working() {
        let qrcode = Arc::new(crate::service::QRCodeService::new());
        let qr_key = issue_user_qr(&qrcode, 1002).await;
        qrcode.revoke(&qr_key).await.expect("revoke");
        let Some(svc) = open_service_with_qrcode(qrcode).await else {
            return;
        };
        let verdict = svc
            .evaluate_detail_access(1001, 1002, UserDetailSource::Qrcode { qr_key })
            .await;
        assert!(
            matches!(verdict, Err(ServerError::Forbidden(_))),
            "撤销掉的二维码还能用: {verdict:?}"
        );
    }

    async fn ensure_user(svc: &PrivacyService, user_id: u64, username: &str) {
        let qr_key = generate_qr_key();
        let _ = sqlx::query(
            r#"
            INSERT INTO privchat_users (user_id, username, display_name, qr_key)
            VALUES ($1, $2, $2, $3)
            ON CONFLICT (user_id) DO UPDATE SET username = EXCLUDED.username
            "#,
        )
        .bind(user_id as i64)
        .bind(username)
        .bind(&qr_key)
        .execute(svc.channel_service.pool())
        .await
        .expect("ensure user");
    }

    async fn cleanup(svc: &PrivacyService, channel_id: u64, users: &[u64]) {
        let _ = sqlx::query("DELETE FROM privchat_channel_participants WHERE channel_id = $1")
            .bind(channel_id as i64)
            .execute(svc.channel_service.pool())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_channels WHERE channel_id = $1")
            .bind(channel_id as i64)
            .execute(svc.channel_service.pool())
            .await;
        for u in users {
            let _ = sqlx::query("DELETE FROM privchat_users WHERE user_id = $1")
                .bind(*u as i64)
                .execute(svc.channel_service.pool())
                .await;
        }
    }

    #[tokio::test]
    async fn search_and_card_evidence_are_bound_to_both_users_and_current_settings() {
        use crate::model::privacy::SearchType;
        let Some(svc) = open_service().await else { return };
        let (viewer, target) = (940_651, 940_652);
        ensure_user(&svc, target, "privacy_evidence_652").await;
        let evaluate = |viewer, target, source| {
            svc.detail_access_with_friendship(viewer, target, source, false)
        };
        for hit in [Some(SearchType::Username), Some(SearchType::Phone), None] {
            let record = svc.cache_manager.create_search_record(viewer, target, hit).await.unwrap();
            let source = UserDetailSource::Search { search_session_id: record.search_session_id };
            let verdict = evaluate(viewer, target, source.clone()).await.unwrap();
            assert_eq!(verdict.username_unlocked, hit == Some(SearchType::Username));
            assert!(matches!(evaluate(1, target, source.clone()).await, Err(ServerError::Forbidden(_))));
            assert!(matches!(evaluate(viewer, 1, source).await, Err(ServerError::Forbidden(_))));
        }
        let phone = svc.cache_manager.create_search_record(viewer, target, Some(SearchType::Phone)).await.unwrap();
        let card = svc.cache_manager.create_card_share(1, target, viewer).await.unwrap();
        let source = UserDetailSource::CardShare { share_id: card.share_id };
        assert!(evaluate(viewer, target, source.clone()).await.unwrap().can_add_friend);
        assert!(matches!(evaluate(1, target, source.clone()).await, Err(ServerError::Forbidden(_))));
        assert!(matches!(evaluate(viewer, 1, source.clone()).await, Err(ServerError::Forbidden(_))));
        svc.update_privacy_settings(target, PrivacySettingsUpdate {
            allow_search_by_phone: Some(false),
            allow_add_by_card: Some(false),
            ..Default::default()
        }).await.unwrap();
        let lookup = UserDetailSource::Search { search_session_id: phone.search_session_id };
        assert!(matches!(evaluate(viewer, target, lookup).await, Err(ServerError::Forbidden(_))));
        let verdict = evaluate(viewer, target, source.clone()).await.unwrap();
        assert!(!verdict.can_add_friend && !verdict.username_unlocked);
        assert_eq!(verdict.deny_reason, Some("personal_privacy"));
        svc.cache_manager.mark_card_share_as_used(card.share_id, viewer).await.unwrap();
        assert!(matches!(evaluate(viewer, target, source).await, Err(ServerError::Forbidden(_))));
        sqlx::query("DELETE FROM privchat_users WHERE user_id=$1")
            .bind(target as i64).execute(svc.channel_service.pool()).await.unwrap();
    }

    #[tokio::test]
    async fn detail_projection_and_grant_share_the_authenticated_viewer_and_access_snapshot() {
        use crate::model::privacy::SearchType;
        use privchat_logic::privacy::profile::Failure;
        use privchat_protocol::rpc::account::user::AccountUserDetailRequest;

        let Some(svc) = open_service().await else { return };
        let (viewer, target) = (940_671, 940_672);
        ensure_user(&svc, viewer, "viewer_671").await;
        ensure_user(&svc, target, "subject_672").await;
        let pool = svc.channel_service.pool();
        sqlx::query("UPDATE privchat_users SET phone='123456789',email='subject672@example.org' WHERE user_id=$1")
            .bind(target as i64).execute(pool).await.unwrap();
        let reads = svc.channel_service.entity_reads();
        // Even a prefilled request cannot replace the authenticated viewer.
        let request = |source: &str, source_id: String| AccountUserDetailRequest {
            user_id: target, target_user_id: target, source: source.into(), source_id,
        };
        let (own, _) = reads.profile_detail(target, request("self", String::new()), &svc, || 1)
            .await.unwrap();
        assert_eq!(own["phone"], "123456789");
        assert_eq!(own["email"], "subject672@example.org");
        assert_eq!(own["username"], "subject_672");
        let denied = reads.profile_detail(viewer, request("self", String::new()), &svc,
            || panic!("issued grant for forged source")).await;
        assert!(matches!(denied, Err(Failure::Access(ServerError::Forbidden(_)))));

        let record = svc.cache_manager.create_search_record(viewer, target, Some(SearchType::Phone))
            .await.unwrap();
        let by_phone = || request("search", record.search_session_id.to_string());
        let (peer, grant) = reads.profile_detail(viewer, by_phone(), &svc, || u64::MAX).await.unwrap();
        assert_eq!(peer["username"], "");
        assert!(peer["email"].is_null() && peer["phone"].is_null());
        assert_eq!(peer["grant_id"], u64::MAX.to_string());
        assert!(peer["can_add_friend"] == true && grant.can_add_friend);
        assert_eq!((grant.viewer_id, grant.target_id), (viewer, target));

        sqlx::query("INSERT INTO privchat_blacklist(user_id,blocked_user_id) VALUES($1,$2)")
            .bind(target as i64).bind(viewer as i64).execute(pool).await.unwrap();
        let (blocked, grant) = reads.profile_detail(viewer, by_phone(), &svc, || 3).await.unwrap();
        assert_eq!(blocked["deny_reason"], "blacklist");
        assert_eq!(grant.deny_reason.as_deref(), Some("blacklist"));
        assert_eq!(blocked["can_send_message"], false);
        assert_eq!(blocked["can_add_friend"], false);
        assert!(!grant.can_add_friend);
        sqlx::query("DELETE FROM privchat_blacklist WHERE user_id=$1 AND blocked_user_id=$2")
            .bind(target as i64).bind(viewer as i64).execute(pool).await.unwrap();
        sqlx::query("DELETE FROM privchat_users WHERE user_id IN ($1,$2)")
            .bind(target as i64).bind(viewer as i64).execute(pool).await.unwrap();
    }

    async fn create_dm(svc: &PrivacyService, a: u64, b: u64) -> u64 {
        let resp = svc
            .channel_service
            .create_channel(
                a,
                CreateChannelRequest {
                    channel_type: ChannelType::Direct,
                    name: None,
                    description: None,
                    member_ids: vec![b],
                    is_public: None,
                    max_members: None,
                },
            )
            .await
            .expect("create dm");
        assert!(resp.success, "{:?}", resp.error);
        resp.channel.id
    }

    #[tokio::test]
    async fn self_lookup_is_allowed_without_any_source() {
        let Some(svc) = open_service().await else {
            eprintln!("skip: DATABASE_URL not configured");
            return;
        };
        let uid = 940_101_u64;
        ensure_user(&svc, uid, "privacy_self_940101").await;

        // 传一个必然通不过真伪校验的来源，仍应因为「是本人」而放行。
        let verdict = svc
            .evaluate_detail_access(uid, uid, UserDetailSource::Friend { friend_id: Some(uid) })
            .await
            .expect("self lookup must not be denied");
        assert!(verdict.username_unlocked, "本人可见自己的 username");
        assert!(!verdict.can_add_friend, "不能加自己为好友");

        cleanup(&svc, 0, &[uid]).await;
    }

    /// self 来源必须端到端可用:协议枚举 → RPC parser → 权限判定。
    /// 第一版只在 service 层放行了本人,却给客户端造了一个协议根本不认的 "self" 字符串,
    /// 请求会在 parser 就被打回 —— service 层单测绿不代表 RPC 通。
    #[tokio::test]
    async fn self_source_parses_and_only_works_for_the_owner() {
        use privchat_protocol::rpc::account::user::DetailSourceType;
        assert_eq!(
            DetailSourceType::from_str("self"),
            Some(DetailSourceType::SelfProfile),
            "协议必须认识 self 来源"
        );
        assert_eq!(DetailSourceType::SelfProfile.as_str(), "self");

        let Some(svc) = open_service().await else {
            eprintln!("skip: DATABASE_URL not configured");
            return;
        };
        let me = 940_601_u64;
        let other = 940_602_u64;
        ensure_user(&svc, me, "privacy_self_940601").await;
        ensure_user(&svc, other, "privacy_self_940602").await;

        svc.evaluate_detail_access(me, me, UserDetailSource::SelfProfile)
            .await
            .expect("本人用 self 来源必须放行");

        // 冒用 self 去看别人:来源不实,拒绝。
        let err = svc
            .evaluate_detail_access(me, other, UserDetailSource::SelfProfile)
            .await
            .expect_err("self 来源不能用来看别人");
        assert!(matches!(err, ServerError::Forbidden(_)), "{err:?}");

        cleanup(&svc, 0, &[me, other]).await;
    }

    #[tokio::test]
    async fn conversation_source_rejects_unknown_channel() {
        let Some(svc) = open_service().await else {
            eprintln!("skip: DATABASE_URL not configured");
            return;
        };
        let a = 940_201_u64;
        let b = 940_202_u64;
        ensure_user(&svc, a, "privacy_conv_940201").await;
        ensure_user(&svc, b, "privacy_conv_940202").await;

        let err = svc
            .evaluate_detail_access(
                a,
                b,
                UserDetailSource::Conversation {
                    channel_id: 949_999_999,
                },
            )
            .await
            .expect_err("伪造的 channel 必须被拒");
        assert!(
            matches!(err, ServerError::NotFound(_) | ServerError::Forbidden(_)),
            "unexpected error: {err:?}"
        );

        cleanup(&svc, 0, &[a, b]).await;
    }

    #[tokio::test]
    async fn conversation_source_requires_both_sides_to_be_members() {
        let Some(svc) = open_service().await else {
            eprintln!("skip: DATABASE_URL not configured");
            return;
        };
        let a = 940_301_u64;
        let b = 940_302_u64;
        let outsider = 940_303_u64;
        ensure_user(&svc, a, "privacy_conv_940301").await;
        ensure_user(&svc, b, "privacy_conv_940302").await;
        ensure_user(&svc, outsider, "privacy_conv_940303").await;
        let channel_id = create_dm(&svc, a, b).await;

        // viewer 在频道内、target 不在 → 拒绝
        let err = svc
            .evaluate_detail_access(a, outsider, UserDetailSource::Conversation { channel_id })
            .await
            .expect_err("target 不在频道必须被拒");
        assert!(matches!(err, ServerError::Forbidden(_)), "{err:?}");

        // target 在频道内、viewer 不在 → 拒绝（此前这条完全没人拦）
        let err = svc
            .evaluate_detail_access(outsider, b, UserDetailSource::Conversation { channel_id })
            .await
            .expect_err("viewer 不在频道必须被拒");
        assert!(matches!(err, ServerError::Forbidden(_)), "{err:?}");

        // 双方都是 DM 成员 → 放行
        let verdict = svc
            .evaluate_detail_access(a, b, UserDetailSource::Conversation { channel_id })
            .await
            .expect("DM 双方互查应放行");
        assert!(!verdict.is_friend, "DM 成员不等于好友");

        cleanup(&svc, channel_id, &[a, b, outsider]).await;
    }

    #[tokio::test]
    async fn database_failure_is_not_downgraded_to_not_friend() {
        let svc = broken_service().await;
        // 好友表查不动时，绝不能得出「不是好友 → 来源不实 → Forbidden」这种把
        // 基础设施故障说成权限问题的结论。
        let err = svc
            .evaluate_detail_access(940_401, 940_402, UserDetailSource::Friend { friend_id: None })
            .await
            .expect_err("DB 故障必须上抛");
        assert!(
            matches!(err, ServerError::Database(_)),
            "expected Database error, got {err:?}"
        );
    }

    #[tokio::test]
    async fn conversation_membership_pass_still_applies_group_and_privacy_gates() {
        let Some(svc) = open_service().await else {
            eprintln!("skip: DATABASE_URL not configured");
            return;
        };
        let owner = 940_501_u64;
        let member = 940_502_u64;
        ensure_user(&svc, owner, "privacy_conv_940501").await;
        ensure_user(&svc, member, "privacy_conv_940502").await;

        let resp = svc
            .channel_service
            .create_channel(
                owner,
                CreateChannelRequest {
                    channel_type: ChannelType::Group,
                    name: Some("privacy-conv-group".to_string()),
                    description: None,
                    member_ids: vec![member],
                    is_public: None,
                    max_members: None,
                },
            )
            .await
            .expect("create group");
        assert!(resp.success, "{:?}", resp.error);
        let channel_id = resp.channel.id;

        // 群成员互查:来源成立 → 可看公开投影。
        let verdict = svc
            .evaluate_detail_access(owner, member, UserDetailSource::Conversation { channel_id })
            .await
            .expect("群成员互查应放行");
        assert!(verdict.can_add_friend, "默认群策略下允许加好友");

        // 关掉「群成员互加好友」→ 仍可看资料,加好友能力按**群来源同一套规则**判定。
        //
        // ⚠️ 这里我第一版写错过:断言「owner 查 member 也不能加好友」。而
        // evaluate_group_source 明确规定群主/管理员任一方**豁免**该策略,
        // conversation 来源既然复用同一函数,就必须得出同样结论,否则同一个群
        // 从会话进和从成员列表进会给出两种答案。
        sqlx::query("UPDATE privchat_groups SET allow_member_add_friend = false WHERE group_id = $1")
            .bind(channel_id as i64)
            .execute(svc.channel_service.pool())
            .await
            .expect("tighten group policy");

        let owner_view = svc
            .evaluate_detail_access(owner, member, UserDetailSource::Conversation { channel_id })
            .await
            .expect("收紧策略后仍可查看公开投影");
        assert!(
            owner_view.can_add_friend,
            "群主豁免 allow_member_add_friend(与 group 来源一致)",
        );

        // 两个普通成员之间才真正被策略挡住。
        let plain = 940_503_u64;
        ensure_user(&svc, plain, "privacy_conv_940503").await;
        svc.channel_service
            .add_member_to_group(channel_id, plain)
            .await
            .expect("add plain member");
        let member_view = svc
            .evaluate_detail_access(member, plain, UserDetailSource::Conversation { channel_id })
            .await
            .expect("普通成员互查仍可看公开投影");
        assert!(!member_view.can_add_friend, "普通成员之间受群策略限制");
        assert_eq!(member_view.deny_reason, Some("group_policy"));

        let _ = sqlx::query("DELETE FROM privchat_groups WHERE group_id = $1")
            .bind(channel_id as i64)
            .execute(svc.channel_service.pool())
            .await;
        cleanup(&svc, channel_id, &[owner, member, plain]).await;
    }
}
