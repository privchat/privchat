//! Pending join requests share the group's partition and ordering guard.
use super::{membership::Change, *};
pub(crate) use privchat_logic::application::Application;
// The caller holds ORDER from the pending-row lookup until projection.
pub(crate) async fn commit(
    command: Application,
    pool: &sqlx::PgPool,
    view: Option<&privchat_internal::directory_agent::View>,
    ch: u64,
    user: u64,
) -> Result<()> {
    let action = membership::preflight(
        view,
        pool,
        ch.try_into()?,
        user.try_into()?,
        Change::Application(command),
    )
    .await?
    .context("request not applicable")?;
    Image::Membership(action).submit_projected().await
}
