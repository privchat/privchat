//! Cursor preflight and delivery targets. Never send reader identities in a group event.
use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use privchat_internal::{
    moderation::{ReadTask, ReadWork},
    timeline::ReadCursor,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

pub const PAGE: usize = 256;
#[derive(Serialize, Deserialize)]
pub enum Reply {
    BeyondHead(i64),
    Unchanged(i64),
    Advance(ReadCursor),
    Direct(i64),
    Group(Vec<(i64, i64)>),
    Badge(i64),
}
impl Reply {
    fn validate(&self, q: ReadWork) -> Result<()> {
        let valid = match (q.task, self) {
            (ReadTask::Badge, Self::Badge(count)) => *count >= 0,
            (ReadTask::Preview { requested, .. }, Self::BeyondHead(h)) => *h >= 0 && *h < requested,
            (ReadTask::Preview { accepted, .. }, Self::Unchanged(old)) => *old >= accepted,
            (
                ReadTask::Preview {
                    requested,
                    accepted,
                },
                Self::Advance(c),
            ) => {
                c.validate()?;
                (c.reader, c.channel, c.pts) == (q.reader, q.channel, accepted)
                    && c.head >= requested
            }
            (ReadTask::Notify { after: 0, .. }, Self::Direct(peer)) => *peer > 0,
            (ReadTask::Notify { after, .. }, Self::Group(rows)) => {
                rows.len() <= PAGE
                    && rows
                        .iter()
                        .all(|&(id, pts)| id > after && id != q.reader && pts > 0)
                    && rows.windows(2).all(|w| w[0].0 < w[1].0)
            }
            _ => false,
        };
        ensure!(valid, "invalid cursor response");
        Ok(())
    }
}

pub async fn load(pool: &PgPool, q: ReadWork) -> Result<Reply> {
    q.check()?;
    let reply = match q.task {
        ReadTask::Badge => Reply::Badge(
            super::badge_count(pool, q.reader, (q.channel != 0).then_some(q.channel)).await?,
        ),
        ReadTask::Preview {
            requested,
            accepted,
        } => {
            let mut tx = pool.begin().await?;
            let state = super::state(&mut tx, q.reader, q.channel).await?;
            let result = if requested > state.0 {
                Reply::BeyondHead(state.0)
            } else if accepted <= state.1 {
                Reply::Unchanged(state.1)
            } else {
                let (_, action) = super::plan_locked(
                    &mut tx,
                    q.reader,
                    q.channel,
                    accepted,
                    crate::image::SYSTEM_MESSAGE_TYPE as i16,
                    state,
                )
                .await?;
                let cursor = action.ok_or_else(|| anyhow::anyhow!("missing cursor change"))?;
                crate::image::Image::ReadCursor(cursor.clone())
                    .persist(&mut tx)
                    .await?;
                Reply::Advance(cursor)
            };
            tx.rollback().await?;
            result
        }
        ReadTask::Notify {
            previous,
            pts,
            after,
        } => {
            // The highest cursor applies to everyone except its owner, who gets the
            // runner-up. Ordering ties by ID also handles multiple equal maxima.
            let (peer, authors, marks) = sqlx::query_as::<_, (Option<i64>, Vec<i64>, Vec<i64>)>(
                r#"
 WITH subject AS (
    SELECT channel_type,group_id,
      CASE WHEN direct_user1_id=$1 THEN direct_user2_id
           WHEN direct_user2_id=$1 THEN direct_user1_id END AS peer
    FROM privchat_channels WHERE channel_id=$2
 ), authors AS (
    SELECT DISTINCT m.sender_id AS id FROM privchat_messages m
    JOIN subject s ON s.channel_type=1
    JOIN privchat_group_members g ON g.group_id=s.group_id AND g.user_id=m.sender_id AND g.left_at IS NULL
    WHERE m.channel_id=$2 AND m.pts>$3 AND m.pts<=$4 AND m.sender_id<>$1
      AND m.sender_id>$5 AND NOT m.revoked AND NOT m.deleted
    ORDER BY id LIMIT $6
 ), highest AS MATERIALIZED (
    SELECT user_id,last_read_pts FROM privchat_channel_read_cursor
    WHERE channel_id=$2 AND last_read_pts>0 AND EXISTS(SELECT 1 FROM authors)
    ORDER BY last_read_pts DESC,user_id LIMIT 2
 ), targets AS (
    SELECT id,(SELECT MAX(last_read_pts) FROM highest WHERE user_id<>id) AS mark FROM authors
 )
 SELECT peer,ARRAY(SELECT id FROM targets ORDER BY id),
        ARRAY(SELECT mark FROM targets ORDER BY id)
 FROM subject WHERE channel_type=1 OR peer IS NOT NULL
 "#,
            )
            .bind(q.reader)
            .bind(q.channel)
            .bind(previous)
            .bind(pts)
            .bind(after)
            .bind(PAGE as i64)
            .fetch_one(pool)
            .await?;
            match peer {
                Some(id) => Reply::Direct(id),
                None => Reply::Group(authors.into_iter().zip(marks).collect()),
            }
        }
    };
    reply.validate(q)?;
    Ok(reply)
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
pub(crate) async fn serve(pool: &PgPool, q: ReadWork) -> Result<Vec<u8>> {
    let mut data = vec![1];
    codec().serialize_into(&mut data, &(q, load(pool, q).await?))?;
    Ok(data)
}
#[cfg(feature = "directory-link")]
pub async fn remote(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    q: ReadWork,
) -> Result<Reply> {
    let data = link.read_work(q).await?;
    ensure!(
        data.len() <= 8193 && data.first() == Some(&1),
        "read work unavailable"
    );
    let (echo, answer): (ReadWork, Reply) = codec().deserialize(&data[1..])?;
    ensure!(q == echo, "read work reply mismatch");
    answer.validate(q)?;
    Ok(answer)
}

impl crate::channel::entities::Reads<'_> {
    pub async fn badge(&self, reader: i64, channel: Option<i64>) -> Result<i64> {
        ensure!(channel.is_none_or(|id| id > 0), "invalid badge channel");
        let q = ReadWork {
            reader,
            channel: channel.unwrap_or(0),
            task: ReadTask::Badge,
        };
        q.check()?;
        #[cfg(feature = "directory-link")]
        let answer = match self.remote() {
            Some(link) => remote(link, q).await?,
            None => load(self.pool()?, q).await?,
        };
        #[cfg(not(feature = "directory-link"))]
        let answer = load(self.pool()?, q).await?;
        match answer {
            Reply::Badge(count) => Ok(count),
            _ => anyhow::bail!("invalid badge reply"),
        }
    }
}
