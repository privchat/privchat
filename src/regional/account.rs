use super::*;
pub use privchat_logic::identity::account::Account;
use privchat_logic::identity::account::Pending;
use sqlx::PgPool;
pub(crate) struct Write {
    pub(crate) tx: Transaction<'static, Postgres>,
    original: Option<Pending>,
    _guard: Option<super::OrderGuard>,
}
impl Write {
    pub(crate) async fn begin(pool: &PgPool, user: Option<i64>) -> Result<Self> {
        let guard = order().await?;
        let mut tx = pool.begin().await?;
        let original = if guard.is_some() {
            Some(Pending::begin(&mut tx, user).await?)
        } else {
            None
        };
        Ok(Self {
            tx,
            original,
            _guard: guard,
        })
    }
    pub(crate) async fn commit(mut self, user: i64) -> Result<()> {
        let Some(pending) = self.original else {
            self.tx.commit().await?;
            return Ok(());
        };
        let Some(change) = pending.prepare(&mut self.tx, user).await? else {
            self.tx.rollback().await?;
            return Ok(());
        };
        let image = Image::Account(Box::new(change));
        image.persist(&mut self.tx).await?;
        self.tx.rollback().await?;
        image.submit_projected().await
    }
}
pub(crate) fn db_error(error: anyhow::Error) -> crate::error::DatabaseError {
    crate::error::DatabaseError::Database(format!("account write failed: {error}"))
}
