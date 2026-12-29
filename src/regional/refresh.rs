//! Ordered refresh metadata only. The signed token never enters this module.
use super::*;
use privchat_logic::identity::refresh as storage;
pub use privchat_logic::identity::refresh::{Mutation, Refresh, Target};
use sqlx::PgPool;

async fn submit(
    mut tx: Transaction<'_, Postgres>,
    user: i64,
    at: i64,
    affected: u64,
    change: Mutation,
) -> Result<()> {
    let command = storage::prepare(&mut tx, user, at, affected, change).await?;
    let image = Image::Refresh(Box::new(command));
    image.persist(&mut tx).await?;
    tx.rollback().await?;
    image.submit_projected().await
}
pub(crate) async fn issue(pool: &PgPool, user: i64, at: i64, change: Mutation) -> Result<()> {
    let _guard = order().await?;
    submit(pool.begin().await?, user, at, 1, change).await
}
pub(crate) async fn touch(pool: &PgPool, jti: &str, at: i64) -> Result<()> {
    let _guard = order().await?;
    let mut tx = pool.begin().await?;
    let user = storage::owner(&mut tx, jti).await?;
    submit(tx, user, at, 1, Mutation::Used { jti: jti.into() }).await
}
pub(crate) async fn revoke(
    pool: &PgPool,
    target: Target<'_>,
    reason: &str,
    at: i64,
) -> Result<u64> {
    let _guard = order().await?;
    let mut tx = pool.begin().await?;
    let Some((user, count, change)) = storage::revocation(&mut tx, target, reason).await? else {
        return Ok(0);
    };
    submit(tx, user, at, count, change).await?;
    Ok(count)
}
