mod catalog;
mod dial;
mod discovery;
mod lease;
use anyhow::{ensure, Context, Result};
use bytes::Bytes;
mod sessions;
use sessions::Sessions;
use msgtrans::*;
use privchat_gate::Listeners;
use privchat_internal::*;
use serde::Deserialize;
use std::{
    sync::{Arc, OnceLock, Weak},
    time::Duration,
};
use tokio::{
    sync::{RwLock, Semaphore},
    time::{sleep, timeout},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    node_id: String,
    #[serde(default = "single_link")]
    pool_size: u8,
    #[serde(default)]
    directory_routed: bool,
    #[serde(default)]
    seeds: Vec<String>,
    discovery_dir: Option<std::path::PathBuf>,
    pins: Vec<String>,
    cert: String,
    key: String,
    tcp: String,
    ws: String,
    quic: String,
    max_connections: usize,
}
fn single_link() -> u8 {
    1
}

struct Pool {
    links: Vec<Arc<Link>>,
    endpoints: Vec<String>,
    term: u64,
    revision: u64,
}

impl Pool {
    fn current(&self, link: &Arc<Link>) -> bool {
        link.deadline.live() && self.links.iter().any(|active| Arc::ptr_eq(active, link))
    }

    #[cfg(test)]
    fn find(&self, generation: u64) -> Option<Arc<Link>> {
        self.links
            .iter()
            .find(|link| link.generation == generation && link.deadline.live())
            .cloned()
    }
}

struct Link {
    verify_trace: bool,
    target: Option<(directory_agent::View, directory_agent::Target)>,
    deadline: lease::Deadline,
    retired: tokio::sync::Notify,
    slot: u8,
    used: std::sync::atomic::AtomicBool,
    client: TransportClient,
    generation: u64,
}
impl Link {
    fn authorized(&self) -> bool {
        self.target
            .as_ref()
            .is_none_or(|(view, target)| view.permits(target))
    }

    async fn withdrawn(&self) {
        if self.target.is_none() {
            return std::future::pending().await;
        }
        while self.authorized() {
            sleep(Duration::from_millis(250)).await;
        }
    }
}

struct RemoteMsgBackend {
    directory: Option<directory_agent::View>,
    id: String,
    discovery: discovery::Writer,
    server: OnceLock<Weak<TransportServer>>,
    instance: [u8; 16],
    pool: RwLock<Pool>,
    next: std::sync::atomic::AtomicUsize,
    catalog: Option<catalog::Channel>,
    sessions: Sessions<catalog::Session, Link>,
    requests: Arc<Semaphore>,
    deliveries: Arc<Semaphore>,
}
impl RemoteMsgBackend {
    fn server(&self) -> Arc<TransportServer> {
        self.server.get().unwrap().upgrade().expect("live listener")
    }
    async fn call(&self, sid: SessionId, p: Packet, r: Option<Responder>) -> Result<()> {
        let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
        // Only the trusted ingress creates this ID. Never copy client extensions.
        let trace = uuid::Uuid::new_v4();
        tokio::time::timeout_at(deadline, self.call_until(sid, p, r, deadline, trace))
            .await
            .context("Gate request deadline")
            .and_then(|result| result)
            .map_err(|e| anyhow::anyhow!("traceId={} {e}", trace.simple()))
    }
    async fn call_until(
        &self,
        sid: SessionId,
        p: Packet,
        r: Option<Responder>,
        deadline: tokio::time::Instant,
        trace: uuid::Uuid,
    ) -> Result<()> {
        let snapshot = self.sessions.snapshot(sid)?;
        let origin = snapshot.origin();
        let link = snapshot.link();
        ensure!(link.deadline.live(), "retired link");
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        ensure!(remaining.as_millis() > 0, "expired Gate request");
        let _permit = self.requests.clone().try_acquire_owned()?;
        if let Some(session) = &snapshot.pinned {
            ensure!(p.biz_type() != catalog::AUTH, "reauthorization requires reconnect");
            if p.biz_type() == catalog::RPC && !(session.routes.allows_unmarked() && p.metadata().is_empty()) {
                let reply = r.context("one-way catalog RPC")?;
                let body = self.catalog_rpc(sid, &snapshot, &origin, p, trace, remaining).await?;
                reply.respond(body).await?;
                return Ok(());
            }
        }
        let ext = origin.encode_request(Some(trace.into_bytes()), Some(remaining))?;
        if let Some(reply) = r {
            let started =
                (origin.binding.is_some() && timing::enabled()).then(std::time::Instant::now);
            let data = link
                .client
                .request_packet_with_options(
                    p.payload().clone(),
                    RequestOptions::new()
                        .biz_type(p.biz_type())
                        .metadata(ext)
                        .timeout(remaining),
                )
                .await?;
            if let Some(start) = started {
                timing::write(format!(
                    "gate_rpc_us {} {}",
                    trace.simple(),
                    start.elapsed().as_micros()
                ));
            }
            ensure!(link.deadline.live(), "retired response");
            trace_header::verify_reply(
                link.verify_trace,
                Some(trace.into_bytes()),
                data.metadata(),
            )?;
            let (binding, body) = split_response(data.into_payload())?;
            let mut accepted = None;
            if let Some(channel) = &self.catalog {
                if p.biz_type() == catalog::AUTH && link.verify_trace && origin.binding.is_none()
                    && binding.as_ref().is_some_and(|b| b.user > 0 && b.epoch > 0 && b.generation > 0)
                    && !p.metadata().is_empty() && link.authorized()
                {
                    accepted = catalog::negotiate(channel, p.metadata())?;
                }
            }
            let mut options = SendOptions::new();
            let pinned = if let Some((session, ack)) = accepted {
                options = options.biz_type(catalog::AUTH_RESPONSE).metadata(ack);
                Some(session)
            } else {
                None
            };
            self.sessions.confirm(sid, &snapshot, binding, pinned)?;
            reply.respond_with_options(body, options).await?;
        } else {
            link.client
                .send_with_options(
                    p.payload().clone(),
                    SendOptions::new().biz_type(p.biz_type()).metadata(ext),
                )
                .await?;
        }
        Ok(())
    }
    async fn deliver(&self, link: &Arc<Link>, p: &ClientRequest) -> Result<Bytes> {
        ensure!(link.deadline.live(), "retired delivery");
        let data = p.payload();
        ensure!(data.len() >= 10, "short delivery");
        let sid = SessionId::new(u64::from_be_bytes(data[1..9].try_into()?));
        let target = self.sessions.delivery(sid, link)?;
        let server = self.server();
        let result = match data[0] {
            WRITE => {
                server
                    .send_with_options(sid, data.slice(10..), SendOptions::new().biz_type(data[9]))
                    .await?;
                Bytes::new()
            }
            REQUEST => {
                server
                    .request_with_options(
                        sid,
                        data.slice(10..),
                        RequestOptions::new().biz_type(data[9]),
                    )
                    .await?
            }
            DROP_SESSION => {
                server.force_close_session(sid).await?;
                Bytes::new()
            }
            _ => anyhow::bail!("unknown delivery"),
        };
        ensure!(
            link.deadline.live(),
            "retired delivery response"
        );
        ensure!(
            self.sessions.delivered(sid, &target, data[0] == DROP_SESSION),
            "retired or replaced delivery target"
        );
        Ok(result)
    }
    async fn run_link(
        self: &Arc<Self>,
        candidates: Vec<String>,
        cfg: &Config,
        secret: &str,
        slot: u8,
    ) -> Result<()> {
        // Directory mode ignores static and learned endpoints, including previously
        // persisted hints. Revalidate the same generation before registration.
        let allowed = self.directory.as_ref().map(|view| {
            if cfg.directory_routed { view.follower_ingress() } else { view.targets() }
        });
        let candidates = if let Some(targets) = &allowed {
            let mut discovered: Vec<_> = targets.iter().map(|t| t.address.to_string()).collect();
            if cfg.directory_routed {
                let pool = self.pool.read().await;
                let occupied = pool.links.iter().find_map(|l| {
                    l.target.as_ref().map(|(_, t)| t.address.to_string())
                });
                discovered = routed_slot(discovered, cfg.pool_size, slot, occupied.as_deref());
            } else if slot > 0 && discovered.len() > 1 {
                discovered.swap(0, 1);
            }
            discovered
        } else {
            candidates
        };
        ensure!(!candidates.is_empty(), "waiting for eligible Msg endpoints");
        let authorized = |seed: &str| {
            self.directory.as_ref().is_none_or(|view| {
                allowed
                    .iter()
                    .flatten()
                    .any(|t| t.address.to_string() == seed && view.permits(t))
            })
        };
        let (term, revision, known) = {
            let pool = self.pool.read().await;
            (pool.term, pool.revision, pool.endpoints.clone())
        };
        let (seed, client, mut events, lease, sent, verify_trace) = dial::open(
            candidates,
            cfg,
            secret,
            term,
            revision,
            &known,
            self.instance,
            slot,
            authorized,
        )
        .await?;
        let generation = lease.generation;
        let target = match (&self.directory, allowed) {
            (Some(view), Some(nodes)) => {
                let Some(node) = nodes
                    .into_iter()
                    .find(|t| t.address.to_string() == seed && view.permits(t))
                else {
                    let _ = client.shutdown().await;
                    anyhow::bail!("Msg endpoint retired during registration");
                };
                Some((view.clone(), node))
            }
            _ => None,
        };
        let link = Arc::new(Link {
            verify_trace,
            target,
            deadline: lease::Deadline::new(sent),
            client,
            generation,
            retired: Default::default(),
            slot,
            used: Default::default(),
        });
        {
            let mut pool = self.pool.write().await;
            if !link.deadline.live()
                || !link.authorized()
                || lease.topology_term < pool.term
                || lease.revision < pool.revision
                || (lease.revision != 0
                    && lease.revision == pool.revision
                    && pool.endpoints != lease.endpoints)
                || pool.links.iter().any(|l| l.generation == generation)
                || (cfg.directory_routed && lease.topology_term == pool.term
                    && pool.links.iter().any(|l| l.target.as_ref().is_some_and(|(_, t)| {
                        t.address.to_string() == seed
                    })))
            {
                drop(pool);
                let _ = link.client.shutdown().await;
                anyhow::bail!("conflicting or stale pool lease");
            }
            if lease.topology_term > pool.term {
                for previous in pool.links.drain(..) {
                    previous.deadline.retire();
                    previous.retired.notify_one();
                }
            }
            pool.term = lease.topology_term;
            pool.revision = lease.revision;
            pool.endpoints = lease.endpoints;
            self.discovery.refresh(cfg, &pool.endpoints);
            // A seed can teach us the current list without being an active
            // endpoint. Never publish that transport to business sessions.
            if pool.revision > 0 && !pool.endpoints.contains(&seed) {
                drop(pool);
                let _ = link.client.shutdown().await;
                anyhow::bail!("seed returned topology without its own address");
            }
            pool.links.push(link.clone());
            if let Some(view) = &self.directory {
                view.set_ready(true);
            }
            eprintln!("Msg topology term={}", pool.term);
            eprintln!("Gate response_trace={verify_trace}");
            eprintln!("Gate {} registered at {seed}", self.id);
            eprintln!("Gate pool active={} slot={slot}", pool.links.len());
        }
        let renewal = async {
            let mut refreshed = tokio::time::Instant::now();
            loop {
                sleep(Duration::from_secs(HEARTBEAT_SECS)).await;
                let revision = self.pool.read().await.revision;
                ensure!(link.deadline.live(), "Gate lease expired");
                let sent = std::time::Instant::now();
                let ok = control(
                    &link.client,
                    HEARTBEAT,
                    Bytes::copy_from_slice(&revision.to_be_bytes()),
                )
                .await?;
                let update = if ok.as_ref() == b"ok" {
                    None
                } else {
                    let snapshot: Advertisement = serde_json::from_slice(&ok)?;
                    snapshot.validate()?;
                    ensure!(snapshot.revision > revision, "stale Msg topology update");
                    Some(snapshot)
                };
                ensure!(
                    link.deadline.renew(sent, std::time::Instant::now()),
                    "late Gate renewal"
                );
                if let Some(snapshot) = update {
                    let mut pool = self.pool.write().await;
                    ensure!(pool.current(&link), "retired pool link");
                    if snapshot.revision < pool.revision {
                        continue;
                    }
                    if snapshot.revision == pool.revision {
                        ensure!(
                            pool.endpoints == snapshot.endpoints,
                            "conflicting Msg topology"
                        );
                        continue;
                    }
                    pool.revision = snapshot.revision;
                    pool.endpoints = snapshot.endpoints;
                    self.discovery.refresh(cfg, &pool.endpoints);
                    refreshed = tokio::time::Instant::now();
                    eprintln!("Msg topology refreshed revision={}", pool.revision);
                } else if refreshed.elapsed() >= Duration::from_secs(6 * 3600) {
                    self.discovery
                        .refresh(cfg, &self.pool.read().await.endpoints);
                    refreshed = tokio::time::Instant::now();
                }
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        };
        let reader = async {
            while let Some(event) = events.next().await {
                match event {
                    ClientEvent::Disconnected { .. } => break,
                    ClientEvent::Request(p) => {
                        let Ok(permit) = self.deliveries.clone().try_acquire_owned() else {
                            p.respond_detached(vec![0]);
                            continue;
                        };
                        let gate = self.clone();
                        let source = link.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let mut out = vec![0];
                            if let Ok(Ok(payload)) =
                                timeout(Duration::from_secs(11), gate.deliver(&source, &p)).await
                            {
                                out[0] = 1;
                                out.extend_from_slice(&payload);
                            }
                            let _ = p.respond(out).await;
                        });
                    }
                    _ => {}
                }
            }
        };
        let reason = tokio::select! {
            _ = link.withdrawn() => "directory_withdrawal",
            _ = reader => "upstream_disconnect",
            _ = renewal => "renewal_failed",
            _ = link.retired.notified() => "retired",
        };
        link.deadline.retire();
        eprintln!("Gate link ended slot={slot} reason={reason}");
        {
            let mut pool = self.pool.write().await;
            pool.links.retain(|l| !Arc::ptr_eq(l, &link));
            if pool.links.is_empty() {
                if let Some(view) = &self.directory {
                    view.set_ready(false);
                }
            }
        }
        for id in self.sessions.ids(&link) {
            if self.sessions.retire(id, &link) {
                let _ = self.server().force_close_session(id).await;
            }
        }
        let _ = link.client.shutdown().await;
        Ok(())
    }
}
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);

// msgtrans starts its response timer after write confirmation. Also bound
// the write itself so a wedged socket cannot pin the renewal loop.
async fn control(client: &TransportClient, ext: &'static [u8], data: Bytes) -> Result<Bytes> {
    Ok(control_packet(client, ext, data).await?.into_payload())
}
async fn control_packet(
    client: &TransportClient,
    ext: &'static [u8],
    data: Bytes,
) -> Result<Packet> {
    let opts = RequestOptions::new()
        .metadata(Bytes::from_static(ext))
        .timeout(CONTROL_TIMEOUT);
    Ok(timeout(
        CONTROL_TIMEOUT,
        client.request_packet_with_options(data, opts),
    )
    .await
    .context("Gate control deadline")??)
}
#[async_trait::async_trait]
impl SessionHandler for RemoteMsgBackend {
    async fn on_connected(&self, sid: SessionId, info: ConnectionInfo) {
        let active = self.pool.read().await;
        let index = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Some(link) = active
            .links
            .iter()
            .cycle()
            .skip(index % active.links.len().max(1))
            .take(active.links.len())
            .find(|l| l.deadline.live() && l.authorized())
            .cloned()
        else {
            drop(active);
            let _ = self.server().force_close_session(sid).await;
            return;
        };
        let protocol = info.protocol.to_lowercase();
        let client = info.client_addr();
        let Some(source) = privchat_internal::link::source_code(client.source) else {
            drop(active);
            let _ = self.server().force_close_session(sid).await;
            return;
        };
        let origin = Origin {
            gate: self.id.clone(),
            generation: link.generation,
            session: sid.as_u64(),
            client: client.addr,
            peer: info.ingress().map_or(client.addr, |_| info.peer_addr),
            transport: if protocol.contains("quic") {
                2
            } else if protocol.contains("ws") || protocol.contains("websocket") {
                3
            } else {
                1
            },
            source,
            binding: None,
        };
        let Ok(header) = origin.encode() else {
            drop(active);
            let _ = self.server().force_close_session(sid).await;
            return;
        };
        self.sessions.insert(sid, origin, info, &link);
        drop(active);
        if !link.deadline.live() {
            let _ = self.server().force_close_session(sid).await;
            return;
        }
        let result = control(&link.client, OPEN, header).await;
        if !matches!(result,Ok(x) if x.as_ref()==b"ok") || !self.pool.read().await.current(&link) {
            let _ = self.server().force_close_session(sid).await;
        } else if !link.used.swap(true, std::sync::atomic::Ordering::Relaxed) {
            eprintln!("Gate pool first session slot={}", link.slot);
        }
    }
    async fn on_request(&self, sid: SessionId, p: Packet, r: Responder) {
        if let Err(e) = self.call(sid, p, Some(r)).await {
            eprintln!("request failed: {e}");
            let _ = self.server().force_close_session(sid).await;
        }
    }
    async fn on_message(&self, sid: SessionId, p: Packet, _: SessionSender) {
        // msgtrans also delivers unmatched responses here after cancellation.
        // A late receipt must never be dispatched as a new one-way frame.
        if p.packet_type() != msgtrans::PacketType::OneWay {
            return;
        }
        if let Err(error) = self.call(sid, p, None).await {
            eprintln!("one-way failed: {error}");
            let _ = self.server().force_close_session(sid).await;
        }
    }
    async fn on_disconnected(&self, sid: SessionId, _: CloseReason) {
        if let Some(l) = self.sessions.remove(sid) {
            if l.deadline.live() {
                let close = l.client.send_with_options(
                    sid.as_u64().to_be_bytes().to_vec(),
                    SendOptions::new().metadata(Bytes::from_static(CLOSE)),
                );
                if !matches!(timeout(CONTROL_TIMEOUT, close).await, Ok(Ok(_))) {
                    // The Msg may still hold the virtual session. Retiring
                    // this link forces cleanup without touching other slots.
                    eprintln!("Gate close unconfirmed slot={}", l.slot);
                    l.deadline.retire();
                    l.retired.notify_one();
                }
            }
        }
    }
}
const MAX_INFLIGHT: usize = 2048;

#[tokio::main]
async fn main() -> Result<()> {
    let _timing = (std::env::var("PRIVCHAT_GATE_TIMING").as_deref() == Ok("1")).then(timing::start);
    let mut args = std::env::args().skip(1);
    let file = match args.next().as_deref() {
        Some("--config-file") => args.next().context("expected config path")?,
        None => "gate.toml".into(),
        Some("--help" | "-h") => {
            println!("privchat-gate --config-file gate.toml");
            return Ok(());
        }
        _ => anyhow::bail!("expected --config-file PATH"),
    };
    ensure!(args.next().is_none(), "unexpected argument");
    let cfg: Config = toml::from_str(&std::fs::read_to_string(file)?)?;
    let settings = directory_agent::Settings::from_env()?;
    ensure!(!cfg.directory_routed || settings.is_some(), "routed discovery needs a directory");
    if let Some(directory) = &settings {
        ensure!(
            directory.node == cfg.node_id,
            "Gate directory identity mismatch"
        );
        ensure!(
            cfg.seeds.is_empty() && cfg.discovery_dir.is_none(),
            "directory mode excludes Msg seeds and persisted hints"
        );
    }
    ensure!(
        (settings.is_some() || !cfg.seeds.is_empty())
            && !cfg.pins.is_empty()
            && (1..=128).contains(&cfg.node_id.len())
            && (1..=2).contains(&cfg.pool_size)
            && cfg.max_connections > 0,
        "missing gate settings"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            std::fs::metadata(&cfg.key)?.permissions().mode() & 0o077 == 0,
            "private key must not be accessible to group or others"
        );
    }
    let secret = std::env::var("PRIVCHAT_GATE_SECRET")?;
    ensure!(secret.len() >= 32, "gate secret too short");
    let probe = if std::env::var("PRIVCHAT_GATE_RPC_PROBE").as_deref() == Ok("1") {
        Some(settings.clone().context("RPC probe requires a directory")?)
    } else {
        None
    };
    let catalog_settings = match std::env::var_os("PRIVCHAT_GATE_CATALOG_RPC") {
        None => None,
        Some(v) if v == "1" => Some(settings.clone().context("Gate catalog requires directory")?),
        Some(_) => anyhow::bail!("invalid PRIVCHAT_GATE_CATALOG_RPC"),
    };
    let agent = settings
        .map(|c| directory_agent::Agent::start(c, directory::Role::Gate, None))
        .transpose()?;
    if let (Some(cfg), Some(agent)) = (probe, &agent) {
        let view = agent.view();
        tokio::spawn(async move {
            for _ in 0..300 {
                if view.live() {
                    match view.probe_logic_routes(&cfg).await {
                        Ok(ids) => eprintln!("Logic RPC probe methods={} digest={}", ids.len(), gate_routes::TABLE_SHA256),
                        Err(err) => eprintln!("Logic RPC probe failed: {err}"),
                    }
                    return;
                }
                sleep(Duration::from_millis(100)).await;
            }
            eprintln!("Logic RPC probe skipped: no Gate lease");
        });
    }
    let gate = Arc::new(RemoteMsgBackend {
        directory: agent.as_ref().map(directory_agent::Agent::view),
        id: cfg.node_id.clone(),
        discovery: discovery::Writer::new(&cfg),
        server: OnceLock::new(),
        instance: *uuid::Uuid::new_v4().as_bytes(),
        pool: RwLock::new(Pool {
            links: Vec::new(),
            endpoints: discovery::load(&cfg),
            term: 0,
            revision: 0,
        }),
        next: Default::default(),
        catalog: catalog_settings.zip(agent.as_ref()).map(|(cfg,a)| catalog::start(a.view(),cfg)),
        sessions: Sessions::new(),
        requests: Arc::new(Semaphore::new(MAX_INFLIGHT)),
        deliveries: Arc::new(Semaphore::new(MAX_INFLIGHT)),
    });
    let server = Listeners {
        tcp: cfg.tcp.clone(),
        ws: cfg.ws.clone(),
        quic: cfg.quic.clone(),
        limit: cfg.max_connections,
        cert: std::fs::read_to_string(&cfg.cert)?,
        key: std::fs::read_to_string(&cfg.key)?,
    }
    .build(gate.clone())
    .await?;
    gate.server.set(Arc::downgrade(&server)).unwrap();
    if std::env::var("PRIVCHAT_DRAIN_STATS").as_deref() == Ok("1") {
        let weak = Arc::downgrade(&gate);
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_secs(1)).await;
                let Some(gate) = weak.upgrade() else { break };
                eprintln!(
                    "drain gate sessions={} requests={} deliveries={}",
                    gate.sessions.len(),
                    MAX_INFLIGHT - gate.requests.available_permits(),
                    MAX_INFLIGHT - gate.deliveries.available_permits(),
                );
            }
        });
    }
    let maintain = |slot: u8| {
        let gate = &gate;
        let cfg = &cfg;
        let secret = &secret;
        async move {
            let mut cold = true;
            let mut backoff = 250;
            loop {
                if gate
                    .directory
                    .as_ref()
                    .is_some_and(|view| view.targets().is_empty())
                {
                    sleep(Duration::from_millis(250)).await;
                    backoff = 250;
                    continue;
                }
                let (discovered, versioned) = {
                    let pool = gate.pool.read().await;
                    (pool.endpoints.clone(), pool.revision != 0)
                };
                let mut candidates = Vec::new();
                let (first, second) = if cold && !versioned {
                    (&cfg.seeds, &discovered)
                } else {
                    (&discovered, &cfg.seeds)
                };
                // During a normal election give the live list exclusive
                // priority. Static seeds can rediscover a newer list later.
                let fallback = !versioned || backoff >= 4000;
                for seed in first.iter().chain(second.iter().filter(|_| fallback)) {
                    if !candidates.contains(seed) {
                        candidates.push(seed.clone());
                    }
                }
                if slot > 0 && first.len() > 1 && candidates.len() > 1 {
                    candidates.swap(0, 1);
                }
                match gate.run_link(candidates, cfg, secret, slot).await {
                    Ok(()) => {
                        cold = false;
                        backoff = 250;
                    }
                    Err(e) => eprintln!("Gate reconnect: {e}"),
                }
                let jitter = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .subsec_nanos() as u64
                    % backoff;
                sleep(Duration::from_millis(backoff + jitter)).await;
                backoff = (backoff * 2).min(8000);
            }
        }
    };
    let connect = async {
        if cfg.pool_size == 2 {
            tokio::join!(maintain(0), maintain(1));
        } else {
            maintain(0).await;
        }
    };
    tokio::select! {r=server.serve()=>r?,_=connect=>{},_=tokio::signal::ctrl_c()=>{}}
    if let Some(agent) = agent {
        agent.shutdown().await;
    }
    server.shutdown().await;
    Ok(())
}

#[cfg(test)]
async fn test_link(sent: std::time::Instant) -> Result<Arc<Link>> {
    let client = TransportClientBuilder::new()
        .protocol(TcpClientConfig::new("127.0.0.1:9100")?.server_name("privchat-msg"))
        .build()
        .await?;
    Ok(Arc::new(Link {
        verify_trace: false,
        target: None,
        deadline: lease::Deadline::new(sent),
        slot: 0,
        generation: 1,
        retired: Default::default(),
        used: Default::default(),
        client,
    }))
}

#[tokio::test]
async fn retired_link_cannot_ack_on_reused_slot_or_generation() -> Result<()> {
    let now = std::time::Instant::now();
    let old = test_link(now).await?;
    let replacement = test_link(now).await?;
    let expired = test_link(now - Duration::from_secs(LEASE_SECS)).await?;
    let mut pool = Pool {
        links: vec![old.clone()],
        term: 1,
        revision: 0,
        endpoints: vec![],
    };
    assert!(pool.current(&old));
    pool.links[0] = replacement.clone();
    assert!(!pool.current(&old));
    assert!(pool.current(&replacement));
    pool.links[0] = expired.clone();
    assert!(!pool.current(&expired));
    assert!(pool.find(1).is_none());
    for link in [old, replacement, expired] {
        let _ = link.client.shutdown().await;
    }
    Ok(())
}

// Disjoint candidates keep racing dials from installing the same ingress
// on both slots. A lone surviving ingress remains usable on slot zero.
fn routed_slot(mut addresses: Vec<String>, width: u8, slot: u8, occupied: Option<&str>) -> Vec<String> {
    addresses.sort_unstable();
    addresses.dedup();
    if let Some(active) = occupied {
        addresses.retain(|address| address != active);
        return addresses;
    }
    addresses.into_iter().skip(slot as usize).step_by(width as usize).collect()
}

#[test]
fn routed_slots_split_duplicates_and_retain_a_single_survivor() {
    let addresses = vec!["b".to_owned(), "a".to_owned(), "a".to_owned()];
    // A surviving slot may move in the sorted order when a voter returns.
    assert_eq!(routed_slot(addresses.clone(), 2, 1, Some("b")), ["a"]);
    assert_eq!(routed_slot(addresses.clone(), 2, 0, Some("a")), ["b"]);
    assert_eq!(routed_slot(addresses.clone(), 2, 0, None), ["a"]);
    assert_eq!(routed_slot(addresses, 2, 1, None), ["b"]);
    assert_eq!(routed_slot(vec!["b".into()], 2, 0, None), ["b"]);
    assert!(routed_slot(vec!["b".into()], 2, 1, None).is_empty());
}

#[tokio::test]
#[ignore = "optimized upstream lookup benchmark"]
async fn upstream_lookup_cost() -> Result<()> {
    use std::{hint::black_box, time::Instant};
    let link = test_link(Instant::now()).await?;
    let pool = RwLock::new(Pool {
        links: vec![link.clone()],
        term: 1,
        revision: 0,
        endpoints: vec![],
    });
    let runtime = tokio::runtime::Handle::current();
    for readers in [1, 4] {
        let mut samples = [[0.0; 7]; 2];
        for round in 0..7 {
            for side in [round % 2, 1 - round % 2] {
                let start = Instant::now();
                std::thread::scope(|scope| {
                    for _ in 0..readers {
                        scope.spawn(|| runtime.block_on(async {
                            for _ in 0..50000 {
                                if side == 0 {
                                    let target = pool.read().await.find(black_box(1)).unwrap();
                                    assert!(pool.read().await.current(black_box(&target)));
                                } else {
                                    let target = black_box(&link);
                                    assert!(target.deadline.live());
                                    assert!(black_box(target).deadline.live());
                                }
                            }
                        }));
                    }
                });
                samples[side][round] =
                    start.elapsed().as_nanos() as f64 / (readers * 50000) as f64;
            }
        }
        for sample in &mut samples {
            sample.sort_by(f64::total_cmp);
        }
        println!("upstream readers={readers} ns/pair previous={:.2} pinned={:.2}", samples[0][3], samples[1][3]);
    }
    link.client.shutdown().await?;
    Ok(())
}
