//! One authenticated msgtrans link multiplexes the public sessions of a Gate.
//! Virtual IDs are process-local handles. The (link, public id) association is
//! destroyed on link loss; no application component sees a Gate-local id.
use super::PrivchatSessionHandler;
use anyhow::{ensure, Context, Result};
use bytes::{BufMut, Bytes, BytesMut};
use dashmap::DashMap;
use msgtrans::*;
use privchat_internal::*;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock, Weak,
    },
    time::{Duration, Instant},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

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
    routes: Arc<Routes>,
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
            let remote = directory_link::moderation::Remote { view, trace: self.trace_id };
            return candidate.deny_unclaimed(&remote, device, local, legacy).await;
        }
        let embedded = privchat_logic::moderation::Reads(self.backend.message_repository.pool());
        candidate.deny_unclaimed(&embedded, device, local, legacy).await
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
        match self.moderation_check(pending, &device, local, key.as_deref()).await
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
        let Some(end) = self.deadline else { return check.await };
        // Only bound pre-dispatch reads. A handed-off write may still commit.
        if Instant::now() >= end { return Err(Bytes::new()); }
        let result = tokio::time::timeout_at(end.into(), check).await.map_err(|_| Bytes::new())?;
        if Instant::now() >= end { return Err(Bytes::new()); }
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
                    match self.moderation_check(mute, &binding.device, local, None).await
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
            || !self.routes.delivery_live(id, self.link, &self.origin, false)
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

// Only the link actor enqueues, including during its final disconnect.
// Each queued ID replaces a live virtual session. Refuse new opens under
// backlog, but always accept closes. Never retain payloads in this queue.
const DRAIN_WORKERS: usize = 32;
const DRAIN_BACKLOG: usize = 256;

#[derive(Default)]
struct DrainState {
    workers: usize,
    waiting: std::collections::VecDeque<SessionId>,
}
#[derive(Default)]
struct Retirements {
    tasks: TaskTracker,
    state: Arc<std::sync::Mutex<DrainState>>,
}
impl Retirements {
    fn overloaded(&self) -> bool {
        self.state.lock().unwrap().waiting.len() >= DRAIN_BACKLOG
    }
    fn enqueue<F, Fut>(&self, id: SessionId, cleanup: F)
    where
        F: Fn(SessionId) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut state = self.state.lock().unwrap();
        if state.workers == DRAIN_WORKERS {
            state.waiting.push_back(id);
            return;
        }
        state.workers += 1;
        drop(state);
        let queue = self.state.clone();
        self.tasks.spawn(async move {
            let mut current = id;
            loop {
                cleanup(current).await;
                let mut state = queue.lock().unwrap();
                match state.waiting.pop_front() {
                    Some(id) => current = id,
                    None => {
                        state.workers -= 1;
                        break;
                    }
                }
            }
        });
    }
    fn retire(&self, id: SessionId, backend: Arc<PrivchatSessionHandler>) {
        self.enqueue(id, move |id| {
            let backend = backend.clone();
            async move { backend.on_disconnected(id, CloseReason::Normal).await }
        });
    }
    async fn finish(self) {
        self.tasks.close();
        self.tasks.wait().await;
    }
}

#[derive(serde::Deserialize)]
struct RegisterFrame {
    #[serde(default)]
    via: Option<RoutedHop>,
    #[serde(flatten)]
    registration: Registration,
}

struct Node {
    // Link loss removes this entire namespace before any callbacks run.
    sessions: HashMap<u64, SessionId>,
    routed: bool,
    id: String,
    generation: u64,
    last: Instant,
    retirements: Retirements,
}
#[derive(Default)]
pub(super) struct Routes {
    nodes: DashMap<SessionId, Node>,
    owners: DashMap<String, GateOwner>,
    reverse: DashMap<SessionId, (SessionId, Origin, CancellationToken)>,
    next: AtomicU64,
}
struct GateOwner {
    instance: Option<[u8; 16]>,
    links: [Option<SessionId>; 2],
}

impl Routes {
    fn attach(&self, reg: &Registration, link: SessionId) -> Result<()> {
        ensure!(reg.slot < 2 && (reg.slot == 0 || reg.instance.is_some()), "invalid Gate slot");
        let mut owner = self.owners.entry(reg.gate.clone()).or_insert_with(|| GateOwner {
            instance: reg.instance,
            links: [None; 2],
        });
        ensure!(owner.instance == reg.instance, "duplicate gate instance");
        let slot = &mut owner.links[reg.slot as usize];
        ensure!(slot.is_none(), "duplicate gate slot");
        *slot = Some(link);
        Ok(())
    }

    fn detach(&self, gate: &str, link: SessionId) {
        self.owners.remove_if_mut(gate, |_, owner| {
            for slot in &mut owner.links {
                if *slot == Some(link) { *slot = None; }
            }
            owner.links.iter().all(Option::is_none)
        });
    }

    // A reverse map entry may outlive its registration until the link
    // actor drains callbacks. Never hold a map guard across transport I/O.
    fn delivery_live(&self, id: SessionId, link: SessionId, origin: &Origin, closing_ack: bool) -> bool {
        let Some(node) = self.nodes.get(&link) else { return false };
        if node.id != origin.gate || node.generation != origin.generation
            || node.last.elapsed().as_secs() >= LEASE_SECS
        {
            return false;
        }
        match node.sessions.get(&origin.session) {
            Some(current) => *current == id,
            // CLOSE may be received before the response to DROP_SESSION.
            None => closing_ack,
        }
    }

    fn unlink(&self, link: SessionId) -> Option<Node> {
        let (_, node) = self.nodes.remove(&link)?;
        self.detach(&node.id, link);
        for &id in node.sessions.values() {
            self.retire(id);
        }
        Some(node)
    }

    fn retire(&self, id: SessionId) {
        if let Some((_, (_, _, token))) = self.reverse.remove(&id) {
            token.cancel();
        }
    }
}
fn dead() -> TransportError {
    TransportError::connection_error("Gate session unavailable", true)
}
pub struct GateDelivery {
    server: Weak<TransportServer>,
    routes: Option<Arc<Routes>>,
}
impl GateDelivery {
    pub(crate) fn local(server: &Arc<TransportServer>) -> Self {
        Self::new(server, None)
    }
    pub(super) fn new(server: &Arc<TransportServer>, routes: Option<Arc<Routes>>) -> Self {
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
        let (link, origin, retired) = routes.reverse
            .get(&id)
            .ok_or_else(dead)?
            .clone();
        if retired.is_cancelled() || !routes.delivery_live(id, link, &origin, false) {
            return Err(dead());
        }
        let mut buf = BytesMut::with_capacity(10 + data.len());
        buf.put_u8(op);
        buf.put_u64(origin.session);
        buf.put_u8(biz);
        buf.extend_from_slice(&data);
        let server = self.server.upgrade().ok_or_else(dead)?;
        let pending = server
            .request_with_options(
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
        if result.first() != Some(&1) || !routes.delivery_live(id, link, &origin, op == DROP_SESSION) {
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
pub(super) struct Ingress {
    pub directory: Option<privchat_internal::directory_agent::View>,
    pub backend: Arc<PrivchatSessionHandler>,
    pub routes: Arc<Routes>,
    pub keys: HashMap<String, String>,
    pub server: OnceLock<Weak<TransportServer>>,
    pub pending: DashMap<SessionId, (Instant, Option<[u8; 32]>)>,
    pub ingress_keys: crate::regional::ingress_peer::PeerKeys,
    pub topology: tokio::sync::watch::Receiver<Advertisement>,
    pub topology_term: u64,
}
impl Ingress {
    pub fn watch(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let Some(this) = weak.upgrade() else { break };
                let Some(server) = this.server.get().and_then(Weak::upgrade) else {
                    break;
                };
                let expired: Vec<_> = this
                    .pending
                    .iter()
                    .filter(|n| n.value().0.elapsed().as_secs() > 6)
                    .map(|n| *n.key())
                    .chain(
                        this.routes
                            .nodes
                            .iter()
                            .filter(|n| n.last.elapsed().as_secs() >= LEASE_SECS)
                            .map(|n| *n.key()),
                    )
                    .collect();
                for id in expired {
                    let _ = server.force_close_session(id).await;
                }
            }
        });
    }
    async fn disconnect(&self, link: SessionId, session: u64) {
        let id = self.routes.nodes.get_mut(&link)
            .and_then(|mut node| node.sessions.remove(&session));
        if let Some(id) = id {
            self.routes.retire(id);
            if let Some(node) = self.routes.nodes.get(&link) {
                node.retirements.retire(id, self.backend.clone());
                return;
            }
            self.backend.on_disconnected(id, CloseReason::Normal).await;
        }
    }
    async fn handle(&self, link: SessionId, p: Packet, reply: Option<Responder>) -> Result<()> {
        let received = Instant::now();
        let arrival = crate::regional::submit_timing::trace_enabled().then_some(received);
        let ext = p.metadata();
        if ext == ROUTE_CHALLENGE {
            ensure!(!self.ingress_keys.is_empty() && p.payload().is_empty(), "unexpected Msg challenge");
            let r = reply.context("challenge requires request")?;
            let nonce = rand::random::<[u8; 32]>();
            {
                let mut pending = self.pending.get_mut(&link).context("not pending")?;
                ensure!(pending.1.is_none(), "duplicate Msg challenge");
                pending.1 = Some(nonce);
            }
            r.respond(nonce.to_vec()).await?;
            return Ok(());
        }
        if ext == REGISTER || ext == HEARTBEAT {
            ensure!(self.directory.as_ref().is_none_or(|v| v.live()), "Msg directory lease expired");
        }
        if ext == REGISTER {
            let r = reply.context("registration requires request")?;
            ensure!(
                self.pending.contains_key(&link) && p.payload().len() < 4096,
                "unexpected register"
            );
            let RegisterFrame { via, registration: reg } = serde_json::from_slice(p.payload())
                .map_err(|_| anyhow::anyhow!("registration format"))?;
            ensure!(
                self.keys.get(&reg.gate) == Some(&reg.secret),
                "gate credentials"
            );
            ensure!(
                self.topology_term >= reg.min_topology_term,
                "stale Msg topology"
            );
            let contract = reg.negotiate(via.is_some())?;
            let challenge = self.pending.get(&link).context("registration expired")?.1;
            crate::regional::ingress_peer::verify_role(
                &self.ingress_keys, challenge, &reg, self.topology_term, via.as_ref(),
            )?;
            let snapshot = self.topology.borrow().clone();
            ensure!(snapshot.revision >= reg.min_revision, "stale Msg advertisement");
            let generation = rand::random::<u64>().max(1);
            self.routes.attach(&reg, link)?;
            self.pending.remove(&link);
            self.routes.nodes.insert(
                link,
                Node {
                    sessions: HashMap::new(),
                    id: reg.gate,
                    routed: via.is_some(),
                    generation,
                    last: Instant::now(),
                    retirements: Retirements::default(),
                },
            );
            r.respond(serde_json::to_vec(&Lease {
                contract: Some(contract),
                slot: reg.slot,
                generation,
                endpoints: snapshot.endpoints,
                revision: snapshot.revision,
                topology_term: self.topology_term,
            })?)
            .await?;
            return Ok(());
        }
        if ext == HEARTBEAT {
            {
                let mut node = self.routes.nodes.get_mut(&link).context("not registered")?;
                ensure!(node.last.elapsed().as_secs() < LEASE_SECS, "lease expired");
                node.last = Instant::now();
            }
            let mut response = Bytes::from_static(b"ok");
            if !p.payload().is_empty() {
                let revision = u64::from_be_bytes(p.payload().as_ref().try_into()?);
                let snapshot = self.topology.borrow();
                ensure!(revision <= snapshot.revision, "stale Msg advertisement");
                if revision < snapshot.revision {
                    response = serde_json::to_vec(&*snapshot)?.into();
                }
            }
            reply.context("heartbeat")?.respond(response).await?;
            return Ok(());
        }
        if ext == CLOSE {
            let sid = u64::from_be_bytes(p.payload().as_ref().try_into()?);
            ensure!(self.routes.nodes.get(&link).is_some_and(|n| n.last.elapsed().as_secs() < LEASE_SECS),
                "unregistered or expired link");
            self.disconnect(link, sid).await;
            return Ok(());
        }
        use crate::regional::ingress::{ingress_channel, Route, FROZEN};
        let (hint, ext) = match Route::parse(ext)? {
            Some((hint, origin)) => {
                ensure!(reply.is_some(), "unexpected routed frame");
                (Some(hint), origin)
            }
            None => (None, ext),
        };
        let open = ext == OPEN;
        if open {
            ensure!(self.directory.as_ref().is_none_or(|v| v.live()), "Msg directory lease expired");
        }
        ensure!(!open || hint.is_none(), "routed open");
        let (o, trace, budget, existing) = {
            let node = self.routes.nodes.get(&link).context("not registered")?;
            ensure!(node.last.elapsed().as_secs() < LEASE_SECS, "lease expired");
            ensure!(hint.is_none() || node.routed, "unexpected routed frame");
            let (o, trace, budget) = Origin::decode_link(if open { p.payload() } else { ext }, node.routed)?;
            ensure!(o.gate == node.id && o.generation == node.generation, "gate identity mismatch");
            let existing = node.sessions.get(&o.session).copied();
            (o, trace, budget, existing)
        };
        if open {
            let r = reply.context("open requires request")?;
            ensure!(o.binding.is_none() && existing.is_none(), "duplicate open");
            let source =
                privchat_internal::link::decode_source(o.source).context("unknown address source")?;
            let opened = {
                let mut node = self.routes.nodes.get_mut(&link).context("not registered")?;
                ensure!(node.generation == o.generation && !node.sessions.contains_key(&o.session),
                    "stale or duplicate open");
                if node.retirements.overloaded() {
                    None
                } else {
                    let id = SessionId::new(self.routes.next.fetch_add(1, Ordering::Relaxed) + 1);
                    node.sessions.insert(o.session, id);
                    Some(id)
                }
            };
            let Some(id) = opened else {
                r.respond(Bytes::new()).await?;
                return Ok(());
            };
            self.routes.reverse.insert(id, (link, o.clone(), CancellationToken::new()));
            let mut info = ConnectionInfo::default();
            info.peer_addr = o.peer;
            info.session_id = id;
            if source != IngressSource::Direct {
                info = info.with_ingress(IngressAddr {
                    addr: o.client,
                    source,
                });
            }
            info.protocol = match o.transport {
                2 => "quic",
                3 => "websocket",
                _ => "tcp",
            }
            .into();
            self.backend.on_connected(id, info).await;
            r.respond(Bytes::from_static(b"ok")).await?;
            return Ok(());
        }
        let Some(id) = existing else {
            if let Some(r) = reply {
                r.respond(Bytes::new()).await?;
            }
            return Ok(());
        };
        let (_, mut expected, retired) = self
            .routes
            .reverse
            .get(&id)
            .context("retired connection")?
            .clone();
        expected.binding = self.backend.binding(id).await;
        if expected.transport == 2 && o.transport == 2 && o.client == o.peer && o.source == 1 {
            expected.client = o.client;
            expected.peer = o.peer;
        }
        let current = if let Some(binding) = &expected.binding {
            self.backend
                .connection_manager
                .get_connection_by_session(&id)
                .await
                .is_some_and(|c| c.user_id == binding.user && c.device_id == binding.device)
        } else {
            true
        };
        if expected != o || !current {
            // A stale user session must not bring down every other user on this link.
            if let Some(r) = reply {
                r.respond(Bytes::new()).await?;
            }
            self.disconnect(link, o.session).await;
            return Ok(());
        }
        if let Some(hint) = hint {
            ensure!(ingress_channel(p.biz_type(), p.payload()) == Some(hint.channel),
                "route does not match channel");
            let current = crate::regional::ingress_route(hint.channel);
            if current != Some(hint) {
                // No application request has been dispatched. Only this
                // branch can authorize the ingress to retry a stale route.
                let responder = reply.context("missing route responder")?;
                if let Some(route) = current {
                    responder.respond(route.refresh()).await?;
                    return Ok(());
                }
                // Do not retain the application frame or block the multiplexed
                // link. A thawed placement is only a hint for a fresh attempt.
                let Some(wait) = crate::regional::ingress::RouteWait::acquire() else {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(100), responder.respond(Bytes::from_static(FROZEN))
                    ).await;
                    return Ok(());
                };
                let limit = Duration::from_secs(2);
                let end = received + budget.map_or(limit, |b| b.remaining.min(limit));
                let routes = self.routes.clone();
                tokio::spawn(async move {
                    let route = tokio::select! {
                        biased;
                        _ = retired.cancelled() => return,
                        _ = tokio::time::sleep_until(end.into()) => None,
                        result = crate::regional::wait_ingress_route(hint.channel) => result,
                    };
                    if !routes.delivery_live(id, link, &o, false) {
                        return;
                    }
                    let route = route.filter(|_| Instant::now() < end);
                    let answer = route.map(Route::refresh).unwrap_or_else(|| Bytes::from_static(FROZEN));
                    if let Ok(Ok(RespondOutcome::Written)) =
                        tokio::time::timeout(Duration::from_millis(100), responder.respond(answer)).await
                    {
                        wait.written(route.is_some());
                    }
                });
                return Ok(());
            }
        }
        if o.transport == 2 {
            if let Some(mut info) = self.backend.peers.get_mut(&id) {
                info.peer_addr = o.peer;
            }
        }
        // Session state never retains per-request metadata. A legacy Gate
        // can omit the optional PCFH field, even on a routed link.
        let trace_id = trace.map(uuid::Uuid::from_bytes).unwrap_or_else(uuid::Uuid::new_v4);
        if trace.is_none() {
            tracing::debug!(traceId = %trace_id.simple(), "legacy Gate trace context missing");
        }
        // SessionActor awaits this callback serially for every multiplexed
        // client. Never wait for quorum or SQL here, including on overload.
        let preflight = (crate::regional::enabled()
            && p.biz_type() != super::MessageType::PingRequest as u8)
            .then(|| Preflight {
                trace_id,
                moderation: self.directory.as_ref().filter(|v| v.remote_moderation()).cloned(),
                deadline: budget.map(|b| received + b.remaining),
                wire_send: p.biz_type() == super::MessageType::SendMessageRequest as u8
                    && reply.is_some(),
                timed_arrival: trace.and(arrival),
                backend: self.backend.clone(),
                routes: self.routes.clone(),
                link,
                origin: o,
                retired,
            });
        self.backend
            .handle_inbound(id, p.biz_type(), p.payload().clone(), reply, preflight, trace_id)
            .await;
        Ok(())
    }
    async fn receive(&self, id: SessionId, p: Packet, r: Option<Responder>) {
        if let Err(e) = self.handle(id, p, r).await {
            tracing::warn!("Gate frame rejected: {e}");
            if let Some(server) = self.server.get().and_then(Weak::upgrade) {
                let _ = server.force_close_session(id).await;
            }
        }
    }
}
#[async_trait::async_trait]
impl SessionHandler for Ingress {
    async fn on_connected(&self, id: SessionId, _: ConnectionInfo) {
        self.pending.insert(id, (Instant::now(), None));
    }
    async fn on_request(&self, id: SessionId, p: Packet, r: Responder) {
        self.receive(id, p, Some(r)).await
    }
    async fn on_message(&self, id: SessionId, p: Packet, _: SessionSender) {
        // msgtrans also delivers unmatched responses here after cancellation.
        // A late receipt must never be dispatched as a new one-way frame.
        if p.packet_type() != msgtrans::PacketType::OneWay {
            return;
        }
        self.receive(id, p, None).await
    }
    async fn on_disconnected(&self, link: SessionId, _: CloseReason) {
        self.pending.remove(&link);
        if let Some(n) = self.routes.unlink(link) {
            for id in n.sessions.into_values() {
                n.retirements.retire(id, self.backend.clone());
            }
            n.retirements.finish().await;
        }
    }
}

#[cfg(test)]
mod retirement_tests {
    #[test]
    fn pool_rejects_duplicate_instances_and_ignores_late_disconnects() {
        let routes = Routes::default();
        let mut reg: Registration = serde_json::from_str(r#"{"gate":"test","secret":"unused"}"#).unwrap();
        let first = SessionId::new(1);
        let second = SessionId::new(2);
        let replacement = SessionId::new(3);
        routes.attach(&reg, first).unwrap();
        reg.slot = 1;
        assert!(routes.attach(&reg, second).is_err());
        reg.instance = Some([1; 16]);
        assert!(routes.attach(&reg, second).is_err());
        routes.detach("test", first);
        routes.attach(&reg, second).unwrap();
        assert!(routes.attach(&reg, first).is_err());
        reg.slot = 0;
        routes.attach(&reg, first).unwrap();
        routes.detach("test", first);
        routes.attach(&reg, replacement).unwrap();
        routes.detach("test", first);
        routes.detach("test", second);
        reg.instance = Some([2; 16]);
        assert!(routes.attach(&reg, first).is_err());
        routes.detach("test", replacement);
        routes.attach(&reg, first).unwrap();
    }

    use super::*;

    #[tokio::test]
    async fn blocked_closes_are_bounded_and_shutdown_joins_all_callbacks() {
        let drains = Retirements::default();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let seen = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let total = DRAIN_WORKERS + DRAIN_BACKLOG + 7;
        for n in 1..=total {
            let gate = release.clone();
            let done = seen.clone();
            drains.enqueue(SessionId::new(n as u64), move |id| {
                let gate = gate.clone();
                let done = done.clone();
                async move {
                    gate.acquire().await.unwrap().forget();
                    assert!(done.lock().unwrap().insert(id.as_u64()));
                }
            });
        }
        assert!(drains.overloaded());
        assert_eq!(drains.tasks.len(), DRAIN_WORKERS);
        let mut finish = Box::pin(drains.finish());
        assert!(futures::poll!(&mut finish).is_pending());
        release.add_permits(total);
        tokio::time::timeout(Duration::from_secs(3), finish)
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), total);
    }

    #[test]
    fn reverse_delivery_fences_late_receipts_and_expired_leases() {
        let routes = Routes::default();
        let link = SessionId::new(1);
        let id = SessionId::new(2);
        let origin = Origin {
            gate: "g".into(), generation: 3, session: 4,
            client: "127.0.0.1:1".parse().unwrap(), peer: "127.0.0.1:1".parse().unwrap(),
            transport: 1, source: 1, binding: None,
        };
        let key = origin.session;
        let live = |closing| routes.delivery_live(id, link, &origin, closing);
        assert!(!live(false));
        routes.nodes.insert(link, Node {
            sessions: HashMap::from([(key, id)]),
            id: origin.gate.clone(), generation: 3, last: Instant::now(),
            routed: true, retirements: Default::default(),
        });
        let other = SessionId::new(7);
        let previous = SessionId::new(8);
        let retired = CancellationToken::new();
        routes.nodes.insert(other, Node {
            sessions: HashMap::from([(key, previous)]),
            id: origin.gate.clone(), generation: 2, last: Instant::now(),
            routed: true, retirements: Default::default(),
        });
        routes.reverse.insert(previous, (other, Origin { generation: 2, ..origin.clone() }, retired.clone()));
        routes.reverse.insert(id, (link, origin.clone(), CancellationToken::new()));
        assert_eq!(routes.unlink(other).unwrap().sessions.len(), 1);
        assert!(routes.unlink(other).is_none());
        assert!(retired.is_cancelled());
        assert!(!routes.reverse.get(&id).unwrap().2.is_cancelled());
        assert!(live(false));
        routes.nodes.get_mut(&link).unwrap().sessions.remove(&key);
        assert!(!live(false));
        assert!(live(true));
        routes.nodes.get_mut(&link).unwrap().sessions.insert(key, SessionId::new(5));
        assert!(!live(true));
        assert!(!live(false));
        routes.nodes.get_mut(&link).unwrap().sessions.insert(key, id);
        routes.nodes.get_mut(&link).unwrap().generation = 6;
        assert!(!live(false));
        routes.nodes.get_mut(&link).unwrap().generation = 3;
        routes.nodes.get_mut(&link).unwrap().last -= Duration::from_secs(LEASE_SECS);
        assert!(!live(false));
        assert!(!live(true));
    }

    #[tokio::test]
    async fn retirement_cancels_only_the_original_virtual_session() {
        let routes = Routes::default();
        let link = SessionId::new(1);
        let old = SessionId::new(2);
        let current = SessionId::new(3);
        let origin = Origin {
            gate: "test".into(),
            generation: 1,
            session: 42,
            client: "127.0.0.1:1".parse().unwrap(),
            peer: "127.0.0.1:1".parse().unwrap(),
            transport: 1,
            source: 1,
            binding: None,
        };
        let token = CancellationToken::new();
        let replacement = CancellationToken::new();
        routes
            .reverse
            .insert(old, (link, origin.clone(), token.clone()));
        routes
            .reverse
            .insert(current, (link, origin, replacement.clone()));
        routes.retire(old);
        routes.retire(old);
        assert!(token.is_cancelled());
        assert!(!replacement.is_cancelled());
        assert!(routes.reverse.contains_key(&current));
    }
}
