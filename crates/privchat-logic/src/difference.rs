//! One authorized snapshot for durable commits and an optional applied Raft suffix.
use anyhow::{ensure, Result};
use bincode::Options;
use privchat_protocol::rpc::sync::{
    GetDifferenceRequest, GetDifferenceResponse, SenderInfo, ServerCommit,
};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};

const PAGE: u64 = 2 * 1024 * 1024;
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(3 * 1024 * 1024)
        .reject_trailing_bytes()
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Key {
    viewer: i64,
    channel: i64,
    kind: u8,
    after: i64,
    limit: u8,
    target: Option<i64>,
}

#[derive(Serialize, Deserialize, sqlx::FromRow)]
struct Item {
    id: i64,
    pts: i64,
    server_msg_id: i64,
    local_message_id: Option<i64>,
    channel_id: i64,
    channel_type: i16,
    message_type: String,
    content: String,
    server_timestamp: i64,
    sender_id: i64,
    sender_username: Option<String>,
    event_schema_version: Option<i16>,
    canonical_event: Option<Vec<u8>>,
}
#[derive(Serialize, Deserialize)]
struct Page {
    head: i64,
    retained: bool,
    rows: Vec<Item>,
}

#[derive(Debug)]
pub enum Read {
    Missing,
    Resync,
    Page(GetDifferenceResponse),
}

impl Key {
    fn check(self) -> Result<()> {
        ensure!(
            self.viewer > 0
                && self.channel > 0
                && self.after >= 0
                && (1..=100).contains(&self.limit)
                && self.target.is_none_or(|n| n >= 0),
            "invalid difference bounds"
        );
        Ok(())
    }

    async fn load(self, pool: &PgPool, tail: &str) -> Result<Option<Page>> {
        self.check()?;
        ensure!(tail.len() as u64 <= PAGE, "oversized difference tail");
        if tail != "[]" {
            let records: Vec<serde_json::Value> = serde_json::from_str(tail)?;
            let target = self
                .target
                .ok_or_else(|| anyhow::anyhow!("unexpected tail"))?;
            ensure!((1..=32).contains(&records.len()), "invalid tail count");
            let mut last = None;
            for record in records {
                let pts = record["pts"]
                    .as_i64()
                    .ok_or_else(|| anyhow::anyhow!("invalid tail PTS"))?;
                ensure!(
                    record["channel_id"].as_i64() == Some(self.channel)
                        && pts > self.after
                        && pts <= target
                        && last.is_none_or(|n| n == pts - 1),
                    "invalid tail range"
                );
                last = Some(pts);
            }
        }
        // UNION compares the complete database record, including canonical bytea.
        // Bound the durable side before merging. Count collisions before the
        // byte cutoff so it cannot split a pair of conflicting records.
        let data=sqlx::query(r#"WITH visible_difference AS MATERIALIZED (
            SELECT COALESCE($4::bigint,p.current_pts,0) AS head,
                EXISTS(SELECT 1 FROM privchat_commit_log l WHERE l.channel_id=$2 AND l.pts<=$3) AS retained
            FROM privchat_channels c LEFT JOIN privchat_channel_pts p USING(channel_id)
            WHERE c.channel_id=$2 AND (
                (c.channel_type=0 AND $1 IN (c.direct_user1_id,c.direct_user2_id))
                OR (c.channel_type=1 AND EXISTS(SELECT 1 FROM privchat_group_members m
                    WHERE m.group_id=c.group_id AND m.user_id=$1 AND m.left_at IS NULL)))
        )
        SELECT v.head,v.retained,e.id,e.pts,e.server_msg_id,e.local_message_id,e.channel_id,e.channel_type,
            e.message_type,e.content::text AS content,e.server_timestamp,e.sender_id,e.sender_username,
            e.event_schema_version,e.canonical_event,e.copies
        FROM visible_difference v LEFT JOIN LATERAL (
            WITH events AS (
                (SELECT * FROM privchat_commit_log WHERE channel_id=$2 AND pts>$3 AND pts<=v.head
                    ORDER BY pts LIMIT $5)
                UNION
                SELECT * FROM jsonb_populate_recordset(NULL::privchat_commit_log,$6::text::jsonb)
                    WHERE channel_id=$2 AND pts>$3 AND pts<=v.head
            ), bounded AS (
                SELECT *, count(*) OVER (PARTITION BY pts) AS copies,
                    sum(pg_column_size(events)) OVER (ORDER BY pts ROWS UNBOUNDED PRECEDING) AS bytes
                FROM events
            )
            SELECT * FROM bounded WHERE bytes<=2097152 ORDER BY pts LIMIT $5
        ) e ON true ORDER BY e.pts"#)
            .bind(self.viewer).bind(self.channel).bind(self.after).bind(self.target)
            .bind(i64::from(self.limit)).bind(tail)
            .fetch_all(pool).await?;
        let Some(first) = data.first() else {
            return Ok(None);
        };
        let mut page = Page {
            head: first.try_get("head")?,
            retained: first.try_get("retained")?,
            rows: Vec::with_capacity(data.len()),
        };
        for row in data {
            if let Some(copies) = row.try_get::<Option<i64>, _>("copies")? {
                ensure!(copies == 1, "conflicting timeline records");
                page.rows.push(<Item as sqlx::FromRow<_>>::from_row(&row)?);
            }
        }
        Ok(Some(page))
    }

    fn finish(self, page: Option<Page>) -> Result<Read> {
        let Some(page) = page else {
            return Ok(Read::Missing);
        };
        ensure!(
            page.head >= 0
                && self.target.is_none_or(|t| t == page.head)
                && page.rows.len() <= self.limit as usize,
            "invalid difference head"
        );
        if self.after > page.head {
            ensure!(self.target.is_none(), "journal behind client");
            return Ok(Read::Resync);
        }
        if self.after < page.head
            && page
                .rows
                .first()
                .is_none_or(|row| row.pts != self.after + 1)
        {
            ensure!(
                self.target.is_none() && !page.retained,
                "gap in retained timeline"
            );
            return Ok(Read::Resync);
        }
        let mut end = self.after;
        let mut commits = Vec::with_capacity(page.rows.len());
        for r in page.rows {
            ensure!(
                r.channel_id == self.channel
                    && r.channel_type == i16::from(self.kind)
                    && Some(r.pts) == end.checked_add(1)
                    && r.pts <= page.head,
                "invalid difference prefix"
            );
            end = r.pts;
            let sender_id = u64::try_from(r.sender_id)?;
            commits.push(ServerCommit {
                event_id: Some(r.id.try_into()?),
                pts: r.pts as u64,
                server_msg_id: r.server_msg_id.try_into()?,
                local_message_id: r.local_message_id.map(u64::try_from).transpose()?,
                channel_id: self.channel as u64,
                channel_type: self.kind,
                message_type: r.message_type,
                content: serde_json::from_str(&r.content)?,
                server_timestamp: r.server_timestamp,
                sender_id,
                sender_info: r.sender_username.map(|username| SenderInfo {
                    user_id: sender_id,
                    username,
                    nickname: None,
                    avatar_url: None,
                }),
                event_schema_version: r.event_schema_version.map(u16::try_from).transpose()?,
                canonical_event: r.canonical_event,
            });
        }
        Ok(Read::Page(GetDifferenceResponse {
            commits,
            current_pts: page.head as u64,
            has_more: end < page.head,
        }))
    }
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, data: &[u8], planner: bool) -> Result<Vec<u8>> {
    let (key, tail): (Key, &str) = codec().deserialize(data)?;
    ensure!(
        planner || key.target.is_none(),
        "standalone journal refused"
    );
    Ok(codec().serialize(&(key, key.load(pool, tail).await?))?)
}

impl crate::channel::entities::Reads<'_> {
    pub async fn difference(
        &self,
        viewer: u64,
        req: &GetDifferenceRequest,
        tail: Option<(u64, &[serde_json::Value])>,
    ) -> Result<Read> {
        let key = Key {
            viewer: viewer.try_into()?,
            channel: req.channel_id.try_into()?,
            kind: req.channel_type,
            after: req.last_pts.try_into()?,
            limit: req.limit.unwrap_or(100).clamp(1, 100) as u8,
            target: tail.map(|(n, _)| i64::try_from(n)).transpose()?,
        };
        key.check()?;
        let records = serde_json::to_string(tail.map(|(_, v)| v).unwrap_or_default())?;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            let bytes = remote
                .difference(&codec().serialize(&(key, &records))?)
                .await?;
            let (echo, page): (Key, Option<Page>) = codec().deserialize(&bytes)?;
            ensure!(echo == key, "difference response mismatch");
            return key.finish(page);
        }
        let page = key.load(self.pool()?, &records).await?;
        codec().serialized_size(&(key, &page))?;
        key.finish(page)
    }
}
