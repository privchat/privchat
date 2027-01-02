//! Msg retains transport and timeline access. The Logic lease ends before
//! the task can be claimed again, even if the worker loses its reply.
use super::*;
use privchat_logic::call_store::effects::{remote, Completion, Reply, Request, Task};
use privchat_internal::directory_link::moderation::Remote;

pub(super) async fn notify_user(
    services: &RpcServiceContext,
    user: u64,
    current: CallSnapshot,
) -> anyhow::Result<()> {
    let bytes = state_notification(current)?;
    for connection in services.connection_manager.get_user_connections(user).await {
        let transport = services.connection_manager.transport_server.read().await;
        let Some(server) = transport.as_ref() else {
            anyhow::bail!("Call transport unavailable");
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            server.send_with_options(
                connection.session_id,
                bytes.clone().into(),
                MessageType::RpcRequest as u8,
            ),
        )
        .await??;
    }
    Ok(())
}
pub(super) async fn send_summary(
    services: &RpcServiceContext,
    call: &CallSnapshot,
    channel_type: u8,
) -> anyhow::Result<u64> {
    let content = json!({"event":"call.ended","call_id":call.call_id,"media_kind":call.media_kind,
                        "duration_ms":call.answered_at_ms.zip(call.ended_at_ms).map(|(a,b)|(b-a).max(0)).unwrap_or(0),"end_reason":call.end_reason});
    let result = services
        .message_service
        .send_message(ServerSendMessageRequest {
            channel_id: call.channel_id,
            sender_id: crate::config::SYSTEM_USER_ID,
            content: content.to_string(),
            message_type: privchat_protocol::ContentMessageType::System,
            metadata: content,
            channel_type,
            recipient_user_ids: call.participants.iter().map(|p| p.user_id).collect(),
            dedup_key: Some(format!("call-summary:{}", call.call_id)),
            attachment_refs_override: None,
        })
        .await?;

    Ok(u64::try_from(result.message_id)?)
}

pub(super) async fn dispatch(
    service: &CallService,
    services: &RpcServiceContext,
) -> anyhow::Result<bool> {
    let view = service
        .push_directory
        .as_ref()
        .and_then(|manager| manager.sessions.view())
        .ok_or_else(|| anyhow::anyhow!("missing Logic effect writer"))?;
    let link = Remote {
        view,
        trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
    };
    let regional = crate::regional::enabled();
    let (lease, task) = match remote(&link, regional, Request::Poll).await? {
        Reply::Idle => return Ok(false),
        Reply::Handled => return Ok(true),
        Reply::Deferred => anyhow::bail!("media task deferred"),
        Reply::Work(lease, task) => (lease, task),
        _ => anyhow::bail!("invalid task"),
    };
    // Never hold the regional read guard while proposing a history message.
    let work = async {
        match task {
            Task::State(users) => {
                for user in users {
                    let answer = {
                        let _read = crate::regional::device_session_view().await?;
                        remote(&link, regional, Request::Visible(lease, user)).await?
                    };
                    match answer {
                        Reply::Visible(Some(snapshot)) => {
                            notify_user(services, user, snapshot).await?
                        }
                        Reply::Visible(None) => continue,
                        _ => anyhow::bail!("unexpected visibility result"),
                    }
                }
                Ok(Completion::Delivered)
            }
            Task::History(call, channel_type) => Ok(Completion::History(
                send_summary(services, &call, channel_type).await?,
            )),
        }
    };
    let result: anyhow::Result<Completion> =
        tokio::time::timeout(std::time::Duration::from_secs(25), work)
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("effect delivery timeout")));
    let completion = result.as_ref().copied().unwrap_or(Completion::Retry);
    remote(&link, regional, Request::Finish(lease, completion)).await?;
    result?;
    Ok(true)
}
