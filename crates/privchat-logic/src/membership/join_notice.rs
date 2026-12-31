//! Atomic administrative join. Replay consumes the original notice and audience.
use super::{Change, Membership};
use crate::image::{Event, SYSTEM_MESSAGE_TYPE};
use crate::{
    image::Image,
    message::Message,
    message_commit::{create_message_in_transaction, AtomicMessageCommitRequest},
};
use anyhow::{ensure, Context, Result};
use privchat_protocol::{
    CanonicalTimelineEvent, ContentMessageType, FlatBufferMessage,
    CANONICAL_TIMELINE_EVENT_SCHEMA_V1,
};
use serde::{Deserialize, Serialize};
use sqlx::{Acquire, PgPool};
use sqlx::{Postgres, Transaction};

#[derive(Serialize, Deserialize)]
pub struct GroupJoinNotice {
    pub membership: Membership,
    pub notice: Event,
}

impl GroupJoinNotice {
    pub fn validate(&self) -> Result<()> {
        let m = &self.membership;
        let e = &self.notice;
        m.validate()?;
        e.validate()?;
        let msg = e.message.as_ref().context("missing join notice")?;
        ensure!(
            matches!(
                m.change,
                Change::Join {
                    role: 2,
                    inviter: None
                }
            ) && m.prior_role.is_none()
                && e.position()
                    == Some((
                        m.channel,
                        m.pts.checked_add(1).context("join PTS overflow")?
                    ))
                && e.commit["channel_type"] == 2
                && e.outbox["channel_type"] == 1
                && e.commit["sender_id"] == 1
                && msg["message_type"] == SYSTEM_MESSAGE_TYPE
                && e.rename.is_none()
                && e.revoke.is_none()
                && e.files.is_empty()
                && e.registry.is_none()
                && e.dedup.is_none()
                && e.recipients.windows(2).all(|pair| pair[0] < pair[1])
                && e.recipients.binary_search(&m.user).is_ok(),
            "invalid group join notice"
        );
        // capture() stores PostgreSQL bytea as hex inside the JSON image.
        // Validate the payload consumed by clients as well as the SQL row.
        let bytes = e.commit["canonical_event"]
            .as_str()
            .and_then(|v| v.strip_prefix("\\x"))
            .context("missing canonical join notice")?;
        let canonical = CanonicalTimelineEvent::decode_fb(&hex::decode(bytes)?)?;
        let CanonicalTimelineEvent::NewMessage(ref event) = canonical else {
            anyhow::bail!("wrong join event kind")
        };
        let (kind, legacy) = canonical.to_legacy_commit(m.channel as u64, 2)?;
        ensure!(
            event.message_type == ContentMessageType::System
                && e.commit["event_schema_version"] == CANONICAL_TIMELINE_EVENT_SCHEMA_V1
                && msg["content"] == event.payload.content
                && e.commit["message_type"] == kind
                && e.commit["content"] == legacy,
            "inconsistent canonical join notice"
        );
        let body: serde_json::Value =
            serde_json::from_str(msg["content"].as_str().context("missing join payload")?)?;
        ensure!(
            body["message_type"] == "system"
                && body["template"] == "system.member_joined"
                && body["refs"].as_array().is_some_and(|refs| refs.len() == 1)
                && body["refs"][0]["type"] == "user"
                && body["refs"][0]["target_id"] == m.user.to_string(),
            "wrong join subject"
        );
        Ok(())
    }

    pub async fn check_audience(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        let (version, members): (i64, Vec<i64>) = sqlx::query_as(
            "SELECT membership_version, ARRAY(SELECT user_id FROM privchat_group_members
              WHERE group_id=$1 AND left_at IS NULL ORDER BY user_id)
             FROM privchat_channels WHERE channel_id=$1 FOR UPDATE",
        )
        .bind(self.membership.channel)
        .fetch_one(&mut **tx)
        .await?;
        ensure!(
            self.notice.outbox["membership_version"] == version
                && members == self.notice.recipients,
            "join notice audience mismatch"
        );
        Ok(())
    }
}

pub fn verify_ids(image: &Image, ids: [i64; 3]) -> Result<()> {
    let Image::GroupJoinNotice(j) = image else {
        anyhow::bail!("unexpected join image")
    };
    j.validate()?;
    ensure!(
        j.membership.channel == ids[0]
            && j.membership.user == ids[1]
            && j.notice.commit["server_msg_id"] == ids[2],
        "mismatched join result"
    );
    Ok(())
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SubjectError {
    #[error("missing join subject")]
    Missing,
    #[error("system user cannot join a group")]
    System,
}

#[cfg(feature = "directory-link")]
pub(crate) fn subject_reply(result: Result<Vec<u8>>) -> Result<Vec<u8>> {
    result.or_else(|error| match error.downcast_ref::<SubjectError>() {
        Some(SubjectError::Missing) => Ok(vec![1, 2]),
        Some(SubjectError::System) => Ok(vec![1, 3]),
        None => Err(error),
    })
}

async fn stage(tx: &mut Transaction<'_, Postgres>, ids: [i64; 3]) -> Result<Option<Image>> {
    let [channel, user, id] = ids;
    ensure!(ids.iter().all(|n| *n > 0), "invalid join identity");
    let (kind, name): (i16, String) = sqlx::query_as(
        "SELECT user_type,COALESCE(display_name,username,'用户'||user_id::text)
         FROM privchat_users WHERE user_id=$1 FOR SHARE",
    )
    .bind(user)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(SubjectError::Missing)?;
    if kind == crate::identity::USER_TYPE_SYSTEM {
        return Err(SubjectError::System.into());
    }
    // Match send lock order. A new snapshot after waiting observes a concurrent join.
    sqlx::query(
        "INSERT INTO privchat_channel_pts(channel_id,current_pts,created_at,updated_at)
        VALUES ($1,0,now_millis(),now_millis()) ON CONFLICT(channel_id) DO NOTHING",
    )
    .bind(channel)
    .execute(&mut **tx)
    .await?;
    sqlx::query("SELECT current_pts FROM privchat_channel_pts WHERE channel_id=$1 FOR UPDATE")
        .bind(channel)
        .fetch_one(&mut **tx)
        .await?;
    let Some(membership) = Membership::plan(
        tx,
        channel,
        user,
        Change::Join {
            role: 2,
            inviter: None,
        },
    )
    .await?
    else {
        return Ok(None);
    };
    membership.persist(tx).await?;
    let content = serde_json::json!({"message_type":"system","template":"system.member_joined",
        "refs":[{"type":"user","target_id":user.to_string(),"text":name}]})
    .to_string();
    let now = chrono::Utc::now();
    let kind = ContentMessageType::System;
    let event = CanonicalTimelineEvent::NewMessage(privchat_protocol::NewMessageEvent {
        message_type: kind,
        payload: privchat_protocol::MessagePayloadEnvelope {
            content: content.clone(),
            metadata: None,
            reply_to_message_id: None,
            mentioned_user_ids: vec![],
            message_source: None,
            links: vec![],
        },
    });
    let message = Message {
        message_id: id as u64,
        channel_id: channel as u64,
        sender_id: 1,
        pts: None,
        local_message_id: None,
        content,
        message_type: kind,
        metadata: serde_json::json!({}),
        reply_to_message_id: None,
        created_at: now,
        updated_at: now,
        deleted: false,
        deleted_at: None,
        revoked: false,
        revoked_at: None,
        revoked_by: None,
        read_detail_expires_at: None,
    };
    let commit = create_message_in_transaction(
        tx,
        AtomicMessageCommitRequest {
            message,
            dedup_key: None,
            client_registry_claim: None,
            attachment_refs: vec![],
            channel_type: 2,
            event,
            sender_username: None,
        },
    )
    .await?;
    let notice = crate::timeline::capture(
        tx,
        commit.event_id.context("missing join event")? as i64,
        None,
        None,
    )
    .await?;
    let joined = GroupJoinNotice { membership, notice };
    joined.validate()?;
    joined.check_audience(tx).await?;
    Ok(Some(Image::GroupJoinNotice(Box::new(joined))))
}

pub async fn standalone(pool: &PgPool, ids: [i64; 3]) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let created = stage(&mut tx, ids).await?.is_some();
    if created {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    Ok(created)
}

pub async fn plan(pool: &PgPool, ids: [i64; 3]) -> Result<Option<Image>> {
    let mut tx = pool.begin().await?;
    let mut preview = tx.begin().await?;
    let image = stage(&mut preview, ids).await?;
    preview.rollback().await?;
    if let Some(image) = &image {
        image.persist(&mut tx).await?;
    }
    tx.rollback().await?;
    Ok(image)
}

#[cfg(feature = "directory-link")]
pub(crate) async fn commit_reply(
    tx: &mut Transaction<'_, Postgres>,
    ids: [i64; 3],
) -> Result<Option<Vec<u8>>> {
    if stage(tx, ids).await?.is_none() {
        return Ok(None);
    }
    let mut reply = vec![1, 1];
    reply.extend_from_slice(&ids[2].to_be_bytes());
    Ok(Some(reply))
}

#[cfg(feature = "directory-link")]
pub async fn plan_reply(pool: &PgPool, ids: [i64; 3]) -> Result<Vec<u8>> {
    let Some(image) = plan(pool, ids).await? else {
        return Ok(vec![1, 0]);
    };
    let mut reply = vec![1, 1];
    serde_json::to_writer(&mut reply, &image)?;
    ensure!(
        reply.len() <= privchat_internal::directory_link::moderation::MAX_COMMIT,
        "oversized join image"
    );
    Ok(reply)
}
