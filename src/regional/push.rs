use super::*;
use privchat_logic::identity::push::Pending;
pub use privchat_logic::identity::push::Push;
use sqlx::PgPool;
pub(crate) struct Write {
    pub(crate) tx: Transaction<'static, Postgres>,
    pending: Option<Pending>,
    _guard: Option<super::OrderGuard>,
}
impl Write {
    pub(crate) async fn begin(
        pool: &PgPool,
        user: u64,
        key: Option<&str>,
    ) -> crate::error::Result<Self> {
        let guard = order().await.map_err(failure)?;
        let user = user as i64;
        let mut tx = pool.begin().await.map_err(failure)?;
        let pending = if guard.is_some() {
            Some(Pending::begin(&mut tx, user, key).await.map_err(failure)?)
        } else {
            None
        };
        Ok(Self {
            tx,
            pending,
            _guard: guard,
        })
    }
    pub(crate) async fn commit(self) -> crate::error::Result<()> {
        self.finish().await.map_err(failure)
    }
    async fn finish(mut self) -> Result<()> {
        let Some(pending) = self.pending else {
            self.tx.commit().await?;
            return Ok(());
        };
        let Some(command) = pending.prepare(&mut self.tx).await? else {
            self.tx.rollback().await?;
            return Ok(());
        };
        let image = Image::Push(Box::new(command));
        image.persist(&mut self.tx).await?;
        self.tx.rollback().await?;
        image.submit_projected().await
    }
}
