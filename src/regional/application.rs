//! Pending join requests share the group's partition and ordering guard.
use super::{membership::Change, *};
pub(crate) use privchat_logic::application::Application;
// The caller holds ORDER from the pending-row lookup until projection.
pub(crate) async fn commit(
    command: Application,
    store: &privchat_logic::channel::access::Request<'_>,
    ch: u64,
    user: u64,
) -> Result<()> {
    let action = store
        .preflight(
            ch.try_into()?,
            user.try_into()?,
            Change::Application(command),
        )
        .await?
        .context("request not applicable")?;
    Image::Membership(action).submit_projected().await
}
