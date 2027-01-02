//! Sender-only read receipts. Authorization, counts and page share one snapshot.
use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use privchat_internal::moderation::DetailQuery;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub enum Denied {
    Missing,
    Channel,
    Sender,
    Membership,
    Revoked,
    Expired,
}
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Reader {
    pub id: i64,
    pub loaded: bool,
    pub nickname: String,
    pub avatar_url: Option<String>,
}
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Page {
    pub expires: i64,
    pub recipients: u32,
    pub reads: u32,
    pub readers: Vec<Reader>,
    pub more: bool,
}
pub type Answer = std::result::Result<Page, Denied>;

#[derive(sqlx::FromRow)]
pub struct Access {
    pub channel_id: i64,
    pub sender_id: i64,
    pub member: bool,
    pub revoked: bool,
    pub created_at: i64,
    pub read_detail_expires_at: Option<i64>,
    pub pts: i64,
}
impl Access {
    pub fn authorize(&self, q: DetailQuery, now: i64) -> std::result::Result<i64, Denied> {
        if self.channel_id != q.channel {
            return Err(Denied::Channel);
        }
        if self.sender_id != q.user {
            return Err(Denied::Sender);
        }
        if !self.member {
            return Err(Denied::Membership);
        }
        if self.revoked {
            return Err(Denied::Revoked);
        }
        let expires = match self.read_detail_expires_at {
            Some(t) => t,
            None => q
                .days
                .checked_mul(86_400_000)
                .and_then(|d| self.created_at.checked_add(d))
                .ok_or(Denied::Expired)?,
        };
        if now >= expires {
            return Err(Denied::Expired);
        }
        Ok(expires)
    }
}

pub async fn load(pool: &sqlx::PgPool, q: DetailQuery) -> Result<Answer> {
    q.check()?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let head = sqlx::query_as::<_, Access>(
        r#"
 SELECT m.channel_id,m.sender_id,m.pts,m.created_at,m.read_detail_expires_at,
        (m.deleted OR m.revoked) AS revoked,
        CASE WHEN c.channel_type=0 THEN $2 IN (c.direct_user1_id,c.direct_user2_id)
             WHEN c.channel_type=1 THEN EXISTS (
                SELECT 1 FROM privchat_group_members g WHERE g.group_id=c.group_id
                  AND g.user_id=$2 AND g.left_at IS NULL)
             ELSE false END AS member
 FROM privchat_messages m JOIN privchat_channels c USING(channel_id)
 WHERE m.message_id=$1 ORDER BY m.created_at DESC LIMIT 1
 "#,
    )
    .bind(q.message)
    .bind(q.user)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(head) = head else {
        return Ok(Err(Denied::Missing));
    };
    let expires = match head.authorize(q, chrono::Utc::now().timestamp_millis()) {
        Ok(t) => t,
        Err(e) => return Ok(Err(e)),
    };
    ensure!(head.pts > 0, "invalid message PTS");
    // Historical eligibility survives departure. A later join or rejoin must not add a reader.
    let (total, reads, mut ids) = sqlx::query_as::<_, (i64, i64, Vec<i64>)>(
        r#"
 WITH eligible AS (
   SELECT CASE WHEN direct_user1_id=$2 THEN direct_user2_id ELSE direct_user1_id END AS user_id
   FROM privchat_channels
   WHERE channel_id=$1 AND channel_type=0 AND $2 IN (direct_user1_id,direct_user2_id)
   UNION ALL
   SELECT DISTINCT i.user_id FROM privchat_channel_membership_interval i
   JOIN privchat_channels c ON c.channel_id=i.channel_id AND c.channel_type=1
   WHERE i.channel_id=$1 AND i.user_id<>$2 AND i.joined_pts<$3 AND (i.left_pts IS NULL OR i.left_pts>=$3)
 ), audience AS (
   SELECT e.user_id, r.last_read_pts >= $3 AS seen FROM eligible e
   LEFT JOIN privchat_channel_read_cursor r ON r.channel_id=$1 AND r.user_id=e.user_id
 )
 SELECT COUNT(*),COUNT(*) FILTER (WHERE seen),
        ARRAY(SELECT user_id FROM audience WHERE seen AND user_id>$4 ORDER BY user_id LIMIT $5)
 FROM audience
 "#,
    )
    .bind(q.channel)
    .bind(q.user)
    .bind(head.pts)
    .bind(q.after)
    .bind(if q.limit == 0 {
        0
    } else {
        i64::from(q.limit) + 1
    })
    .fetch_one(&mut *tx)
    .await?;
    let more = ids.len() > usize::from(q.limit);
    ids.truncate(usize::from(q.limit));
    let readers = if ids.is_empty() {
        Vec::new()
    } else {
        sqlx::query_as::<_, (i64,bool,String,Option<String>)>(
            "SELECT r.id,u.user_id IS NOT NULL,COALESCE(u.display_name,''),u.avatar_url
             FROM unnest($1::bigint[]) AS r(id) LEFT JOIN privchat_users u ON u.user_id=r.id ORDER BY r.id")
            .bind(&ids).fetch_all(&mut *tx).await?.into_iter()
            .map(|(id,loaded,nickname,avatar_url)|Reader{id,loaded,nickname,avatar_url}).collect()
    };
    tx.commit().await?;
    if chrono::Utc::now().timestamp_millis() >= expires {
        return Ok(Err(Denied::Expired));
    }
    Ok(Ok(Page {
        expires,
        recipients: total.try_into()?,
        reads: reads.try_into()?,
        readers,
        more,
    }))
}
#[cfg(feature = "directory-link")]
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(1024 * 1024 - 1)
        .reject_trailing_bytes()
}
#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &sqlx::PgPool, q: DetailQuery) -> Result<Vec<u8>> {
    let mut data = vec![1];
    codec().serialize_into(&mut data, &(q, load(pool, q).await?))?;
    Ok(data)
}
#[cfg(feature = "directory-link")]
pub async fn remote(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    q: DetailQuery,
) -> Result<Answer> {
    let data = link.detail(q).await?;
    ensure!(
        data.len() <= 1024 * 1024 && data.first() == Some(&1),
        "receipt query unavailable"
    );
    let (echo, answer): (DetailQuery, Answer) = codec().deserialize(&data[1..])?;
    ensure!(q == echo, "receipt reply mismatch");
    if let Ok(page) = &answer {
        let n = page.readers.len();
        ensure!(
            n <= usize::from(q.limit)
                && page.reads <= page.recipients
                && n + usize::from(page.more) <= page.reads as usize
                && (!page.more || (q.limit != 0 && n == usize::from(q.limit)))
                && page
                    .readers
                    .iter()
                    .all(|r| r.id > q.after && r.id != q.user)
                && page.readers.windows(2).all(|p| p[0].id < p[1].id),
            "invalid receipt page"
        );
    }
    Ok(answer)
}
