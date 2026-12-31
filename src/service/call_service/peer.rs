//! Signals are private to the call and never pass through the chat timeline.
use super::*;
use store::peer::{self, Fault, Operation, Request};

impl CallService {
    async fn peer_command(
        &self,
        actor: u64,
        device: &str,
        op: Operation,
    ) -> RpcResult<CallPeerEventsResponse> {
        let input = Request {
            actor,
            device: device.into(),
            op,
        };
        let unavailable = || {
            RpcError::from_code(
                privchat_protocol::ErrorCode::ServiceUnavailable,
                "Peer signalling unavailable".into(),
            )
        };
        let result = match std::env::var("PRIVCHAT_REMOTE_CALL_PEER") {
            Ok(v) if v == "1" => {
                let view = self
                    .push_directory
                    .as_ref()
                    .and_then(|manager| manager.session_reader.get())
                    .ok_or_else(unavailable)?;
                let _guard = crate::regional::device_session_view()
                    .await
                    .map_err(|_| unavailable())?;
                let link = privchat_internal::directory_link::moderation::Remote {
                    view,
                    trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
                };
                peer::remote(&link, crate::regional::enabled(), &input)
                    .await
                    .map_err(|_| unavailable())?
            }
            Ok(v) if v != "0" => return Err(unavailable()),
            Err(std::env::VarError::NotUnicode(_)) => return Err(unavailable()),
            _ => {
                let mut tx = self.pool.begin().await.map_err(db)?;
                let runtime = self.runtime_in(&mut tx).await?;
                runtime.enabled()?;
                let result = peer::execute(&mut tx, &runtime.config, input).await;
                if matches!(result, Err(Fault::Storage)) {
                    return Err(unavailable());
                }
                tx.commit().await.map_err(db)?;
                result
            }
        };
        result.map_err(|error| match error {
            Fault::Denied(m) => RpcError::forbidden(m),
            Fault::Invalid(m) => RpcError::validation(m),
            Fault::Missing => RpcError::not_found("Call unavailable"),
            Fault::Storage => unavailable(),
        })
    }
    pub async fn peer_signal(
        &self,
        actor: u64,
        device: &str,
        req: CallPeerSignalRequest,
    ) -> RpcResult<CallPeerEventsResponse> {
        self.peer_command(actor, device, Operation::Signal(req))
            .await
    }
    pub async fn peer_events(
        &self,
        actor: u64,
        device: &str,
        req: CallPeerEventsRequest,
    ) -> RpcResult<CallPeerEventsResponse> {
        self.peer_command(actor, device, Operation::Events(req))
            .await
    }
}
