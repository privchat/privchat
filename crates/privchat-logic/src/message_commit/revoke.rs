//! Revoke authorization belongs to the same transaction as the timeline write.
use super::{append_mutation, AtomicTimelineEventRequest};
use crate::image::Image;
use anyhow::{ensure, Context, Result};
use bincode::Options;
use privchat_protocol::FlatBufferMessage;
use privchat_protocol::{CanonicalTimelineEvent, RevokeEvent};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};

const MAX: u64 = 3 * 1024 * 1024;
fn codec(limit: u64) -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(limit)
        .reject_trailing_bytes()
}
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Request {
    admin: bool,
    target: i64,
    channel: i64,
    actor: i64,
    message: i64,
    limit: i64,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    Missing,
    Denied,
    Already,
    Expired,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    channel: i64,
    kind: u8,
    at: i64,
    event: i64,
    pts: i64,
}
#[derive(Serialize, Deserialize)]
enum Reply {
    Refused(Refusal),
    Written(Receipt),
    Planned(Receipt, Vec<u8>),
}
pub struct Accepted {
    pub channel: u64,
    pub kind: u8,
    pub at: i64,
    pub event: u64,
    pub pts: u64,
    pub image: Option<Image>,
}
pub type Outcome = std::result::Result<Accepted, Refusal>;

pub fn recall_allowed_by_time(limit_secs: i64, now_ts: i64, msg_ts: i64) -> bool {
    limit_secs <= 0 || now_ts.saturating_sub(msg_ts) <= limit_secs
}

impl Request {
    pub fn client(target: u64, channel: u64, actor: u64, message: u64, limit: i64) -> Self {
        Self {
            admin: false,
            target: target as i64,
            channel: channel as i64,
            actor: actor as i64,
            message: message as i64,
            limit,
        }
    }
    pub fn admin(target: u64, actor: u64, message: u64) -> Self {
        Self {
            admin: true,
            ..Self::client(target, 0, actor, message, 0)
        }
    }
    fn check(self) -> Result<()> {
        ensure!(
            self.target > 0
                && self.actor > 0
                && self.message > 0
                && self.target != self.message
                && if self.admin {
                    self.channel == 0 && self.limit == 0
                } else {
                    self.channel > 0
                },
            "invalid revoke identity"
        );
        Ok(())
    }
    fn event(self, at: i64) -> CanonicalTimelineEvent {
        CanonicalTimelineEvent::Revoke(RevokeEvent {
            target_server_message_id: self.target as u64,
            revoked_by: self.actor as u64,
            revoked_at: at,
        })
    }
    async fn apply(self, tx: &mut Transaction<'_, Postgres>, plan: bool) -> Result<Reply> {
        self.check()?;
        let channel = if self.admin {
            let Some(id)=sqlx::query_scalar::<_,i64>("SELECT channel_id FROM privchat_messages WHERE message_id=$1 ORDER BY created_at DESC LIMIT 1")
                .bind(self.target).fetch_optional(&mut **tx).await? else{return Ok(Reply::Refused(Refusal::Missing))};
            id
        } else {
            self.channel
        };
        // Membership writers lock the channel first. Use a fresh statement
        // after waiting, so a completed demotion cannot be missed.
        let Some((kind,a,b))=sqlx::query_as::<_,(i16,Option<i64>,Option<i64>)>(
            "SELECT channel_type,direct_user1_id,direct_user2_id FROM privchat_channels WHERE channel_id=$1 FOR UPDATE")
            .bind(channel).fetch_optional(&mut **tx).await? else{return Ok(Reply::Refused(Refusal::Missing))};
        ensure!((0..=2).contains(&kind), "unknown channel type");
        let moderator = if self.admin {
            true
        } else {
            let role=match kind {
                0 => (a==Some(self.actor)||b==Some(self.actor)).then_some(2i16),
                1=>sqlx::query_scalar::<_,i16>("SELECT role FROM privchat_group_members WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL FOR SHARE")
                    .bind(channel).bind(self.actor).fetch_optional(&mut **tx).await?,
                _=>sqlx::query_scalar::<_,i16>("SELECT role FROM privchat_channel_participants WHERE channel_id=$1 AND user_id=$2 AND left_at IS NULL FOR SHARE")
                    .bind(channel).bind(self.actor).fetch_optional(&mut **tx).await?,
            };
            let Some(role) = role else {
                return Ok(Reply::Refused(Refusal::Denied));
            };
            kind == 1 && matches!(role, 0 | 1)
        };
        let Some((sender,created,revoked))=sqlx::query_as::<_,(i64,i64,bool)>(
            "SELECT sender_id,created_at,revoked FROM privchat_messages WHERE channel_id=$1 AND message_id=$2 AND NOT deleted FOR UPDATE")
            .bind(channel).bind(self.target).fetch_optional(&mut **tx).await? else{return Ok(Reply::Refused(Refusal::Missing))};
        if !moderator && sender != self.actor {
            return Ok(Reply::Refused(Refusal::Denied));
        }
        if revoked {
            return Ok(Reply::Refused(Refusal::Already));
        }
        let at = chrono::Utc::now().timestamp_millis();
        if !moderator
            && !recall_allowed_by_time(self.limit, at.div_euclid(1000), created.div_euclid(1000))
        {
            return Ok(Reply::Refused(Refusal::Expired));
        }
        let kind = crate::channel::ChannelType::from_i16(kind).to_wire_u8();
        let request = AtomicTimelineEventRequest {
            server_msg_id: self.message as u64,
            channel_id: channel as u64,
            channel_type: kind,
            event: self.event(at),
            sender_id: self.actor as u64,
            sender_username: Some(format!("user_{}", self.actor)),
            server_timestamp: at,
        };
        let commit = append_mutation(tx, &request, !plan).await?;
        let event = commit.event_id.context("missing revoke event")? as i64;
        let receipt = Receipt {
            channel,
            kind,
            at,
            event,
            pts: commit.pts as i64,
        };
        if !plan {
            return Ok(Reply::Written(receipt));
        }
        let image = Image::capture(tx, event, Some((self.target, at, self.actor)), None).await?;
        image.validate()?;
        Ok(Reply::Planned(receipt, serde_json::to_vec(&image)?))
    }

    fn accept(self, reply: Reply, plan: bool) -> Result<Outcome> {
        let (r, image) = match reply {
            Reply::Refused(reason) => return Ok(Err(reason)),
            Reply::Written(r) if !plan => (r, None),
            Reply::Planned(r, data) if plan => {
                let image: Image = serde_json::from_slice(&data)?;
                image.validate()?;
                let Image::V1(e) = &image else {
                    anyhow::bail!("wrong revoke image")
                };
                let canonical = self.event(r.at);
                let (ty, content) = canonical.to_legacy_commit(r.channel as u64, r.kind)?;
                ensure!(
                    e.revoke == Some((self.target, r.at, self.actor))
                        && e.position() == Some((r.channel, r.pts))
                        && e.commit["id"] == r.event
                        && e.commit["sender_id"] == self.actor
                        && e.commit["server_msg_id"] == self.message
                        && e.commit["channel_type"] == r.kind
                        && e.commit["server_timestamp"] == r.at
                        && e.commit["message_type"] == ty
                        && e.commit["content"] == content
                        && e.commit["canonical_event"]
                            == format!("\\x{}", hex::encode(canonical.encode_fb()?))
                        && e.rename.is_none()
                        && e.registry.is_none()
                        && e.dedup.is_none()
                        && e.files.is_empty(),
                    "revoke event mismatch"
                );
                (r, Some(image))
            }
            _ => anyhow::bail!("wrong revoke mode"),
        };
        ensure!(
            r.channel > 0
                && (self.admin || r.channel == self.channel)
                && r.event > 0
                && r.pts > 0
                && r.at > 0
                && crate::channel::ChannelType::from_wire_u8(r.kind).is_some(),
            "invalid revoke receipt"
        );
        Ok(Ok(Accepted {
            channel: r.channel as u64,
            kind: r.kind,
            at: r.at,
            event: r.event as u64,
            pts: r.pts as u64,
            image,
        }))
    }
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(
    tx: &mut Transaction<'_, Postgres>,
    data: &[u8],
    plan: bool,
) -> Result<Vec<u8>> {
    ensure!(data.len() == 41, "invalid revoke request");
    let q: Request = codec(41).deserialize(data)?;
    let reply = q.apply(tx, plan).await?;
    Ok(codec(MAX).serialize(&(q, plan, reply))?)
}
#[cfg(feature = "directory-link")]
pub(crate) async fn preview(pool: &PgPool, data: &[u8]) -> Result<Vec<u8>> {
    let mut tx = pool.begin().await?;
    let result = serve(&mut tx, data, true).await?;
    tx.rollback().await?;
    Ok(result)
}

impl crate::channel::entities::Reads<'_> {
    pub async fn revoke(&self, q: Request, plan: bool) -> Result<Outcome> {
        q.check()?;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = &self.remote {
            let grant = if plan {
                None
            } else {
                Some(remote.view.projection_grant()?)
            };
            let data = codec(41).serialize(&q)?;
            let bytes = remote.revoke(&data, plan).await?;
            let (echo, mode, reply): (Request, bool, Reply) = codec(MAX).deserialize(&bytes)?;
            ensure!(q == echo && plan == mode, "revoke reply mismatch");
            if let Some(grant) = grant {
                ensure!(
                    remote.view.locally_ready() && grant == remote.view.projection_grant()?,
                    "revoke writer changed"
                );
            }
            return q.accept(reply, plan);
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        let reply = q.apply(&mut tx, plan).await?;
        codec(MAX).serialized_size(&(q, plan, &reply))?;
        let result = q.accept(reply, plan)?;
        if plan {
            tx.rollback().await?
        } else {
            tx.commit().await?
        }
        Ok(result)
    }
}
