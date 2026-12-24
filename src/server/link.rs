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

struct Node {
    id: String,
    generation: u64,
    last: Instant,
}
#[derive(Default)]
pub(super) struct Routes {
    nodes: DashMap<SessionId, Node>,
    owners: DashMap<String, SessionId>,
    sessions: DashMap<(SessionId, u64), SessionId>,
    reverse: DashMap<SessionId, (SessionId, Origin)>,
    next: AtomicU64,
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
        let (link, origin) = self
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
            self.routes.reverse.remove(&id);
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
            let id = SessionId::new(self.routes.next.fetch_add(1, Ordering::Relaxed) + 1);
            self.routes.sessions.insert(key, id);
            self.routes.reverse.insert(id, (link, o.clone()));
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
        let (_, mut expected) = self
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
        // The session binding above still applies to heartbeats. A Pong only
        // reports liveness, never a business read position or a write ACK.
        // These exact routes establish their own quorum view before authorization.
        let own_view = crate::regional::enabled()
            && p.biz_type() == super::MessageType::RpcRequest as u8
            && privchat_protocol::decode_message::<privchat_protocol::RpcRequest>(p.payload())
                .is_ok_and(|request| {
                    request.route == privchat_protocol::rpc::routes::sync::GET_DIFFERENCE
                        || request.route == privchat_protocol::rpc::routes::sync::GET_CHANNEL_PTS
                        || request.route == privchat_protocol::rpc::routes::sync::BATCH_GET_CHANNEL_PTS
                });
        if !own_view && p.biz_type() != super::MessageType::PingRequest as u8 {
            crate::regional::barrier().await?;
        }
        self.backend
            .handle_inbound(id, p.biz_type(), p.payload().clone(), reply)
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
            use futures::StreamExt;
            // Remove all targets before draining callbacks. A dead Gate must not
            // serialize N client disconnects behind one slow presence update.
            let retired: Vec<_> = ids
                .into_iter()
                .filter_map(|sid| {
                    let (_, id) = self.routes.sessions.remove(&(link, sid))?;
                    self.routes.reverse.remove(&id);
                    Some(id)
                })
                .collect();
            futures::stream::iter(retired)
                .for_each_concurrent(32, |id| {
                    self.backend.on_disconnected(id, CloseReason::Normal)
                })
                .await;
        }
    }
}
