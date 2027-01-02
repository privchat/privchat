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

//! Profile visibility. Resolve only evidence needed for the claimed source.
use super::{SearchType, UserPrivacySettings};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::future::Future;

/// 用户资料查看来源
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UserDetailSource {
    /// 搜索来源
    /// source_id: 搜索会话ID
    Search { search_session_id: u64 },

    /// 群组来源
    /// source_id: 群ID
    Group { group_id: u64 },

    /// 好友来源
    /// source_id: 好友的 user_id（可选）
    Friend { friend_id: Option<u64> },

    /// 名片分享来源
    /// source_id: 分享ID
    CardShare { share_id: u64 },

    /// 临时会话来源（聊天界面查看对方资料）
    /// source_id: channel_id
    Conversation { channel_id: u64 },

    /// 扫码来源（扫对方的个人二维码后打开资料 / 加好友）
    /// source_id: qr_key
    ///
    /// 与其它来源一样要验真伪：qr_key 必须存在、未撤销、未过期，且它指向的
    /// 正是本次要看的那个人。曾经这条路完全不校验（「扫码本身就是验证」），
    /// 可扫码发生在客户端，服务端见到的只是一个字符串——任何已认证用户报一个
    /// `source=qrcode` 就能绕开对方的隐私开关。
    Qrcode { qr_key: String },

    /// 本人查本人（我的资料页 / 资料变更后刷新）。无需任何外部来源。
    SelfProfile,
}

/// detail 访问裁决(PROFILE_VISIBILITY §2.5):来源真伪已通过,
/// can_add_friend/username_unlocked 是 detail 时刻的判定快照。
#[derive(Debug, Clone)]
pub struct DetailAccessVerdict {
    pub is_friend: bool,
    pub can_add_friend: bool,
    pub deny_reason: Option<&'static str>,
    pub username_unlocked: bool,
}

impl DetailAccessVerdict {
    fn viewable_and_addable() -> Self {
        Self {
            is_friend: false,
            can_add_friend: true,
            deny_reason: None,
            username_unlocked: false,
        }
    }

    fn view_only(reason: &'static str) -> Self {
        Self {
            is_friend: false,
            can_add_friend: false,
            deny_reason: Some(reason),
            username_unlocked: false,
        }
    }
}

pub struct Search {
    pub searcher_id: u64,
    pub target_id: u64,
    pub hit_by: Option<SearchType>,
    pub expires_at: DateTime<Utc>,
}

pub struct Card {
    pub receiver_id: u64,
    pub target_user_id: u64,
    pub used: bool,
}

pub struct Qr {
    pub revoked: bool,
    pub expire_at: Option<DateTime<Utc>>,
    pub user_card: bool,
    pub target_id: String,
}

pub struct Conversation {
    pub group: bool,
    pub viewer_member: bool,
    pub target_member: bool,
}

/// Authenticated adapters supply facts, never a client-supplied permission flag.
pub trait Evidence: Sync {
    type Error: Send;
    fn forbidden(message: String) -> Self::Error;
    fn missing(message: String) -> Self::Error;
    fn settings(
        &self,
        user: u64,
    ) -> impl Future<Output = Result<UserPrivacySettings, Self::Error>> + Send;
    fn search(&self, id: u64) -> impl Future<Output = Result<Option<Search>, Self::Error>> + Send;
    fn card(&self, id: u64) -> impl Future<Output = Result<Option<Card>, Self::Error>> + Send;
    fn qr(&self, key: &str) -> impl Future<Output = Option<Qr>> + Send;
    fn conversation(
        &self,
        id: u64,
        viewer: u64,
        target: u64,
    ) -> impl Future<Output = Result<Conversation, Self::Error>> + Send;
    fn group(
        &self,
        id: u64,
        viewer: u64,
        target: u64,
    ) -> impl Future<Output = Result<Option<bool>, Self::Error>> + Send;
}

pub struct Policy<'a, E>(pub &'a E);

impl<E: Evidence> Policy<'_, E> {
    pub async fn decide(
        &self,
        searcher_id: u64,
        target_id: u64,
        source: UserDetailSource,
        friend: bool,
    ) -> Result<DetailAccessVerdict, E::Error> {
        // 本人查本人:无需任何来源。此前会走到下面的好友判定,得出「你不是你自己的好友」
        // 而整体拒绝(生产实测 876 次/天),自查必须最先放行。
        if searcher_id == target_id {
            return Ok(DetailAccessVerdict {
                is_friend: false,
                can_add_friend: false,
                deny_reason: Some("self"),
                username_unlocked: true,
            });
        }

        // 好友是最高权限:来源无需再验,username 可见,不能重复添加。
        //
        // 必须用 try_is_friend:`is_friend` 内部 `unwrap_or(false)` 会把数据库错误吞成
        // 「不是好友」,导致 DB 抖动期间好友被降级按来源校验(可能直接被拒)。权限判定
        // 不能建立在「查不到就当没有」上。
        if friend {
            tracing::debug!("✅ 好友关系验证通过: {} -> {}", searcher_id, target_id);
            return Ok(DetailAccessVerdict {
                is_friend: true,
                can_add_friend: false,
                deny_reason: Some("already_friend"),
                username_unlocked: true,
            });
        }

        match source {
            // 客户端声称 self 但 searcher != target：来源不实（上面的 self 短路没命中）。
            UserDetailSource::SelfProfile => Err(E::forbidden(
                "Self source claimed but searcher is not the target".to_string(),
            )),
            UserDetailSource::Search { search_session_id } => {
                self.evaluate_search_source(searcher_id, target_id, search_session_id)
                    .await
            }
            UserDetailSource::Qrcode { ref qr_key } => {
                self.evaluate_qrcode_source(target_id, qr_key).await
            }
            UserDetailSource::Group { group_id } => {
                self.evaluate_group_source(searcher_id, target_id, group_id)
                    .await
            }
            UserDetailSource::Friend { friend_id: _ } => {
                // 声称好友来源但上面已判非好友 → 来源不实。
                Err(E::forbidden(
                    "Friend source claimed but users are not friends".to_string(),
                ))
            }
            UserDetailSource::CardShare { share_id } => {
                self.validate_card_share_source(searcher_id, target_id, share_id)
                    .await?;
                let privacy = self.0.settings(target_id).await?;
                Ok(if privacy.allow_add_by_card {
                    DetailAccessVerdict::viewable_and_addable()
                } else {
                    DetailAccessVerdict::view_only("personal_privacy")
                })
            }
            UserDetailSource::Conversation { channel_id } => {
                // 来源真伪(PROFILE_VISIBILITY §2.5 表):**viewer ∈ channel ∧ target ∈ channel**。
                // 此前这里完全没有成员校验,任何已认证用户传一个任意 channel_id 就能拿到
                // 任意人的公开投影且 can_add_friend=true。
                //
                // 群会话直接**复用 group 来源的同一套判定**(evaluate_group_source):
                // 双向成员校验 + 群策略 + 群主/管理员豁免 + 个人 allow_add_by_group。
                // 两条路径共用一个函数,避免「同一个群、点进资料的入口不同结论不同」的漂移。
                let channel = self
                    .0
                    .conversation(channel_id, searcher_id, target_id)
                    .await?;
                if channel.group {
                    return self
                        .evaluate_group_source(searcher_id, target_id, channel_id)
                        .await;
                }

                // DM:双方即成员,校验后放行(DM 本就互通,不套群策略)。
                if !channel.viewer_member {
                    return Err(E::forbidden(format!(
                        "User {} is not a member of channel {}",
                        searcher_id, channel_id
                    )));
                }
                if !channel.target_member {
                    return Err(E::forbidden(format!(
                        "User {} is not a member of channel {}",
                        target_id, channel_id
                    )));
                }
                Ok(DetailAccessVerdict::viewable_and_addable())
            }
        }
    }

    /// 评估搜索来源:真伪(归属/目标/过期)Err;命中方式映射个人搜索开关;
    /// by_username 命中解锁 username 回显。
    async fn evaluate_search_source(
        &self,
        searcher_id: u64,
        target_id: u64,
        search_session_id: u64,
    ) -> Result<DetailAccessVerdict, E::Error> {
        let record =
            self.0.search(search_session_id).await?.ok_or_else(|| {
                E::missing(format!("Search record not found: {}", search_session_id))
            })?;

        if record.searcher_id != searcher_id {
            return Err(E::forbidden(
                "Search record does not belong to this user".to_string(),
            ));
        }
        if record.target_id != target_id {
            return Err(E::forbidden(
                "Search record target does not match".to_string(),
            ));
        }
        if Utc::now() > record.expires_at {
            return Err(E::forbidden("Search record has expired".to_string()));
        }

        let privacy = self.0.settings(target_id).await?;

        // 按真实命中方式查对应开关;老记录无 hit_by 时退回"任一允许"旧语义。
        let allowed = match record.hit_by {
            Some(t) => privacy.allows_search(t),
            None => {
                privacy.allow_search_by_username
                    || privacy.allow_search_by_phone
                    || privacy.allow_search_by_email
            }
        };
        if !allowed {
            return Err(E::forbidden(
                "User does not allow being searched".to_string(),
            ));
        }

        Ok(DetailAccessVerdict {
            is_friend: false,
            can_add_friend: true,
            deny_reason: None,
            username_unlocked: matches!(record.hit_by, Some(SearchType::Username)),
        })
    }

    /// 评估扫码来源:qr_key 真伪(存在/未撤销/未过期/确实指向 target)Err;
    /// 个人「允许通过二维码找到我」开关只影响 can_add_friend。
    ///
    /// 用 `get` 而不是 `resolve`：扫的动作在打开资料页那一刻就已经发生并计过数了，
    /// 这里是随后的「加好友」二次校验。再 `resolve` 一次会重复累加 used_count，
    /// 一次性二维码更是直接被自己判成已用尽。
    async fn evaluate_qrcode_source(
        &self,
        target_id: u64,
        qr_key: &str,
    ) -> Result<DetailAccessVerdict, E::Error> {
        let record = self
            .0
            .qr(qr_key)
            .await
            .ok_or_else(|| E::forbidden("QR key not found".to_string()))?;

        if record.revoked {
            return Err(E::forbidden("QR key has been revoked".to_string()));
        }
        if let Some(expire_at) = record.expire_at {
            if expire_at <= chrono::Utc::now() {
                return Err(E::forbidden("QR key has expired".to_string()));
            }
        }
        // 必须是「个人名片」码。群码/登录码指向的不是一个可加好友的人，
        // 拿它来当加好友的来源就是伪造来源。
        if !record.user_card {
            return Err(E::forbidden("QR key is not a user card".to_string()));
        }
        // 🔴 码必须指向本次要看的这个人。少了这一步，任何一个有效 qr_key
        // 都能被拿去看任意人的资料。
        if record.target_id != target_id.to_string() {
            return Err(E::forbidden(
                "QR key does not point to this user".to_string(),
            ));
        }

        let privacy = self.0.settings(target_id).await?;
        Ok(if privacy.allows_search(SearchType::Qrcode) {
            DetailAccessVerdict::viewable_and_addable()
        } else {
            DetailAccessVerdict::view_only("personal_privacy")
        })
    }

    /// 评估群来源:双方成员身份是真伪校验(Err);群策略与个人开关只影响
    /// can_add_friend(查看保留公开投影,微信同款)。
    async fn evaluate_group_source(
        &self,
        searcher_id: u64,
        target_id: u64,
        group_id: u64,
    ) -> Result<DetailAccessVerdict, E::Error> {
        let decision = self.0.group(group_id, searcher_id, target_id).await?;
        match decision {
            None => return Err(E::forbidden("active group membership required".into())),
            Some(false) => return Ok(DetailAccessVerdict::view_only("group_policy")),
            Some(true) => {}
        }

        // 个人「添加我的方式」:允许通过群聊添加我(§2.5,20312)。
        let privacy = self.0.settings(target_id).await?;
        if !privacy.allow_add_by_group {
            return Ok(DetailAccessVerdict::view_only("personal_privacy"));
        }

        Ok(DetailAccessVerdict::viewable_and_addable())
    }

    /// 验证名片分享来源
    async fn validate_card_share_source(
        &self,
        searcher_id: u64,
        target_id: u64,
        share_id: u64,
    ) -> Result<(), E::Error> {
        // 1. 获取分享记录
        let record = self
            .0
            .card(share_id)
            .await?
            .ok_or_else(|| E::missing(format!("Card share record not found: {}", share_id)))?;

        // 2. 验证接收者
        if record.receiver_id != searcher_id {
            return Err(E::forbidden(
                "Card share record does not belong to this user".to_string(),
            ));
        }

        // 3. 验证目标用户
        if record.target_user_id != target_id {
            return Err(E::forbidden(
                "Card share record target does not match".to_string(),
            ));
        }

        // 4. 验证是否已被使用
        if record.used {
            return Err(E::forbidden(
                "Card share record has already been used".to_string(),
            ));
        }

        Ok(())
    }
}
