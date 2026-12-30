//! Hold the regional ordering guard through pair projection.
use super::*;
use crate::error::Result as ServiceResult;
pub use privchat_logic::relationship::Relationship;
use privchat_logic::relationship::{self as storage, Pending};
use sqlx::PgPool;

pub(crate) struct PairWrite {
    pub(crate) tx: Transaction<'static, Postgres>,
    pair: [i64; 2],
    pending: Option<Pending>,
    _order: Option<OrderGuard>,
}
impl PairWrite {
    pub(crate) async fn begin(pool: &PgPool, a: u64, b: u64) -> ServiceResult<Self> {
        Self::open(pool, a, b, false).await
    }
    pub(crate) async fn begin_assistant(
        pool: &PgPool,
        owner: u64,
        assistant: u64,
    ) -> ServiceResult<Self> {
        Self::open(pool, owner, assistant, true).await
    }
    async fn open(pool: &PgPool, a: u64, b: u64, assistant: bool) -> ServiceResult<Self> {
        let guard = order().await.map_err(failure)?;
        let mut tx = pool.begin().await.map_err(failure)?;
        let pair = [a.min(b) as i64, a.max(b) as i64];
        let pending = if guard.is_some() {
            Some(
                Pending::begin(&mut tx, pair, assistant)
                    .await
                    .map_err(failure)?,
            )
        } else {
            tokio::time::timeout(std::time::Duration::from_secs(3), storage::lock_pair(&mut tx, pair))
                .await.map_err(failure)?.map_err(failure)?;
            None
        };
        Ok(Self {
            tx,
            pair,
            pending,
            _order: guard,
        })
    }
    pub(crate) async fn blocked(&mut self) -> ServiceResult<bool> {
        storage::blocked(&mut self.tx, self.pair).await.map_err(failure)
    }
    pub(crate) async fn friends(&mut self) -> ServiceResult<bool> {
        storage::friends(&mut self.tx, self.pair)
            .await
            .map_err(failure)
    }
    pub(crate) async fn commit(self) -> ServiceResult<()> {
        self.finish(None).await
    }
    pub(crate) async fn commit_assistant(self, owner: u64, channel: i64) -> ServiceResult<()> {
        self.finish(Some((owner as i64, channel))).await
    }
    async fn finish(mut self, binding: Option<(i64, i64)>) -> ServiceResult<()> {
        let Some(pending) = self.pending else {
            return self.tx.commit().await.map_err(failure);
        };
        let Some(change) = pending
            .prepare(&mut self.tx, binding)
            .await
            .map_err(failure)?
        else {
            return self.tx.rollback().await.map_err(failure);
        };
        let image = Image::Relationship(Box::new(change));
        image.persist(&mut self.tx).await.map_err(failure)?;
        self.tx.rollback().await.map_err(failure)?;
        image.submit_projected().await.map_err(failure)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use privchat_logic::relationship::State;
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
        let pending = Pending::begin(&mut tx, pair, false).await?;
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
        let change = pending.prepare(&mut tx, None).await?.unwrap();
        let image = Image::Relationship(Box::new(change));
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
