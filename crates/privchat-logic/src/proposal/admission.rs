//! Shared admission under the caller's ORDER guard. Successful proposals
//! retain all row locks through the apply receipt, including across a batch.
use super::{lock_recipients, send_allowed, ProposalSession};
use crate::{file_upload::lock_bindable, message_commit::unique_file_ids_of};
use privchat_protocol::MediaRef;
use sqlx::{Postgres, Transaction};

pub struct Send<'a> {
    pub channel: i64,
    pub sender: u64,
    pub message: u64,
    pub expected_type: Option<i16>,
    pub pending_head: bool,
    pub device: Option<(uuid::Uuid, i64)>,
    pub attachments: &'a [MediaRef],
}

#[derive(Debug)]
pub enum Decision {
    StaleDevice,
    Denied {
        membership_version: i64,
    },
    InvalidAttachment(u64),
    Accepted {
        channel_type: i16,
        membership_version: i64,
        recipients: Vec<i64>,
    },
}

pub async fn check(
    tx: &mut Transaction<'_, Postgres>,
    request: Send<'_>,
    is_system_user: fn(u64) -> bool,
) -> anyhow::Result<Decision> {
    let sender = request.sender as i64;
    let session = request.device.map(|(device, version)| ProposalSession {
        sender,
        device,
        version,
    });
    let Some((channel_type, membership_version, recipients)) = lock_recipients(
        tx,
        request.channel,
        request.expected_type,
        request.pending_head,
        session,
    )
    .await?
    else {
        return Ok(Decision::StaleDevice);
    };
    if !is_system_user(request.sender)
        && !send_allowed(tx, request.channel, sender, channel_type, &recipients).await?
    {
        return Ok(Decision::Denied { membership_version });
    }
    for file in unique_file_ids_of(request.attachments) {
        if file == 0
            || file > i64::MAX as u64
            || !lock_bindable(tx, file as i64, sender, request.message as i64).await?
        {
            return Ok(Decision::InvalidAttachment(file));
        }
    }
    Ok(Decision::Accepted {
        channel_type,
        membership_version,
        recipients,
    })
}

/// Holds only proposal locks. No business writes are committed by this handle.
#[must_use = "retain the admission locks until the apply receipt"]
pub struct Admission(Transaction<'static, Postgres>);

impl Admission {
    pub async fn begin(pool: &sqlx::PgPool) -> sqlx::Result<Self> {
        Ok(Self(pool.begin().await?))
    }

    pub async fn lock_sender(
        &mut self,
        guard: crate::message_commit::SenderGuard,
        sender: u64,
        channel: u64,
    ) -> Result<(), crate::message_commit::CommitError> {
        guard.lock(&mut self.0, sender, channel).await
    }

    pub async fn authorize(
        &mut self,
        request: Send<'_>,
        is_system_user: fn(u64) -> bool,
    ) -> anyhow::Result<Decision> {
        check(&mut self.0, request, is_system_user).await
    }

    pub async fn position(&mut self, channel: i64) -> anyhow::Result<(i64, i64)> {
        super::next_position(&mut self.0, channel).await
    }

    pub async fn release(self) -> sqlx::Result<()> {
        self.0.rollback().await
    }
}

#[cfg(feature = "test-fixtures")]
impl Admission {
    /// Allow fixtures to inspect uncommitted rows and seed conflicts.
    pub fn fixture_connection(&mut self) -> &mut sqlx::PgConnection {
        &mut self.0
    }
}
