//! Administrative channel reads. Keep HTTP field selection outside the SQL transaction.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Query {
    Groups(u32, u32),
    Group(i64),
    Channels(u32, u32, Option<i16>, Option<i64>),
    Channel(i64),
    Members(i64, u32, u32),
    Participants(i64, u32, u32),
    UserGroups(i64),
    Stats,
}
#[derive(Debug, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct ChannelRow {
    pub channel_id: i64,
    pub channel_type: i16,
    pub group_id: Option<i64>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub member_count: i32,
    pub last_message_id: Option<i64>,
    pub last_message_at: Option<i64>,
    pub message_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub owner_id: Option<i64>,
    pub owner_username: Option<String>,
    pub owner_display_name: Option<String>,
    pub owner_avatar_url: Option<String>,
}
#[derive(Debug, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Member {
    pub user_id: i64,
    pub role: Option<i16>,
    pub joined_at: i64,
    pub nickname: Option<String>,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
}
#[derive(Debug, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Membership {
    pub channel_id: i64,
    pub group_id: i64,
    pub name: String,
    pub description: Option<String>,
    pub owner_id: i64,
    pub member_count: i32,
    pub role: Option<i16>,
    pub nickname: Option<String>,
    pub joined_at: i64,
}
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    Channels(Vec<ChannelRow>, u32),
    Members(Vec<Member>, u32),
    UserGroups(Vec<Membership>),
    Stats(i64, i64, i64),
}

use Query::*;
impl Query {
    fn page(self) -> Result<(i64, i64)> {
        let (page, size, max) = match self {
            Groups(p, s) | Channels(p, s, ..) | Participants(_, p, s) => (p, s, 100),
            Members(_, p, s) => (p, s, 200),
            _ => (1, 1, 1),
        };
        ensure!(
            page > 0 && (1..=max).contains(&size),
            "invalid catalog page"
        );
        let id = match self {
            Group(id) | Channel(id) | Members(id, ..) | Participants(id, ..) | UserGroups(id) => {
                Some(id)
            }
            Channels(_, _, _, user) => user,
            _ => None,
        };
        ensure!(id.is_none_or(|v| v > 0), "invalid catalog subject");
        Ok((size as i64, i64::from(page - 1) * i64::from(size)))
    }
    fn check(self, reply: &Reply) -> Result<()> {
        let (limit, offset) = self.page()?;
        let len = |total: u32| (i64::from(total) - offset).clamp(0, limit) as usize;
        ensure!(
            match (self, reply) {
                (
                    Groups(..) | Group(_) | Channels(..) | Channel(_),
                    Reply::Channels(rows, total),
                ) =>
                    rows.len() == len(*total)
                        && rows.iter().all(|r| r.channel_id > 0
                            && match self {
                                Groups(..) => r.channel_type == 1,
                                Group(id) =>
                                    *total == 1 && r.channel_type == 1 && r.group_id == Some(id),
                                Channel(id) => *total == 1 && r.channel_id == id,
                                Channels(_, _, kind, _) => kind.is_none_or(|k| r.channel_type == k),
                                _ => false,
                            }),
                (Members(..) | Participants(..), Reply::Members(rows, total)) =>
                    rows.len() == len(*total) && rows.iter().all(|r| r.user_id > 0),
                (UserGroups(_), Reply::UserGroups(rows)) =>
                    rows.iter().all(|r| r.group_id > 0 && r.channel_id > 0),
                (Stats, Reply::Stats(total, active, dissolved)) =>
                    *active >= 0
                        && *dissolved >= 0
                        && *dissolved <= *total
                        && *active <= *total - *dissolved,
                _ => false,
            },
            "invalid catalog response"
        );
        Ok(())
    }
}
async fn load(pool: &PgPool, q: Query) -> Result<Reply> {
    let (limit, offset) = q.page()?;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let result=match q {
        Stats=>{
            let (total,active,dissolved)=sqlx::query_as("SELECT count(c.channel_id), count(c.channel_id) FILTER(WHERE g.status=0),count(c.channel_id) FILTER(WHERE g.status=1)
                FROM privchat_channels c LEFT JOIN privchat_groups g USING(group_id) WHERE c.channel_type=1").fetch_one(&mut *tx).await?;
            Reply::Stats(total,active,dissolved)
        }
        UserGroups(user)=>Reply::UserGroups(sqlx::query_as("SELECT c.channel_id,g.group_id,g.name,g.description,g.owner_id,COALESCE(g.member_count,0) member_count,m.role,m.nickname,m.joined_at
            FROM privchat_group_members m JOIN privchat_groups g USING(group_id) JOIN privchat_channels c USING(group_id)
            WHERE m.user_id=$1 AND m.left_at IS NULL ORDER BY m.joined_at DESC,c.channel_id DESC").bind(user).fetch_all(&mut *tx).await?),
        Members(id,..)|Participants(id,..)=>{
            let profiles=matches!(q,Members(..));
            let (source,order)=if profiles {
                ("privchat_group_members m WHERE m.group_id=$1 AND m.left_at IS NULL","m.role,m.joined_at,m.user_id")
            } else {
                ("(SELECT gm.user_id,gm.role,gm.nickname,gm.joined_at FROM privchat_channels c JOIN privchat_group_members gm USING(group_id)
                    WHERE c.channel_id=$1 AND c.channel_type=1 AND gm.left_at IS NULL
                    UNION ALL SELECT p.user_id,p.role,p.nickname,p.joined_at FROM privchat_channels c JOIN privchat_channel_participants p USING(channel_id)
                    WHERE c.channel_id=$1 AND c.channel_type=0 AND p.left_at IS NULL) m","m.joined_at,m.user_id")
            };
            let total:i64=sqlx::query_scalar(&format!("SELECT count(m.user_id) FROM {source}")).bind(id).fetch_one(&mut *tx).await?;
            let sql=format!("SELECT x.*,u.username,u.display_name,u.avatar_url FROM
                (SELECT m.user_id,m.role,m.nickname,m.joined_at FROM {source} ORDER BY {order} LIMIT $2 OFFSET $3) x
                LEFT JOIN privchat_users u ON $4 AND u.user_id=x.user_id ORDER BY {}",order.replace("m.","x."));
            let rows=sqlx::query_as(&sql).bind(id).bind(limit).bind(offset).bind(profiles).fetch_all(&mut *tx).await?;
            Reply::Members(rows,total.try_into()?)
        }
        _=>{
            let group=matches!(q,Groups(..)|Group(_));
            let (kind,user)=match q { Channels(_,_,k,u)=>(k,u),_=>(group.then_some(1),None) };
            let gid=if let Group(id)=q {Some(id)}else{None};
            let cid=if let Channel(id)=q {Some(id)}else{None};
            let filter="WHERE ($1::smallint IS NULL OR c.channel_type=$1)
                AND ($2::bigint IS NULL OR EXISTS(SELECT 1 FROM privchat_channel_participants p WHERE p.user_id=$2 AND p.channel_id=c.channel_id AND p.left_at IS NULL))
                AND ($3::bigint IS NULL OR c.group_id=$3) AND ($4::bigint IS NULL OR c.channel_id=$4)";
            let sql=format!("SELECT c.channel_id,c.channel_type,c.group_id,g.name,g.description,COALESCE(g.member_count,0) member_count,
                c.last_message_id,c.last_message_at,COALESCE(c.message_count,0) message_count,
                CASE WHEN $7 THEN COALESCE(g.created_at,0) ELSE c.created_at END created_at,
                CASE WHEN $7 THEN COALESCE(g.updated_at,0) ELSE c.updated_at END updated_at,
                g.owner_id,u.username owner_username,u.display_name owner_display_name,u.avatar_url owner_avatar_url
                FROM privchat_channels c LEFT JOIN privchat_groups g USING(group_id)
                LEFT JOIN privchat_users u ON $3::bigint IS NOT NULL AND u.user_id=g.owner_id
                {filter} ORDER BY c.updated_at DESC,c.channel_id DESC LIMIT $5 OFFSET $6");
            let rows=sqlx::query_as(&sql).bind(kind).bind(user).bind(gid).bind(cid).bind(limit).bind(offset).bind(group).fetch_all(&mut *tx).await?;
            let total:i64=if gid.is_some()||cid.is_some(){rows.len() as i64}else{
                sqlx::query_scalar(&format!("SELECT count(c.channel_id) FROM privchat_channels c {filter}"))
                    .bind(kind).bind(user).bind(gid).bind(cid).fetch_one(&mut *tx).await?
            };
            Reply::Channels(rows,total.try_into()?)
        }
    };
    tx.commit().await?;
    q.check(&result)?;
    Ok(result)
}
#[cfg(feature = "directory-link")]
use bincode::Options;
#[cfg(feature = "directory-link")]
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .reject_trailing_bytes()
}
#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, key: &[u8]) -> Result<Vec<u8>> {
    let (q, offset): (Query, u64) = codec().deserialize(key)?;
    let data = codec().serialize(&load(pool, q).await?)?;
    crate::relationship::read::link::fragment(key, &data, offset.try_into()?)
}
impl super::entities::Reads<'_> {
    pub async fn catalog(&self, q: Query, _regional: bool) -> Result<Reply> {
        q.page()?;
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.remote() {
            let grant = link.view.projection_grant()?;
            let mut result = crate::relationship::read::link::Assembly::default();
            loop {
                let key = codec().serialize(&(q, result.data.len() as u64))?;
                let reply = link.catalog(&key, _regional).await?;
                ensure!(
                    link.view.locally_ready() && link.view.projection_grant()? == grant,
                    "catalog lease changed"
                );
                if result.append(&key, &reply)? {
                    break;
                }
            }
            let reply = codec()
                .with_limit(result.data.len() as u64)
                .deserialize(&result.data)?;
            q.check(&reply)?;
            return Ok(reply);
        }
        load(self.pool()?, q).await
    }
}
