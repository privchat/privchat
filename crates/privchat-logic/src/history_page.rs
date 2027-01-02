//! History reads use one statement snapshot, including authorization and the cursor.
use anyhow::{ensure, Result};
use bincode::Options;
use privchat_protocol::ContentMessageType;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};

const MAX: u64 = 1024 * 1024;
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(MAX)
        .reject_trailing_bytes()
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Request {
    viewer: u64,
    channel: u64,
    anchor: u64,
    around: bool,
    before: u8,
    after: u8,
}

#[derive(Serialize, Deserialize, sqlx::FromRow)]
struct Item {
    message_id: i64,
    channel_id: i64,
    sender_id: i64,
    pts: i64,
    content: String,
    message_type: i16,
    metadata: String,
    reply_to_message_id: Option<i64>,
    created_at: i64,
    revoked: bool,
    revoked_at: Option<i64>,
    revoked_by: Option<i64>,
}

#[derive(Serialize, Deserialize)]
struct Window {
    head: Option<(i64, i64)>,
    more_before: bool,
    more_after: bool,
    items: Vec<Item>,
}

pub struct Page {
    pub head: Option<(i64, i64)>,
    pub more_before: bool,
    pub more_after: bool,
    pub before: Vec<Value>,
    pub anchor: Option<Value>,
    pub after: Vec<Value>,
}

impl Request {
    pub fn older(viewer: u64, channel: u64, cursor: Option<u64>, limit: u8) -> Self {
        Self {
            viewer,
            channel,
            anchor: cursor.unwrap_or(0),
            around: false,
            before: limit,
            after: 0,
        }
    }
    pub fn around(viewer: u64, channel: u64, anchor: u64, before: u8, after: u8) -> Self {
        Self {
            viewer,
            channel,
            anchor,
            around: true,
            before,
            after,
        }
    }
    fn check(self) -> Result<()> {
        ensure!(
            self.viewer > 0
                && self.channel > 0
                && [self.viewer, self.channel, self.anchor]
                    .iter()
                    .all(|&n| n <= i64::MAX as u64)
                && if self.around {
                    self.anchor > 0 && self.before <= 50 && self.after <= 50
                } else {
                    (1..=100).contains(&self.before) && self.after == 0
                },
            "invalid history window"
        );
        Ok(())
    }
    async fn load(self, pool: &PgPool) -> Result<Option<Window>> {
        // LEFT JOIN preserves an authorized empty page. The two index walks
        // are bounded independently, even for a channel with millions of rows.
        let rows=sqlx::query(r#"
            WITH pivot AS MATERIALIZED (
                SELECT c.server_latest_message_pts,c.server_latest_message_id, COALESCE(a.created_at,9223372036854775807::bigint) AS ts,
                       COALESCE(a.message_id,9223372036854775807::bigint) AS id
                FROM privchat_channels c
                LEFT JOIN privchat_messages a ON $3::bigint<>0 AND a.channel_id=$2 AND a.message_id=$3
                WHERE c.channel_id=$2 AND (
                    (c.channel_type=0 AND $1 IN (c.direct_user1_id,c.direct_user2_id))
                    OR (c.channel_type<>0 AND EXISTS (
                        SELECT 1 FROM privchat_channel_participants p
                        JOIN privchat_group_members gm ON gm.group_id=c.group_id
                            AND gm.user_id=p.user_id AND gm.left_at IS NULL
                        WHERE p.channel_id=$2 AND p.user_id=$1 AND p.left_at IS NULL)))
                AND ($3=0 OR (a.message_id IS NOT NULL AND (NOT $4 OR (NOT a.revoked AND NOT a.deleted))))
            ), history AS NOT MATERIALIZED (
                SELECT message_id,channel_id,sender_id,pts,message_type,content,metadata,
                       reply_to_message_id,created_at,deleted,revoked,revoked_at,revoked_by
                FROM privchat_messages WHERE channel_id=$2
            )
            SELECT a.server_latest_message_pts,a.server_latest_message_id,m.message_id,m.channel_id,m.sender_id,m.pts,m.message_type,
                CASE WHEN m.revoked THEN '' ELSE m.content END AS content,
                CASE WHEN m.revoked THEN '{}' ELSE COALESCE(m.metadata::text,'{}') END AS metadata,
                m.reply_to_message_id,m.created_at,m.revoked,m.revoked_at,m.revoked_by
            FROM pivot a LEFT JOIN LATERAL (
                (SELECT * FROM history WHERE NOT deleted
                    AND (created_at,message_id)<(a.ts,a.id)
                    ORDER BY created_at DESC,message_id DESC LIMIT $5)
                UNION ALL
                (SELECT * FROM history WHERE $4 AND message_id=a.id AND created_at=a.ts)
                UNION ALL
                (SELECT * FROM history WHERE NOT deleted
                    AND (created_at,message_id)>(a.ts,a.id)
                    ORDER BY created_at,message_id LIMIT $6)
            ) m ON true ORDER BY m.created_at,m.message_id
        "#).bind(self.viewer as i64).bind(self.channel as i64).bind(self.anchor as i64)
            .bind(self.around).bind(i64::from(self.before)+i64::from(self.before>0)).bind(i64::from(self.after)+i64::from(self.after>0))
            .fetch_all(pool).await?;
        if rows.is_empty() {
            return Ok(None);
        }
        let pts: Option<i64> = rows[0].try_get("server_latest_message_pts")?;
        let id: Option<i64> = rows[0].try_get("server_latest_message_id")?;
        ensure!(pts.is_some() == id.is_some(), "incomplete channel head");
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            if row.try_get::<Option<i64>, _>("message_id")?.is_some() {
                items.push(<Item as sqlx::FromRow<_>>::from_row(&row)?);
            }
        }
        let split = if self.around {
            items
                .iter()
                .position(|m| m.message_id == self.anchor as i64)
                .ok_or_else(|| anyhow::anyhow!("missing history anchor"))?
        } else {
            items.len()
        };
        let more_before = split > self.before as usize;
        let more_after = items.len() > split + 1 + self.after as usize;
        if more_after {
            items.pop();
        }
        if more_before {
            items.remove(0);
        }
        Ok(Some(Window {
            head: pts.zip(id),
            more_before,
            more_after,
            items,
        }))
    }

    fn project(self, items: Option<Window>) -> Result<Option<Page>> {
        let Some(Window {
            head,
            more_before,
            more_after,
            items,
        }) = items
        else {
            return Ok(None);
        };
        let mut page = Page {
            head,
            more_before,
            more_after,
            before: vec![],
            anchor: None,
            after: vec![],
        };
        let mut last = None;
        for m in items {
            let key = (m.created_at, m.message_id);
            ensure!(
                m.channel_id == self.channel as i64
                    && m.message_id > 0
                    && last.is_none_or(|prev| prev < key),
                "invalid history order or channel"
            );
            last = Some(key);
            let metadata: Value = serde_json::from_str(&m.metadata)?;
            ensure!(
                !m.revoked || (m.content.is_empty() && metadata == json!({})),
                "unredacted history"
            );
            let view = json!({
                "message_id":m.message_id,"channel_id":m.channel_id,"sender_id":m.sender_id,
                "content":m.content,"timestamp":m.created_at,"message_seq":m.pts,
                "message_type":ContentMessageType::from_u32(m.message_type as u32).unwrap_or(ContentMessageType::Text).as_str(),
                "metadata":metadata,"reply_to_message_id":m.reply_to_message_id,
                "revoked":m.revoked,"revoked_at":m.revoked_at,"revoked_by":m.revoked_by
            });
            if m.message_id == self.anchor as i64 {
                ensure!(
                    self.around && !m.revoked && page.anchor.is_none(),
                    "invalid anchor"
                );
                page.anchor = Some(view);
            } else if page.anchor.is_some() {
                page.after.push(view)
            } else {
                page.before.push(view)
            }
        }
        ensure!(
            page.before.len() <= self.before as usize
                && page.after.len() <= self.after as usize
                && page.anchor.is_some() == self.around,
            "invalid history window"
        );
        Ok(Some(page))
    }
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, data: &[u8]) -> Result<Vec<u8>> {
    let req: Request = codec().deserialize(data)?;
    req.check()?;
    Ok(codec().serialize(&(req, req.load(pool).await?))?)
}

impl crate::channel::entities::Reads<'_> {
    pub async fn history_page(&self, request: Request) -> Result<Option<Page>> {
        request.check()?;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            let bytes = remote.history_page(&codec().serialize(&request)?).await?;
            let (echo, items): (Request, Option<Window>) = codec().deserialize(&bytes)?;
            ensure!(echo == request, "history request mismatch");
            return request.project(items);
        }
        let items = request.load(self.pool()?).await?;
        ensure!(
            codec().serialized_size(&(request, &items))? <= MAX,
            "history page too large"
        );
        request.project(items)
    }
}
