//! PostgreSQL-authoritative group pins. Keep the ACL and mutation under one lock.
use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub actor: i64,
    pub group: i64,
    pub channel: i64,
    pub message: i64,
    pub action: u8,
}
impl Request {
    pub fn valid(self) -> bool {
        self.group > 0
            && self.actor > 0
            && match self.action {
                0 => self.channel == 0 && self.message == 0,
                1 | 2 => self.channel > 0 && self.message > 0,
                _ => false,
            }
    }
}
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    Missing,
    Forbidden,
    Invalid,
    Revoked,
    Removed,
    Pinned(i64, i64),
    List(Vec<(i64, i64, i64, i64)>),
}
impl Reply {
    fn check(&self, q: Request) -> Result<()> {
        ensure!(
            match self {
                Self::Pinned(user, time) => q.action == 1 && *user > 0 && *time > 0,
                Self::Removed => q.action == 2,
                Self::List(rows) =>
                    q.action == 0
                        && rows.len() <= 32765
                        && rows
                            .iter()
                            .all(|&(m, c, u, t)| m > 0 && c > 0 && u > 0 && t > 0)
                        && rows.windows(2).all(|w| (w[0].3, w[0].0) > (w[1].3, w[1].0)),
                Self::Revoked => q.action == 1,
                _ => true,
            },
            "invalid pin response"
        );
        Ok(())
    }
}
async fn run(tx: &mut Transaction<'_, Postgres>, q: Request) -> Result<Reply> {
    ensure!(q.valid(), "invalid pin request");
    let Some((owner,channel))=sqlx::query_as::<_,(i64,i64)>(
      "SELECT g.owner_id,c.channel_id FROM privchat_groups g JOIN privchat_channels c ON c.group_id=g.group_id
       WHERE g.group_id=$1 AND g.status=0 AND c.channel_type=1 FOR SHARE OF g,c")
      .bind(q.group).fetch_optional(&mut **tx).await? else {return Ok(Reply::Missing)};
    let role:Option<i16>=sqlx::query_scalar("SELECT role FROM privchat_group_members WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL FOR SHARE")
      .bind(q.group).bind(q.actor).fetch_optional(&mut **tx).await?;
    if !matches!(role, Some(0..=2)) {
        return Ok(Reply::Forbidden);
    }
    if q.action == 0 {
        let rows = sqlx::query_as(
            "SELECT message_id,channel_id,pinned_by,pinned_at FROM privchat_group_pinned_messages
        WHERE group_id=$1 AND channel_id=$2 ORDER BY pinned_at DESC,message_id DESC LIMIT 32766",
        )
        .bind(q.group)
        .bind(channel)
        .fetch_all(&mut **tx)
        .await?;
        return Ok(Reply::List(rows));
    }
    if role == Some(2) || (role == Some(0)) != (owner == q.actor) {
        return Ok(Reply::Forbidden);
    }
    if q.channel != channel {
        return Ok(Reply::Invalid);
    }
    let messages = sqlx::query_scalar::<_, bool>(
        "SELECT COALESCE(revoked,false) FROM privchat_messages
        WHERE channel_id=$1 AND message_id=$2 AND (NOT deleted OR $3) LIMIT 2 FOR UPDATE",
    )
    .bind(channel)
    .bind(q.message)
    .bind(q.action == 2)
    .fetch_all(&mut **tx)
    .await?;
    let revoked = match messages.as_slice() {
        [] => return Ok(Reply::Missing),
        [v] => *v,
        _ => return Ok(Reply::Invalid),
    };
    if q.action == 1 {
        if revoked {
            return Ok(Reply::Revoked);
        }
        let (by, at) = sqlx::query_as(include_str!("pin_insert.sql"))
            .bind(q.group)
            .bind(q.message)
            .bind(channel)
            .bind(q.actor)
            .bind(chrono::Utc::now().timestamp_millis())
            .fetch_one(&mut **tx)
            .await?;
        return Ok(Reply::Pinned(by, at));
    }
    let by:Option<i64>=sqlx::query_scalar("SELECT pinned_by FROM privchat_group_pinned_messages WHERE group_id=$1 AND message_id=$2 FOR UPDATE")
      .bind(q.group).bind(q.message).fetch_optional(&mut **tx).await?;
    if by == Some(owner) && q.actor != owner {
        return Ok(Reply::Forbidden);
    }
    sqlx::query("DELETE FROM privchat_group_pinned_messages WHERE group_id=$1 AND message_id=$2")
        .bind(q.group)
        .bind(q.message)
        .execute(&mut **tx)
        .await?;
    Ok(Reply::Removed)
}

#[cfg(feature = "directory-link")]
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(1048576)
        .reject_trailing_bytes()
}
#[cfg(feature = "directory-link")]
pub(crate) async fn serve(
    tx: &mut Transaction<'_, Postgres>,
    data: &[u8],
    regional: bool,
) -> Result<Vec<u8>> {
    let q: Request = codec().deserialize(data)?;
    let reply = run(tx, q).await?;
    reply.check(q)?;
    Ok(codec().serialize(&(q, regional, reply))?)
}
impl super::entities::Reads<'_> {
    pub async fn pin(&self, q: Request, regional: bool) -> Result<Reply> {
        ensure!(q.valid(), "invalid pin request");
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.remote() {
            let bytes = link.pin(&codec().serialize(&q)?, regional).await?;
            let (echo, mode, reply): (Request, bool, Reply) = codec().deserialize(&bytes)?;
            ensure!(echo == q && mode == regional, "pin reply mismatch");
            reply.check(q)?;
            return Ok(reply);
        }
        ensure!(!regional, "missing regional Logic");
        let mut tx = self.pool()?.begin().await?;
        let reply = run(&mut tx, q).await?;
        reply.check(q)?;
        tx.commit().await?;
        Ok(reply)
    }
}

#[cfg(all(test, feature = "directory-link"))]
#[test]
fn pin_wire_is_fixed_and_rejects_invalid_scopes() {
    let q = Request {
        actor: 5,
        group: 6,
        channel: 7,
        message: 8,
        action: 1,
    };
    let mut bytes = codec().serialize(&q).unwrap();
    assert_eq!(bytes.len(), 33);
    assert_eq!(&bytes[..8], &5i64.to_be_bytes());
    assert_eq!(codec().deserialize::<Request>(&bytes).unwrap(), q);
    bytes.push(0);
    assert!(codec().deserialize::<Request>(&bytes).is_err());
    assert!(!Request { action: 0, ..q }.valid());
    assert!(!Request { actor: -1, ..q }.valid());
    assert!(!Request { action: 3, ..q }.valid());
    assert!(Reply::Removed.check(q).is_err());
    let list = Request {
        channel: 0,
        message: 0,
        action: 0,
        ..q
    };
    assert!(Reply::List(vec![(1, 7, 5, 1), (2, 7, 5, 1)])
        .check(list)
        .is_err());
    assert!(Reply::List(vec![(2, 7, 5, 1), (1, 7, 5, 1)])
        .check(list)
        .is_ok());
}
