//! A pair is the atomic unit for reciprocal friendships and directional blocks.
//! Execute existing business SQL speculatively, freezing trigger-generated versions.
mod assistant;
pub use assistant::{ensure_assistant_participants, owner_can_read_detail};
#[cfg(feature = "directory-link")]
pub mod access;
#[cfg(feature = "directory-link")]
pub mod check;
#[cfg(feature = "directory-link")]
pub mod lists;
pub mod command;
pub mod policy;
pub mod read;
use anyhow::{ensure, Context, Result};
use privchat_internal::relationship_record::{Block, Direct, Friend};
pub use privchat_internal::relationship_record::{Relationship, State, SOURCE};
use sqlx::{Postgres, Transaction};
fn friend_row(row: sqlx::postgres::PgRow) -> sqlx::Result<Friend> {
    use sqlx::Row as _;
    Ok(Friend {
        user_id: row.try_get("user_id")?,
        friend_id: row.try_get("friend_id")?,
        status: row.try_get("status")?,
        source: row.try_get("source")?,
        source_id: row.try_get("source_id")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        request_message: row.try_get("request_message")?,
        sync_version: row.try_get("sync_version")?,
        alias: row.try_get("alias")?,
    })
}

fn block_row(row: sqlx::postgres::PgRow) -> sqlx::Result<Block> {
    use sqlx::Row as _;
    Ok(Block {
        user_id: row.try_get("user_id")?,
        blocked_user_id: row.try_get("blocked_user_id")?,
        created_at: row.try_get("created_at")?,
        reason: row.try_get("reason")?,
    })
}

pub async fn load_state(tx: &mut Transaction<'_, Postgres>, [a, b]: [i64; 2]) -> Result<State> {
    let friends=sqlx::query("SELECT * FROM privchat_friendships WHERE (user_id,friend_id) IN (($1,$2),($2,$1)) ORDER BY user_id FOR UPDATE").bind(a).bind(b).try_map(friend_row).fetch_all(&mut **tx).await?;
    let blocks=sqlx::query("SELECT * FROM privchat_blacklist WHERE (user_id,blocked_user_id) IN (($1,$2),($2,$1)) ORDER BY user_id FOR UPDATE").bind(a).bind(b).try_map(block_row).fetch_all(&mut **tx).await?;
    Ok(State { friends, blocks })
}

pub async fn persist(command: &Relationship, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    let current = load_state(tx, command.pair).await?;
    ensure!(
        current == command.before || current == command.after,
        "relationship precondition failed"
    );
    if let Some(binding) = &command.assistant {
        assistant::persist(binding, tx, command.pair).await?;
    }
    if current == command.after {
        return Ok(());
    }

    for f in &command.after.friends {
        if current.friends.contains(f) {
            continue;
        }
        sqlx::query("INSERT INTO privchat_friendships(user_id,friend_id,status,source,source_id,created_at,updated_at,request_message,sync_version,alias)
 VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
 ON CONFLICT(user_id,friend_id) DO UPDATE SET status=$3,source=$4,source_id=$5,created_at=$6,updated_at=$7,request_message=$8,sync_version=$9,alias=$10")
 .bind(f.user_id).bind(f.friend_id).bind(f.status).bind(&f.source).bind(&f.source_id).bind(f.created_at).bind(f.updated_at).bind(&f.request_message).bind(f.sync_version).bind(&f.alias).execute(&mut **tx).await?;
    }
    for r in &current.blocks {
        if !command.after.blocks.contains(r) {
            sqlx::query("DELETE FROM privchat_blacklist WHERE user_id=$1 AND blocked_user_id=$2")
                .bind(r.user_id)
                .bind(r.blocked_user_id)
                .execute(&mut **tx)
                .await?;
        }
    }
    for r in &command.after.blocks {
        if !current.blocks.contains(r) {
            sqlx::query("INSERT INTO privchat_blacklist(user_id,blocked_user_id,created_at,reason) VALUES ($1,$2,$3,$4)").bind(r.user_id).bind(r.blocked_user_id).bind(r.created_at).bind(&r.reason).execute(&mut **tx).await?;
        }
    }
    ensure!(
        load_state(tx, command.pair).await? == command.after,
        "relationship projection mismatch"
    );
    Ok(())
}

pub struct Pending {
    pair: [i64; 2],
    before: State,
    previous: Option<Direct>,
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
        let before = load_state(tx, pair).await?;
        let previous = if assistant {
            assistant::load_direct(tx, pair).await?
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
        let after = load_state(tx, self.pair).await?;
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
pub async fn lock_pair(tx: &mut Transaction<'_, Postgres>, [a, b]: [i64; 2]) -> Result<()> {
    ensure!(a <= b, "unordered relationship key");
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('privchat:pair:' ||
        $1::bigint::text || ':' || $2::bigint::text, 0))",
    )
    .bind(a)
    .bind(b)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn blocked(tx: &mut Transaction<'_, Postgres>, [a, b]: [i64; 2]) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM privchat_blacklist
        WHERE (user_id,blocked_user_id) IN (($1,$2),($2,$1)))",
    )
    .bind(a)
    .bind(b)
    .fetch_one(&mut **tx)
    .await?)
}
