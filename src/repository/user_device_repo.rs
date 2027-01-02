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
use crate::regional::{self, SubmitImage};
use privchat_logic::identity::push::registration::Action;
pub use privchat_logic::identity::push::registration::UserDevice;
use sqlx::PgPool;

/// 推送偏好在 `privchat_user_settings` 里的 key。
pub use privchat_logic::identity::push::PUSH_PREFERENCE_KEY;

pub use privchat_logic::identity::push::preference::PushPreference;

pub use privchat_logic::identity::push::context::PushContext;

/// 用户设备 Repository
pub struct UserDeviceRepository {
    accounts: super::UserRepository,
}

impl UserDeviceRepository {
    pub fn new(pool: PgPool) -> Self {
        Self::with_accounts(super::UserRepository::new(pool.into()))
    }

    pub(crate) fn with_accounts(accounts: super::UserRepository) -> Self {
        Self { accounts }
    }

    async fn change(&self, user: u64, key: &str, action: Action) -> Result<()> {
        let guard = regional::order().await.map_err(regional::failure)?;
        let command = self
            .accounts
            .account_operations()
            .change_push_device(user, key, action, guard.is_some())
            .await
            .map_err(regional::failure)?;
        if let Some(change) = command {
            regional::Image::Push(Box::new(change))
                .submit_projected()
                .await
                .map_err(regional::failure)?;
        }
        Ok(())
    }

    /// 清掉一个已被 provider 判定为失效的 push token。
    ///
    /// 只清 token 并把 apns_armed 置 false，不删设备行：设备的其它状态（platform、
    /// 上次连接时间）还有用，而且用户重装 App 后会带着新 token 再来 upsert 同一行。
    ///
    /// 带上 `push_token = $3` 的条件是防止竞态：推送服务商 报失效和客户端上报新 token
    /// 可能同时发生，不加这个条件就会把刚拿到的新 token 抹掉。
    pub async fn invalidate_push_token(
        &self,
        user_id: u64,
        device_id: &str,
        stale_token: &str,
    ) -> Result<()> {
        self.change(user_id, device_id, Action::Invalidate(stale_token.into()))
            .await
    }

    /// 生成一条推送需要的全部收件人侧状态，一次查询取回。
    ///
    /// 以前是三次独立往返（免打扰、未读总数、推送偏好），而这条路径对**每个离线
    /// 收件人**都要走一遍——群聊里就是每人三次。合成一次之后，判定所依据的也是
    /// 同一时刻的快照，不会出现"读到的免打扰是新的、未读数是旧的"。
    ///
    /// 🔴 **查询失败返回 Err，调用方必须放弃这次推送。**
    ///
    /// "查不到就按默认值推"是错的：默认值是"显示预览、不静音"，于是数据库抖一下，
    /// 一个已经关掉预览的用户就会在锁屏上看到消息正文，一个开了全局免打扰的用户
    /// 就会被吵醒。这两件事都不可撤销。
    ///
    /// 注意区分**没有设置记录**和**读不到**：前者是"用户没设置过"，用产品默认值是对的
    /// （在 [PushPreference::from_json] 里处理）；后者是"我们不知道用户设了什么"，
    /// 唯一安全的动作是不推。
    pub async fn load_push_context(&self, user_id: u64, channel_id: u64) -> Result<PushContext> {
        self.accounts
            .account_operations()
            .push_context(user_id, channel_id)
            .await
            .map_err(crate::regional::failure)
    }

    /// 读取推送偏好。
    pub async fn get_push_preference(&self, user_id: u64) -> Result<PushPreference> {
        self.accounts
            .account_operations()
            .push_preference(user_id)
            .await
            .map_err(crate::regional::failure)
    }

    pub async fn merge_push_preference(
        &self,
        user_id: u64,
        show_preview: Option<bool>,
        global_mute: Option<bool>,
    ) -> Result<PushPreference> {
        let guard = regional::order().await.map_err(regional::failure)?;
        let (preference, change) = self
            .accounts
            .account_operations()
            .merge_push_preference(user_id, show_preview, global_mute, guard.is_some())
            .await
            .map_err(regional::failure)?;
        if let Some(change) = change {
            regional::Image::Push(Box::new(change))
                .submit_projected()
                .await
                .map_err(regional::failure)?;
        }
        Ok(preference)
    }

    /// 获取用户的所有设备
    pub async fn get_user_devices(&self, user_id: u64) -> Result<Vec<UserDevice>> {
        self.accounts
            .account_operations()
            .push_devices(user_id, None)
            .await
            .map_err(regional::failure)
    }

    pub async fn get_device(&self, user_id: u64, device_id: &str) -> Result<Option<UserDevice>> {
        Ok(self
            .accounts
            .account_operations()
            .push_devices(user_id, Some(device_id))
            .await
            .map_err(regional::failure)?
            .pop())
    }

    /// ✨ Phase 3.5: 更新设备推送状态
    pub async fn update_device_push_state(
        &self,
        user_id: u64,
        device_id: &str,
        apns_armed: bool,
        push_token: Option<&str>,
        vendor: Option<&str>,
        locale: Option<&str>,
        push_sound: Option<bool>,
    ) -> Result<()> {
        if let Some(v) = vendor.map(str::trim).filter(|v| !v.is_empty()) {
            if crate::push::types::PushVendor::from_str(v).is_none() {
                return Err(ServerError::BadRequest("不支持的推送 vendor".into()));
            }
        }
        self.change(
            user_id,
            device_id,
            Action::Update {
                armed: apns_armed,
                token: push_token.map(str::to_owned),
                vendor: vendor.map(str::to_owned),
                locale: locale.map(str::to_owned),
                sound: push_sound,
            },
        )
        .await
    }

    /// ✨ Phase 3.5: 检查用户是否所有设备都需要推送
    pub async fn check_user_push_enabled(&self, user_id: u64) -> Result<bool> {
        self.accounts
            .account_operations()
            .push_enabled(user_id)
            .await
            .map_err(crate::regional::failure)
    }

    /// ✨ Phase 3.5: 更新设备连接状态
    pub async fn update_device_connected(
        &self,
        user_id: u64,
        device_id: &str,
        connected: bool,
    ) -> Result<()> {
        self.accounts
            .account_operations()
            .change_push_device(
                user_id,
                device_id,
                Action::Connected(connected),
                regional::enabled(),
            )
            .await
            .map_err(regional::failure)?;
        Ok(())
    }

    /// 注册或更新设备推送令牌
    pub async fn register_or_update_device(
        &self,
        user_id: u64,
        device_id: &str,
        platform: &str,
        vendor: &str,
        push_token: &str,
    ) -> Result<()> {
        self.change(
            user_id,
            device_id,
            Action::Register {
                platform: platform.into(),
                vendor: vendor.into(),
                token: push_token.into(),
            },
        )
        .await
    }

    pub async fn unregister_device(&self, user_id: u64, device_id: &str) -> Result<()> {
        self.change(user_id, device_id, Action::Delete).await
    }
}

#[cfg(test)]
mod push_preference_tests {
    use super::*;
    use privchat_logic::identity::push::registration::{resolve_vendor, PushVendor};
    use sqlx::postgres::PgPoolOptions;

    async fn pool() -> Option<PgPool> {
        let url = crate::require_test_database_url()?;
        Some(
            PgPoolOptions::new()
                .max_connections(4)
                .connect(&url)
                .await
                .expect("连接测试库"),
        )
    }

    /// 清掉偏好，并保证用户行存在（`privchat_user_settings.user_id` 有外键）。
    async fn reset(pool: &PgPool, user_id: i64) {
        sqlx::query("DELETE FROM privchat_user_settings WHERE user_id = $1 AND setting_key = $2")
            .bind(user_id)
            .bind(PUSH_PREFERENCE_KEY)
            .execute(pool)
            .await
            .expect("清理偏好");
        sqlx::query(
            r#"
            INSERT INTO privchat_users (user_id, username, display_name, qr_key)
            VALUES ($1, $2, $2, $3)
            ON CONFLICT (user_id) DO NOTHING
            "#,
        )
        .bind(user_id)
        .bind(format!("pushpref{user_id}"))
        .bind(format!("qk{user_id}"))
        .execute(pool)
        .await
        .expect("预置用户行");
    }

    /// 🔴 生产上 platform 全是 unknown，这一档是 iOS 设备唯一能被认出来的途径。
    /// 判错的后果是拿 APNs token 去调 FCM——一条都发不出去，错误还指向"token 无效"。
    #[test]
    fn vendor_falls_back_to_token_shape_when_platform_is_unknown() {
        let apns = "a".repeat(64);
        let fcm = "cXyZ:APA91bH-abcdef_1234";

        assert_eq!(
            resolve_vendor(None, "unknown", Some(&apns)).unwrap(),
            PushVendor::Apns
        );
        assert_eq!(
            resolve_vendor(None, "unknown", Some(fcm)).unwrap(),
            PushVendor::Fcm
        );
    }

    /// 客户端显式说了走哪个通道就听它的——接了厂商通道之后，形态判别不成立。
    #[test]
    fn explicit_vendor_wins_over_token_shape() {
        let apns_shaped = "b".repeat(64);
        assert_eq!(
            resolve_vendor(Some("xiaomi"), "unknown", Some(&apns_shaped)).unwrap(),
            PushVendor::Xiaomi
        );
    }

    /// platform 有值时不必看 token。
    #[test]
    fn platform_still_wins_over_token_shape() {
        let fcm_shaped = "cXyZ:APA91b";
        assert_eq!(
            resolve_vendor(None, "ios", Some(fcm_shaped)).unwrap(),
            PushVendor::Apns
        );
    }

    /// 没有记录 = 用户没设置过，用产品默认值（显示预览、不静音）。
    #[tokio::test]
    async fn missing_record_falls_back_to_product_defaults() {
        let Some(pool) = pool().await else { return };
        let uid = 990_001_i64;
        reset(&pool, uid).await;

        let repo = UserDeviceRepository::new(pool.clone());
        let preference = repo
            .get_push_preference(uid as u64)
            .await
            .expect("读取偏好");
        assert!(preference.show_preview);
        assert!(!preference.global_mute);
    }

    /// 🔴 两台设备同时改**不同**字段，两项改动都要保留。
    ///
    /// 先 SELECT 再整体 UPDATE 的实现会在这里挂：两个请求都读到初始值，
    /// 后写的那个把对方刚改的字段写回了旧值。
    #[tokio::test]
    async fn concurrent_updates_to_different_fields_both_survive() {
        let Some(pool) = pool().await else { return };
        let uid = 990_002_i64;
        reset(&pool, uid).await;

        let repo = std::sync::Arc::new(UserDeviceRepository::new(pool.clone()));
        // 先落一条初始记录，让两个并发请求都走 ON CONFLICT 分支（真正的竞态点）。
        repo.merge_push_preference(uid as u64, Some(true), Some(false))
            .await
            .expect("初始化偏好");

        let a = {
            let repo = repo.clone();
            tokio::spawn(async move {
                repo.merge_push_preference(uid as u64, Some(false), None)
                    .await
            })
        };
        let b = {
            let repo = repo.clone();
            tokio::spawn(async move {
                repo.merge_push_preference(uid as u64, None, Some(true))
                    .await
            })
        };
        a.await.expect("join a").expect("设备 A 更新");
        b.await.expect("join b").expect("设备 B 更新");

        let final_state = repo
            .get_push_preference(uid as u64)
            .await
            .expect("读取偏好");
        assert!(
            !final_state.show_preview,
            "设备 A 关闭预览的改动被覆盖了: {:?}",
            final_state
        );
        assert!(
            final_state.global_mute,
            "设备 B 开启免打扰的改动被覆盖了: {:?}",
            final_state
        );
    }

    /// 只提供一个字段时，另一个字段保持库里的原值——不能被默认值顶掉。
    #[tokio::test]
    async fn partial_update_keeps_the_other_field() {
        let Some(pool) = pool().await else { return };
        let uid = 990_003_i64;
        reset(&pool, uid).await;

        let repo = UserDeviceRepository::new(pool.clone());
        repo.merge_push_preference(uid as u64, Some(false), Some(true))
            .await
            .expect("初始化偏好");

        // 只改 global_mute，show_preview 必须还是 false（而不是回到默认的 true）。
        let merged = repo
            .merge_push_preference(uid as u64, None, Some(false))
            .await
            .expect("部分更新");
        assert!(!merged.show_preview);
        assert!(!merged.global_mute);
    }

    /// 🔴 读不到偏好时必须报错，不能返回"显示预览、不静音"的默认值：
    /// 那会让数据库抖动直接翻译成隐私泄露 + 免打扰失效。
    #[tokio::test]
    async fn load_push_context_fails_loudly_when_query_fails() {
        let Some(url) = crate::require_test_database_url() else {
            return;
        };
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("连接测试库");
        // 关掉连接池再查：模拟数据库不可达。
        pool.close().await;

        let repo = UserDeviceRepository::new(pool);
        let result = repo.load_push_context(990_004, 1).await;
        assert!(
            result.is_err(),
            "查询失败时返回了默认值，这会把正文推给关掉预览的用户"
        );
    }
}
