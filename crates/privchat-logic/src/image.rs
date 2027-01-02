//! Regional WAL business records. Logic validates and projects them without
//! a running Msg authority. Keep the archived serde tags and fields stable.
use crate::{
    channel,
    identity::{account, device, login, push, refresh},
    membership, relationship,
};
use anyhow::{Context, Result};
use privchat_internal::timeline::{MessageDeliveryReceiptRecord as Receipt, ReadCursor};
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};

/// Persisted protocol discriminator, checked against the protocol in privchat.
pub use privchat_internal::group_record::SYSTEM_MESSAGE_TYPE;

impl privchat_internal::ports::EmbeddedImage for Image {
    fn rejected() -> Self {
        Self::Rejected
    }

    fn decode_wal(data: &[u8]) -> Result<Self> {
        Ok(serde_json::from_slice(data)?)
    }

    fn batch_boundary(&self) -> bool {
        matches!(self, Self::Account(_) | Self::PlatformSearch { .. })
    }

    fn projection_partition(&self, single_group: bool) -> Result<Option<usize>> {
        match self {
            Self::Rejected => Ok(None),
            _ if single_group => Ok(Some(0)),
            _ => self.partition().map(Some),
        }
    }
}

impl privchat_internal::ports::ProjectionWire for Image {
    fn into_wire(self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&self)?)
    }
}

impl crate::batch::PersistImage for Image {
    async fn persist_image(self, tx: &mut Transaction<'_, Postgres>, slot: i16) -> Result<()> {
        self.record_retired_ids(tx, slot).await?;
        self.persist(tx).await
    }
}

#[derive(Serialize, Deserialize)]
pub enum Image {
    V1(Box<Event>),
    ReadCursor(ReadCursor),
    Delivered(Receipt),
    CreateGroup(Box<channel::CreateGroup>),
    GroupProfile(Box<GroupProfile>),
    Push(Box<push::Push>),
    Account(Box<account::Account>),
    PlatformSearch { enabled: bool, at: i64 },
    Refresh(Box<refresh::Refresh>),
    LoginAudit(login::LoginAudit),
    Device(Box<device::DeviceChange>),
    Relationship(Box<relationship::Relationship>),
    BotFollow(Box<privchat_internal::channel_record::BotFollow>),
    CreateDirect(channel::CreateDirect),
    Membership(membership::Membership),
    Mute {
        channel: i64,
        user: i64,
        until: Option<i64>,
        ts: i64,
    },
    // A business refusal belongs to the same partition as the send, even
    // though it has no timeline position. Rejected remains the legacy no-op.
    SendDenied {
        channel: i64,
        sender: i64,
        membership_version: i64,
    },
    Rejected,
    RepairDirect(channel::RepairDirect),
    Preference(channel::preference::Change),
    GroupJoinNotice(Box<membership::join_notice::GroupJoinNotice>),
}
pub use privchat_internal::timeline::Event;

impl Image {
    pub fn partition(&self) -> Result<usize> {
        let ch = match self {
            Self::V1(e) => e.commit["channel_id"]
                .as_u64()
                .context("missing partition key")?,
            Self::SendDenied { channel, .. } | Self::Mute { channel, .. } => {
                u64::try_from(*channel)?
            }
            Self::GroupJoinNotice(j) => u64::try_from(j.membership.channel)?,
            Self::GroupProfile(p) => u64::try_from(p.channel)?,
            Self::Push(p) => u64::try_from(p.user())?,
            Self::Refresh(r) => u64::try_from(r.user())?,
            Self::LoginAudit(log) => u64::try_from(log.user())?,
            Self::Device(d) => u64::try_from(d.user())?,
            Self::Account(_) | Self::PlatformSearch { .. } => 0,
            Self::Relationship(r) => r.key(),
            Self::Preference(c) => u64::try_from(c.channel)?,
            Self::RepairDirect(c) => u64::try_from(c.channel)?,
            Self::BotFollow(c) => u64::try_from(c.channel)?,
            Self::CreateDirect(c) => u64::try_from(c.channel)?,
            Self::CreateGroup(c) => u64::try_from(c.channel)?,
            Self::Delivered(r) => r.channel_id,
            Self::ReadCursor(c) => u64::try_from(c.channel)?,
            Self::Membership(m) => u64::try_from(m.channel)?,
            Self::Rejected => 0,
        };
        Ok(privchat_internal::timeline::channel_partition(ch))
    }

    /// Called only by the regional projector, before cascading deletes.
    /// The slot cursor and its retired IDs must commit atomically.
    pub async fn record_retired_ids(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        slot: i16,
    ) -> Result<()> {
        let (channel, group, member, entity, device) = match self {
            Self::Membership(m) => {
                let Some(v) = m.retired_versions(tx).await? else {
                    return Ok(());
                };
                (m.channel, v.group, v.member, v.entity, 0)
            }
            Self::Push(command) => match command.as_ref() {
                push::Push::Device {
                    previous: Some((id, _)),
                    next: None,
                    ..
                } => (0, 0, 0, 0, *id),
                _ => return Ok(()),
            },
            _ => return Ok(()),
        };
        crate::timeline::record_retired(tx, slot, (channel, group, member, entity, device)).await
    }

    pub fn position(&self) -> Option<(i64, i64)> {
        match self {
            Self::GroupJoinNotice(j) => j.notice.position(),
            Self::GroupProfile(p) => p.position(),
            Self::V1(e) => e.position(),
            _ => None,
        }
    }
    pub fn validate(&self) -> Result<()> {
        if let Self::GroupJoinNotice(j) = self {
            return j.validate();
        }
        if let Self::GroupProfile(p) = self {
            return p.validate();
        }
        if let Self::Push(p) = self {
            return p.validate();
        }
        if let Self::Refresh(r) = self {
            return r.validate();
        }
        if let Self::LoginAudit(log) = self {
            return log.validate();
        }
        if let Self::Device(d) = self {
            return d.validate();
        }
        if let Self::PlatformSearch { at, .. } = self {
            anyhow::ensure!(*at > 0, "invalid platform setting timestamp");
        }
        if let Self::BotFollow(c) = self { return c.validate(); }
        if let Self::Account(a) = self {
            return a.validate();
        }
        if let Self::Relationship(r) = self {
            return r.validate();
        }
        if let Self::Preference(c) = self {
            return c.validate();
        }
        if let Self::RepairDirect(direct) = self {
            return direct.validate();
        }
        if let Self::CreateDirect(direct) = self {
            return direct.validate();
        }
        if let Self::CreateGroup(group) = self {
            return group.validate();
        }
        if let Self::Delivered(receipt) = self {
            return receipt.validate();
        }
        if let Self::ReadCursor(change) = self {
            return change.validate();
        }
        if let Self::SendDenied {
            channel,
            sender,
            membership_version,
        } = self
        {
            return privchat_internal::timeline::validate_send_denied(
                *channel,
                *sender,
                *membership_version,
            );
        }
        if let Self::Membership(change) = self {
            return change.validate();
        }
        if let Self::V1(e) = self {
            return e.validate();
        }
        Ok(())
    }
    pub async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        self.validate()?;
        match self {
            Self::SendDenied { .. } | Self::Rejected => Ok(()),
            Self::Membership(change) => change.persist(tx).await,
            Self::GroupJoinNotice(j) => {
                j.membership.persist(tx).await?;
                membership::join_notice::check_audience(j, tx).await?;
                persist_event(&j.notice, tx).await
            }
            Self::GroupProfile(p) => persist_profile(p, tx).await,
            Self::Push(p) => push::persist(p, tx).await,
            Self::BotFollow(c) => channel::bot::persist(c,tx).await,
            Self::Account(a) => a.persist(tx).await,
            Self::PlatformSearch { enabled, at } => {
                crate::privacy::persist_search(tx,*enabled,*at).await?;
                Ok(())
            }
            Self::Refresh(r) => r.persist(tx).await,
            Self::LoginAudit(log) => {
                login::persist(log, tx).await?;
                // Only the committed projection may retire a reminder. Planner
                // previews must not consume the pending work.
                if let login::LoginAudit::Notified { id, method, .. } = log {
                    if method == "system" {
                        sqlx::query("DELETE FROM public.privchat_login_notices WHERE log_id=$1")
                            .bind(id)
                            .execute(&mut **tx)
                            .await?;
                    }
                }
                Ok(())
            }
            Self::Device(d) => device::persist(d, tx).await,
            Self::Relationship(r) => relationship::persist(r, tx).await,
            Self::Preference(c) => c.persist(tx).await,
            Self::RepairDirect(direct) => direct.persist(tx).await,
            Self::CreateDirect(direct) => direct.persist(tx).await,
            Self::CreateGroup(group) => group.persist(tx).await,
            Self::ReadCursor(change) => crate::read_cursor::persist(change, tx).await,
            Self::Delivered(receipt) => crate::timeline::delivered(tx, receipt).await,
            Self::Mute {
                channel,
                user,
                until,
                ts,
            } => crate::timeline::mute(tx, *channel, *user, *until, *ts).await,
            Self::V1(e) => persist_event(e, tx).await,
        }
    }

    pub async fn capture(
        tx: &mut Transaction<'_, Postgres>,
        id: i64,
        revoke: Option<(i64, i64, i64)>,
        rename: Option<(String, Option<String>, i64)>,
    ) -> Result<Self> {
        let event = crate::timeline::capture(tx, id, revoke, rename).await?;
        Ok(Self::V1(Box::new(event)))
    }
}

async fn persist_event(event: &Event, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    crate::timeline::persist(event, tx, SYSTEM_MESSAGE_TYPE).await
}

pub use privchat_internal::group_record::{GroupProfile, ProfileNotice};

async fn persist_profile(profile: &GroupProfile, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    crate::profile::ProfileUpdate {
        channel: profile.channel,
        operator: profile.operator,
        previous_name: profile.previous_name.as_str(),
        previous_description: profile.previous_description.as_deref(),
        name: profile.name.as_str(),
        description: profile.description.as_deref(),
        updated_at: profile.updated_at,
        sync_version: profile.sync_version,
    }
    .persist(tx)
    .await?;
    if let Some(ProfileNotice::V1(event)) = profile.notice.as_deref() {
        persist_event(event, tx).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archived_group_images_keep_their_shape() -> Result<()> {
        // Literal inputs catch incompatible changes to the serde tags and field names.
        for raw in [
            r#"{"Membership":{"channel":17,"user":22,"ts":1000,"version":5,"pts":8,"owner":11,"prior_role":null,"group_version":7,"change":{"Approve":{"request":"j1","handler":11,"at":"1970-01-01T00:00:01Z"}}}}"#,
            r#"{"Membership":{"channel":17,"user":22,"ts":1000,"version":5,"pts":8,"owner":11,"prior_role":null,"group_version":null,"change":{"Application":{"Reject":{"request":"j1","handler":11,"reason":null,"at":"1970-01-01T00:00:01Z"}}}}}"#,
            r#"{"GroupProfile":{"channel":17,"operator":11,"previous_name":"g","previous_description":null,"name":"g","description":"new","updated_at":1000,"sync_version":8,"notice":null}}"#,
        ] {
            let image: Image = serde_json::from_str(raw)?;
            image.validate()?;
            assert_eq!(
                serde_json::to_value(image)?,
                serde_json::from_str::<serde_json::Value>(raw)?
            );
        }
        let old: Image = serde_json::from_str(
            r#"{"Membership":{"channel":17,"user":22,"ts":1000,"version":5,"pts":8,"owner":11,"prior_role":2,"change":"Leave"}}"#,
        )?;
        old.validate()?;
        Ok(())
    }
}
