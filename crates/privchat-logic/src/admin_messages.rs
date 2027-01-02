//! Service-key administration only. Client visibility is enforced separately by history_page.
use crate::{message_commit::MessageRow, message_read};
use anyhow::{ensure, Result};
use bincode::Options;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub enum Request {
    Page {
        channel: Option<u64>,
        sender: Option<u64>,
        start: Option<i64>,
        end: Option<i64>,
        search: Option<(String, Option<i16>)>,
        page: u32,
        size: u32,
    },
    After {
        channel: u64,
        after: u64,
        limit: u32,
    },
    Detail(u64),
}
fn codec(limit: u64) -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(limit)
        .reject_trailing_bytes()
}
const MAX: u64 = 3 * 1024 * 1024;
pub type Page = (Vec<Value>, u32);

impl Request {
    fn check(&self) -> Result<()> {
        let id = |v: u64| v > 0 && v <= i64::MAX as u64;
        ensure!(
            match self {
                Self::Page {
                    channel,
                    sender,
                    search,
                    page,
                    size,
                    ..
                } =>
                    channel.is_none_or(id)
                        && sender.is_none_or(id)
                        && *page > 0
                        && (1..=100).contains(size)
                        && search
                            .as_ref()
                            .is_none_or(|(text, _)| !text.trim().is_empty()),
                Self::After {
                    channel,
                    after,
                    limit,
                } => id(*channel) && *after <= i64::MAX as u64 && (1..=100).contains(limit),
                Self::Detail(message) => id(*message),
            },
            "invalid admin message request"
        );
        Ok(())
    }

    async fn load(&self, pool: &PgPool) -> Result<Option<Page>> {
        self.check()?;
        let rows = match self {
            Self::Detail(message) => message_read::by_id(pool, *message)
                .await?
                .map(detail)
                .into_iter()
                .collect::<Vec<_>>(),
            Self::After {
                channel,
                after,
                limit,
            } => {
                let Some(rows) =
                    message_read::after(pool, *channel as i64, *after as i64, *limit).await?
                else {
                    return Ok(None);
                };
                rows.into_iter().map(admin_message_json).collect()
            }
            Self::Page {
                channel,
                sender,
                start,
                end,
                search,
                page,
                size,
            } => {
                let mut tx = pool.begin().await?;
                sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
                    .execute(&mut *tx)
                    .await?;
                let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new(
                    "SELECT count(*) FROM privchat_messages m",
                );
                let filter = |q: &mut sqlx::QueryBuilder<'_, sqlx::Postgres>| {
                    q.push(" WHERE TRUE");
                    if let Some(v) = channel {
                        q.push(" AND m.channel_id=").push_bind(*v as i64);
                    }
                    if let Some(v) = sender {
                        q.push(" AND m.sender_id=").push_bind(*v as i64);
                    }
                    if let Some(v) = start {
                        q.push(" AND m.created_at>=").push_bind(*v);
                    }
                    if let Some(v) = end {
                        q.push(" AND m.created_at<=").push_bind(*v);
                    }
                    if let Some((text, kind)) = search {
                        q.push(" AND m.content ILIKE ")
                            .push_bind(format!("%{text}%"));
                        if let Some(v) = kind {
                            q.push(" AND m.message_type=").push_bind(*v);
                        }
                    }
                };
                filter(&mut query);
                let total: i64 = query.build_query_scalar().fetch_one(&mut *tx).await?;
                let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new(if search.is_some() {
                    "SELECT m.message_id,m.channel_id,m.sender_id,m.content,m.message_type,m.created_at FROM privchat_messages m"
                } else {
                    "SELECT m.message_id,m.channel_id,m.sender_id,m.pts,m.local_message_id,m.content,
                    m.message_type,m.metadata,m.reply_to_message_id,m.created_at,m.updated_at,m.deleted,
                    m.deleted_at,m.revoked,m.revoked_at,m.revoked_by,m.read_detail_expires_at,
                    u.username AS sender_username,u.display_name AS sender_display_name,u.avatar_url AS sender_avatar_url
                    FROM privchat_messages m LEFT JOIN privchat_users u ON u.user_id=m.sender_id"
                });
                filter(&mut query);
                query
                    .push(" ORDER BY m.created_at DESC,m.message_id DESC LIMIT ")
                    .push_bind(i64::from(*size))
                    .push(" OFFSET ")
                    .push_bind(i64::from(*page - 1) * i64::from(*size));
                let rows = if search.is_some() {
                    query.build_query_as::<(i64,i64,i64,String,i16,i64)>().fetch_all(&mut *tx).await?.into_iter()
                        .map(|(message_id,channel_id,sender_id,content,message_type,created_at)|serde_json::json!({
                            "message_id":message_id,"channel_id":channel_id,"sender_id":sender_id,"content":content,
                            "message_type":message_type,"created_at":created_at
                        })).collect()
                } else {
                    query
                        .build_query_as::<MessageRow>()
                        .fetch_all(&mut *tx)
                        .await?
                        .into_iter()
                        .map(admin_message_json)
                        .collect()
                };
                tx.commit().await?;
                return Ok(Some((rows, total.try_into()?)));
            }
        };
        let total = rows.len() as u32;
        Ok(Some((rows, total)))
    }
}
#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, data: &[u8]) -> Result<Vec<u8>> {
    ensure!(data.len() <= 8192, "oversized admin message query");
    let request: Request = codec(8192).deserialize(data)?;
    let json = serde_json::to_vec(&request.load(pool).await?)?;
    Ok(codec(MAX).serialize(&(request, json))?)
}

impl crate::channel::entities::Reads<'_> {
    pub async fn admin_messages(&self, request: Request) -> Result<Option<Page>> {
        request.check()?;
        let size = codec(8192).serialized_size(&request)?;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            let bytes = remote
                .admin_messages(&codec(8192).serialize(&request)?)
                .await?;
            ensure!(bytes.len() as u64 <= MAX, "oversized admin message reply");
            let (echo, json): (Request, Vec<u8>) = codec(MAX).deserialize(&bytes)?;
            ensure!(echo == request, "admin message request mismatch");
            let page: Option<Page> = serde_json::from_slice(&json)?;
            if let Some((rows, total)) = &page {
                let limit = match request {
                    Request::Detail(_) => 1,
                    Request::Page { size, .. } => size,
                    Request::After { limit, .. } => limit,
                };
                ensure!(
                    rows.len() <= limit.min(*total) as usize,
                    "invalid admin message count"
                );
                for row in rows {
                    let msg = row["message_id"].as_u64();
                    let channel_id = row["channel_id"].as_u64();
                    ensure!(
                        msg.is_some_and(|id| id > 0)
                            && channel_id.is_some_and(|id| id > 0)
                            && match request {
                                Request::Detail(id) => msg == Some(id),
                                Request::After { channel, .. } => channel_id == Some(channel),
                                Request::Page {
                                    channel, sender, ..
                                } =>
                                    channel.is_none_or(|id| channel_id == Some(id))
                                        && sender
                                            .is_none_or(|id| row["sender_id"].as_u64() == Some(id)),
                            },
                        "invalid admin message row"
                    );
                }
            } else {
                ensure!(
                    matches!(request, Request::After { .. }),
                    "missing admin message page"
                );
            }
            return Ok(page);
        }
        let page = request.load(self.pool()?).await?;
        ensure!(
            size + 8 + serde_json::to_vec(&page)?.len() as u64 <= MAX,
            "oversized admin message reply"
        );
        Ok(page)
    }
}
fn admin_message_json(r: MessageRow) -> serde_json::Value {
    serde_json::json!({
        "message_id": r.message_id as u64,
        "channel_id": r.channel_id as u64,
        "sender_id": r.sender_id as u64,
        "pts": r.pts,
        "local_message_id": r.local_message_id.map(|n| n as u64),
        "content": r.content,
        "message_type": privchat_protocol::ContentMessageType::from_u32(r.message_type as u32).map(|t| t.as_str()).unwrap_or("text"),
        "metadata": r.metadata,
        "reply_to_message_id": r.reply_to_message_id.map(|id| id as u64),
        "created_at": r.created_at,
        "updated_at": r.updated_at,
        "deleted": r.deleted,
        "deleted_at": r.deleted_at,
        "revoked": r.revoked,
        "revoked_at": r.revoked_at,
        "revoked_by": r.revoked_by.map(|id| id as u64),
        "sender_username": r.sender_username,
        "sender_display_name": r.sender_display_name,
        "sender_avatar_url": r.sender_avatar_url,
    })
}

fn detail(m: crate::message::Message) -> Value {
    serde_json::json!({
        "message_id": m.message_id,
        "channel_id": m.channel_id,
        "sender_id": m.sender_id,
        "pts": m.pts,
        "local_message_id": m.local_message_id,
        "content": m.content,
        "message_type": m.message_type.as_u32(),
        "metadata": m.metadata,
        "reply_to_message_id": m.reply_to_message_id,
        "created_at": m.created_at.timestamp_millis(),
        "updated_at": m.updated_at.timestamp_millis(),
        "deleted": m.deleted,
        "deleted_at": m.deleted_at.map(|dt| dt.timestamp_millis()),
        "revoked": m.revoked,
        "revoked_at": m.revoked_at.map(|dt| dt.timestamp_millis()),
        "revoked_by": m.revoked_by,
    })
}
