use super::PrivchatSessionHandler;
use anyhow::{ensure, Context, Result};
use bytes::{BufMut, Bytes, BytesMut};
use msgtrans::*;
use privchat_internal::gate_sessions::{self as port, Routes};
use privchat_internal::*;
use std::{
    sync::{Arc, Weak},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

/// Only for RPCs rejected before dispatch. Never send a synthetic success
/// or copy database/consensus error text into the client response.
fn unavailable_rpc(binding: &Option<Binding>) -> Result<Bytes> {
    let payload = privchat_protocol::encode_message(&privchat_protocol::RpcResponse {
        code: privchat_protocol::ErrorCode::ServiceUnavailable.code() as i32,
        message: "Regional read barrier unavailable".into(),
        data: None,
    })?;
    response(binding, payload.into())
}

#[test]
fn unavailable_rpc_preserves_gate_binding_and_has_no_success_payload() -> Result<()> {
    let binding = Binding {
        generation: 7,
        user: 12,
        device: "device".into(),
        epoch: 19,
    };
    for expected in [None, Some(binding)] {
        let (actual, body) = split_response(unavailable_rpc(&expected)?)?;
        assert_eq!(actual, expected);
        let rpc = privchat_protocol::decode_message::<privchat_protocol::RpcResponse>(&body)?;
        assert_eq!(rpc.code, 3);
        assert!(rpc.data.is_none());
    }
    Ok(())
}

use crate::regional::ingress::wire_refusal;

#[test]
fn wire_refusal_echoes_only_sequence_and_binding() -> Result<()> {
    use privchat_protocol::ErrorCode;
    let binding = Some(Binding {
        generation: 4,
        user: 23,
        device: "device".into(),
        epoch: 17,
    });
    for code in [
        ErrorCode::GroupMuted,
        ErrorCode::MemberMuted,
        ErrorCode::ServiceUnavailable,
    ] {
        let (owner, bytes) = split_response(wire_refusal(&binding, 19, code)?)?;
        let reply: privchat_protocol::protocol::SendMessageResponse =
            privchat_protocol::decode_message(&bytes)?;
        assert_eq!(owner, binding);
        assert_eq!((reply.client_seq, reply.reason_code), (19, code.code()));
        assert_eq!((reply.server_message_id, reply.message_seq), (0, 0));
    }
    Ok(())
}

fn wire_receipt(
    seq: u32,
    channel: u64,
    receipt: crate::regional::PendingReceipt,
) -> privchat_protocol::protocol::SendMessageResponse {
    // Direct SendMessage has no channel type field. Its channel ID is authoritative.
    let matches = channel == receipt.channel;
    privchat_protocol::protocol::SendMessageResponse {
        client_seq: seq,
        reason_code: if matches {
            0
        } else {
            privchat_protocol::ErrorCode::InvalidParams.code()
        },
        server_message_id: if matches { receipt.id } else { 0 },
        message_seq: if matches { receipt.pts as u32 } else { 0 },
    }
}

#[test]
fn pending_wire_receipt_is_bound_to_claim_and_channel() {
    use crate::regional::{submit_view::find_receipt, PendingReceipt};
    let lookup = |sender, device: &str, local| {
        find_receipt(
            vec![PendingReceipt {
                sender: 11,
                device: "phone".into(),
                local: u64::MAX,
                channel: 93,
                kind: 1,
                id: 1007,
                pts: 55,
                timestamp: 123,
            }],
            sender,
            device,
            local,
        )
    };
    assert!(lookup(12, "phone", u64::MAX).is_none());
    assert!(lookup(11, "tablet", u64::MAX).is_none());
    assert!(lookup(11, "phone", 0).is_none());
    assert!(lookup(11, "phone", 1).is_none());
    let reply = |channel| wire_receipt(19, channel, lookup(11, "phone", u64::MAX).unwrap());
    let ok = reply(93);
    assert_eq!(
        (
            ok.client_seq,
            ok.reason_code,
            ok.server_message_id,
            ok.message_seq
        ),
        (19, 0, 1007, 55)
    );
    let conflict = reply(94);
    assert_eq!(
        (
            conflict.client_seq,
            conflict.reason_code,
            conflict.server_message_id,
            conflict.message_seq
        ),
        (19, privchat_protocol::ErrorCode::InvalidParams.code(), 0, 0)
    );
}

pub(super) struct Preflight {
    moderation: Option<directory_agent::View>,
    trace_id: uuid::Uuid,
    deadline: Option<Instant>,
    wire_send: bool,
    pub(super) timed_arrival: Option<Instant>,
    backend: Arc<PrivchatSessionHandler>,
    routes: Arc<dyn Routes>,
    link: SessionId,
    origin: Origin,
    retired: CancellationToken,
}

impl Preflight {
    async fn moderation_check(
        &self,
        candidate: crate::regional::pending_mute::Candidate,
        device: &str,
        local: u64,
        legacy: Option<&str>,
    ) -> Result<Option<privchat_protocol::ErrorCode>> {
        if let Some(view) = &self.moderation {
            let remote = directory_link::moderation::Remote {
                view,
                trace: self.trace_id,
            };
            return candidate
                .deny_unclaimed(&remote, device, local, legacy)
                .await;
        }
        let embedded = privchat_logic::moderation::Reads(self.backend.message_repository.pool());
        candidate
            .deny_unclaimed(&embedded, device, local, legacy)
            .await
    }

    async fn wire_barrier(
        &self,
        id: SessionId,
        payload: &Bytes,
    ) -> Result<Option<privchat_protocol::protocol::SendMessageResponse>> {
        use crate::regional::{barrier, submit_view};
        use privchat_protocol::protocol::SendMessageRequest;
        let Some(binding) = self.origin.binding.as_ref() else {
            return barrier().await.map(|_| None);
        };
        let receipts = submit_view::wire_ingress(binding.user).await?;
        if receipts.is_empty() {
            return Ok(None);
        }
        let request: SendMessageRequest = privchat_protocol::decode_message(payload)
            .map_err(|_| anyhow::anyhow!("invalid direct send"))?;
        let (seq, channel, from, local) = (
            request.client_seq,
            request.channel_id,
            request.from_uid,
            request.local_message_id,
        );
        drop(request);
        let Some(receipt) =
            submit_view::find_receipt(receipts, binding.user, &binding.device, local)
        else {
            return barrier().await.map(|_| None);
        };
        let info = self
            .backend
            .auth_session_manager
            .get_session_info(&id)
            .await
            .context("missing send session")?;
        let (user, device) = super::SendMessageHandler::resolve_authenticated_sender(
            Some((info.user_id, info.device_id)),
            from,
        )
        .map_err(|_| anyhow::anyhow!("invalid direct sender"))?;
        ensure!(
            user == binding.user && device == binding.device,
            "direct session changed"
        );
        submit_view::fence_receipt(
            user,
            &device,
            info.jwt_claims.session_version,
            &self.backend.message_repository,
        )
        .await?;
        Ok(Some(wire_receipt(seq, channel, receipt)))
    }

    async fn pending_wire_refusal(
        &self,
        id: SessionId,
        payload: &Bytes,
    ) -> Option<(u32, privchat_protocol::ErrorCode)> {
        use super::SendMessageHandler;
        use privchat_protocol::{protocol::SendMessageRequest, ErrorCode};
        let binding = self.origin.binding.as_ref()?;
        let pending = crate::regional::pending_mute::for_sender(binding.user)?;
        let request: SendMessageRequest = privchat_protocol::decode_message(payload).ok()?;
        if !pending.matches_channel(request.channel_id) {
            return None;
        }
        let info = self
            .backend
            .auth_session_manager
            .get_session_info(&id)
            .await?;
        let (user, device) = SendMessageHandler::resolve_authenticated_sender(
            Some((info.user_id, info.device_id)),
            request.from_uid,
        )
        .ok()?;
        if user != binding.user
            || device != binding.device
            || self.backend.binding(id).await != self.origin.binding
        {
            return None;
        }
        let seq = request.client_seq;
        let local = request.local_message_id;
        let key = (local != 0).then(|| SendMessageHandler::client_dedup_key(user, &device, local));
        match self
            .moderation_check(pending, &device, local, key.as_deref())
            .await
        {
            Ok(code) => code.map(|code| (seq, code)),
            Err(_) => Some((seq, ErrorCode::ServiceUnavailable)),
        }
    }

    // Only run inside the admitted virtual session task. Revalidate the
    // original target after the wait, including on successful reads.
    pub(super) async fn check(
        &self,
        id: SessionId,
        rpc: bool,
        payload: &Bytes,
    ) -> Result<Option<crate::regional::submit_view::View>, Bytes> {
        let check = async {
            tokio::select! {
                biased;
                _ = self.retired.cancelled() => Err(Bytes::new()),
                result = self.check_live(id, rpc, payload) => result,
            }
        };
        let Some(end) = self.deadline else {
            return check.await;
        };
        // Only bound pre-dispatch reads. A handed-off write may still commit.
        if Instant::now() >= end {
            return Err(Bytes::new());
        }
        let result = tokio::time::timeout_at(end.into(), check)
            .await
            .map_err(|_| Bytes::new())?;
        if Instant::now() >= end {
            return Err(Bytes::new());
        }
        result
    }

    async fn check_live(
        &self,
        id: SessionId,
        rpc: bool,
        payload: &Bytes,
    ) -> Result<Option<crate::regional::submit_view::View>, Bytes> {
        use privchat_protocol::rpc::routes::sync;
        let request = rpc
            .then(|| {
                privchat_protocol::decode_message::<privchat_protocol::RpcRequest>(payload).ok()
            })
            .flatten();
        let pending = match (&self.origin.binding, request.as_ref()) {
            (Some(b), Some(r)) if r.route == sync::SUBMIT => {
                crate::regional::pending_mute::matching(b.user, &r.body)
            }
            _ => None,
        };
        // Drop the decoded copy of the request body before waiting on Raft.
        let route = request.map(|r| r.route);
        let wire = if self.wire_send {
            self.pending_wire_refusal(id, payload).await
        } else {
            None
        };
        let mut receipt = None;
        let mut muted = None;
        let barrier = match (route.as_deref(), pending) {
            _ if wire.is_some() => Ok(None),
            _ if self.wire_send => self.wire_barrier(id, payload).await.map(|reply| {
                receipt = reply;
                None
            }),
            (Some(sync::SUBMIT), Some((mute, local))) => {
                // Only an authenticated, capability-checked denial can bypass
                // the projection wait. Never dispatch this path as a send.
                let auth = crate::middleware::AuthMiddleware::new(
                    self.backend.auth_session_manager.clone(),
                );
                let user = auth
                    .check_rpc_route(sync::SUBMIT, &id)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|u| u.parse::<u64>().ok());
                if user.is_none()
                    || user != self.origin.binding.as_ref().map(|b| b.user)
                    || self.backend.binding(id).await != self.origin.binding
                {
                    Err(anyhow::anyhow!("mute refusal session changed"))
                } else {
                    let binding = self.origin.binding.as_ref().expect("matched bound session");
                    match self
                        .moderation_check(mute, &binding.device, local, None)
                        .await
                    {
                        Ok(Some(code)) => {
                            muted = Some(code);
                            Ok(None)
                        }
                        // No fast refusal. This path never grants permission.
                        Ok(None) => crate::regional::submit_view::ingress(user).await,
                        Err(error) => Err(error),
                    }
                }
            }
            (Some(sync::SUBMIT), None) => {
                crate::regional::submit_view::ingress(self.origin.binding.as_ref().map(|b| b.user))
                    .await
            }
            (
                Some(sync::GET_DIFFERENCE | sync::GET_CHANNEL_PTS | sync::BATCH_GET_CHANNEL_PTS),
                _,
            ) => Ok(None),
            _ => crate::regional::barrier().await.map(|()| None),
        };
        let binding = self.backend.binding(id).await;
        let current = match &binding {
            Some(b) => self
                .backend
                .connection_manager
                .get_connection_by_session(&id)
                .await
                .is_some_and(|c| c.user_id == b.user && c.device_id == b.device),
            None => true,
        };
        if !current
            || binding != self.origin.binding
            || !self
                .routes
                .delivery_live(id, self.link, &self.origin, false)
        {
            return Err(Bytes::new());
        }
        if let Some(reply) = receipt {
            return Err(privchat_protocol::encode_message(&reply)
                .ok()
                .and_then(|bytes| response(&binding, bytes.into()).ok())
                .unwrap_or_default());
        }
        if let Some((seq, code)) = wire {
            return Err(wire_refusal(&binding, seq, code).unwrap_or_default());
        }
        if let Some(code) = muted {
            let body = privchat_protocol::encode_message(&privchat_protocol::RpcResponse {
                code: code.code() as i32,
                message: code.message().into(),
                data: None,
            });
            return Err(body
                .ok()
                .and_then(|body| response(&binding, body.into()).ok())
                .unwrap_or_default());
        }
        barrier.map_err(|error| {
            tracing::warn!(%error,"regional request refused before dispatch");
            if rpc {
                unavailable_rpc(&binding).unwrap_or_default()
            } else {
                Bytes::new()
            }
        })
    }

    pub(super) async fn close(&self, id: SessionId) {
        self.backend
            .connection_manager
            .force_close_session(id)
            .await;
    }
}

fn dead() -> TransportError {
    TransportError::connection_error("Gate session unavailable", true)
}
pub struct GateDelivery {
    server: Weak<TransportServer>,
    routes: Option<Arc<dyn Routes>>,
}
impl GateDelivery {
    pub(crate) fn local(server: &Arc<TransportServer>) -> Self {
        Self::new(server, None)
    }
    pub(super) fn new(server: &Arc<TransportServer>, routes: Option<Arc<dyn Routes>>) -> Self {
        Self {
            server: Arc::downgrade(server),
            routes,
        }
    }
    async fn remote(
        &self,
        id: SessionId,
        op: u8,
        biz: u8,
        data: Bytes,
    ) -> Result<Bytes, TransportError> {
        let routes = self.routes.as_ref().unwrap();
        let (link, origin, retired) = routes.resolve(id).ok_or_else(dead)?;
        if retired.is_cancelled() || !routes.delivery_live(id, link, &origin, false) {
            return Err(dead());
        }
        let mut buf = BytesMut::with_capacity(10 + data.len());
        buf.put_u8(op);
        buf.put_u64(origin.session);
        buf.put_u8(biz);
        buf.extend_from_slice(&data);
        let server = self.server.upgrade().ok_or_else(dead)?;
        let pending = server.request_with_options(
            link,
            buf.freeze(),
            RequestOptions::new().timeout(Duration::from_secs(12)),
        );
        let result = tokio::select! {
            biased;
            _ = retired.cancelled(), if op != DROP_SESSION => return Err(dead()),
            reply = tokio::time::timeout(Duration::from_secs(12), pending) => {
                reply.map_err(|_| dead())??
            },
        };
        if result.first() != Some(&1)
            || !routes.delivery_live(id, link, &origin, op == DROP_SESSION)
        {
            return Err(dead());
        }
        Ok(result.slice(1..))
    }
    pub async fn send_with_options(
        &self,
        id: SessionId,
        data: Bytes,
        biz: u8,
    ) -> Result<(), TransportError> {
        if self.routes.is_none() {
            self.server
                .upgrade()
                .ok_or_else(dead)?
                .send_with_options(id, data, SendOptions::new().biz_type(biz))
                .await?;
        } else {
            self.remote(id, WRITE, biz, data).await?;
        }
        Ok(())
    }
    pub async fn request_with_options(
        &self,
        id: SessionId,
        data: Bytes,
        biz: u8,
    ) -> Result<Bytes, TransportError> {
        if self.routes.is_none() {
            self.server
                .upgrade()
                .ok_or_else(dead)?
                .request_with_options(id, data, RequestOptions::new().biz_type(biz))
                .await
        } else {
            self.remote(id, REQUEST, biz, data).await
        }
    }
    pub async fn close_session(&self, id: SessionId) -> Result<(), TransportError> {
        if self.routes.is_none() {
            return self
                .server
                .upgrade()
                .ok_or_else(dead)?
                .close_session(id)
                .await;
        }
        self.remote(id, DROP_SESSION, 0, Bytes::new())
            .await
            .map(|_| ())
    }
    pub async fn force_close_session(&self, id: SessionId) -> Result<(), TransportError> {
        if self.routes.is_none() {
            return self
                .server
                .upgrade()
                .ok_or_else(dead)?
                .force_close_session(id)
                .await;
        }
        self.close_session(id).await
    }
}

impl port::Sessions for PrivchatSessionHandler {
    async fn current(&self, id: SessionId) -> (Option<Binding>, bool) {
        let binding = self.binding(id).await;
        let current = match &binding {
            Some(b) => self
                .connection_manager
                .get_connection_by_session(&id)
                .await
                .is_some_and(|c| c.user_id == b.user && c.device_id == b.device),
            None => true,
        };
        (binding, current)
    }

    fn update_peer(&self, id: SessionId, peer: std::net::SocketAddr) {
        if let Some(mut info) = self.peers.get_mut(&id) {
            info.peer_addr = peer;
        }
    }

    async fn dispatch(
        self: Arc<Self>,
        id: SessionId,
        p: Packet,
        reply: Option<Responder>,
        frame: port::Frame,
    ) {
        let port::Frame {
            received,
            trace,
            budget,
            moderation,
            routes,
            link,
            origin: o,
            retired,
        } = frame;
        let arrival = crate::regional::submit_timing::trace_enabled().then_some(received);
        // Session state never retains per-request metadata. A legacy Gate
        // can omit the optional PCFH field, even on a routed link.
        let trace_id = trace
            .map(uuid::Uuid::from_bytes)
            .unwrap_or_else(uuid::Uuid::new_v4);
        if trace.is_none() {
            tracing::debug!(traceId = %trace_id.simple(), "legacy Gate trace context missing");
        }
        // SessionActor awaits this callback serially for every multiplexed
        // client. Never wait for quorum or SQL here, including on overload.
        let preflight = (crate::regional::enabled()
            && p.biz_type() != super::MessageType::PingRequest as u8)
            .then(|| Preflight {
                trace_id,
                moderation,
                deadline: budget.map(|b| received + b.remaining),
                wire_send: p.biz_type() == super::MessageType::SendMessageRequest as u8
                    && reply.is_some(),
                timed_arrival: trace.and(arrival),
                backend: self.clone(),
                routes,
                link,
                origin: o,
                retired,
            });
        self.handle_inbound(
            id,
            p.biz_type(),
            p.payload().clone(),
            reply,
            preflight,
            trace_id,
        )
        .await;
    }
}
