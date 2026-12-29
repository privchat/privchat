//! Route by the assigned channel ID. The regional coordinator serializes
//! pair lookup through projection so reverse-direction retries reuse the ID.
use super::*;
use sqlx::PgPool;

pub use privchat_logic::channel::CreateDirect;
use privchat_logic::channel::DirectPlan;

pub(crate) async fn get_or_create(
    pool: &PgPool,
    left: u64,
    right: u64,
    source: Option<&str>,
    source_id: Option<&str>,
) -> Result<(u64, bool)> {
    let left = i64::try_from(left)?;
    let right = i64::try_from(right)?;
    ensure!(left > 0 && left < right, "invalid direct pair");
    let _guard = order().await?;
    let mut tx = pool.begin().await?;
    let command = match CreateDirect::plan(&mut tx, left, right, source, source_id).await? {
        DirectPlan::Existing(id) => {
            tx.rollback().await?;
            return Ok((id, false));
        }
        DirectPlan::New(command) => command,
    };
    let channel = command.channel;
    let image = Image::CreateDirect(command);
    image.persist(&mut tx).await?;
    tx.rollback().await?;
    image.submit_projected().await?;
    Ok((channel.try_into()?, true))
}
