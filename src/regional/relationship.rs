//! Hold the regional ordering guard through pair projection.
use super::*;
use crate::error::Result as ServiceResult;
pub use privchat_logic::relationship::Relationship;
use privchat_logic::relationship::{self as storage, Pending};
use sqlx::PgPool;

use privchat_internal::directory_agent::View;
use storage::command::{self, Action, Command, Outcome};

#[derive(Default, Clone)]
pub(crate) struct Writer(pub(crate) std::sync::Arc<std::sync::OnceLock<(View, bool)>>);

impl Writer {
    pub(crate) async fn read(
        &self,
        pool: &PgPool,
        user: u64,
        query: storage::read::Read,
    ) -> ServiceResult<storage::read::Rows> {
        let user = i64::try_from(user).map_err(failure)?;
        let Some((view, regional)) = self.0.get() else {
            return storage::read::load(pool, user, query)
                .await
                .map_err(failure);
        };
        let link = privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        };
        let grant = view.projection_grant().map_err(failure)?;
        let rows = storage::read::remote(&link, user, query, *regional)
            .await
            .map_err(failure)?;
        if !view.locally_ready() || view.projection_grant().ok() != Some(grant) {
            return Err(failure("relationship list lease changed"));
        }
        Ok(rows)
    }

    // The caller retains the existing regional read/submit barrier. Reentering
    // the ordering lock here would deadlock a submit against a queued writer.
    pub(crate) async fn policy(
        &self,
        pool: &PgPool,
        a: u64,
        b: u64,
    ) -> ServiceResult<storage::policy::Policy> {
        self.channel_policy(pool, a, b, None).await
    }

    pub(crate) async fn channel_policy(
        &self, pool: &PgPool, a: u64, b: u64, channel: Option<u64>,
    ) -> ServiceResult<storage::policy::Policy> {
        let channel = channel.map(i64::try_from).transpose().map_err(failure)?;
        let a = i64::try_from(a).map_err(failure)?;
        let b = i64::try_from(b).map_err(failure)?;
        let Some((view, regional)) = self.0.get() else {
            return storage::policy::load(pool, a, b, channel).await.map_err(failure);
        };
        let link = privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        };
        let grant = view.projection_grant().map_err(failure)?;
        let data = link.pair_policy(a, b, *regional, channel).await.map_err(failure)?;
        if !view.locally_ready() || view.projection_grant().ok() != Some(grant) {
            return Err(failure("relationship read lease changed"));
        }
        storage::policy::Policy::decode(&data, a, b, channel).map_err(failure)
    }

    pub(crate) async fn change(
        &self,
        pool: &PgPool,
        actor: u64,
        peer: u64,
        action: Action,
    ) -> ServiceResult<Outcome> {
        let q = Command::new(actor, peer, action).map_err(failure)?;
        let guard = order().await.map_err(failure)?;
        let plan = guard.is_some();
        let (result, image) = if let Some((view, expected)) = self.0.get() {
            if *expected != plan {
                return Err(failure("relationship authority mode changed"));
            }
            let link = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            let grant = view.projection_grant().map_err(failure)?;
            let reply = command::remote(&link, &q, plan).await.map_err(failure)?;
            if !view.locally_ready() || view.projection_grant().ok() != Some(grant) {
                return Err(failure("relationship lease changed"));
            }
            reply
        } else {
            command::execute(pool, &q, plan).await.map_err(failure)?
        };
        if let Some(change) = image {
            Image::Relationship(Box::new(change))
                .submit_projected()
                .await
                .map_err(failure)?;
        }
        drop(guard);
        match result {
            Outcome::Permanent => Err(crate::error::ServerError::Authorization(
                "私人助理与主人的好友关系不可删除或拉黑".into(),
            )),
            Outcome::Blocked => Err(crate::error::ServerError::Forbidden(
                "friend request blocked".into(),
            )),
            value => Ok(value),
        }
    }

    pub(crate) async fn changed(
        &self,
        pool: &PgPool,
        actor: u64,
        peer: u64,
        action: Action,
    ) -> ServiceResult<bool> {
        match self.change(pool, actor, peer, action).await? {
            Outcome::Changed(changed) => Ok(changed),
            Outcome::NotFriends => Err(crate::error::ServerError::Validation(
                "不是好友关系，无法设置备注".into(),
            )),
            _ => Err(failure("invalid relationship outcome")),
        }
    }
}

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
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                storage::lock_pair(&mut tx, pair),
            )
            .await
            .map_err(failure)?
            .map_err(failure)?;
            None
        };
        Ok(Self {
            tx,
            pair,
            pending,
            _order: guard,
        })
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
    use privchat_logic::relationship::load_state;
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
        let before = load_state(&mut tx, pair).await?;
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
        let after = load_state(&mut tx, pair).await?;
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
        assert_eq!(load_state(&mut tx, pair).await?, before);
        image.persist(&mut tx).await?;
        image.persist(&mut tx).await?;
        assert_eq!(load_state(&mut tx, pair).await?, after);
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
