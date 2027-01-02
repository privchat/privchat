//! A cursor and unread count are a single projection.
pub mod access;
pub mod work;
use anyhow::{ensure, Context, Result};
use privchat_internal::timeline::ReadCursor;
use sqlx::{Postgres, Transaction};

// m is the original message. Never infer a recipient from today's group
// roster. A retained outbox is authoritative even for a negative answer.
macro_rules! eligible_recipient {
    ($reader:literal) => {
        concat!(
            " CASE WHEN o.event_id IS NOT NULL THEN EXISTS (
                SELECT FROM privchat_message_dispatch_recipient d
                WHERE d.event_id=o.event_id AND d.user_id=",
            $reader,
            ")
              WHEN ch.channel_type=0 THEN ",
            $reader,
            " IN (ch.direct_user1_id,ch.direct_user2_id)
              ELSE EXISTS (SELECT FROM privchat_channel_membership_interval i
                WHERE i.channel_id=m.channel_id AND i.user_id=",
            $reader,
            "
                AND i.joined_pts<m.pts AND (i.left_pts IS NULL OR i.left_pts>=m.pts)) END "
        )
    };
}
pub(crate) use eligible_recipient;

macro_rules! audience_source {
    () => {
        " FROM privchat_messages m JOIN privchat_channels ch ON ch.channel_id=m.channel_id
          LEFT JOIN privchat_commit_log c ON c.channel_id=m.channel_id
            AND c.pts=m.pts AND c.server_msg_id=m.message_id
          LEFT JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id "
    };
}
pub(crate) use audience_source;

pub async fn state(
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

pub async fn plan(
    tx: &mut Transaction<'_, Postgres>,
    reader: i64,
    channel: i64,
    pts: i64,
    system_type: i16,
) -> Result<(i64, Option<ReadCursor>)> {
    let current = state(tx, reader, channel).await?;
    plan_locked(tx, reader, channel, pts, system_type, current).await
}

async fn plan_locked(
    tx: &mut Transaction<'_, Postgres>,
    reader: i64,
    channel: i64,
    pts: i64,
    system_type: i16,
    (head, previous, existing): (i64, i64, i32),
) -> Result<(i64, Option<ReadCursor>)> {
    ensure!(pts <= head, "read position exceeds channel head");
    if pts <= previous {
        return Ok((previous, None));
    }
    // Count only eligible messages remaining above a partial read. Cap
    // at the stored count to avoid resurrecting previously cleared rows.
    let unread = if pts == head || existing == 0 {
        0
    } else {
        sqlx::query_scalar(concat!(
            "SELECT count(*)::int FROM (SELECT 1 ",
            audience_source!(),
            " WHERE m.channel_id=$2 AND m.pts>$3 AND m.pts<=$4 AND m.sender_id<>$1
                  AND NOT COALESCE(m.revoked,false) AND NOT COALESCE(m.deleted,false)
                  AND m.message_type<>$5 AND ",
            eligible_recipient!("$1"),
            " LIMIT $6) eligible"
        ))
        .bind(reader)
        .bind(channel)
        .bind(pts)
        .bind(head)
        .bind(system_type)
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
        Some(ReadCursor {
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

pub async fn persist(cursor: &ReadCursor, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    let (head, previous, _) = state(tx, cursor.reader, cursor.channel).await?;
    ensure!(
        (head, previous) == (cursor.head, cursor.previous),
        "read cursor predecessor changed"
    );
    persist_locked(cursor, tx).await
}

async fn persist_locked(cursor: &ReadCursor, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    let previous = cursor.previous;
    let version:i64=sqlx::query_scalar("INSERT INTO privchat_channel_read_cursor
            (user_id,channel_id,last_read_pts,updated_at,sync_version)
            VALUES ($1,$2,$3,$4,$5)
            ON CONFLICT(user_id,channel_id) DO UPDATE SET last_read_pts=excluded.last_read_pts,
            last_read_message_id=NULL,updated_at=excluded.updated_at,sync_version=excluded.sync_version
            WHERE privchat_channel_read_cursor.last_read_pts=$6 RETURNING sync_version")
            .bind(cursor.reader).bind(cursor.channel).bind(cursor.pts)
            .bind(chrono::DateTime::from_timestamp_millis(cursor.ts).context("invalid cursor timestamp")?)
            .bind(cursor.version).bind(previous).fetch_one(&mut **tx).await?;
    ensure!(
        version == cursor.version,
        "read cursor version mismatch; verify migration 006"
    );
    sqlx::query("INSERT INTO privchat_user_channels(user_id,channel_id,unread_count,is_pinned,is_muted,updated_at)
            VALUES($1,$2,$3,false,false,$4) ON CONFLICT(user_id,channel_id)
            DO UPDATE SET unread_count=excluded.unread_count,updated_at=excluded.updated_at")
            .bind(cursor.reader).bind(cursor.channel).bind(cursor.unread).bind(cursor.ts).execute(&mut **tx).await?;
    Ok(())
}

use sqlx::{PgPool, Row};

pub async fn head(pool: &PgPool, channel: i64) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT current_pts FROM privchat_channel_pts WHERE channel_id=$1")
            .bind(channel)
            .fetch_optional(pool)
            .await?
            .unwrap_or(0),
    )
}

#[derive(Debug, Clone, Copy)]
pub struct UpsertCursorResult {
    pub last_read_pts: u64,
    pub advanced: bool,
    /// 本次推进之前的水位。群聚合通知只处理 `(previous_pts, last_read_pts]` 这一段，
    /// 不重扫整段历史。首次建行时为 0。
    pub previous_pts: u64,
}

pub async fn standalone_upsert(
    pool: &PgPool,
    reader_id: u64,
    channel_id: u64,
    last_read_pts: u64,
    last_read_message_id: Option<u64>,
) -> std::result::Result<UpsertCursorResult, sqlx::Error> {
    let upserted = sqlx::query(
        r#"
        WITH existing AS (
            SELECT last_read_pts
            FROM privchat_channel_read_cursor
            WHERE user_id = $1 AND channel_id = $2
        ),
        upserted AS (
            INSERT INTO privchat_channel_read_cursor (
                user_id, channel_id, last_read_pts, last_read_message_id, updated_at
            )
            VALUES ($1, $2, $3, $4, NOW())
            ON CONFLICT (user_id, channel_id)
            DO UPDATE SET
                last_read_pts = GREATEST(privchat_channel_read_cursor.last_read_pts, EXCLUDED.last_read_pts),
                last_read_message_id = CASE
                    WHEN EXCLUDED.last_read_pts >= privchat_channel_read_cursor.last_read_pts
                    THEN EXCLUDED.last_read_message_id
                    ELSE privchat_channel_read_cursor.last_read_message_id
                END,
                updated_at = CASE
                    WHEN EXCLUDED.last_read_pts > privchat_channel_read_cursor.last_read_pts
                    THEN NOW()
                    ELSE privchat_channel_read_cursor.updated_at
                END
            RETURNING last_read_pts
        )
        SELECT
            upserted.last_read_pts,
            COALESCE((SELECT last_read_pts FROM existing LIMIT 1), 0) AS previous_pts,
            (
                (SELECT last_read_pts FROM existing LIMIT 1) IS NULL
                OR $3 > (SELECT last_read_pts FROM existing LIMIT 1)
            ) AS advanced
        FROM upserted
        "#,
    )
    .bind(reader_id as i64)
    .bind(channel_id as i64)
    .bind(last_read_pts as i64)
    .bind(last_read_message_id.map(|v| v as i64))
    .fetch_one(pool)
    .await?;

    Ok(UpsertCursorResult {
        last_read_pts: upserted.get::<i64, _>("last_read_pts") as u64,
        advanced: upserted.get::<bool, _>("advanced"),
        previous_pts: upserted.get::<i64, _>("previous_pts").max(0) as u64,
    })
}

/// Serialize with PTS allocation before observing the cursor or its badge.
/// Under READ COMMITTED the next statement sees writes committed while waiting.
pub async fn standalone_advance(
    pool: &PgPool,
    reader: i64,
    channel: i64,
    accepted: i64,
    system_type: i16,
) -> Result<Option<(UpsertCursorResult, u64)>> {
    let mut tx = pool.begin().await?;
    let result = advance_in(&mut tx, [reader, channel, accepted, accepted], system_type).await?;
    tx.commit().await?;
    match result {
        access::Advance::Stored(cursor, unread) => Ok(Some((cursor, unread))),
        access::Advance::Denied => Ok(None),
        access::Advance::BeyondHead(_) => anyhow::bail!("read position exceeds channel head"),
    }
}

async fn advance_in(
    tx: &mut Transaction<'_, Postgres>,
    [reader, channel, requested, accepted]: [i64; 4],
    system_type: i16,
) -> Result<access::Advance> {
    use access::Advance;
    ensure!(
        reader > 0 && channel > 0 && requested > 0 && (0..=requested).contains(&accepted),
        "invalid read advance"
    );
    let head: i64 = sqlx::query_scalar(
        "SELECT current_pts FROM privchat_channel_pts WHERE channel_id=$1 FOR UPDATE",
    )
    .bind(channel)
    .fetch_optional(&mut **tx)
    .await?
    .unwrap_or(0);
    if requested > head {
        return Ok(Advance::BeyondHead(head));
    }
    let Some((previous, existing)) = sqlx::query_as::<_, (i64, i32)>(
        "SELECT COALESCE(r.last_read_pts,0),COALESCE(u.unread_count,0)
         FROM privchat_channels c
         LEFT JOIN privchat_channel_read_cursor r ON r.channel_id=c.channel_id AND r.user_id=$1
         LEFT JOIN privchat_user_channels u ON u.channel_id=c.channel_id AND u.user_id=$1
         WHERE c.channel_id=$2 AND (
            (c.channel_type=0 AND $1 IN (c.direct_user1_id,c.direct_user2_id))
            OR (c.channel_type=1 AND EXISTS(SELECT FROM privchat_group_members m
                WHERE m.group_id=c.group_id AND m.user_id=$1 AND m.left_at IS NULL))
            OR (c.channel_type NOT IN (0,1) AND EXISTS(SELECT FROM privchat_channel_participants p
                WHERE p.channel_id=c.channel_id AND p.user_id=$1 AND p.left_at IS NULL))
         ) FOR SHARE OF c",
    )
    .bind(reader)
    .bind(channel)
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(Advance::Denied);
    };
    let (_, change) = plan_locked(
        tx,
        reader,
        channel,
        accepted,
        system_type,
        (head, previous, existing),
    )
    .await?;
    let unread = if let Some(cursor) = &change {
        persist_locked(cursor, tx).await?;
        cursor.unread
    } else {
        existing
    };
    Ok(Advance::Stored(
        UpsertCursorResult {
            previous_pts: previous as u64,
            last_read_pts: previous.max(accepted) as u64,
            advanced: change.is_some(),
        },
        unread.max(0) as u64,
    ))
}

pub async fn badge_count(pool: &PgPool, reader: i64, channel: Option<i64>) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(sum(unread_count),0)::bigint
        FROM privchat_user_channels WHERE user_id=$1 AND ($2::bigint IS NULL OR channel_id=$2)",
    )
    .bind(reader)
    .bind(channel)
    .fetch_one(pool)
    .await?)
}
