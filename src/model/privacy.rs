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

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::infra::next_message_id;

pub use privchat_logic::privacy::{SearchType, UserPrivacySettings};

pub use privchat_logic::privacy::detail::UserDetailSource;

/// 搜索记录
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchRecord {
    /// 搜索会话ID（唯一标识）
    pub search_session_id: u64,

    /// 搜索者
    pub searcher_id: u64,

    /// 被搜索的用户
    pub target_id: u64,

    /// 命中方式（PROFILE_VISIBILITY D1:仅 by_username 精确命中解锁 username
    /// 回显）。老缓存记录缺省 None,按"不解锁"处理。
    #[serde(default)]
    pub hit_by: Option<SearchType>,

    /// 创建时间
    pub created_at: DateTime<Utc>,

    /// 过期时间（默认1小时后）
    pub expires_at: DateTime<Utc>,
}

impl SearchRecord {
    /// 创建新的搜索记录
    pub fn new(searcher_id: u64, target_id: u64, hit_by: Option<SearchType>) -> Self {
        let search_session_id = next_message_id();
        Self {
            search_session_id,
            searcher_id,
            target_id,
            hit_by,
            created_at: Utc::now(),
            expires_at: Utc::now() + chrono::Duration::hours(1), // 1小时后过期
        }
    }

    /// 检查是否过期
    pub fn is_expired(&self) -> bool {
        Utc::now() > self.expires_at
    }
}

/// 名片分享记录
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardShareRecord {
    /// 分享ID（唯一标识）
    pub share_id: u64,

    /// 分享者（必须是目标用户的好友）
    pub sharer_id: u64,

    /// 被分享的用户（名片的主人）
    pub target_user_id: u64,

    /// 接收者（被分享给的人）
    pub receiver_id: u64,

    /// 创建时间
    pub created_at: DateTime<Utc>,

    /// 是否已被使用（添加好友）
    pub used: bool,

    /// 使用时间（如果已使用）
    pub used_at: Option<DateTime<Utc>>,

    /// 使用者的 user_id
    pub used_by: Option<u64>,
}

impl CardShareRecord {
    /// 创建新的名片分享记录
    pub fn new(share_id: u64, sharer_id: u64, target_user_id: u64, receiver_id: u64) -> Self {
        Self {
            share_id,
            sharer_id,
            target_user_id,
            receiver_id,
            created_at: Utc::now(),
            used: false,
            used_at: None,
            used_by: None,
        }
    }

    /// 标记为已使用
    pub fn mark_as_used(&mut self, user_id: u64) {
        self.used = true;
        self.used_at = Some(Utc::now());
        self.used_by = Some(user_id);
    }
}

pub use privchat_logic::privacy::profile::{FriendRequestSource, ProfileViewGrant};
