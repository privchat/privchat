//! Immutable group WAL layouts and deterministic checks. No SQL, clock or
//! directory calls are permitted when replaying a frozen command.
use crate::{moderation::Action, timeline::Event};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const SYSTEM_MESSAGE_TYPE: u32 = 5;
/// 加群请求状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinRequestStatus {
    Pending = 0,  // 待审批
    Approved = 1, // 已同意
    Rejected = 2, // 已拒绝
    Expired = 3,  // 已过期
}

/// 加群方式
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinMethod {
    /// 成员邀请
    MemberInvite { inviter_id: String },
    /// 二维码
    QRCode { qr_code_id: String },
}

/// 加群请求
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinRequest {
    pub request_id: String,
    pub group_id: u64,
    pub user_id: u64,
    pub method: JoinMethod,
    pub status: JoinRequestStatus,
    pub message: Option<String>, // 申请消息
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub handler_id: Option<u64>,       // 处理人ID
    pub reject_reason: Option<String>, // 拒绝原因
}

#[derive(Clone, Serialize, Deserialize)]
pub enum Application {
    Create(Box<JoinRequest>),
    Reject {
        request: String,
        handler: i64,
        reason: Option<String>,
        at: DateTime<Utc>,
    },
    Expire {
        request: String,
        at: DateTime<Utc>,
    },
}

impl Application {
    pub fn validate(&self, ch: i64, user: i64) -> Result<()> {
        match self {
            Self::Create(r) => ensure!(
                r.group_id == ch as u64
                    && r.user_id == user as u64
                    && !r.request_id.is_empty()
                    && r.status == JoinRequestStatus::Pending
                    && r.handler_id.is_none()
                    && r.reject_reason.is_none(),
                "invalid pending request"
            ),
            Self::Reject {
                request, handler, ..
            } => ensure!(!request.is_empty() && *handler > 0, "invalid rejection"),
            Self::Expire { request, .. } => ensure!(!request.is_empty(), "invalid expiration"),
        }
        Ok(())
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub enum Change {
    AdminDissolve,
    Application(Application),
    RotateQr {
        previous: String,
        next: String,
    },
    QrJoin {
        key: String,
    },
    Moderate {
        operator: i64,
        until: Option<i64>,
    },
    ExpireMute {
        expected: i64,
    },
    Policy {
        allow_search: Option<bool>,
        join_policy: Option<i16>,
        allow_member_invite: Option<bool>,
        allow_member_add_friend: Option<bool>,
        all_muted: Option<bool>,
        allow_member_post: Option<bool>,
        forbid_forward: Option<bool>,
        mute_only: bool,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        announcement: Option<String>,
        #[serde(default)]
        max_members: Option<i32>,
    },
    Join {
        role: i16,
        inviter: Option<i64>,
    },
    Approve {
        request: String,
        handler: i64,
        at: DateTime<Utc>,
    },
    Leave,
    Role {
        role: i16,
        operator: Option<i64>,
    },
    Transfer {
        previous: i64,
    },
}

#[derive(Serialize, Deserialize)]
pub struct Membership {
    pub channel: i64,
    pub user: i64,
    pub ts: i64,
    pub version: i64,
    pub pts: i64,
    pub owner: i64,
    pub prior_role: Option<i16>,
    // Freeze the visible group version before proposing. Older entries
    // without a version retain the original sequence-driven projection.
    #[serde(default)]
    pub group_version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired: Option<RetiredVersions>,
    pub change: Change,
}
// Versions observed by clients can exceed those assigned by triggers when
// replaying a different interleaving of groups on an older database.
#[derive(Serialize, Deserialize)]
pub struct RetiredVersions {
    pub group: i64,
    pub member: i64,
    pub entity: i64,
}

impl Membership {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.channel > 0
                && self.user > 0
                && self.ts > 0
                && self.version >= 0
                && self.pts >= 0
                && self.owner > 0
                && self.group_version.is_none_or(|v| v > 0),
            "invalid membership key"
        );
        if let Some(v) = &self.retired {
            ensure!(
                matches!(self.change, Change::AdminDissolve)
                    && v.group >= 0
                    && v.member >= 0
                    && v.entity >= 0,
                "invalid retired group versions"
            );
        }
        match &self.change {
            Change::AdminDissolve => ensure!(
                self.user == self.owner && self.prior_role == Some(0),
                "dissolution owner mismatch"
            ),
            Change::RotateQr { previous, next } => ensure!(
                matches!(self.prior_role, Some(0 | 1))
                    && !previous.is_empty()
                    && !next.is_empty()
                    && previous != next,
                "invalid QR replacement"
            ),
            Change::Application(command) => command.validate(self.channel, self.user)?,
            Change::QrJoin { key } => ensure!(
                !key.is_empty() && self.prior_role.is_none(),
                "invalid QR join"
            ),
            Change::Moderate { operator, until } => ensure!(
                *operator > 0
                    && *operator != self.user
                    && self.user != self.owner
                    && matches!(self.prior_role, Some(1 | 2))
                    && until.is_none_or(|deadline| deadline > self.ts),
                "invalid mute target or deadline"
            ),
            Change::ExpireMute { expected } => ensure!(
                self.prior_role.is_some() && *expected > 0 && *expected <= self.ts,
                "mute has not expired"
            ),
            Change::Policy {
                allow_search,
                join_policy,
                allow_member_invite,
                allow_member_add_friend,
                all_muted,
                allow_member_post,
                forbid_forward,
                mute_only,
                description,
                announcement,
                max_members,
            } => {
                let metadata =
                    description.is_some() || announcement.is_some() || max_members.is_some();
                ensure!(
                    max_members.is_none_or(|n| n > 0)
                        && join_policy.is_none_or(|p| (0..=2).contains(&p))
                        && (!metadata || self.group_version.is_some()),
                    "invalid group settings"
                );
                let other = metadata
                    || allow_search.is_some()
                    || join_policy.is_some()
                    || allow_member_invite.is_some()
                    || allow_member_add_friend.is_some()
                    || allow_member_post.is_some()
                    || forbid_forward.is_some();
                ensure!(other || all_muted.is_some(), "empty group policy");
                if *mute_only {
                    ensure!(
                        !other && matches!(self.prior_role, Some(0 | 1)),
                        "mute requires admin"
                    );
                } else {
                    ensure!(
                        self.user == self.owner && self.prior_role == Some(0),
                        "group policy requires owner"
                    );
                }
            }
            Change::Join { role, inviter } => ensure!(
                self.prior_role.is_none()
                    && matches!(role, 1 | 2)
                    && inviter.is_none_or(|id| id > 0 && (*role == 2 || id == self.owner)),
                "invalid invitation"
            ),
            Change::Approve {
                handler,
                request,
                at,
            } => ensure!(
                *handler > 0 && !request.is_empty() && at.timestamp_millis() == self.ts,
                "invalid approval"
            ),
            Change::Leave => ensure!(
                matches!(self.prior_role, Some(1 | 2)) && self.user != self.owner,
                "invalid departure"
            ),
            Change::Role { role, operator } => ensure!(
                matches!(role, 1 | 2)
                    && matches!(self.prior_role, Some(1 | 2))
                    && self.user != self.owner
                    && operator.is_none_or(|id| id == self.owner),
                "invalid role transition"
            ),
            Change::Transfer { previous } => ensure!(
                *previous == self.owner
                    && self.user != self.owner
                    && matches!(self.prior_role, Some(1 | 2)),
                "invalid ownership transition"
            ),
        }
        Ok(())
    }
}
impl Change {
    pub fn moderation_action(&self) -> Option<Action> {
        match self {
            Self::Join { role, inviter } => Some(Action::Join {
                role: *role,
                inviter: *inviter,
            }),
            Self::Leave => Some(Action::Leave),
            Self::Role { role, operator } => Some(Action::Role {
                role: *role,
                operator: *operator,
            }),
            Self::Transfer { previous } => Some(Action::Transfer {
                previous: *previous,
            }),
            Self::Moderate { operator, until } => Some(Action::Member {
                operator: *operator,
                until: *until,
            }),
            Self::ExpireMute { expected } => Some(Action::Expire(*expected)),
            Self::Policy {
                all_muted: Some(enabled),
                mute_only: true,
                allow_search: None,
                join_policy: None,
                allow_member_invite: None,
                allow_member_add_friend: None,
                allow_member_post: None,
                forbid_forward: None,
                description: None,
                announcement: None,
                max_members: None,
            } => Some(Action::Group(*enabled)),
            _ => None,
        }
    }
    pub fn from_action(action: Action) -> Self {
        match action {
            Action::Join { role, inviter } => Self::Join { role, inviter },
            Action::Leave => Self::Leave,
            Action::Role { role, operator } => Self::Role { role, operator },
            Action::Transfer { previous } => Self::Transfer { previous },
            Action::Member { operator, until } => Self::Moderate { operator, until },
            Action::Expire(expected) => Self::ExpireMute { expected },
            Action::Group(enabled) => Self::Policy {
                all_muted: Some(enabled),
                mute_only: true,
                allow_search: None,
                join_policy: None,
                allow_member_invite: None,
                allow_member_add_friend: None,
                allow_member_post: None,
                forbid_forward: None,
                description: None,
                announcement: None,
                max_members: None,
            },
        }
    }
}

// The change is request-only. Never deserialize a peer-supplied WAL image.
// New enum variants must be appended, or the request version must change.
fn membership_codec() -> impl bincode::Options {
    use bincode::Options;
    bincode::DefaultOptions::new()
        .with_big_endian()
        .with_fixint_encoding()
        .with_limit(65535)
        .reject_trailing_bytes()
}

impl Change {
    pub fn encode_extended(&self) -> Result<Vec<u8>> {
        use bincode::Options;
        ensure!(
            self.moderation_action().is_none(),
            "expected extended change"
        );
        let mut data = vec![1];
        membership_codec().serialize_into(&mut data, self)?;
        Ok(data)
    }
    pub fn decode_extended(data: &[u8]) -> Result<Self> {
        use bincode::Options;
        ensure!(
            data.first() == Some(&1) && data.len() <= 65536,
            "invalid membership format"
        );
        let change: Self = membership_codec().deserialize(&data[1..])?;
        ensure!(
            change.encode_extended()? == data,
            "noncanonical membership change"
        );
        Ok(change)
    }
}

use privchat_protocol::{
    CanonicalTimelineEvent, ContentMessageType, FlatBufferMessage,
    CANONICAL_TIMELINE_EVENT_SCHEMA_V1,
};
#[derive(Serialize, Deserialize)]
pub struct GroupJoinNotice<M = Membership> {
    pub membership: M,
    pub notice: Event,
}

impl<M: std::borrow::Borrow<Membership>> GroupJoinNotice<M> {
    pub fn validate(&self) -> Result<()> {
        let m = self.membership.borrow();
        let e = &self.notice;
        m.validate()?;
        e.validate()?;
        let msg = e.message.as_ref().context("missing join notice")?;
        ensure!(
            matches!(
                m.change,
                Change::Join {
                    role: 2,
                    inviter: None
                }
            ) && m.prior_role.is_none()
                && e.position()
                    == Some((
                        m.channel,
                        m.pts.checked_add(1).context("join PTS overflow")?
                    ))
                && e.commit["channel_type"] == 2
                && e.outbox["channel_type"] == 1
                && e.commit["sender_id"] == 1
                && msg["message_type"] == SYSTEM_MESSAGE_TYPE
                && e.rename.is_none()
                && e.revoke.is_none()
                && e.files.is_empty()
                && e.registry.is_none()
                && e.dedup.is_none()
                && e.recipients.windows(2).all(|pair| pair[0] < pair[1])
                && e.recipients.binary_search(&m.user).is_ok(),
            "invalid group join notice"
        );
        // capture() stores PostgreSQL bytea as hex inside the JSON image.
        // Validate the payload consumed by clients as well as the SQL row.
        let bytes = e.commit["canonical_event"]
            .as_str()
            .and_then(|v| v.strip_prefix("\\x"))
            .context("missing canonical join notice")?;
        let canonical = CanonicalTimelineEvent::decode_fb(&hex::decode(bytes)?)?;
        let CanonicalTimelineEvent::NewMessage(ref event) = canonical else {
            anyhow::bail!("wrong join event kind")
        };
        let (kind, legacy) = canonical.to_legacy_commit(m.channel as u64, 2)?;
        ensure!(
            event.message_type == ContentMessageType::System
                && e.commit["event_schema_version"] == CANONICAL_TIMELINE_EVENT_SCHEMA_V1
                && msg["content"] == event.payload.content
                && e.commit["message_type"] == kind
                && e.commit["content"] == legacy,
            "inconsistent canonical join notice"
        );
        let body: serde_json::Value =
            serde_json::from_str(msg["content"].as_str().context("missing join payload")?)?;
        ensure!(
            body["message_type"] == "system"
                && body["template"] == "system.member_joined"
                && body["refs"].as_array().is_some_and(|refs| refs.len() == 1)
                && body["refs"][0]["type"] == "user"
                && body["refs"][0]["target_id"] == m.user.to_string(),
            "wrong join subject"
        );
        Ok(())
    }
}
/// Group profile notices have exactly one legal nested WAL variant.
#[derive(Serialize, Deserialize)]
pub enum ProfileNotice {
    V1(Box<Event>),
}

#[derive(Serialize, Deserialize)]
pub struct GroupProfile {
    pub channel: i64,
    pub operator: i64,
    pub previous_name: String,
    pub previous_description: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub updated_at: i64,
    pub sync_version: i64,
    pub notice: Option<Box<ProfileNotice>>,
}
impl GroupProfile {
    pub fn position(&self) -> Option<(i64, i64)> {
        match self.notice.as_deref() {
            Some(ProfileNotice::V1(event)) => event.position(),
            _ => None,
        }
    }
    pub fn validate(&self) -> Result<()> {
        let renamed = self.name != self.previous_name;
        ensure!(
            self.channel > 0
                && self.operator > 0
                && self.updated_at > 0
                && self.sync_version > 0
                && (renamed || self.description != self.previous_description),
            "invalid group profile change"
        );
        ensure!(
            renamed == self.notice.is_some(),
            "missing or unexpected group notice"
        );
        if let Some(image) = self.notice.as_deref() {
            let ProfileNotice::V1(event) = image;
            ensure!(
                event.rename.is_none()
                    && event.revoke.is_none()
                    && event.commit["channel_id"].as_i64() == Some(self.channel),
                "invalid group notice"
            );
            event.validate()?;
        }
        Ok(())
    }
}
