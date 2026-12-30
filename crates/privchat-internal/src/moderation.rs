//! Ordered preflight reads. Never replicate a roster or consult it during replay.
use anyhow::Result;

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
