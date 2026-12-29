//! An accepted cursor and its unread projection move together. Never consult
//! the current clock, delivery tracker or a cache during state-machine replay.
use super::*;
use sqlx::PgPool;

pub use privchat_internal::timeline::ReadCursor;

async fn plan(
    tx: &mut Transaction<'_, Postgres>,
    reader: i64,
    channel: i64,
    pts: i64,
) -> Result<(i64, Option<ReadCursor>)> {
    privchat_logic::read_cursor::plan(
        tx,
        reader,
        channel,
        pts,
        privchat_protocol::ContentMessageType::System.as_u32() as i16,
    )
    .await
}

// Caller holds the exclusive regional order guard through cache refresh.
pub(crate) async fn advance(
    pool: &PgPool,
    reader: u64,
    channel: u64,
    pts: u64,
) -> Result<(u64, Option<u64>)> {
    let mut tx = pool.begin().await?;
    let (previous, action) = plan(
        &mut tx,
        reader.try_into()?,
        channel.try_into()?,
        pts.try_into()?,
    )
    .await?;
    let Some(action) = action else {
        tx.rollback().await?;
        return Ok((previous.try_into()?, None));
    };
    let unread = action.unread as u64;
    let image = Image::ReadCursor(action);
    image.persist(&mut tx).await?;
    tx.rollback().await?;
    image.submit_projected().await?;
    Ok((previous.try_into()?, Some(unread)))
}

#[cfg(test)]
pub(super) async fn check_replay(
    tx: &mut Transaction<'_, Postgres>,
    reader: i64,
    channel: i64,
) -> Result<()> {
    use sqlx::Acquire;
    assert!(plan(tx, reader, channel, 9).await.is_err());
    let (previous, command) = plan(tx, reader, channel, 7).await?;
    assert_eq!(previous, 0);
    let command = command.unwrap();
    let version = command.version;
    let image = Image::ReadCursor(command);
    let mut preview = tx.begin().await?;
    image.persist(&mut preview).await?;
    preview.rollback().await?;
    let replay: Image = serde_json::from_slice(&serde_json::to_vec(&image)?)?;
    replay.persist(tx).await?;
    assert!(replay.persist(tx).await.is_err());
    let stored: i64 = sqlx::query_scalar(
        "SELECT sync_version FROM privchat_channel_read_cursor WHERE user_id=$1 AND channel_id=$2",
    )
    .bind(reader)
    .bind(channel)
    .fetch_one(&mut **tx)
    .await?;
    assert_eq!(stored, version);
    assert!(plan(tx, reader, channel, 7).await?.1.is_none());
    let (previous, change) = plan(tx, reader, channel, 8).await?;
    assert_eq!(previous, 7);
    let change = change.unwrap();
    assert!(change.version > version);
    Image::ReadCursor(change).persist(tx).await?;
    assert_eq!(
        privchat_logic::read_cursor::state(tx, reader, channel).await?,
        (8, 8, 0)
    );
    let ordinary:i64=sqlx::query_scalar("UPDATE privchat_channel_read_cursor SET updated_at=NOW() WHERE user_id=$1 AND channel_id=$2 RETURNING sync_version")
        .bind(reader).bind(channel).fetch_one(&mut **tx).await?;
    assert!(ordinary > stored);
    Ok(())
}
