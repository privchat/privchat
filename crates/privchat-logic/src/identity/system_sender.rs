//! Administrative sender discovery and independent point checks before sends.
use anyhow::{ensure, Result};
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

/// Serialize new admin sends with changes to the sender's type. The caller
/// holds this transaction through standalone commit or Raft submission.
pub async fn lock_authorized(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: u64,
) -> Result<bool> {
    let id = i64::try_from(id)?;
    ensure!(id > 0, "invalid sender ID");
    let allowed: Option<bool> = sqlx::query_scalar(
        "SELECT COALESCE(user_type IN (1,2),false) FROM privchat_users WHERE user_id=$1 FOR SHARE NOWAIT",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(allowed == Some(true))
}

pub(crate) const OWNER_SQL: &str = "SELECT c.channel_id FROM privchat_channels c
         JOIN privchat_users o ON o.user_id=$1 AND o.user_type=0 AND o.status=0
         JOIN privchat_users a ON a.user_id=$2 AND a.user_type=3 AND a.status=0
         WHERE c.channel_type=0 AND c.create_source=$3 AND c.create_source_id=($1::bigint)::text
         AND ((c.direct_user1_id=$1 AND c.direct_user2_id=$2) OR
              (c.direct_user1_id=$2 AND c.direct_user2_id=$1))";

pub async fn owner_channel(
    pool: &PgPool,
    owner: u64,
    assistant: u64,
) -> Result<Option<u64>, sqlx::Error> {
    let id: Option<i64> = sqlx::query_scalar(OWNER_SQL)
        .bind(owner as i64)
        .bind(assistant as i64)
        .bind(crate::relationship::SOURCE)
        .fetch_optional(pool)
        .await?;
    Ok(id.map(|id| id as u64))
}

pub async fn lock_assistant(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner: u64,
    assistant: u64,
    channel: u64,
) -> Result<bool> {
    // Serialize competing welcomes before either claims the dedup key.
    // Two SHARE locks on c would deadlock when the winner advances its head.
    let sql = format!("{OWNER_SQL} FOR NO KEY UPDATE OF c FOR SHARE OF o, a NOWAIT");
    let id: Option<i64> = sqlx::query_scalar(&sql)
        .bind(i64::try_from(owner)?)
        .bind(i64::try_from(assistant)?)
        .bind(crate::relationship::SOURCE)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(id == Some(i64::try_from(channel)?))
}

/// Ordinary pairs may proceed to normal discovery. An assistant pair must
/// never create a new Direct, including when either account is disabled.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Pair {
    Ordinary,
    Denied,
    Provisioned { owner: i64, channel: i64 },
}

async fn pair(pool: &PgPool, left: i64, right: i64) -> Result<Pair> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let assistants: Vec<i64> = sqlx::query_scalar(
        "SELECT user_id FROM privchat_users WHERE user_id IN ($1,$2) AND user_type=3",
    )
    .bind(left)
    .bind(right)
    .fetch_all(&mut *tx)
    .await?;
    let result = match assistants.as_slice() {
        [] => Pair::Ordinary,
        &[assistant] => {
            let owner = if assistant == left { right } else { left };
            let channel = sqlx::query_scalar(OWNER_SQL)
                .bind(owner)
                .bind(assistant)
                .bind(crate::relationship::SOURCE)
                .fetch_optional(&mut *tx)
                .await?;
            channel.map_or(Pair::Denied, |channel| Pair::Provisioned { owner, channel })
        }
        _ => Pair::Denied,
    };
    tx.commit().await?;
    Ok(result)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventTarget {
    System(i64),
    Assistant(i64),
}

const PAGE: usize = 128;
const MAX_BYTES: u64 = 512 * 1024;

#[derive(Debug, Serialize, Deserialize, sqlx::FromRow)]
pub struct Sender {
    pub user_id: i64,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub user_type: i16,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
enum Request {
    Page(i64),
    Check(i64),
    Pair(i64, i64),
    EventTarget(i64, i64),
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Page(Vec<Sender>),
    Check(Option<i16>),
    Pair(Pair),
    EventTarget(Option<EventTarget>),
}

fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_limit(MAX_BYTES)
        .reject_trailing_bytes()
}

impl Request {
    fn validate(self) -> Result<()> {
        ensure!(
            match self {
                Self::EventTarget(channel, sender) => channel > 0 && sender > 0,
                Self::Page(n) => n >= 0,
                Self::Check(n) => n > 0,
                Self::Pair(a, b) => a > 0 && b > 0 && a != b,
            },
            "invalid sender ID"
        );
        Ok(())
    }

    async fn read(self, pool: &PgPool) -> Result<Reply> {
        self.validate()?;
        Ok(match self {
            Self::EventTarget(channel, sender) => {
                // Derive the peer and check the owner in one database snapshot.
                let row = sqlx::query_as::<_,(i64,i16)>(
                    "SELECT /* direct event target */ p.user_id,p.user_type FROM privchat_channels c
                     JOIN privchat_users s ON s.user_id=$2
                     JOIN privchat_users p ON p.user_id=CASE
                       WHEN c.direct_user1_id=$2 THEN c.direct_user2_id
                       WHEN c.direct_user2_id=$2 THEN c.direct_user1_id END
                     WHERE c.channel_id=$1 AND c.channel_type=0 AND p.user_id<>s.user_id
                       AND s.user_type<>1 AND (p.user_type=1 OR
                         (p.user_type=3 AND s.user_type=0 AND p.status=0 AND s.status=0
                          AND c.create_source=$3 AND c.create_source_id=s.user_id::text))"
                ).bind(channel).bind(sender).bind(crate::relationship::SOURCE).fetch_optional(pool).await?;
                Reply::EventTarget(row.map(|(id, kind)| {
                    if kind == 1 {
                        EventTarget::System(id)
                    } else {
                        EventTarget::Assistant(id)
                    }
                }))
            }
            Self::Pair(a, b) => Reply::Pair(pair(pool, a, b).await?),
            Self::Check(id) => Reply::Check(
                sqlx::query_scalar("SELECT COALESCE(user_type,0::smallint) FROM privchat_users WHERE user_id=$1")
                    .bind(id)
                    .fetch_optional(pool)
                    .await?,
            ),
            Self::Page(after) => Reply::Page(
                sqlx::query_as(
                    "SELECT user_id,username,display_name,avatar_url,user_type FROM privchat_users
                 WHERE user_type IN (1,2) AND user_id>$1 ORDER BY user_id LIMIT $2",
                )
                .bind(after)
                .bind(PAGE as i64)
                .fetch_all(pool)
                .await?,
            ),
        })
    }

    fn verify(self, reply: &Reply) -> Result<()> {
        match (self, reply) {
            (Self::EventTarget(_, sender), Reply::EventTarget(target)) => {
                if let Some(EventTarget::System(peer) | EventTarget::Assistant(peer)) = target {
                    ensure!(*peer > 0 && *peer != sender, "invalid direct event peer");
                }
                Ok(())
            }
            (Self::Pair(a, b), Reply::Pair(value)) => {
                if let Pair::Provisioned { owner, channel } = value {
                    ensure!(
                        (*owner == a || *owner == b) && *channel > 0,
                        "invalid assistant pair"
                    );
                }
                Ok(())
            }
            (Self::Check(_), Reply::Check(_)) => Ok(()),
            (Self::Page(mut after), Reply::Page(rows)) => {
                ensure!(rows.len() <= PAGE, "oversized sender page");
                for row in rows {
                    ensure!(
                        row.user_id > after && matches!(row.user_type, 1 | 2),
                        "invalid sender page"
                    );
                    after = row.user_id;
                }
                Ok(())
            }
            _ => anyhow::bail!("unexpected sender reply"),
        }
    }
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, data: &[u8]) -> Result<Vec<u8>> {
    let request: Request = codec().deserialize(data)?;
    let mut reply = request.read(pool).await?;
    request.verify(&reply)?;
    // A long avatar URL can make a normal page exceed the transport limit.
    loop {
        match codec().serialize(&(request, &reply)) {
            Ok(bytes) => return Ok(bytes),
            Err(e) => match &mut reply {
                Reply::Page(rows) if rows.len() > 1 => rows.truncate(rows.len() / 2),
                _ => return Err(e.into()),
            },
        }
    }
}

pub struct Reads<'a> {
    pub pool: &'a PgPool,
    #[cfg(feature = "directory-link")]
    pub remote: Option<privchat_internal::directory_link::moderation::Remote<'a>>,
}

impl Reads<'_> {
    async fn query(&self, request: Request) -> Result<Reply> {
        request.validate()?;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = &self.remote {
            let raw = remote.system_sender(&codec().serialize(&request)?).await?;
            let (echo, reply): (Request, Reply) = codec().deserialize(&raw)?;
            ensure!(echo == request, "sender response mismatch");
            request.verify(&reply)?;
            return Ok(reply);
        }
        let reply = request.read(self.pool).await?;
        request.verify(&reply)?;
        Ok(reply)
    }

    pub async fn event_target(&self, channel: u64, sender: u64) -> Result<Option<EventTarget>> {
        let request = Request::EventTarget(channel.try_into()?, sender.try_into()?);
        let Reply::EventTarget(target) = self.query(request).await? else {
            anyhow::bail!("missing event target")
        };
        Ok(target)
    }

    pub async fn pair(&self, left: u64, right: u64) -> Result<Pair> {
        let request = Request::Pair(i64::try_from(left)?, i64::try_from(right)?);
        let Reply::Pair(result) = self.query(request).await? else {
            anyhow::bail!("missing assistant pair")
        };
        Ok(result)
    }

    pub async fn check(&self, id: i64) -> Result<Option<i16>> {
        let Reply::Check(kind) = self.query(Request::Check(id)).await? else {
            anyhow::bail!("missing sender result")
        };
        Ok(kind)
    }

    pub async fn list(&self) -> Result<Vec<Sender>> {
        let mut items = Vec::new();
        let mut after = 0;
        loop {
            let Reply::Page(page) = self.query(Request::Page(after)).await? else {
                anyhow::bail!("missing sender page")
            };
            let Some(last) = page.last() else { break };
            after = last.user_id;
            items.extend(page);
        }
        items.sort_unstable_by_key(|s| (s.user_type, s.user_id));
        Ok(items)
    }
}

#[test]
fn sender_pages_are_ordered_and_only_contain_privileged_accounts() {
    let row = |user_id, user_type| Sender {
        user_id,
        user_type,
        username: None,
        display_name: None,
        avatar_url: None,
    };
    let page = Request::Page(2);
    assert!(page
        .verify(&Reply::Page(vec![row(3, 2), row(4, 1)]))
        .is_ok());
    for rows in [vec![row(2, 1)], vec![row(3, 0)], vec![row(3, 1), row(3, 2)]] {
        assert!(page.verify(&Reply::Page(rows)).is_err());
    }
    assert!(Request::Check(0).validate().is_err());
    assert!(Request::Check(2).verify(&Reply::Page(vec![])).is_err());
}

#[test]
fn pair_reply_is_bound_to_the_requested_accounts() {
    assert!(Request::Pair(4, 4).validate().is_err());
    assert!(Request::Pair(0, 1).validate().is_err());
    let q = Request::Pair(i64::MAX, i64::MAX - 1);
    assert_eq!(codec().serialize(&q).unwrap().len(), 19);
    assert!(q
        .verify(&Reply::Pair(Pair::Provisioned {
            owner: 1,
            channel: 2
        }))
        .is_err());
    assert!(q
        .verify(&Reply::Pair(Pair::Provisioned {
            owner: i64::MAX,
            channel: 0
        }))
        .is_err());
    assert!(q.verify(&Reply::Check(None)).is_err());
}

#[test]
fn event_target_requires_valid_distinct_peer() {
    assert!(Request::EventTarget(0, 1).validate().is_err());
    assert!(Request::EventTarget(3, -1).validate().is_err());
    let request = Request::EventTarget(3, 1);
    for target in [EventTarget::Assistant(1), EventTarget::System(-2)] {
        assert!(request.verify(&Reply::EventTarget(Some(target))).is_err());
    }
    assert!(request.verify(&Reply::Check(Some(1))).is_err());
}
