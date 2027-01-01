use super::*;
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

/// Keep the same account ordering and projection barrier as embedded writes.
/// Logic returns a predecessor-bound delta without modifying the user row.
pub(crate) async fn update_privacy(
    view: &privchat_internal::directory_agent::View,
    user: u64,
    update: &privchat_logic::privacy::PrivacySettingsUpdate,
) -> Result<Option<privchat_logic::privacy::UserPrivacySettings>> {
    let _guard = order().await?.context("regional privacy writer inactive")?;
    let remote = privchat_internal::directory_link::moderation::Remote {
        view,
        trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
    };
    let Some((change, settings)) =
        privchat_logic::privacy::plan::remote(&remote, user, update).await?
    else {
        return Ok(None);
    };
    Image::Account(Box::new(change)).submit_projected().await?;
    Ok(Some(settings))
}

pub(crate) async fn rotate_qr(
    reads: &privchat_logic::channel::entities::Reads<'_>,
    user: u64,
    key: &str,
) -> Result<privchat_logic::channel::user_qr::Reply> {
    use privchat_logic::channel::user_qr::{Reply, Request};
    let Some(_guard) = order().await? else {
        return reads.user_qr(Request::Rotate(user, key.into())).await;
    };
    match reads.user_qr(Request::Plan(user, key.into())).await? {
        Reply::Planned(old, previous, next, at) => {
            anyhow::ensure!(old != key, "unchanged QR plan");
            let change = privchat_logic::identity::account::Account::qr_change(
                user as i64,
                previous,
                next,
                at,
                key.into(),
            )?;
            Image::Account(Box::new(change)).submit_projected().await?;
            Ok(Reply::Rotated(old))
        }
        reply @ (Reply::Missing | Reply::Conflict) => Ok(reply),
        _ => anyhow::bail!("unexpected account QR plan"),
    }
}
