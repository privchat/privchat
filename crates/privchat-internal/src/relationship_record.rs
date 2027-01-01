//! Reciprocal friendship, directional block and assistant binding snapshots.
//! The canonical pair is the partition key, even for one-way changes.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

pub const SOURCE: &str = "personal_assistant";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Friend {
    pub user_id: i64,
    pub friend_id: i64,
    pub status: Option<i16>,
    pub source: Option<String>,
    pub source_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub request_message: Option<String>,
    pub sync_version: i64,
    pub alias: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Block {
    pub user_id: i64,
    pub blocked_user_id: i64,
    pub created_at: i64,
    pub reason: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub friends: Vec<Friend>,
    pub blocks: Vec<Block>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Relationship {
    pub pair: [i64; 2],
    pub before: State,
    pub after: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant: Option<Binding>,
}
impl Relationship {
    pub fn key(&self) -> u64 {
        (self.pair[0] as u64).wrapping_mul(0x9e3779b97f4a7c15) ^ self.pair[1] as u64
    }
    pub fn validate(&self) -> Result<()> {
        let [a, b] = self.pair;
        ensure!(
            a > 0 && a < b && (self.before != self.after || self.assistant.is_some()),
            "invalid relationship transition"
        );
        if let Some(binding) = &self.assistant {
            binding.validate(self.pair, &self.after)?;
        }
        let valid = |x, y| [x, y] == [a, b] || [x, y] == [b, a];
        for s in [&self.before, &self.after] {
            ensure!(
                s.friends.windows(2).all(|w| w[0].user_id < w[1].user_id)
                    && s.blocks.windows(2).all(|w| w[0].user_id < w[1].user_id),
                "duplicate relationship"
            );
            ensure!(
                s.friends
                    .iter()
                    .all(|f| valid(f.user_id, f.friend_id) && f.sync_version > 0)
                    && s.blocks.iter().all(|r| valid(r.user_id, r.blocked_user_id)),
                "relationship outside pair"
            );
        }
        for old in &self.before.friends {
            let f = self
                .after
                .friends
                .iter()
                .find(|f| f.user_id == old.user_id)
                .context("missing friendship tombstone")?;
            ensure!(
                f == old || f.sync_version > old.sync_version,
                "stale friend version"
            );
        }
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Direct {
    pub channel_id: i64,
    pub created_at: i64,
    pub create_source: Option<String>,
    pub create_source_id: Option<String>,
    pub sync_version: i64,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Binding {
    pub owner: i64,
    pub previous: Option<Direct>,
    pub direct: Direct,
    // Only rows missing at preflight. Values follow canonical pair order.
    pub inserted: [Option<i64>; 2],
    pub timestamp: i64,
}
impl Binding {
    pub(super) fn validate(&self, pair: [i64; 2], state: &State) -> Result<()> {
        let d = &self.direct;
        ensure!(
            pair.contains(&self.owner)
                && d.channel_id > 0
                && d.sync_version > 0
                && d.create_source.as_deref() == Some(SOURCE)
                && d.create_source_id.as_ref() == Some(&self.owner.to_string())
                && self.timestamp > 0
                && self.inserted.iter().flatten().all(|v| *v > 0),
            "invalid assistant binding"
        );
        ensure!(
            state.blocks.is_empty()
                && state.friends.len() == 2
                && state.friends.iter().all(|f| f.status == Some(1)
                    && f.source == d.create_source
                    && f.source_id == d.create_source_id),
            "invalid assistant friendship"
        );
        if let Some(old) = &self.previous {
            ensure!(
                old == d
                    || (old.channel_id == d.channel_id
                        && old.created_at == d.created_at
                        && old.sync_version < d.sync_version),
                "invalid assistant upgrade"
            );
        } else {
            ensure!(
                self.inserted.iter().all(Option::is_some),
                "missing assistant user channels"
            );
        }
        Ok(())
    }
}
