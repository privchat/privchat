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

use super::detail::{DetailAccessVerdict, Evidence, Policy, UserDetailSource};
use crate::channel::entities::Reads;
use chrono::{DateTime, Utc};
use privchat_protocol::rpc::account::user::{AccountUserDetailRequest, DetailSourceType};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// 查看凭证(PROFILE_VISIBILITY §2.5.1)。
///
/// `account/user/detail` 来源校验通过后签发;`friend/apply` 凭 grant_id 放行,
/// 不再重跑来源校验。detail 时刻的判定快照(TTL 窗口内状态漂移按快照,唯
/// 黑名单在 apply 时刻重验)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileViewGrant {
    pub grant_id: u64,
    pub viewer_id: u64,
    pub target_id: u64,
    /// 来源快照(落申请记录用,供审计/"通过群聊添加"展示)
    pub source_type: String,
    pub source_id: String,
    /// detail 时刻的加好友判定
    pub can_add_friend: bool,
    /// can_add_friend=false 时的原因:group_policy / personal_privacy /
    /// blacklist / already_friend
    pub deny_reason: Option<String>,
    /// by_username 精确搜索来源为 true(D1 username 回显解锁)
    pub username_unlocked: bool,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl ProfileViewGrant {
    pub const TTL_MINUTES: i64 = 10;

    fn new(
        grant_id: u64,
        viewer_id: u64,
        target_id: u64,
        source_type: String,
        source_id: String,
        can_add_friend: bool,
        deny_reason: Option<String>,
        username_unlocked: bool,
    ) -> Self {
        let now = Utc::now();
        Self {
            grant_id,
            viewer_id,
            target_id,
            source_type,
            source_id,
            can_add_friend,
            deny_reason,
            username_unlocked,
            created_at: now,
            expires_at: now + chrono::Duration::minutes(Self::TTL_MINUTES),
        }
    }

    pub fn is_expired(&self) -> bool {
        Utc::now() > self.expires_at
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Denial {
    Expired,
    Mismatch,
    Group,
    Personal,
    AlreadyFriends,
    Forbidden,
    Blocked,
}

impl ProfileViewGrant {
    pub fn authorize(
        &self,
        id: u64,
        viewer: u64,
        target: u64,
        blocked: bool,
    ) -> Result<(), Denial> {
        if self.is_expired() {
            return Err(Denial::Expired);
        }
        if self.grant_id != id || self.viewer_id != viewer || self.target_id != target {
            return Err(Denial::Mismatch);
        }
        if !self.can_add_friend {
            return Err(match self.deny_reason.as_deref() {
                Some("group_policy") => Denial::Group,
                Some("personal_privacy") => Denial::Personal,
                Some("already_friend") => Denial::AlreadyFriends,
                _ => Denial::Forbidden,
            });
        }
        if blocked {
            return Err(Denial::Blocked);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum Failure<E> {
    Invalid(String),
    Missing,
    Probe,
    Access(E),
    Read(anyhow::Error),
}

impl Reads<'_> {
    /// The caller authenticates the viewer and crosses the regional read barrier.
    pub async fn profile_detail<E: Evidence>(
        &self,
        viewer: u64,
        request: AccountUserDetailRequest,
        evidence: &E,
        next_id: impl FnOnce() -> u64 + Send,
    ) -> Result<(Value, ProfileViewGrant), Failure<E::Error>> {
        let searcher_id = viewer;
        let user_id = request.target_user_id;
        let missing = || Failure::Missing;
        let origin = match (
            request.source.as_str(),
            request.source_id.parse::<u64>().ok(),
        ) {
            ("conversation", Some(id)) => i64::try_from(id).unwrap_or(0),
            ("friend", Some(id)) if id == user_id => -1,
            _ => 0,
        };
        let query = privchat_internal::moderation::AccountDetailQuery {
            viewer: i64::try_from(searcher_id).map_err(|_| missing())?,
            target: i64::try_from(user_id).map_err(|_| missing())?,
            origin,
            mode: 0,
        };
        if user_id == 0 {
            return Err(missing());
        }

        let access_snapshot = self
            .detail_access(query)
            .await
            .map_err(|_| Failure::Probe)?
            .ok_or_else(missing)?;
        let source = parse_source(&request.source, &request.source_id).map_err(Failure::Invalid)?;
        let verdict = if access_snapshot.owner_assistant {
            DetailAccessVerdict {
                is_friend: access_snapshot.friend,
                can_add_friend: false,
                deny_reason: Some("personal_assistant"),
                username_unlocked: false,
            }
        } else {
            Policy(evidence)
                .decide(viewer, user_id, source, access_snapshot.friend)
                .await
                .map_err(Failure::Access)?
        };
        let reveal = viewer == user_id || verdict.is_friend || verdict.username_unlocked;
        let user_profile = self
            .authorized_detail(query, access_snapshot, reveal)
            .await
            .map_err(Failure::Read)?
            .ok_or_else(missing)?;
        let profile_sync_version = user_profile.sync_version;
        let is_friend = access_snapshot.friend;
        let is_follow = user_profile.followed;
        let uid = user_id;
        let is_self = searcher_id == uid;

        // Logic rechecked both directions and privacy with this profile.
        let blocked = access_snapshot.blocked;
        let can_send_message = user_profile.can_send;
        let can_add_friend = !is_self && !blocked && verdict.can_add_friend;
        let deny_reason: Option<&str> = if is_self {
            None
        } else if blocked {
            Some("blacklist")
        } else {
            verdict.deny_reason
        };

        // 字段投影(D1/D2):username 仅 本人/好友/by_username 搜索来源;
        // 其余回空串(滚动兼容:老客户端解析不炸,且天然清洗本地旧缓存)。
        // phone/email 只有本人可见——此前对任意查看者裸奔,一并收口。
        let username_visible = username_visible(
            is_self,
            verdict.is_friend || verdict.username_unlocked,
            user_profile.user_type,
        );
        let projected_username = if username_visible {
            user_profile.username
        } else {
            String::new()
        };

        // 签发查看凭证(§2.5.1):friend/apply 凭 grant_id 放行。
        let grant = ProfileViewGrant::new(
            next_id(),
            searcher_id,
            uid,
            request.source,
            request.source_id,
            can_add_friend,
            deny_reason.map(|r| r.to_string()),
            verdict.username_unlocked,
        );
        let response = json!({
            "user_id": uid,
            "username": projected_username, // 账号(按可见性投影)
            "nickname": user_profile.nickname, // 昵称
            "avatar_url": user_profile.avatar_url, // 头像
            "phone": if is_self { user_profile.phone } else { None }, // 仅本人
            "email": if is_self { user_profile.email } else { None }, // 仅本人
            "user_type": user_profile.user_type, // 用户类型（0 普通 1 系统 2 机器人）
            "is_friend": is_friend, // ✨ 是否好友
            "can_send_message": can_send_message, // ✨ 是否有权限发消息
            "can_add_friend": can_add_friend, // ✨ 服务端算好的能力位(§2.5)
            "deny_reason": deny_reason, // group_policy/personal_privacy/blacklist/already_friend
            "grant_id": grant.grant_id.to_string(), // 查看凭证(§2.5.1,u64 走字符串防 JS 精度)
            "is_follow": is_follow, // ✨ 是否已关注 Bot（仅 user_type=2 有意义）
            "source_type": grant.source_type, // 本次查看的来源类型
            "source_id": grant.source_id, // 本次查看的来源 ID
            // 这份资料在 user 实体序列里的位置,与上面字段同一次读取。
            // 客户端据此把详情放进和实体增量同一条版本轴比较。
            "sync_version": profile_sync_version,
        });

        Ok((response, grant))
    }
}

/// Whether a profile detail shows the account (username): to the user themself, and to a friend or a
/// viewer who found them by that username (PROFILE_VISIBILITY D1/D2). A personal assistant has no
/// account to show (ACCOUNT_IDENTITY_SPEC 6.5): its username is a generated internal handle, so even
/// its owner — who may read its detail and is its friend — gets an empty one.
fn username_visible(is_self: bool, friend_or_unlocked: bool, user_type: i16) -> bool {
    is_self || (friend_or_unlocked && user_type != crate::identity::USER_TYPE_PERSONAL_ASSISTANT)
}

#[cfg(test)]
mod username_visibility_tests {
    use super::*;

    #[test]
    fn a_personal_assistant_never_shows_its_internal_handle_to_its_owner() {
        assert!(!username_visible(
            false,
            true,
            crate::identity::USER_TYPE_PERSONAL_ASSISTANT
        ));
    }

    #[test]
    fn friends_and_self_still_see_an_ordinary_username() {
        assert!(username_visible(false, true, 0));
        assert!(username_visible(true, false, 0));
        assert!(!username_visible(false, false, 0));
    }
}

#[test]
fn grant_checks_cached_id_users_expiration_and_live_block() {
    let grant = ProfileViewGrant::new(93, 1, 2, "group".into(), "4".into(), true, None, false);
    let mut grant: ProfileViewGrant =
        serde_json::from_value(serde_json::to_value(grant).unwrap()).unwrap();
    assert_eq!(grant.authorize(93, 1, 2, false), Ok(()));
    for (id, viewer, target) in [(94, 1, 2), (93, 3, 2), (93, 1, 3)] {
        assert_eq!(
            grant.authorize(id, viewer, target, false),
            Err(Denial::Mismatch)
        );
    }
    assert_eq!(grant.authorize(93, 1, 2, true), Err(Denial::Blocked));
    grant.can_add_friend = false;
    for (reason, expected) in [
        ("group_policy", Denial::Group),
        ("personal_privacy", Denial::Personal),
        ("already_friend", Denial::AlreadyFriends),
        ("other", Denial::Forbidden),
    ] {
        grant.deny_reason = Some(reason.into());
        assert_eq!(grant.authorize(93, 1, 2, false), Err(expected));
    }
    grant.expires_at = Utc::now() - chrono::Duration::seconds(1);
    assert_eq!(grant.authorize(93, 1, 2, false), Err(Denial::Expired));
}

/// 好友申请来源
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FriendRequestSource {
    /// 通过搜索添加
    Search { search_session_id: u64 },

    /// 通过群组添加
    Group { group_id: u64 },

    /// 通过名片分享添加
    CardShare { share_id: u64 },

    /// 通过二维码添加
    Qrcode { qrcode: String },

    /// 通过手机号添加
    Phone { phone: String },

    /// 通过聊天会话添加（1v1 / 群聊页打开对方资料后添加）
    Conversation { channel_id: u64 },
}

fn parse_source(source_str: &str, source_id: &str) -> Result<UserDetailSource, String> {
    let source_type = DetailSourceType::from_str(source_str).ok_or_else(|| {
        format!(
            "Invalid source type: {}. Must be one of: search, group, friend, card_share, qrcode, friend_pending, conversation, self",
            source_str
        )
    })?;

    // 构建来源对象
    Ok(match source_type {
        DetailSourceType::Search => {
            let search_session_id = source_id
                .parse::<u64>()
                .map_err(|_| format!("Invalid search_session_id: {}", source_id))?;
            UserDetailSource::Search { search_session_id }
        }
        DetailSourceType::Group => {
            let group_id = source_id
                .parse::<u64>()
                .map_err(|_| format!("Invalid group_id: {}", source_id))?;
            UserDetailSource::Group { group_id }
        }
        DetailSourceType::Friend => {
            let friend_id = source_id
                .parse::<u64>()
                .map_err(|_| format!("Invalid friend_id: {}", source_id))?;
            UserDetailSource::Friend {
                friend_id: Some(friend_id),
            }
        }
        DetailSourceType::CardShare => {
            let share_id = source_id
                .parse::<u64>()
                .map_err(|_| format!("Invalid share_id: {}", source_id))?;
            UserDetailSource::CardShare { share_id }
        }
        DetailSourceType::Qrcode => UserDetailSource::Qrcode {
            qr_key: source_id.to_string(),
        },
        DetailSourceType::FriendPending => UserDetailSource::Friend { friend_id: None },
        DetailSourceType::Conversation => {
            let channel_id = source_id
                .parse::<u64>()
                .map_err(|_| format!("Invalid channel_id: {}", source_id))?;
            UserDetailSource::Conversation { channel_id }
        }
        // 本人查本人：source_id 不参与判定（真伪由 ctx 里的 searcher_id 与 target 相等决定，
        // 客户端说了不算）。
        DetailSourceType::SelfProfile => UserDetailSource::SelfProfile,
    })
}

impl UserDetailSource {
    pub fn for_application(kind: &str, id: &str) -> Result<Self, String> {
        match kind {
            "search" | "group" | "card_share" | "friend" | "conversation" | "qrcode" => parse_source(kind,id),
            _ => Err(format!("Invalid source type: {}. Must be one of: search, group, qrcode, card_share, friend, conversation",kind)),
        }
    }

    pub fn into_request_source(self) -> Option<FriendRequestSource> {
        use FriendRequestSource as S;
        match self {
            Self::Search { search_session_id }
            | Self::Friend {
                friend_id: Some(search_session_id),
            } => Some(S::Search { search_session_id }),
            Self::Group { group_id } => Some(S::Group { group_id }),
            Self::CardShare { share_id } => Some(S::CardShare { share_id }),
            Self::Conversation { channel_id } => Some(S::Conversation { channel_id }),
            Self::Qrcode { qr_key } => Some(S::Qrcode { qrcode: qr_key }),
            Self::SelfProfile | Self::Friend { friend_id: None } => None,
        }
    }
}

impl ProfileViewGrant {
    pub fn request_source(&self) -> Option<FriendRequestSource> {
        // A cached grant never copies a QR key into the friend application.
        if self.source_type == "qrcode" {
            return None;
        }
        parse_source(&self.source_type, &self.source_id)
            .ok()?
            .into_request_source()
    }
}

#[test]
fn application_source_is_a_strict_subset_of_profile_sources() {
    for source in ["self", "friend_pending"] {
        assert!(parse_source(source, "").is_ok());
        assert!(UserDetailSource::for_application(source, "1").is_err());
    }
    for source in ["search", "group", "friend", "card_share", "conversation"] {
        assert!(UserDetailSource::for_application(source, "bad").is_err());
        let raw = UserDetailSource::for_application(source, "17")
            .unwrap()
            .into_request_source();
        let grant = ProfileViewGrant::new(1, 2, 3, source.into(), "17".into(), true, None, false);
        assert!(raw.is_some());
        assert_eq!(
            serde_json::to_value(raw).unwrap(),
            serde_json::to_value(grant.request_source()).unwrap()
        );
    }
    let grant = ProfileViewGrant::new(1, 2, 3, "qrcode".into(), "token".into(), true, None, false);
    assert!(grant.request_source().is_none());
}
