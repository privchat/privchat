//! A pair is the atomic unit for reciprocal friendships and directional blocks.
//! Execute existing business SQL speculatively, freezing trigger-generated versions.
mod assistant;
use super::*;
use crate::error::Result as ServiceResult;
use sqlx::PgPool;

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
struct State {
    friends: Vec<Friend>,
    blocks: Vec<Block>,
}
impl State {
    async fn load(tx: &mut Transaction<'_, Postgres>, [a, b]: [i64; 2]) -> Result<Self> {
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
    pub(super) fn validate(&self) -> Result<()> {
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
    pub(super) async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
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

pub(crate) struct PairWrite {
    pub(crate) tx: Transaction<'static, Postgres>,
    pair: [i64; 2],
    before: Option<State>,
    previous: Option<assistant::Direct>,
    assistant: Option<assistant::Binding>,
    _order: Option<tokio::sync::RwLockWriteGuard<'static, ()>>,
}
impl PairWrite {
    pub(crate) async fn begin(pool: &PgPool, a: u64, b: u64) -> ServiceResult<Self> {
        let guard = order().await.map_err(failure)?;
        let mut tx = pool.begin().await.map_err(failure)?;
        let pair = [a.min(b) as i64, a.max(b) as i64];
        let before = if guard.is_some() {
            sqlx::query("SAVEPOINT pair_write")
                .execute(&mut *tx)
                .await
                .map_err(failure)?;
            Some(State::load(&mut tx, pair).await.map_err(failure)?)
        } else {
            None
        };
        Ok(Self {
            tx,
            pair,
            before,
            previous: None,
            assistant: None,
            _order: guard,
        })
    }
    pub(crate) async fn friends(&mut self) -> ServiceResult<bool> {
        let [a, b] = self.pair;
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_friendships WHERE (user_id,friend_id) IN (($1,$2),($2,$1)) AND status=1)").bind(a).bind(b).fetch_one(&mut *self.tx).await.map_err(failure)
    }
    pub(crate) async fn commit(mut self) -> ServiceResult<()> {
        let Some(before) = self.before else {
            return self.tx.commit().await.map_err(failure);
        };
        let after = State::load(&mut self.tx, self.pair)
            .await
            .map_err(failure)?;
        if before == after && self.assistant.is_none() {
            return self.tx.rollback().await.map_err(failure);
        }
        let image = Image::Relationship(Box::new(Relationship {
            pair: self.pair,
            before,
            after,
            assistant: self.assistant,
        }));
        sqlx::query("ROLLBACK TO SAVEPOINT pair_write")
            .execute(&mut *self.tx)
            .await
            .map_err(failure)?;
        image.persist(&mut self.tx).await.map_err(failure)?;
        self.tx.rollback().await.map_err(failure)?;
        image.submit_projected().await.map_err(failure)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "requires migrated isolated PostgreSQL"]
    async fn regional_relationship_replay_in_postgres() -> Result<()> {
        let pool = PgPool::connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?).await?;
        let mut tx = pool.begin().await?;
        let pair = [99332001i64, 99332002];
        let [a, b] = pair;
        for user in pair {
            sqlx::query("INSERT INTO privchat_users(user_id,username,qr_key) VALUES($1,$2,$3)")
                .bind(user)
                .bind(format!("friend_{user}"))
                .bind(crate::rpc::qr::generate_qr_key())
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("INSERT INTO privchat_friendships(user_id,friend_id,status) VALUES($1,$2,0)")
            .bind(a)
            .bind(b)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO privchat_blacklist(user_id,blocked_user_id) VALUES($1,$2)")
            .bind(a)
            .bind(b)
            .execute(&mut *tx)
            .await?;
        let before = State::load(&mut tx, pair).await?;
        sqlx::query("SAVEPOINT start_pair")
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE privchat_friendships SET status=1,alias='test' WHERE user_id=$1 AND friend_id=$2").bind(a).bind(b).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO privchat_friendships(user_id,friend_id,status) VALUES($1,$2,1)")
            .bind(b)
            .bind(a)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM privchat_blacklist WHERE user_id=$1 AND blocked_user_id=$2")
            .bind(a)
            .bind(b)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO privchat_blacklist(user_id,blocked_user_id,reason) VALUES($1,$2,'test')",
        )
        .bind(b)
        .bind(a)
        .execute(&mut *tx)
        .await?;
        let after = State::load(&mut tx, pair).await?;
        let image = Image::Relationship(Box::new(Relationship {
            pair,
            before: before.clone(),
            after: after.clone(),
            assistant: None,
        }));
        let image: Image = serde_json::from_slice(&serde_json::to_vec(&image)?)?;
        sqlx::query("ROLLBACK TO start_pair")
            .execute(&mut *tx)
            .await?;
        image.persist(&mut tx).await?;
        sqlx::query("ROLLBACK TO start_pair")
            .execute(&mut *tx)
            .await?;
        assert_eq!(State::load(&mut tx, pair).await?, before);
        image.persist(&mut tx).await?;
        image.persist(&mut tx).await?;
        assert_eq!(State::load(&mut tx, pair).await?, after);
        sqlx::query("UPDATE privchat_friendships SET status=2 WHERE user_id=$1 AND friend_id=$2")
            .bind(a)
            .bind(b)
            .execute(&mut *tx)
            .await?;
        assert!(image.persist(&mut tx).await.is_err());
        tx.rollback().await?;
        Ok(())
    }
}
