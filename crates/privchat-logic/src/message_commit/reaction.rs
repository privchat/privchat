//! Reaction rows and their timeline entry have a single commit boundary.
use super::{append_mutation, AtomicTimelineEventRequest};
use crate::image::Image;
use anyhow::{ensure, Context, Result};
use bincode::Options;
use privchat_protocol::{
    CanonicalTimelineEvent as Event, FlatBufferMessage, ReactionChangeEvent as Change,
    ReactionOperation as Op,
};
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};
use std::collections::BTreeMap;

const MAX: u64 = 3 * 1024 * 1024;
fn codec(n: u64) -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(n)
        .reject_trailing_bytes()
}
#[derive(Serialize, Deserialize, PartialEq, Clone)]
pub enum Action {
    Read,
    Set(String),
    Remove,
}
#[derive(Serialize, Deserialize, PartialEq, Clone)]
pub struct Request {
    pub target: u64,
    pub actor: u64,
    pub message: u64,
    pub action: Action,
}
#[derive(Serialize, Deserialize, Default)]
pub struct Stats {
    pub reactions: BTreeMap<String, Vec<u64>>,
    pub total_count: usize,
}
#[derive(Serialize, Deserialize)]
enum Reply {
    Denied,
    Stats(Stats),
    Unchanged,
    Changed {
        event: i64,
        channel: i64,
        pts: i64,
        kind: u8,
        at: i64,
        emoji: String,
        image: Option<Vec<u8>>,
    },
}
pub enum Outcome {
    Denied,
    Stats(Stats),
    Unchanged,
    Changed(u64, Option<Image>),
}

async fn project(tx: &mut Transaction<'_, Postgres>, change: &Change, at: i64) -> Result<()> {
    let target = i64::try_from(change.target_server_message_id)?;
    let actor = i64::try_from(change.actor_id)?;
    ensure!(
        target > 0 && actor > 0 && at > 0 && (1..=10).contains(&change.emoji.len()),
        "invalid reaction"
    );
    let n = match change.operation {
        Op::Add => sqlx::query(
            "INSERT INTO privchat_message_reactions(message_id,user_id,emoji,created_at,updated_at)
             VALUES($1,$2,$3,$4,$4) ON CONFLICT(message_id,user_id)
             DO UPDATE SET emoji=excluded.emoji,updated_at=excluded.updated_at",
        )
        .bind(target).bind(actor).bind(&change.emoji).bind(at)
        .execute(&mut **tx).await?,
        Op::Remove => sqlx::query(
            "DELETE FROM privchat_message_reactions WHERE message_id=$1 AND user_id=$2 AND emoji=$3",
        )
        .bind(target).bind(actor).bind(&change.emoji)
        .execute(&mut **tx).await?,
    };
    ensure!(n.rows_affected() == 1, "reaction projection diverged");
    Ok(())
}
pub(crate) async fn replay(
    tx: &mut Transaction<'_, Postgres>,
    c: &serde_json::Value,
) -> Result<()> {
    let bytes = hex::decode(
        c["canonical_event"]
            .as_str()
            .and_then(|s| s.strip_prefix("\\x"))
            .context("missing reaction bytes")?,
    )?;
    let Event::ReactionChange(change) = Event::decode_fb(&bytes)? else {
        anyhow::bail!("wrong reaction kind")
    };
    ensure!(c["sender_id"] == change.actor_id, "reaction actor mismatch");
    project(
        tx,
        &change,
        c["server_timestamp"]
            .as_i64()
            .context("missing reaction time")?,
    )
    .await
}
impl Request {
    fn check(&self, method: u8) -> Result<()> {
        ensure!(
            self.actor > 0
                && self.target > 0
                && [self.actor, self.target, self.message]
                    .iter()
                    .all(|id| *id <= i64::MAX as u64),
            "invalid reaction identity"
        );
        ensure!(
            match &self.action {
                Action::Read => method == 124 && self.message == 0,
                _ =>
                    matches!(method, 122 | 123) && self.message != 0 && self.message != self.target,
            },
            "invalid reaction method"
        );
        if let Action::Set(s) = &self.action {
            ensure!((1..=10).contains(&s.len()), "invalid emoji")
        }
        Ok(())
    }
    fn change(&self, emoji: String) -> Change {
        Change {
            target_server_message_id: self.target,
            actor_id: self.actor,
            emoji,
            operation: if self.action == Action::Remove {
                Op::Remove
            } else {
                Op::Add
            },
        }
    }
    async fn apply(&self, tx: &mut Transaction<'_, Postgres>, method: u8) -> Result<Reply> {
        self.check(method)?;
        let target = self.target as i64;
        let actor = self.actor as i64;
        // Match membership writers' lock order, then read fresh membership.
        let channel = sqlx::query_as::<_, (i64, i16, Option<i64>, Option<i64>)>(
            "SELECT c.channel_id,c.channel_type,c.direct_user1_id,c.direct_user2_id
             FROM privchat_channels c JOIN privchat_messages m USING(channel_id)
             WHERE m.message_id=$1 ORDER BY m.created_at DESC LIMIT 1 FOR SHARE OF c",
        )
        .bind(target)
        .fetch_optional(&mut **tx)
        .await?;
        let Some((ch, kind, a, b)) = channel else {
            return Ok(Reply::Denied);
        };
        let member = match kind {
            0 => a == Some(actor) || b == Some(actor),
            1 | 2 => {
                let lookup = if kind == 1 {
                    "SELECT 1 FROM privchat_group_members WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL FOR SHARE"
                } else {
                    "SELECT 1 FROM privchat_channel_participants WHERE channel_id=$1 AND user_id=$2 AND left_at IS NULL FOR SHARE"
                };
                sqlx::query(lookup)
                    .bind(ch)
                    .bind(actor)
                    .fetch_optional(&mut **tx)
                    .await?
                    .is_some()
            }
            _ => false,
        };
        if !member {
            return Ok(Reply::Denied);
        }
        let lock = if method == 124 {
            "SELECT 1 FROM privchat_messages WHERE message_id=$1 AND channel_id=$2 AND NOT deleted AND NOT revoked FOR SHARE"
        } else {
            "SELECT 1 FROM privchat_messages WHERE message_id=$1 AND channel_id=$2 AND NOT deleted AND NOT revoked FOR UPDATE"
        };
        if sqlx::query(lock)
            .bind(target)
            .bind(ch)
            .fetch_optional(&mut **tx)
            .await?
            .is_none()
        {
            return Ok(Reply::Denied);
        }
        if method == 124 {
            let mut stats = Stats::default();
            let rows=sqlx::query_as::<_,(i64,String)>("SELECT user_id,emoji FROM privchat_message_reactions WHERE message_id=$1 ORDER BY created_at,user_id LIMIT 393217").bind(target).fetch_all(&mut **tx).await?;
            ensure!(rows.len() <= 393216, "reaction response too large");
            stats.total_count = rows.len();
            for (user, emoji) in rows {
                stats.reactions.entry(emoji).or_default().push(user as u64)
            }
            return Ok(Reply::Stats(stats));
        }
        let old = sqlx::query_scalar::<_, String>(
            "SELECT emoji FROM privchat_message_reactions WHERE message_id=$1 AND user_id=$2",
        )
        .bind(target)
        .bind(actor)
        .fetch_optional(&mut **tx)
        .await?;
        let emoji = match (&self.action, old) {
            (Action::Set(s), prev) if prev.as_ref() != Some(s) => s.clone(),
            (Action::Remove, Some(s)) => s,
            _ => return Ok(Reply::Unchanged),
        };
        let at = chrono::Utc::now().timestamp_millis();
        let kind = crate::channel::ChannelType::from_i16(kind).to_wire_u8();
        let change = self.change(emoji.clone());
        project(tx, &change, at).await?;
        let req = AtomicTimelineEventRequest {
            server_msg_id: self.message,
            channel_id: ch as u64,
            channel_type: kind,
            event: Event::ReactionChange(change),
            sender_id: self.actor,
            sender_username: Some(format!("user_{actor}")),
            server_timestamp: at,
        };
        let commit = append_mutation(tx, &req, method == 122).await?;
        let event = commit.event_id.context("missing event")? as i64;
        let image = if method == 123 {
            let image = Image::capture(tx, event, None, None).await?;
            image.validate()?;
            Some(serde_json::to_vec(&image)?)
        } else {
            None
        };
        Ok(Reply::Changed {
            event,
            channel: ch,
            kind,
            pts: commit.pts as i64,
            at,
            emoji,
            image,
        })
    }
    fn accept(&self, method: u8, r: Reply) -> Result<Outcome> {
        match r {
            Reply::Denied => Ok(Outcome::Denied),
            Reply::Stats(s) if method == 124 => {
                ensure!(
                    s.total_count == s.reactions.values().map(Vec::len).sum::<usize>(),
                    "invalid reaction count"
                );
                Ok(Outcome::Stats(s))
            }
            Reply::Unchanged if method != 124 => Ok(Outcome::Unchanged),
            Reply::Changed {
                event,
                channel,
                pts,
                kind,
                at,
                emoji,
                image,
            } if method != 124 => {
                ensure!(
                    event > 0
                        && channel > 0
                        && pts > 0
                        && at > 0
                        && (1..=3).contains(&kind)
                        && (1..=10).contains(&emoji.len())
                        && (method == 123) == image.is_some(),
                    "invalid reaction receipt"
                );
                if let Action::Set(s) = &self.action {
                    ensure!(*s == emoji, "reaction mismatch")
                }
                let image = if let Some(data) = image {
                    let img: Image = serde_json::from_slice(&data)?;
                    img.validate()?;
                    let Image::V1(e) = &img else {
                        anyhow::bail!("invalid reaction image")
                    };
                    let canonical = Event::ReactionChange(self.change(emoji));
                    let (ty, content) = canonical.to_legacy_commit(channel as u64, kind)?;
                    let c = &e.commit;
                    ensure!(
                        e.position() == Some((channel, pts))
                            && e.outbox["event_kind"] == 3
                            && c["id"] == event
                            && c["sender_id"] == self.actor
                            && c["server_msg_id"] == self.message
                            && c["channel_type"] == kind
                            && c["server_timestamp"] == at
                            && c["message_type"] == ty
                            && c["content"] == content
                            && c["canonical_event"]
                                == format!("\\x{}", hex::encode(canonical.encode_fb()?))
                            && e.rename.is_none()
                            && e.dedup.is_none()
                            && e.registry.is_none()
                            && e.files.is_empty(),
                        "reaction image mismatch"
                    );
                    Some(img)
                } else {
                    None
                };
                Ok(Outcome::Changed(event as u64, image))
            }
            _ => anyhow::bail!("wrong reaction response"),
        }
    }
}
#[cfg(feature = "directory-link")]
pub(crate) async fn serve(
    tx: &mut Transaction<'_, Postgres>,
    data: &[u8],
    method: u8,
) -> Result<Vec<u8>> {
    let q: Request = codec(64).deserialize(data)?;
    let r = q.apply(tx, method).await?;
    Ok(codec(MAX).serialize(&(q, method, r))?)
}
#[cfg(feature = "directory-link")]
pub(crate) async fn preview(pool: &sqlx::PgPool, data: &[u8], method: u8) -> Result<Vec<u8>> {
    let mut tx = pool.begin().await?;
    let result = serve(&mut tx, data, method).await?;
    tx.rollback().await?;
    Ok(result)
}
impl crate::channel::entities::Reads<'_> {
    pub async fn reaction(&self, q: Request, plan: bool) -> Result<Outcome> {
        let method = if q.action == Action::Read {
            124
        } else if plan {
            123
        } else {
            122
        };
        q.check(method)?;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = &self.remote {
            let grant = if method == 122 {
                Some(remote.view.projection_grant()?)
            } else {
                None
            };
            let bytes = remote.reaction(&codec(64).serialize(&q)?, method).await?;
            let (echo, m, r): (Request, u8, Reply) = codec(MAX).deserialize(&bytes)?;
            ensure!(q == echo && method == m, "reaction echo mismatch");
            if let Some(g) = grant {
                ensure!(
                    remote.view.locally_ready() && g == remote.view.projection_grant()?,
                    "reaction writer changed"
                )
            }
            return q.accept(method, r);
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        let r = q.apply(&mut tx, method).await?;
        codec(MAX).serialized_size(&(&q, method, &r))?;
        let result = q.accept(method, r)?;
        if method == 122 {
            tx.commit().await?
        } else {
            tx.rollback().await?
        }
        Ok(result)
    }
}
