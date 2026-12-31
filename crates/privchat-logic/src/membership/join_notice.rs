//! Atomic administrative join. Replay consumes the original notice and audience.
use super::{Change, Membership};
use crate::image::{Event, SYSTEM_MESSAGE_TYPE};
use anyhow::{ensure, Context, Result};
use privchat_protocol::{
    CanonicalTimelineEvent, ContentMessageType, FlatBufferMessage,
    CANONICAL_TIMELINE_EVENT_SCHEMA_V1,
};
use serde::{Deserialize, Serialize};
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
