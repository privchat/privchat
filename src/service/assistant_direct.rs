//! Trusted provisioning of an owner/private-assistant Direct. No second session model.
use crate::error::ServerError;
use sqlx::PgPool;

pub use privchat_logic::relationship::SOURCE;

pub async fn guard_relationship_removal(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    a: u64,
    b: u64,
) -> Result<(), ServerError> {
    let permanent = privchat_logic::relationship::command::permanent(tx, a as i64, b as i64)
        .await
        .map_err(|e| ServerError::Database(format!("assistant relationship guard: {e}")))?;
    if permanent {
        return Err(ServerError::Authorization(
            "私人助理与主人的好友关系不可删除或拉黑".into(),
        ));
    }
    Ok(())
}

pub use privchat_logic::identity::system_sender::owner_channel;

pub async fn authorized_pair(
    pool: &PgPool,
    channel: u64,
    a: u64,
    b: u64,
) -> Result<bool, sqlx::Error> {
    Ok(owner_channel(pool, a, b).await? == Some(channel)
        || owner_channel(pool, b, a).await? == Some(channel))
}

pub use privchat_logic::relationship::owner_can_read_detail;

pub async fn ensure(pool: &PgPool, owner: u64, assistant: u64) -> Result<(u64, bool), ServerError> {
    provision(&crate::regional::relationship::Writer::embedded(pool), owner, assistant).await
}

pub(crate) async fn provision(
    writer: &crate::regional::relationship::Writer,
    owner: u64,
    assistant: u64,
) -> Result<(u64, bool), ServerError> {
    if owner == 0
        || assistant == 0
        || owner > i64::MAX as u64
        || assistant > i64::MAX as u64
        || owner == assistant
    {
        return Err(ServerError::Validation(
            "invalid owner/assistant IDs".into(),
        ));
    }
    use privchat_logic::relationship::command::{Action, Outcome};
    match writer
        .change(owner, assistant, Action::ProvisionAssistant)
        .await?
    {
        Outcome::Provisioned(id, created) => Ok((id as u64, created)),
        Outcome::AssistantDenied => Err(ServerError::Authorization(
            "assistant ownership denied".into(),
        )),
        _ => Err(ServerError::Database("invalid assistant outcome".into())),
    }
}

pub async fn received_event(
    pool: &PgPool,
    channel_id: u64,
    server_message_id: u64,
    from_user_id: u64,
    assistant_uid: u64,
    now: i64,
) -> Result<Option<crate::server_event::ServerEvent>, anyhow::Error> {
    if owner_channel(pool, from_user_id, assistant_uid).await? != Some(channel_id) {
        return Ok(None);
    }
    assistant_event(
        channel_id,
        server_message_id,
        from_user_id,
        assistant_uid,
        now,
    )
    .map(Some)
}

fn assistant_event(
    channel_id: u64,
    server_message_id: u64,
    from_user_id: u64,
    assistant_uid: u64,
    now: i64,
) -> anyhow::Result<crate::server_event::ServerEvent> {
    Ok(crate::server_event::ServerEvent::new(
        "assistant.message_received",
        &serde_json::json!({
            "channel_id":channel_id,"server_message_id":server_message_id,
            "from_user_id":from_user_id,"assistant_uid":assistant_uid
        }),
        now,
    )?)
}

pub(crate) struct DirectNotice {
    pub channel: u64,
    pub sender: u64,
    pub message: u64,
    pub pts: u64,
    pub kind: String,
    pub timestamp: i64,
}

impl DirectNotice {
    pub fn spawn(
        self,
        channels: std::sync::Arc<crate::service::ChannelService>,
        client: std::sync::Arc<crate::server_event::ServerEventClient>,
    ) {
        crate::context::spawn_traced(self.dispatch(channels, client));
    }

    pub async fn dispatch(
        self,
        channels: std::sync::Arc<crate::service::ChannelService>,
        client: std::sync::Arc<crate::server_event::ServerEventClient>,
    ) {
        match self.build(&channels.sender_reads()).await {
            Ok(Some(event)) => {
                if let Err(e) = client.send(&event).await {
                    tracing::warn!("direct event delivery failed: {e}");
                }
            }
            Ok(None) => {}
            Err(e) => tracing::warn!("direct event lookup or encoding failed: {e}"),
        }
    }

    async fn build(
        self,
        reads: &privchat_logic::identity::system_sender::Reads<'_>,
    ) -> anyhow::Result<Option<crate::server_event::ServerEvent>> {
        use privchat_logic::identity::system_sender::EventTarget;
        let event = match reads.event_target(self.channel, self.sender).await? {
            None => return Ok(None),
            Some(EventTarget::Assistant(id)) => assistant_event(
                self.channel,
                self.message,
                self.sender,
                id as u64,
                self.timestamp,
            )?,
            Some(EventTarget::System(id)) => {
                crate::server_event::ServerEvent::system_user_message_received(
                    id as u64,
                    self.sender,
                    self.channel,
                    self.message,
                    self.pts,
                    self.kind,
                    self.timestamp,
                )?
            }
        };
        Ok(Some(event))
    }
}
