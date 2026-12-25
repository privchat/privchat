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

pub(super) struct Preflight {
    backend: Arc<PrivchatSessionHandler>,
    routes: Arc<Routes>,
    link: SessionId,
    origin: Origin,
    retired: CancellationToken,
}

impl Preflight {
    // Only run inside the admitted virtual session task. Revalidate the
    // original target after the wait, including on successful reads.
    pub(super) async fn check(
        &self,
        id: SessionId,
        rpc: bool,
        payload: &Bytes,
    ) -> Result<Option<crate::regional::submit_view::View>, Bytes> {
        tokio::select! {
            biased;
            _ = self.retired.cancelled() => Err(Bytes::new()),
            result = self.check_live(id, rpc, payload) => result,
        }
    }

    async fn check_live(
        &self,
        id: SessionId,
        rpc: bool,
        payload: &Bytes,
    ) -> Result<Option<crate::regional::submit_view::View>, Bytes> {
        use privchat_protocol::rpc::routes::sync;
        let route = if rpc {
            privchat_protocol::decode_message::<privchat_protocol::RpcRequest>(payload)
                .ok()
                .map(|r| r.route)
        } else {
            None
        };
        let barrier = match route.as_deref() {
            Some(sync::SUBMIT) => {
                crate::regional::submit_view::ingress(self.origin.binding.as_ref().map(|b| b.user))
                    .await
            }
            Some(sync::GET_DIFFERENCE | sync::GET_CHANNEL_PTS | sync::BATCH_GET_CHANNEL_PTS) => {
                Ok(None)
            }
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
                .sessions
                .get(&(self.link, self.origin.session))
                .is_some_and(|v| *v == id)
            || !self.routes.nodes.get(&self.link).is_some_and(|n| {
                n.generation == self.origin.generation && n.last.elapsed().as_secs() < LEASE_SECS
            })
        {
            return Err(Bytes::new());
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

struct Node {
    id: String,
    generation: u64,
    last: Instant,
    retirements: Retirements,
}
#[derive(Default)]
pub(super) struct Routes {
    nodes: DashMap<SessionId, Node>,
    owners: DashMap<String, SessionId>,
    sessions: DashMap<(SessionId, u64), SessionId>,
    reverse: DashMap<SessionId, (SessionId, Origin, CancellationToken)>,
    next: AtomicU64,
}
impl Routes {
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
        let (link, origin, _) = self
            .routes
            .as_ref()
            .unwrap()
            .reverse
            .get(&id)
            .ok_or_else(dead)?
            .clone();
        let mut buf = BytesMut::with_capacity(10 + data.len());
        buf.put_u8(op);
        buf.put_u64(origin.session);
        buf.put_u8(biz);
        buf.extend_from_slice(&data);
        let result = self
            .server
            .upgrade()
            .ok_or_else(dead)?
            .request_with_options(
                link,
                buf.freeze(),
                RequestOptions::new().timeout(Duration::from_secs(12)),
            )
            .await?;
        if result.first() != Some(&1) {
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
    pub backend: Arc<PrivchatSessionHandler>,
    pub routes: Arc<Routes>,
    pub keys: HashMap<String, String>,
    pub server: OnceLock<Weak<TransportServer>>,
    pub pending: DashMap<SessionId, Instant>,
    pub endpoints: Vec<String>,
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
                    .filter(|n| n.elapsed().as_secs() > 6)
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
        if let Some((_, id)) = self.routes.sessions.remove(&(link, session)) {
            self.routes.retire(id);
            if let Some(node) = self.routes.nodes.get(&link) {
                node.retirements.retire(id, self.backend.clone());
                return;
            }
            self.backend.on_disconnected(id, CloseReason::Normal).await;
        }
    }
    async fn handle(&self, link: SessionId, p: Packet, reply: Option<Responder>) -> Result<()> {
        let ext = p.ext_header();
        if ext == REGISTER {
            let r = reply.context("registration requires request")?;
            ensure!(
                self.pending.contains_key(&link) && p.payload().len() < 4096,
                "unexpected register"
            );
            let reg: Registration = serde_json::from_slice(p.payload())
                .map_err(|_| anyhow::anyhow!("registration format"))?;
            ensure!(
                self.keys.get(&reg.gate) == Some(&reg.secret),
                "gate credentials"
            );
            let generation = rand::random::<u64>().max(1);
            match self.routes.owners.entry(reg.gate.clone()) {
                dashmap::mapref::entry::Entry::Vacant(e) => {
                    e.insert(link);
                }
                _ => anyhow::bail!("duplicate gate"),
            }
            self.pending.remove(&link);
            self.routes.nodes.insert(
                link,
                Node {
                    id: reg.gate,
                    generation,
                    last: Instant::now(),
                    retirements: Retirements::default(),
                },
            );
            r.respond(serde_json::to_vec(&Lease {
                generation,
                endpoints: self.endpoints.clone(),
            })?)
            .await?;
            return Ok(());
        }
        let (gate, generation) = {
            let mut node = self.routes.nodes.get_mut(&link).context("not registered")?;
            ensure!(node.last.elapsed().as_secs() < LEASE_SECS, "lease expired");
            if ext == HEARTBEAT {
                node.last = Instant::now();
            }
            (node.id.clone(), node.generation)
        };
        if ext == HEARTBEAT {
            reply
                .context("heartbeat")?
                .respond(Bytes::from_static(b"ok"))
                .await?;
            return Ok(());
        }
        if ext == CLOSE {
            let sid = u64::from_be_bytes(p.payload().as_ref().try_into()?);
            self.disconnect(link, sid).await;
            return Ok(());
        }
        let open = ext == OPEN;
        let o = Origin::decode(if open { p.payload() } else { ext })?;
        ensure!(
            o.gate == gate && o.generation == generation,
            "gate identity mismatch"
        );
        let key = (link, o.session);
        if open {
            let r = reply.context("open requires request")?;
            ensure!(
                o.binding.is_none() && !self.routes.sessions.contains_key(&key),
                "duplicate open"
            );
            if self
                .routes
                .nodes
                .get(&link)
                .is_none_or(|node| node.retirements.overloaded())
            {
                r.respond(Bytes::new()).await?;
                return Ok(());
            }
            let id = SessionId::new(self.routes.next.fetch_add(1, Ordering::Relaxed) + 1);
            self.routes.sessions.insert(key, id);
            self.routes
                .reverse
                .insert(id, (link, o.clone(), CancellationToken::new()));
            let mut info = ConnectionInfo::default();
            info.peer_addr = o.peer;
            info.session_id = id;
            let source =
                privchat_gate::decode_source(o.source).context("unknown address source")?;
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
        let Some(id) = self.routes.sessions.get(&key).map(|v| *v) else {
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
            self.disconnect(link, key.1).await;
            return Ok(());
        }
        if o.transport == 2 {
            if let Some(mut info) = self.backend.peers.get_mut(&id) {
                info.peer_addr = o.peer;
            }
        }
        // SessionActor awaits this callback serially for every multiplexed
        // client. Never wait for quorum or SQL here, including on overload.
        let preflight = (crate::regional::enabled()
            && p.biz_type() != super::MessageType::PingRequest as u8)
            .then(|| Preflight {
                backend: self.backend.clone(),
                routes: self.routes.clone(),
                link,
                origin: o,
                retired,
            });
        self.backend
            .handle_inbound(id, p.biz_type(), p.payload().clone(), reply, preflight)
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
        self.pending.insert(id, Instant::now());
    }
    async fn on_request(&self, id: SessionId, p: Packet, r: Responder) {
        self.receive(id, p, Some(r)).await
    }
    async fn on_message(&self, id: SessionId, p: Packet, _: SessionSender) {
        self.receive(id, p, None).await
    }
    async fn on_disconnected(&self, link: SessionId, _: CloseReason) {
        self.pending.remove(&link);
        if let Some((_, n)) = self.routes.nodes.remove(&link) {
            self.routes.owners.remove_if(&n.id, |_, s| *s == link);
            let ids: Vec<_> = self
                .routes
                .sessions
                .iter()
                .filter(|s| s.key().0 == link)
                .map(|s| s.key().1)
                .collect();
            // Remove all targets before draining callbacks. A dead Gate must not
            // serialize N client disconnects behind one slow presence update.
            let retired: Vec<_> = ids
                .into_iter()
                .filter_map(|sid| {
                    let (_, id) = self.routes.sessions.remove(&(link, sid))?;
                    self.routes.retire(id);
                    Some(id)
                })
                .collect();
            for id in retired {
                n.retirements.retire(id, self.backend.clone());
            }
            n.retirements.finish().await;
        }
    }
}

#[cfg(test)]
mod retirement_tests {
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
