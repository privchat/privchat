//! PostgreSQL reads of already projected messages. Callers own authorization
//! and any Raft read barrier. No connection is held across an RPC.
use crate::{
    message::Message,
    message_commit::{message_from_row, MessageRow},
};
use sqlx::{FromRow, PgPool, Row};

macro_rules! messages {
    ($suffix:literal) => {
        concat!(
            "SELECT message_id,channel_id,sender_id,pts,local_message_id,
            content,message_type,metadata,reply_to_message_id,created_at,updated_at,
            deleted,deleted_at,revoked,revoked_at,revoked_by,read_detail_expires_at
            FROM privchat_messages ",
            $suffix
        )
    };
}

pub async fn by_id(pool: &PgPool, message: u64) -> sqlx::Result<Option<Message>> {
    Ok(sqlx::query_as::<_, MessageRow>(messages!(
        "WHERE message_id=$1 ORDER BY created_at DESC LIMIT 1"
    ))
    .bind(message as i64)
    .fetch_optional(pool)
    .await?
    .map(message_from_row))
}

pub async fn by_channel_pts(
    pool: &PgPool,
    channel: u64,
    pts: i64,
) -> sqlx::Result<Option<Message>> {
    Ok(sqlx::query_as::<_, MessageRow>(messages!(
        "WHERE channel_id=$1 AND pts=$2 ORDER BY created_at DESC LIMIT 1"
    ))
    .bind(channel as i64)
    .bind(pts)
    .fetch_optional(pool)
    .await?
    .map(message_from_row))
}

pub async fn channel_of(pool: &PgPool, message: u64) -> sqlx::Result<Option<u64>> {
    Ok(sqlx::query_scalar::<_,i64>(
        "SELECT channel_id FROM privchat_messages WHERE message_id=$1 ORDER BY created_at DESC LIMIT 1"
    ).bind(message as i64).fetch_optional(pool).await?.map(|n|n as u64))
}

pub async fn dedup(pool: &PgPool, key: &str) -> sqlx::Result<Option<(u64, i64)>> {
    Ok(sqlx::query_as::<_, (i64, i64)>(
        "SELECT message_id,created_at FROM privchat_message_dedup WHERE dedup_key=$1 LIMIT 1",
    )
    .bind(key)
    .fetch_optional(pool)
    .await?
    .map(|(id, ts)| (id as u64, ts)))
}

pub async fn list(
    pool: &PgPool,
    channel: u64,
    limit: i64,
    before: Option<i64>,
) -> sqlx::Result<Vec<Message>> {
    let query = match before {
        Some(ts) => sqlx::query_as::<_, MessageRow>(messages!(
            "WHERE channel_id=$1 AND created_at<$2 AND deleted=false ORDER BY created_at DESC LIMIT $3"
        )).bind(channel as i64).bind(ts).bind(limit),
        None => sqlx::query_as::<_, MessageRow>(messages!(
            "WHERE channel_id=$1 AND deleted=false ORDER BY created_at DESC LIMIT $2"
        )).bind(channel as i64).bind(limit),
    };
    Ok(query
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(message_from_row)
        .collect())
}

/// None means the anchor is missing or belongs to a different channel.
/// An empty page with a valid anchor is a distinct, successful result.
pub async fn after(
    pool: &PgPool,
    channel: i64,
    after: i64,
    limit: u32,
) -> sqlx::Result<Option<Vec<MessageRow>>> {
    // A single statement fixes the snapshot across anchor, gap, and content.
    // Both sides of the gap check are page-local. Joining the base table
    // again can build a hash over the entire message history. A projection
    // at a different PTS must not certify a missing event.
    let rows = sqlx::query(
        "WITH anchor AS MATERIALIZED (
            SELECT CASE WHEN $2::bigint=0 THEN 0 ELSE (
                SELECT pts FROM privchat_messages WHERE channel_id=$1 AND message_id=$2
                AND pts IS NOT NULL ORDER BY created_at DESC LIMIT 1
            ) END AS pos
        ), page AS MATERIALIZED (
            SELECT m.* FROM privchat_messages m
            WHERE m.channel_id=$1 AND m.pts>(SELECT pos FROM anchor)
              AND m.pts<9223372036854775807
            ORDER BY m.pts LIMIT $3
        ), gap AS (
            SELECT MIN(c.pts) AS stop FROM privchat_commit_log c
            WHERE c.channel_id=$1 AND c.pts>(SELECT pos FROM anchor)
              AND c.pts<=(SELECT MAX(pts) FROM page)
              AND c.message_type IN ('text','voice','image','video','file','system','sticker',
                  'contact_card','contact','location','link','forward','red_packet','money_transfer')
              AND NOT EXISTS (SELECT 1 FROM page m
                    WHERE m.pts=c.pts AND m.message_id=c.server_msg_id)
        )
        SELECT a.pos AS anchor_pts,p.*,u.username AS sender_username,
               u.display_name AS sender_display_name,u.avatar_url AS sender_avatar_url
        FROM anchor a LEFT JOIN page p ON p.pts<COALESCE((SELECT stop FROM gap),9223372036854775807)
        LEFT JOIN privchat_users u ON u.user_id=p.sender_id ORDER BY p.pts"
    ).bind(channel).bind(after).bind(i64::from(limit.clamp(1,100))).fetch_all(pool).await?;
    let mut messages = Vec::with_capacity(rows.len());
    for row in rows {
        if row.try_get::<Option<i64>, _>("anchor_pts")?.is_none() {
            return Ok(None);
        }
        if row.try_get::<Option<i64>, _>("message_id")?.is_some() {
            messages.push(MessageRow::from_row(&row)?);
        }
    }
    Ok(Some(messages))
}
