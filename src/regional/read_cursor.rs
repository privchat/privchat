//! An accepted cursor and its unread projection move together. Never consult
//! the current clock, delivery tracker or a cache during state-machine replay.
use super::*;
use sqlx::PgPool;

#[derive(Clone, Serialize, Deserialize)]
pub struct ReadCursor {
    pub channel: i64,
    reader: i64,
    previous: i64,
    pts: i64,
    head: i64,
    unread: i32,
    version: i64,
    ts: i64,
}

impl ReadCursor {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.reader > 0
                && self.channel > 0
                && self.previous >= 0
                && self.previous < self.pts
                && self.pts <= self.head
                && self.unread >= 0
                && self.version > 0
                && self.ts > 0,
            "invalid read cursor"
        );
        Ok(())
    }

    async fn state(
        tx: &mut Transaction<'_, Postgres>,
        reader: i64,
        channel: i64,
    ) -> Result<(i64, i64, i32)> {
        Ok(sqlx::query_as("SELECT p.current_pts,COALESCE(r.last_read_pts,0),COALESCE(u.unread_count,0)
            FROM privchat_channels c JOIN privchat_channel_pts p USING(channel_id)
            LEFT JOIN privchat_channel_read_cursor r ON r.channel_id=c.channel_id AND r.user_id=$1
            LEFT JOIN privchat_user_channels u ON u.channel_id=c.channel_id AND u.user_id=$1
            WHERE c.channel_id=$2 AND ((c.channel_type=0 AND $1 IN (c.direct_user1_id,c.direct_user2_id))
                OR (c.channel_type=1 AND EXISTS(SELECT 1 FROM privchat_group_members m WHERE m.group_id=c.group_id
                AND m.user_id=$1 AND m.left_at IS NULL))) FOR UPDATE OF c,p")
            .bind(reader).bind(channel).fetch_one(&mut **tx).await?)
    }

    async fn plan(
        tx: &mut Transaction<'_, Postgres>,
        reader: i64,
        channel: i64,
        pts: i64,
    ) -> Result<(i64, Option<Self>)> {
        let (head, previous, existing) = Self::state(tx, reader, channel).await?;
        ensure!(pts <= head, "read position exceeds channel head");
        if pts <= previous {
            return Ok((previous, None));
        }
        // Count only eligible messages remaining above a partial read. Cap
        // at the stored count to avoid resurrecting previously cleared rows.
        let unread = if pts == head || existing == 0 {
            0
        } else {
            sqlx::query_scalar(
                "SELECT count(*)::int FROM (
                SELECT 1 FROM privchat_commit_log c JOIN privchat_messages m
                ON m.message_id=c.server_msg_id AND m.channel_id=c.channel_id AND m.pts=c.pts
                JOIN privchat_message_dispatch_recipient r ON r.event_id=c.id AND r.user_id=$1
                WHERE c.channel_id=$2 AND c.pts>$3 AND c.pts<=$4 AND c.sender_id<>$1
                AND NOT COALESCE(m.revoked,false) AND NOT COALESCE(m.deleted,false)
                AND m.message_type<>$5 LIMIT $6) eligible",
            )
            .bind(reader)
            .bind(channel)
            .bind(pts)
            .bind(head)
            .bind(privchat_protocol::ContentMessageType::System.as_u32() as i16)
            .bind(existing as i64)
            .fetch_one(&mut **tx)
            .await?
        };
        let version =
            sqlx::query_scalar("SELECT nextval('privchat_channel_read_cursor_sync_version_seq')")
                .fetch_one(&mut **tx)
                .await?;
        Ok((
            previous,
            Some(Self {
                reader,
                channel,
                previous,
                pts,
                head,
                unread,
                version,
                ts: chrono::Utc::now().timestamp_millis(),
            }),
        ))
    }

    pub(super) async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        let (head, previous, _) = Self::state(tx, self.reader, self.channel).await?;
        ensure!(
            (head, previous) == (self.head, self.previous),
            "read cursor predecessor changed"
        );
        let version:i64=sqlx::query_scalar("INSERT INTO privchat_channel_read_cursor
            (user_id,channel_id,last_read_pts,updated_at,sync_version)
            VALUES ($1,$2,$3,$4,$5)
            ON CONFLICT(user_id,channel_id) DO UPDATE SET last_read_pts=excluded.last_read_pts,
            last_read_message_id=NULL,updated_at=excluded.updated_at,sync_version=excluded.sync_version
            WHERE privchat_channel_read_cursor.last_read_pts=$6 RETURNING sync_version")
            .bind(self.reader).bind(self.channel).bind(self.pts)
            .bind(chrono::DateTime::from_timestamp_millis(self.ts).context("invalid cursor timestamp")?)
            .bind(self.version).bind(previous).fetch_one(&mut **tx).await?;
        ensure!(
            version == self.version,
            "read cursor version mismatch; verify migration 006"
        );
        sqlx::query("INSERT INTO privchat_user_channels(user_id,channel_id,unread_count,is_pinned,is_muted,updated_at)
            VALUES($1,$2,$3,false,false,$4) ON CONFLICT(user_id,channel_id)
            DO UPDATE SET unread_count=excluded.unread_count,updated_at=excluded.updated_at")
            .bind(self.reader).bind(self.channel).bind(self.unread).bind(self.ts).execute(&mut **tx).await?;
        Ok(())
    }

    // Caller holds the exclusive regional order guard through cache refresh.
    pub(crate) async fn advance(
        pool: &PgPool,
        reader: u64,
        channel: u64,
        pts: u64,
    ) -> Result<(u64, Option<u64>)> {
        let mut tx = pool.begin().await?;
        let (previous, action) = Self::plan(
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
}

#[cfg(test)]
pub(super) async fn check_replay(
    tx: &mut Transaction<'_, Postgres>,
    reader: i64,
    channel: i64,
) -> Result<()> {
    use sqlx::Acquire;
    assert!(ReadCursor::plan(tx, reader, channel, 9).await.is_err());
    let (previous, command) = ReadCursor::plan(tx, reader, channel, 7).await?;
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
    assert!(ReadCursor::plan(tx, reader, channel, 7).await?.1.is_none());
    let (previous, change) = ReadCursor::plan(tx, reader, channel, 8).await?;
    assert_eq!(previous, 7);
    let change = change.unwrap();
    assert!(change.version > version);
    Image::ReadCursor(change).persist(tx).await?;
    assert_eq!(ReadCursor::state(tx, reader, channel).await?, (8, 8, 0));
    let ordinary:i64=sqlx::query_scalar("UPDATE privchat_channel_read_cursor SET updated_at=NOW() WHERE user_id=$1 AND channel_id=$2 RETURNING sync_version")
        .bind(reader).bind(channel).fetch_one(&mut **tx).await?;
    assert!(ordinary > stored);
    Ok(())
}
