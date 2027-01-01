//! Non-allocating lookup for reopening an already projected Direct.
use super::DirectRow;
use anyhow::{ensure, Result};

impl DirectRow {
    /// Use the same canonical pair as the unique index and the repair planner.
    /// A partial projection is a miss even if the channel itself exists.
    pub async fn ready(pool: &sqlx::PgPool, left: i64, right: i64) -> Result<Option<Self>> {
        ensure!(left > 0 && left < right, "invalid direct pair");
        let row = sqlx::query_as::<_, Self>(
            "SELECT /* ready direct */ c.channel_id,c.direct_user1_id,c.direct_user2_id,
                    c.last_message_id,c.last_message_at,c.message_count,c.created_at,c.updated_at,c.sync_version
             FROM privchat_channels c
             WHERE c.channel_type=0 AND c.direct_user1_id IS NOT NULL AND c.direct_user2_id IS NOT NULL
               AND LEAST(c.direct_user1_id,c.direct_user2_id)=$1
               AND GREATEST(c.direct_user1_id,c.direct_user2_id)=$2
               AND EXISTS (SELECT FROM privchat_user_channels WHERE channel_id=c.channel_id AND user_id=$1)
               AND EXISTS (SELECT FROM privchat_user_channels WHERE channel_id=c.channel_id AND user_id=$2)",
        )
        .bind(left)
        .bind(right)
        .fetch_optional(pool)
        .await?;
        if let Some(channel) = &row {
            channel.check(left, right, channel.channel_id)?;
        }
        Ok(row)
    }
}

#[cfg(feature = "directory-link")]
impl DirectRow {
    pub(crate) async fn ready_reply(pool: &sqlx::PgPool, left: i64, right: i64) -> Result<Vec<u8>> {
        if let Some(row) = Self::ready(pool, left, right).await? {
            return row.reply();
        }
        let mut miss = Vec::with_capacity(17);
        miss.push(2);
        miss.extend_from_slice(&left.to_be_bytes());
        miss.extend_from_slice(&right.to_be_bytes());
        Ok(miss)
    }

    fn decode_ready(data: &[u8], left: i64, right: i64) -> Result<Option<Self>> {
        use bincode::Options;
        ensure!(left > 0 && left < right, "invalid direct pair");
        if let [1, body @ ..] = data {
            let row: Self = Self::codec().deserialize(body)?;
            row.check(left, right, row.channel_id)?;
            return Ok(Some(row));
        }
        ensure!(
            data.len() == 17
                && data[0] == 2
                && data[1..9] == left.to_be_bytes()
                && data[9..] == right.to_be_bytes(),
            "invalid direct reopen response"
        );
        Ok(None)
    }

    pub async fn ready_remote(
        remote: &privchat_internal::directory_link::moderation::Remote<'_>,
        left: i64,
        right: i64,
        source: Option<&str>,
        id: Option<&str>,
    ) -> Result<Option<Self>> {
        let data = remote.ready_direct(left, right, source, id).await?;
        Self::decode_ready(&data, left, right)
    }
}

#[cfg(all(test, feature = "directory-link"))]
#[test]
fn ready_direct_binds_both_success_and_miss() -> Result<()> {
    let mut row = DirectRow {
        channel_id: 7,
        direct_user1_id: 3,
        direct_user2_id: 2,
        last_message_id: Some(9),
        last_message_at: Some(11),
        message_count: 1,
        created_at: 10,
        updated_at: 11,
        sync_version: 1,
    };
    let mut hit = row.reply()?;
    assert_eq!(DirectRow::decode_ready(&hit, 2, 3)?.unwrap().channel_id, 7);
    assert!(DirectRow::decode_ready(&hit, 2, 4).is_err());
    hit.push(0);
    assert!(DirectRow::decode_ready(&hit, 2, 3).is_err());
    row.channel_id = 0;
    assert!(DirectRow::decode_ready(&row.reply()?, 2, 3).is_err());
    let mut miss = vec![2];
    miss.extend_from_slice(&2i64.to_be_bytes());
    miss.extend_from_slice(&3i64.to_be_bytes());
    assert!(DirectRow::decode_ready(&miss, 2, 3)?.is_none());
    assert!(DirectRow::decode_ready(&miss, 2, 4).is_err());
    miss.push(0);
    assert!(DirectRow::decode_ready(&miss, 2, 3).is_err());
    assert!(DirectRow::decode_ready(&[0], 2, 3).is_err());
    Ok(())
}
