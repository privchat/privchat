//! Authenticated service reads. Public member projections have their own wire type.
use anyhow::{ensure, Result};
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

const MAX: u64 = 65536;
fn codec(n: u64) -> impl Options {
    bincode::DefaultOptions::new()
        .with_big_endian()
        .with_fixint_encoding()
        .with_limit(n)
        .reject_trailing_bytes()
}
#[derive(Serialize, Deserialize, PartialEq)]
pub enum Query {
    Id(i64),
    Username(String),
    Email(String),
    Phone(String),
    Members(Vec<i64>),
    Related(Vec<i64>, i64, u32),
    Page {
        page: u32,
        size: u32,
        kind: Option<i16>,
        status: Option<i16>,
        search: Option<String>,
    },
    Count,
    Exists(i64),
}
#[derive(Serialize, Deserialize, sqlx::FromRow)]
pub struct Row {
    pub user_id: i64,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub avatar_url: Option<String>,
    pub user_type: i16,
    pub status: i16,
    pub privacy: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_active_at: Option<i64>,
    pub business_system_id: Option<String>,
    pub sync_version: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Member {
    pub user_id: i64,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub user_type: i16,
}
#[derive(Serialize, Deserialize)]
pub enum Answer {
    Rows(Vec<Row>),
    Members(Vec<Member>),
    Page(Vec<Row>, u32),
    Count(i64),
    Exists(bool),
}
const COLUMNS: &str = "SELECT user_id,username,display_name,email,phone,avatar_url,
 coalesce(user_type,0::smallint) AS user_type,coalesce(status,0::smallint) AS status,
 coalesce(privacy_settings,'{}')::text AS privacy,created_at,updated_at,last_active_at,
 business_system_id,sync_version FROM privchat_users ";
const FILTER: &str = "WHERE ($1::smallint IS NULL OR coalesce(user_type,0)=$1)
 AND ($2::smallint IS NULL OR coalesce(status,0)=$2)
 AND ($3::text IS NULL OR username ILIKE $3 OR display_name ILIKE $3)";
impl Query {
    fn validate(&self) -> Result<()> {
        use Query::*;
        match self {
            Id(i) | Exists(i) => ensure!(*i > 0, "invalid account"),
            Members(ids) | Related(ids, ..) => {
                ensure!(
                    !ids.is_empty()
                        && ids.len()
                            <= if matches!(self, Members(_)) {
                                200
                            } else {
                                4096
                            }
                        && ids.iter().all(|i| *i > 0),
                    "invalid account set"
                );
                if let Related(_, since, n) = self {
                    ensure!(*since >= 0 && (1..=200).contains(n), "invalid version page");
                }
            }
            Page { page, size, .. } => {
                ensure!(*page > 0 && (1..=100).contains(size), "invalid page")
            }
            _ => {}
        }
        Ok(())
    }
    async fn load(&self, pool: &PgPool) -> Result<Answer> {
        self.validate()?;
        use Query::*;
        Ok(match self{
 Count=>Answer::Count(sqlx::query_scalar("SELECT count(*) FROM privchat_users").fetch_one(pool).await?),
 Exists(id)=>Answer::Exists(sqlx::query_scalar("SELECT EXISTS(SELECT FROM privchat_users WHERE user_id=$1)").bind(id).fetch_one(pool).await?),
 Members(ids)=>Answer::Members(sqlx::query_as("SELECT user_id,username,display_name,avatar_url,coalesce(user_type,0::smallint) AS user_type FROM privchat_users WHERE user_id=ANY($1) ORDER BY user_id").bind(ids).fetch_all(pool).await?),
 Related(ids,since,n)=>Answer::Rows(sqlx::query_as(&format!("{COLUMNS} WHERE user_id=ANY($1) AND sync_version>$2 ORDER BY sync_version,user_id LIMIT $3")).bind(ids).bind(since).bind(i64::from(*n)).fetch_all(pool).await?),
 Page{page,size,kind,status,search}=>{
 let pattern=search.as_ref().map(|v|format!("%{v}%"));
 let mut tx=pool.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?;
 let count:i64=sqlx::query_scalar(&format!("SELECT count(*) FROM privchat_users {FILTER}")).bind(kind).bind(status).bind(&pattern).fetch_one(&mut *tx).await?;
 let rows=sqlx::query_as(&format!("{COLUMNS}{FILTER} ORDER BY created_at DESC,user_id DESC LIMIT $4 OFFSET $5"))
 .bind(kind).bind(status).bind(pattern).bind(i64::from(*size)).bind(i64::from(page-1)*i64::from(*size)).fetch_all(&mut *tx).await?;
 tx.commit().await?;
 Answer::Page(rows,count.try_into()?)
 }
 Id(id)=>Answer::Rows(sqlx::query_as(&format!("{COLUMNS} WHERE user_id=$1")).bind(id).fetch_all(pool).await?),
 Username(key)|Email(key)|Phone(key)=>{
 let filter=match self{Username(_)=>"lower(username)=lower($1)",Email(_)=>"lower(email)=lower($1)",_=>"phone=$1"};
 Answer::Rows(sqlx::query_as(&format!("{COLUMNS} WHERE {filter} ORDER BY user_id LIMIT 1")).bind(key).fetch_all(pool).await?)
 }
 })
    }
    fn check(&self, answer: &Answer) -> Result<()> {
        use Query::*;
        let valid = match (self, answer) {
            (Count, Answer::Count(n)) => *n >= 0,
            (Exists(_), Answer::Exists(_)) => true,
            (Members(ids), Answer::Members(v)) => {
                v.len() <= ids.len()
                    && v.iter().all(|r| ids.contains(&r.user_id))
                    && v.windows(2).all(|w| w[0].user_id < w[1].user_id)
            }
            (Related(ids, since, limit), Answer::Rows(v)) => {
                v.len() <= *limit as usize
                    && v.iter()
                        .all(|r| ids.contains(&r.user_id) && r.sync_version > *since)
                    && v.windows(2).all(|w| {
                        (w[0].sync_version, w[0].user_id) < (w[1].sync_version, w[1].user_id)
                    })
            }
            (
                Page {
                    page,
                    size,
                    kind,
                    status,
                    ..
                },
                Answer::Page(v, n),
            ) => {
                let remaining =
                    u64::from(*n).saturating_sub(u64::from(page - 1) * u64::from(*size));
                v.len() == remaining.min(u64::from(*size)) as usize
                    && v.iter().all(|r| {
                        r.user_id > 0
                            && kind.is_none_or(|k| r.user_type == k)
                            && status.is_none_or(|s| r.status == s)
                    })
                    && v.windows(2)
                        .all(|w| (w[0].created_at, w[0].user_id) > (w[1].created_at, w[1].user_id))
            }
            (Id(_) | Username(_) | Phone(_) | Email(_), Answer::Rows(v)) => {
                v.len() <= 1
                    && v.iter().all(|r| {
                        r.user_id > 0
                            && match self {
                                Id(i) => r.user_id == *i,
                                Username(k) => r
                                    .username
                                    .as_ref()
                                    .is_some_and(|s| s.to_lowercase() == k.to_lowercase()),
                                Email(k) => r
                                    .email
                                    .as_ref()
                                    .is_some_and(|s| s.to_lowercase() == k.to_lowercase()),
                                Phone(k) => r.phone.as_ref() == Some(k),
                                _ => false,
                            }
                    })
            }
            _ => false,
        };
        ensure!(valid, "invalid account read response");
        Ok(())
    }
}
#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, data: &[u8]) -> Result<Vec<u8>> {
    let q: Query = codec(MAX).deserialize(data)?;
    let result = q.load(pool).await?;
    Ok(codec(MAX * 48).serialize(&(q, result))?)
}
impl crate::channel::entities::Reads<'_> {
    pub async fn accounts(&self, q: Query) -> Result<Answer> {
        q.validate()?;
        ensure!(
            codec(MAX).serialized_size(&q)? <= MAX,
            "account query too large"
        );
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            let data = remote.accounts(&codec(MAX).serialize(&q)?).await?;
            let (echo, result): (Query, Answer) = codec(MAX * 48).deserialize(&data)?;
            ensure!(echo == q, "account read echo mismatch");
            q.check(&result)?;
            return Ok(result);
        }
        let result = q.load(self.pool()?).await?;
        q.check(&result)?;
        Ok(result)
    }
}
