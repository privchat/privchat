//! Pending join requests share the group's partition and ordering guard.
use super::{
    membership::{Change, Membership},
    *,
};
pub(crate) use privchat_logic::application::Application;
// The caller holds ORDER from the pending-row lookup until projection.
pub(crate) async fn commit(
    command: Application,
    pool: &sqlx::PgPool,
    ch: u64,
    user: u64,
) -> Result<()> {
    let mut tx = pool.begin().await?;
    let action = Membership::plan(
        &mut tx,
        ch.try_into()?,
        user.try_into()?,
        Change::Application(command),
    )
    .await?
    .context("request not applicable")?;
    let image = Image::Membership(action);
    image.persist(&mut tx).await?;
    tx.rollback().await?;
    image.submit_projected().await
}
