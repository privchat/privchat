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

#[cfg(feature = "directory-link")]
mod access;
pub mod detail;
pub mod rpc;
pub mod profile;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// 用户隐私设置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserPrivacySettings {
    pub user_id: u64,

    /// 是否允许通过群组添加好友
    pub allow_add_by_group: bool,

    /// 是否允许通过名片分享添加好友（PROFILE_VISIBILITY §2.5;老数据缺省 true）
    #[serde(default = "default_true")]
    pub allow_add_by_card: bool,

    /// 是否允许通过手机号搜索到自己
    pub allow_search_by_phone: bool,

    /// 是否允许通过用户名搜索到自己
    pub allow_search_by_username: bool,

    /// 是否允许通过邮箱搜索到自己
    pub allow_search_by_email: bool,

    /// 是否允许通过二维码搜索到自己
    pub allow_search_by_qrcode: bool,

    /// 是否允许非好友查看资料
    pub allow_view_by_non_friend: bool,

    /// 是否允许接收非好友消息（类似QQ/Telegram/Zalo，用于客服系统）
    /// 默认 true，允许接收非好友消息
    pub allow_receive_message_from_non_friend: bool,

    /// 更新时间
    pub updated_at: DateTime<Utc>,
}

impl UserPrivacySettings {
    /// 创建默认隐私设置（全部允许）
    pub fn new(user_id: u64) -> Self {
        Self {
            user_id,
            allow_add_by_group: true,
            allow_add_by_card: true,
            allow_search_by_phone: true,
            allow_search_by_username: true,
            allow_search_by_email: true,
            allow_search_by_qrcode: true,
            allow_view_by_non_friend: false, // 默认不允许非好友查看
            allow_receive_message_from_non_friend: true, // 默认允许接收非好友消息（类似QQ/Telegram/Zalo）
            updated_at: Utc::now(),
        }
    }

    /// 检查是否允许被搜索（根据搜索类型）
    pub fn allows_search(&self, search_type: SearchType) -> bool {
        match search_type {
            SearchType::Phone => self.allow_search_by_phone,
            SearchType::Username => self.allow_search_by_username,
            SearchType::Email => self.allow_search_by_email,
            SearchType::Qrcode => self.allow_search_by_qrcode,
        }
    }
}

/// 搜索类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchType {
    Phone,
    Username,
    Email,
    Qrcode,
}

fn default_true() -> bool {
    true
}

// A missing field inherits the default. Explicit null is not a boolean.
fn stored_bool<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(d).map(Some)
}

/// DB 里存着的隐私设置（**部分字段**）。
///
/// 单独一个 DTO 而不是直接反序列化 [`UserPrivacySettings`]：存的是增量，
/// 缺字段属正常，字段类型不对属脏数据——两者必须区分开，
/// 否则「缺字段」和「坏数据」都会走到同一个「回落默认」，把限制策略关掉。
/// 🔴 **不加 `deny_unknown_fields`**：滚动升级期间新版本会写入老版本不认识的
/// 字段，拒绝未知字段等于让老实例把整行判成脏数据、进而拒发消息。
/// 边界是「未知字段忽略，已知字段类型错误拒绝」。
#[derive(Debug, Clone, Default, serde::Deserialize)]
struct StoredPrivacySettings {
    #[serde(default, deserialize_with = "stored_bool")]
    allow_add_by_group: Option<bool>,
    #[serde(default, deserialize_with = "stored_bool")]
    allow_add_by_card: Option<bool>,
    #[serde(default, deserialize_with = "stored_bool")]
    allow_search_by_phone: Option<bool>,
    #[serde(default, deserialize_with = "stored_bool")]
    allow_search_by_username: Option<bool>,
    #[serde(default, deserialize_with = "stored_bool")]
    allow_search_by_email: Option<bool>,
    #[serde(default, deserialize_with = "stored_bool")]
    allow_search_by_qrcode: Option<bool>,
    #[serde(default, deserialize_with = "stored_bool")]
    allow_view_by_non_friend: Option<bool>,
    #[serde(default, deserialize_with = "stored_bool")]
    allow_receive_message_from_non_friend: Option<bool>,
    #[serde(default, rename = "user_id")]
    _user_id: Option<u64>,
    #[serde(default, rename = "created_at")]
    _created_at: Option<serde_json::Value>,
    #[serde(default, rename = "updated_at")]
    _updated_at: Option<serde_json::Value>,
}

impl StoredPrivacySettings {
    fn apply_to(self, settings: &mut UserPrivacySettings) {
        macro_rules! apply {
            ($($field:ident),+ $(,)?) => {
                $(if let Some(value) = self.$field { settings.$field = value; })+
            };
        }
        apply!(
            allow_add_by_group,
            allow_add_by_card,
            allow_search_by_phone,
            allow_search_by_username,
            allow_search_by_email,
            allow_search_by_qrcode,
            allow_view_by_non_friend,
            allow_receive_message_from_non_friend,
        );
    }
}

impl UserPrivacySettings {
    /// Decode the database patch with the authenticated account as the subject.
    pub fn from_stored(
        user_id: u64,
        stored: Option<serde_json::Value>,
    ) -> serde_json::Result<Self> {
        let mut settings = Self::new(user_id);
        if let Some(value) = stored.filter(|value| !value.is_null()) {
            let parsed: StoredPrivacySettings = serde_json::from_value(value)?;
            parsed.apply_to(&mut settings);
        }
        Ok(settings)
    }
}

#[test]
fn stored_patch_preserves_subject_defaults_and_known_field_validation() {
    use serde_json::json;
    for stored in [None, Some(json!(null)), Some(json!({}))] {
        let defaults = UserPrivacySettings::from_stored(7, stored).unwrap();
        assert!(defaults.allow_receive_message_from_non_friend);
        assert!(!defaults.allow_view_by_non_friend);
    }
    let settings = UserPrivacySettings::from_stored(
        7,
        Some(json!({
            "user_id": 8, "future_setting": true, "allow_search_by_phone": false,
            "allow_receive_message_from_non_friend": false
        })),
    )
    .unwrap();
    assert_eq!(settings.user_id, 7);
    assert!(!settings.allow_receive_message_from_non_friend);
    assert!(!settings.allows_search(SearchType::Phone));
    assert!(settings.allows_search(SearchType::Email));
    for invalid in [
        json!({"allow_receive_message_from_non_friend":"true"}),
        json!({"allow_add_by_group": 0}),
        json!("broken"),
        json!({"allow_receive_message_from_non_friend": null}),
    ] {
        assert!(UserPrivacySettings::from_stored(7, Some(invalid)).is_err());
    }
}

/// 隐私设置更新（部分更新）
#[derive(Debug, Clone, Default)]
pub struct PrivacySettingsUpdate {
    pub allow_add_by_group: Option<bool>,
    pub allow_add_by_card: Option<bool>,
    pub allow_search_by_phone: Option<bool>,
    pub allow_search_by_username: Option<bool>,
    pub allow_search_by_email: Option<bool>,
    pub allow_search_by_qrcode: Option<bool>,
    pub allow_view_by_non_friend: Option<bool>,
    pub allow_receive_message_from_non_friend: Option<bool>,
}

impl PrivacySettingsUpdate {
    /// 只把**本次真正要改的字段**变成 JSON patch。
    ///
    /// 没设的字段不出现在 patch 里，因此 `privacy_settings || patch` 不会碰它们——
    /// 这正是「两台设备同时改不同字段不会互相覆盖」的来源。
    fn to_patch_json(&self) -> serde_json::Value {
        let mut patch = serde_json::Map::new();
        macro_rules! put {
            ($($field:ident),+ $(,)?) => {
                $(if let Some(value) = self.$field {
                    patch.insert(stringify!($field).to_string(), serde_json::Value::Bool(value));
                })+
            };
        }
        put!(
            allow_add_by_group,
            allow_add_by_card,
            allow_search_by_phone,
            allow_search_by_username,
            allow_search_by_email,
            allow_search_by_qrcode,
            allow_view_by_non_friend,
            allow_receive_message_from_non_friend,
        );
        serde_json::Value::Object(patch)
    }
}

pub(crate) const PLATFORM_KEY_USERNAME_SEARCHABLE: &str = "privacy.username_searchable";

pub async fn username_searchable(pool: &sqlx::PgPool) -> Result<Option<bool>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT CASE WHEN jsonb_typeof(value)='boolean' THEN value::boolean END FROM privchat_platform_settings WHERE key = $1",
    )
    .bind(PLATFORM_KEY_USERNAME_SEARCHABLE)
    .fetch_optional(pool)
    .await
}
pub async fn set_username_searchable(pool: &sqlx::PgPool, enabled: bool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    persist_search(&mut tx, enabled, Utc::now().timestamp_millis()).await?;
    tx.commit().await
}

pub(crate) async fn persist_search(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    enabled: bool,
    at: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
            "INSERT INTO privchat_platform_settings (key, value, updated_at)
             VALUES ($1, to_jsonb($2::boolean), $3)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
        )
        .bind(PLATFORM_KEY_USERNAME_SEARCHABLE)
        .bind(enabled)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
pub async fn load(
    pool: &sqlx::PgPool,
    user_id: u64,
) -> anyhow::Result<Option<UserPrivacySettings>> {
    let stored =
        sqlx::query_scalar("SELECT privacy_settings FROM privchat_users WHERE user_id = $1")
            .bind(i64::try_from(user_id)?)
            .fetch_optional(pool)
            .await?;
    stored
        .map(|value| UserPrivacySettings::from_stored(user_id, Some(value)))
        .transpose()
        .map_err(Into::into)
}

pub async fn patch(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: u64,
    updates: PrivacySettingsUpdate,
) -> anyhow::Result<Option<UserPrivacySettings>> {
    let stored = sqlx::query_scalar(
        "UPDATE privchat_users
         SET privacy_settings = COALESCE(privacy_settings, '{}'::jsonb) || $2::jsonb,
             updated_at = now_millis()
         WHERE user_id = $1 RETURNING privacy_settings",
    )
    .bind(i64::try_from(user_id)?)
    .bind(updates.to_patch_json())
    .fetch_optional(&mut **tx)
    .await?;
    stored
        .map(|value| UserPrivacySettings::from_stored(user_id, Some(value)))
        .transpose()
        .map_err(Into::into)
}

#[cfg(feature = "directory-link")]
impl UserPrivacySettings {
    pub(crate) fn flags(&self) -> u8 {
        u8::from(self.allow_add_by_group)
            | (u8::from(self.allow_add_by_card) << 1)
            | (u8::from(self.allow_search_by_phone) << 2)
            | (u8::from(self.allow_search_by_username) << 3)
            | (u8::from(self.allow_search_by_email) << 4)
            | (u8::from(self.allow_search_by_qrcode) << 5)
            | (u8::from(self.allow_view_by_non_friend) << 6)
            | (u8::from(self.allow_receive_message_from_non_friend) << 7)
    }

    fn from_flags(user_id: u64, flags: u8) -> Self {
        Self {
            user_id,
            allow_add_by_group: flags & 1 != 0,
            allow_add_by_card: flags & 2 != 0,
            allow_search_by_phone: flags & 4 != 0,
            allow_search_by_username: flags & 8 != 0,
            allow_search_by_email: flags & 16 != 0,
            allow_search_by_qrcode: flags & 32 != 0,
            allow_view_by_non_friend: flags & 64 != 0,
            allow_receive_message_from_non_friend: flags & 128 != 0,
            updated_at: Utc::now(),
        }
    }
}

#[cfg(feature = "directory-link")]
pub async fn remote(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    user_id: u64,
) -> anyhow::Result<UserPrivacySettings> {
    let flags = link.privacy(i64::try_from(user_id)?).await?;
    Ok(UserPrivacySettings::from_flags(user_id, flags))
}

#[cfg(feature = "directory-link")]
#[test]
fn privacy_flags_round_trip_all_combinations() {
    for flags in 0..=u8::MAX {
        let value = UserPrivacySettings::from_flags(7, flags);
        assert_eq!(value.user_id, 7);
        assert_eq!(value.flags(), flags);
    }
    assert_eq!(UserPrivacySettings::new(7).flags(), 0xbf);
}

#[cfg(feature = "directory-link")]
pub mod plan;
