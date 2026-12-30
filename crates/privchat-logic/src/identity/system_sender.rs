//! Administrative sender discovery and independent point checks before sends.
use anyhow::{ensure, Result};
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

/// Serialize new admin sends with changes to the sender's type. The caller
/// holds this transaction through standalone commit or Raft submission.
pub async fn lock_authorized(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, id: u64) -> Result<bool> {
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
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Page(Vec<Sender>),
    Check(Option<i16>),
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
                Self::Page(n) => n >= 0,
                Self::Check(n) => n > 0,
            },
            "invalid sender ID"
        );
        Ok(())
    }

    async fn read(self, pool: &PgPool) -> Result<Reply> {
        self.validate()?;
        Ok(match self {
            Self::Check(id) => Reply::Check(
                sqlx::query_scalar("SELECT user_type FROM privchat_users WHERE user_id=$1")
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
