//! Frozen channel commands shared by Msg admission, WAL replay and Logic.
//! No allocation of identities or versions is allowed during validation.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
pub struct CreateGroup {
    pub channel: i64,
    pub owner: i64,
    pub name: String,
    pub description: Option<String>,
    pub capacity: i32,
    pub qr: String,
    pub created: i64,
    pub group_version: i64,
    pub channel_version: i64,
    pub members: Vec<i64>,
    pub member_versions: Vec<i64>,
    pub user_versions: Vec<i64>,
}

impl CreateGroup {
    pub fn validate(&self) -> Result<()> {
        let n = self.members.len();
        ensure!(
            self.channel > 0
                && self.owner > 0
                && self.created > 0
                && !self.name.trim().is_empty()
                && self.name.chars().count() <= 128
                && !self.qr.is_empty()
                && self.qr.len() <= 16
                && self.capacity > 0
                && n <= self.capacity as usize
                && self.members.binary_search(&self.owner).is_ok()
                && self.members.first().is_some_and(|v| *v > 0)
                && self.members.windows(2).all(|w| w[0] < w[1]),
            "invalid initial group"
        );
        ensure!(
            self.group_version > 0
                && self.channel_version > 0
                && self.member_versions.len() == n
                && self.user_versions.len() == n
                && self
                    .member_versions
                    .iter()
                    .chain(&self.user_versions)
                    .all(|v| *v > 0)
                && self.member_versions.windows(2).all(|w| w[0] < w[1])
                && self.user_versions.windows(2).all(|w| w[0] < w[1])
                && self.user_versions[0] > self.channel_version,
            "invalid initial sync versions"
        );
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CreateDirect {
    pub channel: i64,
    pub left: i64,
    pub right: i64,
    pub source: Option<String>,
    pub source_id: Option<String>,
    pub created: i64,
    pub versions: [i64; 3],
}

impl CreateDirect {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.channel > 0
                && self.left > 0
                && self.left < self.right
                && self.created > 0
                && self.versions[0] > 0
                && self.versions.windows(2).all(|w| w[0] < w[1])
                && self.source.as_ref().is_none_or(|s| s.chars().count() <= 64)
                && self
                    .source_id
                    .as_ref()
                    .is_none_or(|s| s.chars().count() <= 256),
            "invalid direct channel"
        );
        Ok(())
    }
}

/// Repair missing user views without changing channel history or settings.
#[derive(Clone, Serialize, Deserialize)]
pub struct RepairDirect {
    pub channel: i64,
    pub left: i64,
    pub right: i64,
    pub updated: i64,
    // Zero preserves an existing side, positive values are frozen at planning.
    pub versions: [i64; 2],
}

impl RepairDirect {
    pub fn validate(&self) -> Result<()> {
        let [a, b] = self.versions;
        ensure!(
            self.channel > 0
                && self.left > 0
                && self.left < self.right
                && self.updated > 0
                && a >= 0
                && b >= 0
                && a != b,
            "invalid direct repair"
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub struct Preference {
    pub channel: i64,
    pub user: i64,
    pub op: u8,
    pub at: i64,
    pub version: i64,
}

impl Preference {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.channel > 0
                && self.user > 0
                && (1..=6).contains(&self.op)
                && self.at > 0
                && self.version > 0,
            "invalid channel preference"
        );
        Ok(())
    }
}

/// A Bot subscription and its Direct channel share one projection boundary.
#[derive(Clone, Serialize, Deserialize)]
pub struct BotFollow {
    pub user: i64,
    pub bot: i64,
    pub channel: i64,
    pub id: i64,
    pub at: i64,
    pub follow: bool,
    /// Status and channel of the existing subscription, if any.
    pub previous: Option<(i16, i64)>,
    pub direct: BotDirect,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum BotDirect {
    Existing,
    New(CreateDirect),
    Repair(RepairDirect),
}

impl BotFollow {
    pub fn changed(&self) -> bool {
        self.previous.map(|p| p.0) != Some(i16::from(self.follow))
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.user > 0 && self.bot > 0 && self.user != self.bot
            && self.channel > 0 && self.id > 0 && self.at > 0, "invalid bot subscription");
        if let Some((status, channel)) = self.previous {
            ensure!(matches!(status, 0 | 1) && channel > 0, "invalid bot predecessor");
        }
        if !self.follow {
            ensure!(self.previous == Some((1,self.channel)) && matches!(self.direct,BotDirect::Existing),
                "invalid unfollow");
        }
        let pair = (self.user.min(self.bot), self.user.max(self.bot), self.channel);
        match &self.direct {
            BotDirect::New(d) => {
                d.validate()?;
                ensure!((d.left,d.right,d.channel)==pair && d.source.as_deref()==Some("bot_follow")
                    && d.source_id.is_none(), "invalid bot direct");
            }
            BotDirect::Repair(d) => {
                d.validate()?;
                ensure!((d.left,d.right,d.channel)==pair, "invalid bot repair");
            }
            BotDirect::Existing => ensure!(self.changed() || self.previous != Some((1,self.channel)),
                "redundant bot record"),
        }
        Ok(())
    }
}
