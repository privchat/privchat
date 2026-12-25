mod dial;
mod discovery;
use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use dashmap::DashMap;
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
struct Link {
    client: TransportClient,
    generation: u64,
}
struct RemoteMsgBackend {
    id: String,
    discovery: discovery::Writer,
    server: OnceLock<Weak<TransportServer>>,
    link: RwLock<Option<Arc<Link>>>,
    sessions: DashMap<SessionId, (Origin, ConnectionInfo)>,
    requests: Arc<Semaphore>,
    deliveries: Arc<Semaphore>,
}
impl RemoteMsgBackend {
    fn server(&self) -> Arc<TransportServer> {
        self.server.get().unwrap().upgrade().expect("live listener")
    }
    async fn call(&self, sid: SessionId, p: Packet, r: Option<Responder>) -> Result<()> {
        let (mut origin, info) = self.sessions.get(&sid).context("missing session")?.clone();
        if origin.transport == 2 {
            origin.client = info.current_peer_addr();
            origin.peer = origin.client;
        }
        let link = self.link.read().await.clone().context("not registered")?;
        ensure!(link.generation == origin.generation, "retired link");
        let trace =
            (r.is_some() && origin.binding.is_some() && timing::enabled()).then(uuid::Uuid::new_v4);
        let ext = origin.encode_traced(trace.map(|id| *id.as_bytes()))?;
        let _permit = self.requests.clone().try_acquire_owned()?;
        if let Some(reply) = r {
            let started = trace.map(|_| std::time::Instant::now());
            let data = link
                .client
                .request_with_options(
                    p.payload().clone(),
                    RequestOptions::new()
                        .biz_type(p.biz_type())
                        .ext_header(ext)
                        .timeout(Duration::from_secs(15)),
                )
                .await?;
            if let (Some(id), Some(start)) = (trace, started) {
                timing::write(format!(
                    "gate_rpc_us {} {}",
                    id.simple(),
                    start.elapsed().as_micros()
                ));
            }
            let (binding, body) = split_response(data)?;
            {
                let mut target = self.sessions.get_mut(&sid).context("retired session")?;
                ensure!(target.0.generation == origin.generation, "stale response");
                target.0.binding = binding;
            }
            reply.respond(body).await?;
        } else {
            link.client
                .send_with_options(
                    p.payload().clone(),
                    SendOptions::new().biz_type(p.biz_type()).ext_header(ext),
                )
                .await?;
        }
        Ok(())
    }
    async fn deliver(&self, generation: u64, p: &ClientRequest) -> Result<Bytes> {
        let data = p.payload();
        ensure!(data.len() >= 10, "short delivery");
        let sid = SessionId::new(u64::from_be_bytes(data[1..9].try_into()?));
        ensure!(
            self.sessions
                .get(&sid)
                .is_some_and(|o| o.0.generation == generation),
            "stale target"
        );
        let server = self.server();
        match data[0] {
            WRITE => {
                server
                    .send_with_options(sid, data.slice(10..), SendOptions::new().biz_type(data[9]))
                    .await?;
            }
            REQUEST => {
                return Ok(server
                    .request_with_options(
                        sid,
                        data.slice(10..),
                        RequestOptions::new().biz_type(data[9]),
                    )
                    .await?)
            }
            DROP_SESSION => {
                server.force_close_session(sid).await?;
            }
            _ => anyhow::bail!("unknown delivery"),
        }
        Ok(Bytes::new())
    }
    async fn run_link(
        self: &Arc<Self>,
        candidates: Vec<String>,
        cfg: &Config,
        secret: &str,
        discovered: &mut Vec<String>,
    ) -> Result<()> {
        let (seed, client, mut events, lease) = dial::open(candidates, cfg, secret).await?;
        let generation = lease.generation;
        *discovered = lease.endpoints;
        self.discovery.refresh(cfg, discovered);
        let link = Arc::new(Link { client, generation });
        *self.link.write().await = Some(link.clone());
        eprintln!("Gate {} registered at {seed}", self.id);
        let renewal = async {
            let mut refreshed = tokio::time::Instant::now();
            loop {
                sleep(Duration::from_secs(LEASE_SECS / 3)).await;
                let ok = link
                    .client
                    .request_with_options(Bytes::new(), control(HEARTBEAT))
                    .await?;
                ensure!(ok.as_ref() == b"ok", "lease lost");
                if refreshed.elapsed() >= Duration::from_secs(6 * 3600) {
                    self.discovery.refresh(cfg, discovered);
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
                        tokio::spawn(async move {
                            let _permit = permit;
                            let mut out = vec![0];
                            if let Ok(Ok(payload)) =
                                timeout(Duration::from_secs(11), gate.deliver(generation, &p)).await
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
        tokio::select! {_ = reader=>{},_ = renewal=>{}}
        *self.link.write().await = None;
        let ids: Vec<_> = self
            .sessions
            .iter()
            .filter(|x| x.0.generation == generation)
            .map(|x| *x.key())
            .collect();
        for id in ids {
            self.sessions.remove(&id);
            let _ = self.server().force_close_session(id).await;
        }
        let _ = link.client.shutdown().await;
        Ok(())
    }
}
fn control(ext: &'static [u8]) -> RequestOptions {
    RequestOptions::new()
        .ext_header(Bytes::from_static(ext))
        .timeout(Duration::from_secs(5))
}
#[async_trait::async_trait]
impl SessionHandler for RemoteMsgBackend {
    async fn on_connected(&self, sid: SessionId, info: ConnectionInfo) {
        let active = self.link.read().await;
        let Some(link) = active.clone() else {
            let _ = self.server().force_close_session(sid).await;
            return;
        };
        let protocol = info.protocol.to_lowercase();
        let client = info.client_addr();
        let Some(source) = privchat_gate::source_code(client.source) else {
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
            let _ = self.server().force_close_session(sid).await;
            return;
        };
        self.sessions.insert(sid, (origin, info));
        drop(active);
        let result = link
            .client
            .request_with_options(header, control(OPEN))
            .await;
        if !matches!(result,Ok(x) if x.as_ref()==b"ok") {
            let _ = self.server().force_close_session(sid).await;
        }
    }
    async fn on_request(&self, sid: SessionId, p: Packet, r: Responder) {
        if let Err(e) = self.call(sid, p, Some(r)).await {
            eprintln!("request failed: {e}");
            let _ = self.server().force_close_session(sid).await;
        }
    }
    async fn on_message(&self, sid: SessionId, p: Packet, _: SessionSender) {
        if self.call(sid, p, None).await.is_err() {
            let _ = self.server().force_close_session(sid).await;
        }
    }
    async fn on_disconnected(&self, sid: SessionId, _: CloseReason) {
        if let Some((_, (o, _))) = self.sessions.remove(&sid) {
            let link = self.link.read().await.clone();
            if let Some(l) = link.filter(|l| l.generation == o.generation) {
                let _ = l
                    .client
                    .send_with_options(
                        sid.as_u64().to_be_bytes().to_vec(),
                        SendOptions::new().ext_header(Bytes::from_static(CLOSE)),
                    )
                    .await;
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
    ensure!(
        !cfg.seeds.is_empty()
            && !cfg.pins.is_empty()
            && (1..=128).contains(&cfg.node_id.len())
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
    let gate = Arc::new(RemoteMsgBackend {
        id: cfg.node_id.clone(),
        discovery: discovery::Writer::new(&cfg),
        server: OnceLock::new(),
        link: RwLock::new(None),
        sessions: DashMap::new(),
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
    let connect = async {
        let mut discovered = discovery::load(&cfg);
        let mut cold = true;
        let mut backoff = 250;
        loop {
            let mut candidates = Vec::new();
            let (first, second) = if cold {
                (&cfg.seeds, &discovered)
            } else {
                (&discovered, &cfg.seeds)
            };
            for seed in first.iter().chain(second) {
                if !candidates.contains(seed) {
                    candidates.push(seed.clone());
                }
            }
            match gate
                .run_link(candidates, &cfg, &secret, &mut discovered)
                .await
            {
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
    };
    tokio::select! {r=server.serve()=>r?,_=connect=>{},_=tokio::signal::ctrl_c()=>{}}
    server.shutdown().await;
    Ok(())
}
