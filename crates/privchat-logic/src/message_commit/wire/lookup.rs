//! Reads of projected messages only. Authorization and ordering stay with Msg.
use super::WireMessage;
use crate::{message::Message, message_commit, message_read};
use anyhow::{ensure, Result};
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

const MAX_QUERY: u64 = 65536;
const MAX_REPLY: u64 = 3 * 1024 * 1024;
fn codec(limit: u64) -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(limit)
        .reject_trailing_bytes()
}

#[derive(Serialize, Deserialize, PartialEq)]
pub enum Lookup {
    Dedup(String),
    Registry(u64, String, u64),
    Id(u64),
    Position(u64, i64),
    Channel(u64),
    Index(String),
    Page(u64, i64, Option<i64>),
}

#[derive(Serialize, Deserialize)]
struct Row(#[serde(with = "WireMessage")] Message);

#[derive(Serialize, Deserialize)]
enum Answer {
    Rows(Vec<Row>),
    Channel(Option<u64>),
    Index(Option<(u64, i64)>),
}

fn valid(id: u64) -> bool {
    id > 0 && id <= i64::MAX as u64
}

impl Lookup {
    fn validate(&self) -> Result<()> {
        ensure!(
            match self {
                Self::Dedup(k) | Self::Index(k) => !k.is_empty(),
                Self::Registry(user, device, local) =>
                    valid(*user) && *local != 0 && device.chars().count() <= 128,
                Self::Channel(id) | Self::Id(id) => valid(*id),
                Self::Position(id, pts) => valid(*id) && *pts > 0,
                Self::Page(id, n, _) => valid(*id) && (1..=100).contains(n),
            },
            "invalid projected message query"
        );
        ensure!(
            codec(MAX_QUERY).serialized_size(self)? <= MAX_QUERY,
            "oversized message lookup"
        );
        Ok(())
    }

    async fn load(&self, pool: &PgPool) -> Result<Answer> {
        let one = match self {
            Self::Dedup(k) => message_commit::find_message_by_dedup_key(pool, k).await?,
            Self::Registry(user, device, local) => {
                message_commit::find_message_by_client_registry(pool, *user, device, *local).await?
            }
            Self::Id(id) => message_read::by_id(pool, *id).await?,
            Self::Position(channel, pts) => {
                message_read::by_channel_pts(pool, *channel, *pts).await?
            }
            Self::Channel(id) => {
                return Ok(Answer::Channel(message_read::channel_of(pool, *id).await?))
            }
            Self::Index(k) => return Ok(Answer::Index(message_read::dedup(pool, k).await?)),
            Self::Page(channel, n, before) => {
                return Ok(Answer::Rows(
                    message_read::list(pool, *channel, *n, *before)
                        .await?
                        .into_iter()
                        .map(Row)
                        .collect(),
                ))
            }
        };
        Ok(Answer::Rows(one.into_iter().map(Row).collect()))
    }

    fn verify(&self, a: &Answer) -> Result<()> {
        let rows = match (self, a) {
            (Self::Channel(_), Answer::Channel(id)) if id.is_none_or(valid) => return Ok(()),
            (Self::Index(_), Answer::Index(pair)) if pair.is_none_or(|(id, _)| valid(id)) => {
                return Ok(())
            }
            (Self::Index(_) | Self::Channel(_), _) => anyhow::bail!("wrong message index answer"),
            (_, Answer::Rows(rows)) => rows,
            _ => anyhow::bail!("wrong projected message answer"),
        };
        let max = if let Self::Page(_, n, _) = self {
            *n as usize
        } else {
            1
        };
        ensure!(rows.len() <= max, "too many projected messages");
        let mut last = i64::MAX;
        for Row(m) in rows {
            let ts = m.created_at.timestamp_millis();
            ensure!(
                valid(m.message_id)
                    && valid(m.channel_id)
                    && match self {
                        Self::Id(id) => m.message_id == *id,
                        Self::Position(c, p) => m.channel_id == *c && m.pts == Some(*p),
                        Self::Dedup(_) => true,
                        Self::Registry(u, _, n) =>
                            m.sender_id == *u && m.local_message_id == Some(*n),
                        Self::Page(c, _, before) =>
                            m.channel_id == *c
                                && !m.deleted
                                && before.is_none_or(|n| ts < n)
                                && ts <= last,
                        _ => false,
                    },
                "projected message scope mismatch"
            );
            last = ts;
        }
        Ok(())
    }
}

pub(crate) async fn serve(pool: &PgPool, data: &[u8]) -> Result<Vec<u8>> {
    let q: Lookup = codec(MAX_QUERY).deserialize(data)?;
    q.validate()?;
    let a = q.load(pool).await?;
    q.verify(&a)?;
    Ok(codec(MAX_REPLY).serialize(&(q, a))?)
}

impl crate::channel::entities::Reads<'_> {
    async fn lookup(&self, q: Lookup) -> Result<Answer> {
        q.validate()?;
        let answer = if let Some(remote) = self.remote() {
            let reply = remote
                .projected_message(&codec(MAX_QUERY).serialize(&q)?)
                .await?;
            let (echo, a): (Lookup, Answer) = codec(MAX_REPLY).deserialize(&reply)?;
            ensure!(echo == q, "wrong projected message echo");
            a
        } else {
            let answer = q.load(self.pool()?).await?;
            ensure!(
                codec(MAX_REPLY).serialized_size(&(&q, &answer))? <= MAX_REPLY,
                "oversized message reply"
            );
            answer
        };
        q.verify(&answer)?;
        Ok(answer)
    }
    pub async fn projected_one(&self, q: Lookup) -> Result<Option<Message>> {
        ensure!(
            !matches!(q, Lookup::Page(..) | Lookup::Index(_) | Lookup::Channel(_)),
            "expected a message lookup"
        );
        let Answer::Rows(mut rows) = self.lookup(q).await? else {
            anyhow::bail!("missing message answer")
        };
        Ok(rows.pop().map(|r| r.0))
    }
    pub async fn projected_page(
        &self,
        channel: u64,
        limit: i64,
        before: Option<i64>,
    ) -> Result<Vec<Message>> {
        let Answer::Rows(rows) = self.lookup(Lookup::Page(channel, limit, before)).await? else {
            anyhow::bail!("missing page")
        };
        Ok(rows.into_iter().map(|r| r.0).collect())
    }
    pub async fn projected_channel(&self, id: u64) -> Result<Option<u64>> {
        let Answer::Channel(id) = self.lookup(Lookup::Channel(id)).await? else {
            anyhow::bail!("missing channel answer")
        };
        Ok(id)
    }
    pub async fn projected_index(&self, key: &str) -> Result<Option<(u64, i64)>> {
        let Answer::Index(pair) = self.lookup(Lookup::Index(key.into())).await? else {
            anyhow::bail!("missing index answer")
        };
        Ok(pair)
    }
}
