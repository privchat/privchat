//! Ordered preflight reads. Never replicate a roster or consult it during replay.
use anyhow::{ensure, Result};

/// Account detail over the authenticated planner. Origin is the conversation
/// ID, -1 for a friend source naming the target, or zero for other sources.
/// Mode 0 probes reachability, 1 reads masked fields, 2 permits a username.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AccountDetailQuery {
    pub viewer: i64,
    pub target: i64,
    pub origin: i64,
    pub mode: u8,
}

impl AccountDetailQuery {
    pub fn check(self) -> Result<()> {
        ensure!(self.viewer > 0 && self.target > 0 && self.origin >= -1 && self.mode <= 2,
            "invalid account detail");
        Ok(())
    }
}

/// Entity sync over the read planner. Scope is the last channel ID, zero
/// for group and friend lists, a required group ID for its member page,
/// or an optional peer ID for related profiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EntityQuery {
    pub user: i64,
    pub since: i64,
    pub scope: i64,
    pub kind: u8,
    pub limit: u8,
}

impl EntityQuery {
    pub fn check(self) -> Result<()> {
        ensure!(
            self.user > 0 && self.since >= 0 && (1..=200).contains(&self.limit)
                && match self.kind {
                    1 | 4 => self.scope >= 0,
                    2 | 5 => self.scope == 0,
                    3 => self.scope > 0,
                    _ => false,
                },
            "invalid entity query"
        );
        Ok(())
    }
}

/// A zero limit requests counts only. Retention comes from the server config.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DetailQuery {
    pub user: i64,
    pub channel: i64,
    pub message: i64,
    pub days: i64,
    pub after: i64,
    pub limit: u8,
}
impl DetailQuery {
    pub fn check(self) -> Result<()> {
        ensure!(
            self.user > 0
                && self.channel > 0
                && self.message > 0
                && self.days >= 0
                && self.after >= 0
                && self.limit <= 100
                && (self.limit != 0 || self.after == 0),
            "invalid receipt query"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReadWork {
    pub reader: i64,
    pub channel: i64,
    pub task: ReadTask,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ReadTask {
    Preview { requested: i64, accepted: i64 },
    Notify { previous: i64, pts: i64, after: i64 },
    Badge,
}
impl ReadWork {
    pub fn check(self) -> Result<()> {
        ensure!(
            self.reader > 0 && (self.channel > 0 || (self.channel == 0 && self.task == ReadTask::Badge)),
            "invalid cursor subject"
        );
        match self.task {
            ReadTask::Badge => {}
            ReadTask::Preview {
                requested,
                accepted,
            } => ensure!(
                accepted >= 0 && requested >= accepted,
                "invalid read positions"
            ),
            ReadTask::Notify {
                previous,
                pts,
                after,
            } => ensure!(
                previous >= 0 && pts > previous && after >= 0,
                "invalid notification range"
            ),
        }
        Ok(())
    }
}

pub enum Target {
    Member { user: i64, until: i64 },
    Group,
}

pub enum Audience {
    Member { user: i64, until: i64 },
    Group(Vec<(i64, i64)>),
    LargeGroup,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    MemberMuted,
    GroupMuted,
}

#[async_trait::async_trait]
pub trait Moderation: Send + Sync {
    async fn load(&self, channel: i64, target: Target) -> Result<Audience>;
    /// Only ordinary active members are subject to group mute.
    async fn ordinary_until(&self, channel: i64, sender: i64) -> Result<Option<i64>>;
    /// A projected message must use its existing receipt even after a mute.
    async fn claimed(
        &self,
        sender: i64,
        device: &str,
        local: u64,
        legacy: Option<&str>,
    ) -> Result<bool>;
}

impl Audience {
    pub async fn refusal(
        &self,
        reads: &dyn Moderation,
        channel: i64,
        sender: i64,
        now: i64,
    ) -> Result<Option<Refusal>> {
        let until = match self {
            Self::Member { user, until } => {
                return Ok((*user == sender && *until > now).then_some(Refusal::MemberMuted));
            }
            Self::Group(members) => members
                .binary_search_by_key(&sender, |row| row.0)
                .ok()
                .map(|index| members[index].1),
            Self::LargeGroup => reads.ordinary_until(channel, sender).await?,
        };
        Ok(until.map(|end| {
            if end > now {
                Refusal::MemberMuted
            } else {
                Refusal::GroupMuted
            }
        }))
    }
}

/// Only operations whose entire intent fits in a fixed-size preflight frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Member { operator: i64, until: Option<i64> },
    Expire(i64),
    Group(bool),
    Join { role: i16, inviter: Option<i64> },
    Leave,
    Role { role: i16, operator: Option<i64> },
    Transfer { previous: i64 },
}

impl Action {
    pub fn allocates_group_version(self) -> bool {
        matches!(
            self,
            Self::Group(_) | Self::Join { .. } | Self::Leave | Self::Transfer { .. }
        )
    }
    pub fn allows_noop(self) -> bool {
        matches!(self, Self::Expire(_) | Self::Join { .. } | Self::Leave)
    }
    pub fn accepts_prior_role(self, role: Option<i16>) -> bool {
        match self {
            Self::Join { .. } => role.is_none(),
            Self::Group(_) => matches!(role, Some(0 | 1)),
            Self::Expire(_) => matches!(role, Some(0..=2)),
            _ => matches!(role, Some(1 | 2)),
        }
    }
}

/// Logic supplies predecessor fields. Msg retains the original operation.
#[derive(Debug, PartialEq, Eq)]
pub struct Predecessor {
    pub ts: i64,
    pub version: i64,
    pub pts: i64,
    pub owner: i64,
    pub role: Option<i16>,
    pub group_version: Option<i64>,
}

use bytes::{Buf, BufMut};
pub fn encode_predecessor(plan: Option<Predecessor>) -> Vec<u8> {
    let Some(p) = plan else { return vec![2] };
    let mut data = Vec::with_capacity(43);
    data.put_u8(1);
    for value in [
        p.ts,
        p.version,
        p.pts,
        p.owner,
        p.group_version.unwrap_or(0),
    ] {
        data.put_i64(value);
    }
    data.put_i16(p.role.unwrap_or(-1));
    data
}
pub fn decode_predecessor(reply: &[u8]) -> Result<Predecessor> {
    ensure!(
        reply.len() == 43 && reply[0] == 1,
        "moderation plan unavailable"
    );
    let mut r = &reply[1..];
    let (ts, version, pts, owner, group) = (
        r.get_i64(),
        r.get_i64(),
        r.get_i64(),
        r.get_i64(),
        r.get_i64(),
    );
    let role = r.get_i16();
    let role = (role != -1).then_some(role);
    ensure!(
        ts > 0
            && version >= 0
            && pts >= 0
            && owner > 0
            && role.is_none_or(|v| (0..=2).contains(&v))
            && group >= 0,
        "invalid predecessor"
    );
    Ok(Predecessor {
        ts,
        version,
        pts,
        owner,
        role,
        group_version: (group > 0).then_some(group),
    })
}

/// Identity of an attempted device send. Only used after a quorum barrier.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SendProof {
    pub sender: i64,
    pub device: uuid::Uuid,
    pub version: i64,
    pub local: u64,
    pub channel: i64,
    pub message: i64,
    pub pts: i64,
    pub event: i64,
    pub timestamp: i64,
}

impl SendProof {
    pub fn check(self) -> Result<()> {
        ensure!(
            self.sender > 0 && self.version > 0 && self.local != 0 && self.channel > 0
                && self.message > 0 && self.pts > 0 && self.event > 0 && !self.device.is_nil(),
            "invalid attempted send"
        );
        Ok(())
    }

    pub fn frame(self) -> [u8; 80] {
        let mut data = [0; 80];
        let fields = [self.sender, self.version, self.local as i64, self.channel,
            self.message, self.pts, self.event, self.timestamp];
        for (chunk, n) in data[..64].chunks_exact_mut(8).zip(fields) {
            chunk.copy_from_slice(&n.to_be_bytes());
        }
        data[64..].copy_from_slice(self.device.as_bytes());
        data
    }
}
