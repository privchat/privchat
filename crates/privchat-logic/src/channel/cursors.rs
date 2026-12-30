//! One projected page. Only direct conversations expose the peer's identity.
use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, sqlx::FromRow, PartialEq)]
pub struct Row {
    pub channel_id: i64,
    pub kind: i16,
    pub reader: i64,
    pub pts: i64,
    pub version: i64,
}

fn validate(rows: &[Row], user: i64, mut since: i64, scope: Option<i64>, limit: u8) -> Result<()> {
    ensure!(rows.len() <= usize::from(limit) + 1, "oversized page");
    for r in rows {
        ensure!(
            r.channel_id > 0
                && scope.is_none_or(|id| id == r.channel_id)
                && r.pts >= 0
                && r.version > since
                && match r.kind {
                    1 => r.reader > 0,
                    2 => r.reader == 0 || r.reader == user,
                    _ => false,
                },
            "invalid read cursor"
        );
        since = r.version;
    }
    Ok(())
}

pub async fn load(
    pool: &sqlx::PgPool,
    user: i64,
    since: i64,
    scope: Option<i64>,
    limit: u8,
) -> Result<Vec<Row>> {
    ensure!(
        user > 0 && since >= 0 && scope.is_none_or(|id| id > 0) && (1..=200).contains(&limit),
        "invalid cursor query"
    );
    // Keep personal history. Other readers' group high-water marks are permanent:
    // a newer low cursor must never replace an older high cursor.
    let rows=sqlx::query_as::<_,Row>(r#"
 WITH changed_groups AS (
    SELECT DISTINCT c.channel_id
    FROM privchat_channel_participants me
    JOIN privchat_channels c ON c.channel_id=me.channel_id AND c.channel_type=1
    JOIN privchat_group_members m ON m.group_id=c.group_id AND m.user_id=me.user_id AND m.left_at IS NULL
    JOIN privchat_channel_read_cursor r ON r.channel_id=c.channel_id
    WHERE me.user_id=$1 AND me.left_at IS NULL AND r.user_id<>$1 AND r.sync_version>$2
      AND ($3::bigint IS NULL OR c.channel_id=$3)
 )
 SELECT r.channel_id,(c.channel_type+1)::smallint AS kind,r.user_id AS reader,
        r.last_read_pts AS pts,r.sync_version AS version
 FROM privchat_channel_read_cursor r JOIN privchat_channels c USING(channel_id)
 WHERE r.user_id=$1 AND r.sync_version>$2 AND ($3::bigint IS NULL OR r.channel_id=$3)
 UNION ALL
 SELECT r.channel_id,1::smallint,r.user_id,r.last_read_pts,r.sync_version
 FROM privchat_channel_read_cursor r JOIN privchat_channels c USING(channel_id)
 WHERE c.channel_type=0 AND r.sync_version>$2 AND ($3::bigint IS NULL OR r.channel_id=$3)
 AND r.user_id<>$1 AND ((c.direct_user1_id=$1 AND c.direct_user2_id=r.user_id)
                     OR (c.direct_user2_id=$1 AND c.direct_user1_id=r.user_id))
 UNION ALL
 SELECT r.channel_id,2::smallint,0::bigint,MAX(r.last_read_pts),MAX(r.sync_version)
 FROM changed_groups g JOIN privchat_channel_read_cursor r USING(channel_id)
 WHERE r.user_id<>$1 GROUP BY r.channel_id
 ORDER BY version,channel_id,reader LIMIT $4
 "#).bind(user).bind(since).bind(scope).bind(i64::from(limit)+1).fetch_all(pool).await?;
    validate(&rows, user, since, scope, limit)?;
    Ok(rows)
}
#[cfg(feature = "directory-link")]
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(8192)
        .reject_trailing_bytes()
}
#[cfg(feature = "directory-link")]
pub(crate) async fn serve(
    pool: &sqlx::PgPool,
    user: i64,
    since: i64,
    scope: Option<i64>,
    limit: u8,
) -> Result<Vec<u8>> {
    let rows = load(pool, user, since, scope, limit).await?;
    let mut data = vec![1];
    codec().serialize_into(&mut data, &(user, since, scope, limit, rows))?;
    Ok(data)
}
#[cfg(feature = "directory-link")]
pub async fn remote(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    user: i64,
    since: i64,
    scope: Option<i64>,
    limit: u8,
) -> Result<Vec<Row>> {
    let data = link.cursors(user, since, scope, limit).await?;
    ensure!(
        data.len() <= 8193 && data.first() == Some(&1),
        "cursor query unavailable"
    );
    let (u, s, c, l, rows): (i64, i64, Option<i64>, u8, Vec<Row>) =
        codec().deserialize(&data[1..])?;
    ensure!(
        (u, s, c, l) == (user, since, scope, limit),
        "cursor reply mismatch"
    );
    validate(&rows, user, since, scope, limit)?;
    Ok(rows)
}
