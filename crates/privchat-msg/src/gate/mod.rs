//! One authenticated msgtrans link multiplexes the public sessions of a Gate.
//! Virtual IDs are process-local handles. The (link, public id) association is
//! destroyed on link loss; no application component sees a Gate-local id.
mod route_wait;
mod topology;
use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use dashmap::DashMap;
use msgtrans::*;
use privchat_internal::*;
use privchat_internal::{authority::Authority, gate_sessions as port};
pub use route_wait::route_wait_metrics;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock, Weak,
    },
    time::{Duration, Instant},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

#[derive(Default)]
pub struct Listener {
    authority: Option<Arc<dyn Authority>>,
}

impl Listener {
    pub fn regional(authority: Arc<dyn Authority>) -> Self {
        Self {
            authority: Some(authority),
        }
    }
}

#[async_trait::async_trait]
impl<B: port::Sessions> port::Listener<B> for Listener {
    async fn build(
        &self,
        backend: Arc<B>,
        settings: port::Settings,
    ) -> Result<(Arc<TransportServer>, port::GateDelivery)> {
        let port::Settings {
            bind,
            certificate: cert,
            key,
            keys,
            advertised,
            term: topology_term,
            ingress_keys,
            directory,
        } = settings;
        ensure!(
            self.authority.is_some() == (topology_term != 0),
            "invalid Msg authority for term"
        );
        ensure!(
            !keys.is_empty()
                && keys
                    .iter()
                    .all(|(id, key)| (1..=128).contains(&id.len()) && key.len() >= 32),
            "require named Gate credentials of at least 32 bytes"
        );
        let cfg = TcpServerConfig::new(&bind)?.cert_pem(cert).key_pem(key);
        let routes = Arc::new(Routes::default());
        let keys_count = keys.len().saturating_mul(4) + 16;
        let endpoints = match std::env::var("PRIVCHAT_MSG_ADVERTISE") {
            Ok(value) => value
                .split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .collect(),
            Err(std::env::VarError::NotPresent) => advertised,
            Err(_) => anyhow::bail!("invalid Msg advertisement"),
        };
        if endpoints.len() > 32 {
            anyhow::bail!("too many Msg endpoints");
        }
        let ingress = Arc::new(Ingress {
            authority: self.authority.clone(),
            directory: directory,
            ingress_keys,
            backend,
            topology: topology::start(endpoints).await.context("Msg topology")?,
            topology_term,
            routes: routes.clone(),
            keys,
            server: Default::default(),
            pending: Default::default(),
        });
        let server = Arc::new(
            TransportServerBuilder::new()
                .limits(
                    msgtrans::ServerLimits::new()
                        .max_metadata_size(1024 + privchat_internal::ingress::SIZE),
                )
                .max_connections(keys_count)
                .protocol(cfg)
                .build(ingress.clone())
                .await?,
        );
        ingress.server.set(Arc::downgrade(&server)).unwrap();
        ingress.watch();
        tracing::info!("Msg internal TLS listener {bind}");
        let delivery = port::GateDelivery::new(&server, Some(routes));
        Ok((server, delivery))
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
    fn retire<B: port::Sessions>(&self, id: SessionId, backend: Arc<B>) {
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
struct Routes {
    nodes: DashMap<SessionId, Node>,
    owners: DashMap<String, GateOwner>,
    reverse: DashMap<SessionId, (SessionId, Arc<Origin>, CancellationToken)>,
    next: AtomicU64,
}
struct GateOwner {
    instance: Option<[u8; 16]>,
    links: [Option<SessionId>; 2],
}

impl Routes {
    fn attach(&self, reg: &Registration, link: SessionId) -> Result<()> {
        ensure!(
            reg.slot < 2 && (reg.slot == 0 || reg.instance.is_some()),
            "invalid Gate slot"
        );
        let mut owner = self
            .owners
            .entry(reg.gate.clone())
            .or_insert_with(|| GateOwner {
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
                if *slot == Some(link) {
                    *slot = None;
                }
            }
            owner.links.iter().all(Option::is_none)
        });
    }

    // A reverse map entry may outlive its registration until the link
    // actor drains callbacks. Never hold a map guard across transport I/O.
    fn delivery_live(
        &self,
        id: SessionId,
        link: SessionId,
        origin: &Origin,
        closing_ack: bool,
    ) -> bool {
        let Some(node) = self.nodes.get(&link) else {
            return false;
        };
        if node.id != origin.gate
            || node.generation != origin.generation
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

impl port::Routes for Routes {
    fn resolve(&self, id: SessionId) -> Option<(SessionId, Arc<Origin>, CancellationToken)> {
        self.reverse.get(&id).map(|entry| entry.value().clone())
    }
    fn delivery_live(
        &self,
        id: SessionId,
        link: SessionId,
        origin: &Origin,
        closing_ack: bool,
    ) -> bool {
        Routes::delivery_live(self, id, link, origin, closing_ack)
    }
}

// The immutable OPEN origin can be shared by both directions. Compare
// every field except the binding, which comes from the live application.
fn matches_session(open: &Origin, incoming: &Origin, binding: Option<&Binding>) -> bool {
    let Origin {
        gate,
        generation,
        session,
        client,
        peer,
        transport,
        source,
        binding: claimed,
    } = incoming;
    let direct_migration = *transport == 2 && client == peer && *source == 1;
    gate == &open.gate
        && *generation == open.generation
        && *session == open.session
        && *transport == open.transport
        && *source == open.source
        && claimed.as_ref() == binding
        && (direct_migration || (*client == open.client && *peer == open.peer))
}

struct Ingress<B> {
    authority: Option<Arc<dyn Authority>>,
    directory: Option<privchat_internal::directory_agent::View>,
    backend: Arc<B>,
    routes: Arc<Routes>,
    keys: HashMap<String, String>,
    server: OnceLock<Weak<TransportServer>>,
    pending: DashMap<SessionId, (Instant, Option<[u8; 32]>)>,
    ingress_keys: privchat_internal::ingress_peer::PeerKeys,
    topology: tokio::sync::watch::Receiver<Advertisement>,
    topology_term: u64,
}
impl<B: port::Sessions> Ingress<B> {
    fn watch(self: &Arc<Self>) {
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
        let id = self
            .routes
            .nodes
            .get_mut(&link)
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
        let ext = p.metadata();
        if ext == ROUTE_CHALLENGE {
            ensure!(
                !self.ingress_keys.is_empty() && p.payload().is_empty(),
                "unexpected Msg challenge"
            );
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
            ensure!(
                self.directory.as_ref().is_none_or(|v| v.live()),
                "Msg directory lease expired"
            );
        }
        if ext == REGISTER {
            let r = reply.context("registration requires request")?;
            ensure!(
                self.pending.contains_key(&link) && p.payload().len() < 4096,
                "unexpected register"
            );
            let RegisterFrame {
                via,
                registration: reg,
            } = serde_json::from_slice(p.payload())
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
            privchat_internal::ingress_peer::verify_role(
                &self.ingress_keys,
                challenge,
                &reg,
                self.topology_term,
                via.as_ref(),
            )?;
            let snapshot = self.topology.borrow().clone();
            ensure!(
                snapshot.revision >= reg.min_revision,
                "stale Msg advertisement"
            );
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
            r.respond_with_options(
                serde_json::to_vec(&Lease {
                    contract: Some(contract),
                    slot: reg.slot,
                    generation,
                    endpoints: snapshot.endpoints,
                    revision: snapshot.revision,
                    topology_term: self.topology_term,
                })?,
                msgtrans::SendOptions::new()
                    .metadata(Bytes::from_static(trace_header::REPLY_TRACE_V1)),
            )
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
            ensure!(
                self.routes
                    .nodes
                    .get(&link)
                    .is_some_and(|n| n.last.elapsed().as_secs() < LEASE_SECS),
                "unregistered or expired link"
            );
            self.disconnect(link, sid).await;
            return Ok(());
        }
        use privchat_internal::ingress::{ingress_channel, Route, FROZEN};
        let (hint, ext) = match Route::parse(ext)? {
            Some((hint, origin)) => {
                ensure!(reply.is_some(), "unexpected routed frame");
                (Some(hint), origin)
            }
            None => (None, ext),
        };
        let open = ext == OPEN;
        if open {
            ensure!(
                self.directory.as_ref().is_none_or(|v| v.live()),
                "Msg directory lease expired"
            );
        }
        ensure!(!open || hint.is_none(), "routed open");
        let (o, trace, budget, existing) = {
            let node = self.routes.nodes.get(&link).context("not registered")?;
            ensure!(node.last.elapsed().as_secs() < LEASE_SECS, "lease expired");
            ensure!(hint.is_none() || node.routed, "unexpected routed frame");
            let (o, trace, budget) =
                Origin::decode_link(if open { p.payload() } else { ext }, node.routed)?;
            ensure!(
                o.gate == node.id && o.generation == node.generation,
                "gate identity mismatch"
            );
            let existing = node.sessions.get(&o.session).copied();
            (o, trace, budget, existing)
        };
        if open {
            let r = reply.context("open requires request")?;
            ensure!(o.binding.is_none() && existing.is_none(), "duplicate open");
            let source = privchat_internal::link::decode_source(o.source)
                .context("unknown address source")?;
            let opened = {
                let mut node = self.routes.nodes.get_mut(&link).context("not registered")?;
                ensure!(
                    node.generation == o.generation && !node.sessions.contains_key(&o.session),
                    "stale or duplicate open"
                );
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
            self.routes
                .reverse
                .insert(id, (link, Arc::new(o), CancellationToken::new()));
            self.backend.on_connected(id, info).await;
            r.respond(Bytes::from_static(b"ok")).await?;
            return Ok(());
        }
        let Some(id) = existing else {
            if let Some(r) = reply {
                r.respond_with_options(Bytes::new(), trace_header::reply_options(trace))
                    .await?;
            }
            return Ok(());
        };
        let (opened_on, expected, retired) = self
            .routes
            .reverse
            .get(&id)
            .context("retired connection")?
            .clone();
        let (binding, current) = self.backend.current(id).await;
        if opened_on != link || !current || !matches_session(&expected, &o, binding.as_ref()) {
            // A stale user session must not bring down every other user on this link.
            if let Some(r) = reply {
                r.respond_with_options(Bytes::new(), trace_header::reply_options(trace))
                    .await?;
            }
            self.disconnect(link, o.session).await;
            return Ok(());
        }
        if let Some(hint) = hint {
            ensure!(
                ingress_channel(p.biz_type(), p.payload()) == Some(hint.channel),
                "route does not match channel"
            );
            let authority = self.authority.as_ref().context("missing route authority")?;
            let current = authority.ingress_route(hint.channel);
            if current != Some(hint) {
                // No application request has been dispatched. Only this
                // branch can authorize the ingress to retry a stale route.
                let responder = reply.context("missing route responder")?;
                if let Some(route) = current {
                    responder
                        .respond_with_options(route.refresh(), trace_header::reply_options(trace))
                        .await?;
                    return Ok(());
                }
                // Do not retain the application frame or block the multiplexed
                // link. A thawed placement is only a hint for a fresh attempt.
                let Some(wait) = route_wait::RouteWait::acquire() else {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(100),
                        responder.respond_with_options(
                            Bytes::from_static(FROZEN),
                            trace_header::reply_options(trace),
                        ),
                    )
                    .await;
                    return Ok(());
                };
                let limit = Duration::from_secs(2);
                let end = received + budget.map_or(limit, |b| b.remaining.min(limit));
                let routes = self.routes.clone();
                let authority = authority.clone();
                tokio::spawn(async move {
                    let route = tokio::select! {
                        biased;
                        _ = retired.cancelled() => return,
                        _ = tokio::time::sleep_until(end.into()) => None,
                        result = authority.wait_ingress_route(hint.channel) => result,
                    };
                    if !routes.delivery_live(id, link, &o, false) {
                        return;
                    }
                    let route = route.filter(|_| Instant::now() < end);
                    let answer = route
                        .map(Route::refresh)
                        .unwrap_or_else(|| Bytes::from_static(FROZEN));
                    if let Ok(Ok(RespondOutcome::Written)) = tokio::time::timeout(
                        Duration::from_millis(100),
                        responder.respond_with_options(answer, trace_header::reply_options(trace)),
                    )
                    .await
                    {
                        wait.written(route.is_some());
                    }
                });
                return Ok(());
            }
        }
        if o.transport == 2 {
            self.backend.update_peer(id, o.peer);
        }
        let frame = port::Frame {
            received,
            trace,
            budget,
            link,
            origin: o,
            retired,
            moderation: self
                .directory
                .as_ref()
                .filter(|v| v.remote_moderation())
                .cloned(),
            routes: self.routes.clone(),
        };
        self.backend.clone().dispatch(id, p, reply, frame).await;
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
impl<B: port::Sessions> SessionHandler for Ingress<B> {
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
        let mut reg: Registration =
            serde_json::from_str(r#"{"gate":"test","secret":"unused"}"#).unwrap();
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
    fn only_direct_quic_can_change_address_with_the_same_live_binding() {
        let open = Origin {
            gate: "east".into(),
            generation: 3,
            session: 7,
            client: "127.0.0.1:1".parse().unwrap(),
            peer: "127.0.0.1:1".parse().unwrap(),
            transport: 2,
            source: 1,
            binding: None,
        };
        let binding = Binding {
            generation: 4,
            user: 9,
            device: "a".into(),
            epoch: 5,
        };
        let mut frame = open.clone();
        frame.binding = Some(binding.clone());
        frame.client.set_port(2);
        assert!(!matches_session(&open, &frame, Some(&binding)));
        frame.peer = frame.client;
        assert!(matches_session(&open, &frame, Some(&binding)));
        assert!(!matches_session(&open, &frame, None));
        let mut other = open.clone();
        other.source = 2;
        frame.source = 2;
        assert!(!matches_session(&other, &frame, Some(&binding)));
        other.transport = 1;
        frame.transport = 1;
        other.source = 1;
        frame.source = 1;
        assert!(!matches_session(&other, &frame, Some(&binding)));
    }

    #[test]
    fn reverse_delivery_fences_late_receipts_and_expired_leases() {
        let routes = Routes::default();
        let link = SessionId::new(1);
        let id = SessionId::new(2);
        let origin = Origin {
            gate: "g".into(),
            generation: 3,
            session: 4,
            client: "127.0.0.1:1".parse().unwrap(),
            peer: "127.0.0.1:1".parse().unwrap(),
            transport: 1,
            source: 1,
            binding: None,
        };
        let key = origin.session;
        let view: &dyn port::Routes = &routes;
        let live = |closing| view.delivery_live(id, link, &origin, closing);
        assert!(!live(false));
        routes.nodes.insert(
            link,
            Node {
                sessions: HashMap::from([(key, id)]),
                id: origin.gate.clone(),
                generation: 3,
                last: Instant::now(),
                routed: true,
                retirements: Default::default(),
            },
        );
        let other = SessionId::new(7);
        let previous = SessionId::new(8);
        let retired = CancellationToken::new();
        routes.nodes.insert(
            other,
            Node {
                sessions: HashMap::from([(key, previous)]),
                id: origin.gate.clone(),
                generation: 2,
                last: Instant::now(),
                routed: true,
                retirements: Default::default(),
            },
        );
        routes.reverse.insert(
            previous,
            (
                other,
                Arc::new(Origin {
                    generation: 2,
                    ..origin.clone()
                }),
                retired.clone(),
            ),
        );
        routes.reverse.insert(
            id,
            (link, Arc::new(origin.clone()), CancellationToken::new()),
        );
        let (original_link, original, cancellation) = view.resolve(previous).unwrap();
        assert!(Arc::ptr_eq(&original, &view.resolve(previous).unwrap().1));
        assert_eq!(original_link, other);
        assert_eq!(original.generation, 2);
        assert!(!cancellation.is_cancelled());
        assert_eq!(routes.unlink(other).unwrap().sessions.len(), 1);
        assert!(routes.unlink(other).is_none());
        assert!(retired.is_cancelled());
        assert!(cancellation.is_cancelled());
        assert!(view.resolve(previous).is_none());
        assert!(!routes.reverse.get(&id).unwrap().2.is_cancelled());
        assert!(live(false));
        routes.nodes.get_mut(&link).unwrap().sessions.remove(&key);
        assert!(!live(false));
        assert!(live(true));
        routes
            .nodes
            .get_mut(&link)
            .unwrap()
            .sessions
            .insert(key, SessionId::new(5));
        assert!(!live(true));
        assert!(!live(false));
        routes
            .nodes
            .get_mut(&link)
            .unwrap()
            .sessions
            .insert(key, id);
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
            .insert(old, (link, Arc::new(origin.clone()), token.clone()));
        routes
            .reverse
            .insert(current, (link, Arc::new(origin), replacement.clone()));
        routes.retire(old);
        routes.retire(old);
        assert!(token.is_cancelled());
        assert!(!replacement.is_cancelled());
        assert!(routes.reverse.contains_key(&current));
    }
}
