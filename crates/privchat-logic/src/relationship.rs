//! A pair is the atomic unit for reciprocal friendships and directional blocks.
//! Execute existing business SQL speculatively, freezing trigger-generated versions.
mod assistant;
pub use assistant::ensure_assistant_participants;
pub mod command;
pub mod policy;
pub mod read;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};
pub const SOURCE: &str = "personal_assistant";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
struct Friend {
    user_id: i64,
    friend_id: i64,
    status: Option<i16>,
    source: Option<String>,
    source_id: Option<String>,
    created_at: i64,
    updated_at: i64,
    request_message: Option<String>,
    sync_version: i64,
    alias: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
struct Block {
    user_id: i64,
    blocked_user_id: i64,
    created_at: i64,
    reason: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct State {
    friends: Vec<Friend>,
    blocks: Vec<Block>,
}
impl State {
    pub async fn load(tx: &mut Transaction<'_, Postgres>, [a, b]: [i64; 2]) -> Result<Self> {
        let friends=sqlx::query_as("SELECT * FROM privchat_friendships WHERE (user_id,friend_id) IN (($1,$2),($2,$1)) ORDER BY user_id FOR UPDATE").bind(a).bind(b).fetch_all(&mut **tx).await?;
        let blocks=sqlx::query_as("SELECT * FROM privchat_blacklist WHERE (user_id,blocked_user_id) IN (($1,$2),($2,$1)) ORDER BY user_id FOR UPDATE").bind(a).bind(b).fetch_all(&mut **tx).await?;
        Ok(Self { friends, blocks })
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Relationship {
    pair: [i64; 2],
    before: State,
    after: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assistant: Option<assistant::Binding>,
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
    pub async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        let current = State::load(tx, self.pair).await?;
        ensure!(
            current == self.before || current == self.after,
            "relationship precondition failed"
        );
        if let Some(binding) = &self.assistant {
            binding.persist(tx, self.pair).await?;
        }
        if current == self.after {
            return Ok(());
        }

        for f in &self.after.friends {
            if current.friends.contains(f) {
                continue;
            }
            sqlx::query("INSERT INTO privchat_friendships(user_id,friend_id,status,source,source_id,created_at,updated_at,request_message,sync_version,alias)
 VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
 ON CONFLICT(user_id,friend_id) DO UPDATE SET status=$3,source=$4,source_id=$5,created_at=$6,updated_at=$7,request_message=$8,sync_version=$9,alias=$10")
 .bind(f.user_id).bind(f.friend_id).bind(f.status).bind(&f.source).bind(&f.source_id).bind(f.created_at).bind(f.updated_at).bind(&f.request_message).bind(f.sync_version).bind(&f.alias).execute(&mut **tx).await?;
        }
        for r in &current.blocks {
            if !self.after.blocks.contains(r) {
                sqlx::query(
                    "DELETE FROM privchat_blacklist WHERE user_id=$1 AND blocked_user_id=$2",
                )
                .bind(r.user_id)
                .bind(r.blocked_user_id)
                .execute(&mut **tx)
                .await?;
            }
        }
        for r in &self.after.blocks {
            if !current.blocks.contains(r) {
                sqlx::query("INSERT INTO privchat_blacklist(user_id,blocked_user_id,created_at,reason) VALUES ($1,$2,$3,$4)").bind(r.user_id).bind(r.blocked_user_id).bind(r.created_at).bind(&r.reason).execute(&mut **tx).await?;
            }
        }
        ensure!(
            State::load(tx, self.pair).await? == self.after,
            "relationship projection mismatch"
        );
        Ok(())
    }
}

pub struct Pending {
    pair: [i64; 2],
    before: State,
    previous: Option<assistant::Direct>,
}
impl Pending {
    pub async fn begin(
        tx: &mut Transaction<'_, Postgres>,
        pair: [i64; 2],
        assistant: bool,
    ) -> Result<Self> {
        sqlx::query("SAVEPOINT pair_write")
            .execute(&mut **tx)
            .await?;
        let before = State::load(tx, pair).await?;
        let previous = if assistant {
            assistant::Direct::load(tx, pair).await?
        } else {
            None
        };
        Ok(Self {
            pair,
            before,
            previous,
        })
    }

    pub async fn prepare(
        mut self,
        tx: &mut Transaction<'_, Postgres>,
        binding: Option<(i64, i64)>,
    ) -> Result<Option<Relationship>> {
        let assistant = match binding {
            Some((owner, channel)) => self.binding(tx, owner, channel).await?,
            None => None,
        };
        let after = State::load(tx, self.pair).await?;
        if self.before == after && assistant.is_none() {
            return Ok(None);
        }
        let command = Relationship {
            pair: self.pair,
            before: self.before,
            after,
            assistant,
        };
        sqlx::query("ROLLBACK TO SAVEPOINT pair_write")
            .execute(&mut **tx)
            .await?;
        Ok(Some(command))
    }
}

pub async fn friends(tx: &mut Transaction<'_, Postgres>, [a, b]: [i64; 2]) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_friendships WHERE (user_id,friend_id) IN (($1,$2),($2,$1)) AND status=1)")
       .bind(a).bind(b).fetch_one(&mut **tx).await?)
}

// In standalone mode both sides must serialize even when there is no block
// row to lock yet. Use a separate key namespace from assistant channel locks.
pub async fn lock_pair(tx: &mut Transaction<'_, Postgres>, [a,b]: [i64;2]) -> Result<()> {
    ensure!(a <= b, "unordered relationship key");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('privchat:pair:' ||
        $1::bigint::text || ':' || $2::bigint::text, 0))")
        .bind(a).bind(b).execute(&mut **tx).await?;
    Ok(())
}

pub async fn blocked(tx: &mut Transaction<'_, Postgres>, [a,b]: [i64;2]) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_blacklist
        WHERE (user_id,blocked_user_id) IN (($1,$2),($2,$1)))")
        .bind(a).bind(b).fetch_one(&mut **tx).await?)
}
