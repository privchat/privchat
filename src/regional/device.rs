use super::*;
pub use privchat_logic::identity::device::DeviceChange;
use privchat_logic::identity::device::Pending;
use sqlx::PgPool;
pub(crate) struct Edit {
    pub tx: Transaction<'static, Postgres>,
    _guard: Option<super::OrderGuard>,
    before: Option<Pending>,
}
impl Edit {
    pub async fn begin(pool: &PgPool, user: u64) -> crate::error::Result<Self> {
        let user = i64::try_from(user).map_err(failure)?;
        let guard = order().await.map_err(failure)?;
        let mut tx = pool.begin().await.map_err(failure)?;
        let before = if guard.is_some() {
            Some(Pending::begin(&mut tx, user).await.map_err(failure)?)
        } else {
            None
        };
        Ok(Self {
            tx,
            before,
            _guard: guard,
        })
    }
    pub async fn finish(mut self) -> crate::error::Result<()> {
        let Some(pending) = self.before else {
            return self.tx.commit().await.map_err(failure);
        };
        let change = pending.prepare(&mut self.tx).await.map_err(failure)?;
        self.tx.rollback().await.map_err(failure)?;
        if let Some(change) = change {
            Image::Device(Box::new(change))
                .submit_projected()
                .await
                .map_err(failure)?;
        }
        Ok(())
    }
}
