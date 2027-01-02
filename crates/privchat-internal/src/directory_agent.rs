//! One process boot, one logical lease across all authenticated Logic seeds.
mod control;
use crate::directory::{Cache, Role, Token, RENEW_AFTER_MS};
use crate::directory_link::{Answer, Call, Client, Request};
use anyhow::{ensure, Context, Result};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{atomic::{AtomicUsize, Ordering}, Arc, RwLock},
    time::{Duration, Instant},
};
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{sleep, timeout},
};
use uuid::Uuid;

#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub cluster: String,
    pub node: String,
    pub seeds: Vec<SocketAddr>,
    pub server_name: String,
    pub ca: PathBuf,
    pub certificate: PathBuf,
    pub key: PathBuf,
}

impl Settings {
    pub fn from_env() -> Result<Option<Self>> {
        let Some(path) = std::env::var_os("PRIVCHAT_DIRECTORY_CLIENT") else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(&std::fs::read(path)?)?))
    }
}

/// File can serve existing proxy sessions. Bit 0 is reserved for new work.
pub const FILE_RESUME: i64 = 2;
/// Routed follower ingress is distinct from Msg business readiness.
pub const MSG_FOLLOWER_INGRESS: i64 = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ready {
    Offline,
    Serving,
    Follower,
}
impl Ready {
    fn mask(self, serving: i64) -> i64 {
        match self {
            Self::Offline => 0,
            Self::Serving => serving,
            Self::Follower => MSG_FOLLOWER_INGRESS,
        }
    }
}

/// Disjoint open bits prevent legacy issuers from selecting a private volume.
pub const FILE_PRIVATE_OWNER: i64 = FILE_RESUME | 4;

struct Credentials {
    config: Settings,
    ca: String,
    certificate: String,
    key: String,
    role: Role,
    ready_mask: i64,
    expected_address: Option<SocketAddr>,
}

pub fn private_key(path: &std::path::Path) -> Result<String> {
    let file = std::fs::File::open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            file.metadata()?.permissions().mode() & 0o077 == 0,
            "directory key must be private"
        );
    }
    Ok(std::io::read_to_string(file)?)
}

// A lease may survive multiple withdrawals of local readiness. Only a
// response for the same uninterrupted period can confirm serving again.
#[derive(Clone, Copy)]
struct Readiness {
    mode: Ready,
    period: Uuid,
}
impl Readiness {
    fn new(mode: Ready) -> Self {
        Self { mode, period: Uuid::new_v4() }
    }

    fn change(&mut self, mode: Ready) -> bool {
        if self.mode == mode {
            return false;
        }
        *self = Self::new(mode);
        true
    }
}

struct State {
    renewed_at: Option<SocketAddr>,
    confirmed_period: Option<Uuid>,
    grant: Option<Token>,
    deadline: Instant,
    epoch: Uuid,
    generation: i64,
    endpoints: Option<Cache>,
}

#[derive(Clone)]
pub struct View {
    boot: Uuid,
    moderation: Option<Arc<ModerationLink>>,
    plan_moderation: bool,
    state: Arc<RwLock<State>>,
    readiness: watch::Sender<Readiness>,
    discovered: Arc<tokio::sync::Notify>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Target {
    pub address: SocketAddr,
    pub epoch: Uuid,
    pub node: String,
    pub generation: i64,
    caller: i64,
    required: i64,
}

impl View {
    pub fn set_ready(&self, ready: bool) {
        self.publish(if ready { Ready::Serving } else { Ready::Offline });
    }
    /// Called only by a configured routed voter, after binding its listener.
    pub fn set_follower_ingress(&self, eligible: bool) {
        self.readiness.send_if_modified(|state| {
            let next = if eligible { Ready::Follower } else { Ready::Offline };
            state.mode != Ready::Serving && state.change(next)
        });
    }
    fn publish(&self, ready: Ready) {
        self.readiness.send_if_modified(|state| state.change(ready));
    }
    pub fn boot_id(&self) -> Uuid {
        self.boot
    }
    /// Diagnostic only. Never carry these methods to another connection.
    pub async fn probe_logic_routes(&self, cfg: &Settings) -> Result<Vec<u16>> {
        let link = self.connect_catalog(cfg).await?;
        let ids = link.routes.ids().to_vec();
        link.shutdown().await?;
        Ok(ids)
    }

    pub async fn connect_catalog(&self, cfg: &Settings) -> Result<CatalogLink> {
        let current = || -> Result<_> {
            let state = self.state.read().unwrap();
            let token = state.grant.context("missing Gate lease")?;
            let addr = state.renewed_at.context("no confirmed Logic endpoint")?;
            ensure!(token.boot == self.boot && Instant::now() < state.deadline
                    && cfg.seeds.contains(&addr), "inactive Gate registration");
            Ok((token, addr))
        };
        let (token, addr) = current()?;
        let ca = std::fs::read_to_string(&cfg.ca)?;
        let cert = std::fs::read_to_string(&cfg.certificate)?;
        let key = private_key(&cfg.key)?;
        timeout(crate::directory_link::DEADLINE, async {
            let client = Client::connect(addr, &cfg.server_name, &ca, &cert, &key).await?;
            let trace = Uuid::new_v4();
            let result: Result<crate::gate_routes::Publication> = async {
                let identity = client.call(&Request::new(Call::Identity), trace).await?;
                ensure!(matches!(identity, Answer::Identity { version, cluster, node, role: Role::Gate, .. }
                    if version.epoch == token.epoch && cluster == cfg.cluster && node == cfg.node),
                    "unexpected directory identity");
                ensure!(current()? == (token, addr), "Gate lease changed");
                match client.call(&Request::new(Call::LogicRoutes(token)), trace).await? {
                    Answer::LogicRoutes(p) => Ok(p),
                    _ => anyhow::bail!("Logic publication unavailable"),
                }
            }.await;
            match result {
                Ok(routes) if current().ok() == Some((token,addr)) => Ok(CatalogLink {
                    client, routes, token, addr, view: self.clone(), node: cfg.node.clone(),
                }),
                other => {
                    client.shutdown().await?;
                    other?;
                    anyhow::bail!("Gate lease changed")
                }
            }
        }).await?
    }

    pub fn projection_grant(&self) -> Result<Token> {
        let state = self.state.read().unwrap();
        ensure!(Instant::now() < state.deadline, "inactive projection lease");
        let grant = state.grant.context("missing projection lease")?;
        ensure!(grant.boot == self.boot, "projection boot changed");
        Ok(grant)
    }
    pub fn locally_ready(&self) -> bool {
        self.readiness.borrow().mode == Ready::Serving && self.live()
    }
    pub fn serving_confirmed(&self) -> bool {
        self.confirmed_serving().is_some()
    }
    fn confirmed_serving(&self) -> Option<(Token, Uuid)> {
        let local = self.readiness.borrow();
        if local.mode != Ready::Serving {
            return None;
        }
        let state = self.state.read().unwrap();
        let grant = state.grant?;
        (state.confirmed_period == Some(local.period)
            && grant.boot == self.boot
            && Instant::now() < state.deadline)
            .then_some((grant, local.period))
    }
    pub fn live(&self) -> bool {
        let state = self.state.read().unwrap();
        Instant::now() < state.deadline
    }
    pub fn owns(&self, epoch: Uuid, generation: i64) -> bool {
        let state = self.state.read().unwrap();
        state.epoch == epoch && state.generation == generation && Instant::now() < state.deadline
    }
    pub fn follower_ingress(&self) -> Vec<Target> {
        self.targets_requiring(MSG_FOLLOWER_INGRESS)
    }
    pub fn targets(&self) -> Vec<Target> {
        self.targets_requiring(1)
    }
    pub(crate) fn targets_requiring(&self, required: i64) -> Vec<Target> {
        let state = self.state.read().unwrap();
        let Some(cache) = &state.endpoints else {
            return Vec::new();
        };
        cache
            .eligible(Instant::now(), state.deadline, required)
            .map(|(name, address, generation)| Target {
                address,
                epoch: state.epoch,
                node: name.to_owned(),
                generation,
                caller: state.generation,
                required,
            })
            .collect()
    }
    pub fn permits(&self, target: &Target) -> bool {
        let state = self.state.read().unwrap();
        state.epoch == target.epoch
            && state.generation == target.caller
            && state.endpoints.as_ref().is_some_and(|cache| {
                cache
                    .eligible(Instant::now(), state.deadline, target.required)
                    .any(|(node, address, generation)| {
                        node == target.node
                            && address == target.address
                            && generation == target.generation
                    })
            })
    }
    // Subscribe before reading the snapshot. notify_waiters also reaches
    // Notified futures created but not yet polled. No lock spans the wait.
    pub(crate) async fn await_discovery<T>(
        &self,
        end: tokio::time::Instant,
        mut select: impl FnMut() -> Option<T>,
    ) -> Result<T> {
        let grant = self.projection_grant()?;
        loop {
            let changed = self.discovered.notified();
            let lease = {
                let state = self.state.read().unwrap();
                ensure!(state.grant == Some(grant), "discovery lease changed");
                tokio::time::Instant::from_std(state.deadline)
            };
            ensure!(tokio::time::Instant::now() < end.min(lease), "discovery deadline");
            if let Some(value) = select() {
                ensure!(self.projection_grant()? == grant, "discovery lease changed");
                return Ok(value);
            }
            tokio::time::timeout_at(end.min(lease), changed).await.context("discovery timeout")?;
        }
    }
    fn revoke(&self) {
        let mut state = self.state.write().unwrap();
        state.grant = None;
        state.renewed_at = None;
        state.confirmed_period = None;
        state.deadline = Instant::now();
        state.endpoints = None;
        drop(state);
        self.discovered.notify_waiters();
    }
}

pub struct Agent {
    view: View,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}
impl Agent {
    pub fn start(
        config: Settings,
        role: Role,
        expected_address: Option<SocketAddr>,
    ) -> Result<Self> {
        Self::start_mask(
            config,
            role,
            expected_address,
            if role == Role::File { FILE_RESUME } else { 1 },
        )
    }
    pub fn start_proxy_file(
        config: Settings,
        address: SocketAddr,
        independent: bool,
    ) -> Result<Self> {
        let mask = if independent {
            FILE_PRIVATE_OWNER
        } else {
            FILE_RESUME | 1
        };
        Self::start_mask(config, Role::File, Some(address), mask)
    }
    pub(crate) fn start_issuer(config: Settings) -> Result<Self> {
        let agent = Self::start_mask(
            config,
            Role::Logic,
            None,
            crate::directory_link::issuance::ISSUER,
        )?;
        agent.view().set_ready(true);
        Ok(agent)
    }
    fn start_mask(
        config: Settings,
        role: Role,
        expected_address: Option<SocketAddr>,
        ready_mask: i64,
    ) -> Result<Self> {
        ensure!(
            (1..=16).contains(&config.seeds.len())
                && !config.server_name.is_empty()
                && !config.cluster.is_empty()
                && !config.node.is_empty(),
            "invalid directory configuration"
        );
        let credentials = Credentials {
            ca: std::fs::read_to_string(&config.ca)?,
            certificate: std::fs::read_to_string(&config.certificate)?,
            key: private_key(&config.key)?,
            config,
            role,
            ready_mask,
            expected_address,
        };
        let (readiness, ready) = watch::channel(Readiness::new(Ready::Offline));
        let (stop, shutdown) = watch::channel(false);
        let boot = Uuid::new_v4();
        let view = View {
            discovered: Default::default(),
            boot,
            moderation: None,
            plan_moderation: false,
            state: Arc::new(RwLock::new(State {
                renewed_at: None,
                confirmed_period: None,
                deadline: Instant::now(),
                epoch: Uuid::nil(),
                generation: 0,
                grant: None,
                endpoints: None,
            })),
            readiness,
        };
        let worker = Worker {
            view: view.clone(),
            credentials,
            ready,
            boot,
            epoch: None,
            token: None,
            registration: None,
            renewal: None,
            seq: 0,
        };
        let task = tokio::spawn(worker.run(shutdown));
        Ok(Self { view, stop, task })
    }

    pub fn view(&self) -> View {
        self.view.clone()
    }

    pub async fn shutdown(mut self) {
        self.view.revoke();
        self.stop.send_replace(true);
        if timeout(Duration::from_secs(4), &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.view.revoke();
        self.stop.send_replace(true);
    }
}

struct Worker {
    credentials: Credentials,
    view: View,
    ready: watch::Receiver<Readiness>,
    boot: Uuid,
    epoch: Option<Uuid>,
    token: Option<Token>,
    registration: Option<(Request, Uuid)>,
    renewal: Option<(Request, Uuid, Uuid)>,
    seq: i64,
}

fn jitter(limit: u64) -> u64 {
    (Uuid::new_v4().as_u128() % limit as u128) as u64
}

impl Worker {
    async fn run(mut self, mut shutdown: watch::Receiver<bool>) {
        let mut index = 0;
        let mut backoff = 200;
        while !*shutdown.borrow() {
            let c = &self.credentials;
            let addr = c.config.seeds[index];
            index = (index + 1) % c.config.seeds.len();
            let open = Client::connect(addr, &c.config.server_name, &c.ca, &c.certificate, &c.key);
            let result = tokio::select! {
                biased;
                _=shutdown.changed()=>break,
                result=open=>result,
            };
            if let Ok(client) = result {
                let stopped = tokio::select! {
                    biased;
                    _=shutdown.changed()=>true,
                    result=self.connected(&client,addr,&mut backoff)=>{
                        if let Err(error) = result {
                            eprintln!("directory session at {addr} ended: {error}");
                        }
                        false
                    },
                };
                if stopped {
                    self.view.revoke();
                    if let Some(token) = self.token {
                        let _ = timeout(Duration::from_secs(3), async {
                            if matches!(
                                client
                                    .call(&Request::new(Call::Drain(token)), Uuid::new_v4())
                                    .await,
                                Ok(Answer::Withdrawn(_))
                            ) {
                                let _ = client
                                    .call(&Request::new(Call::Unregister(token)), Uuid::new_v4())
                                    .await;
                            }
                        })
                        .await;
                    }
                }
                let _ = timeout(Duration::from_millis(500), client.shutdown()).await;
                if stopped {
                    break;
                }
            } else if backoff >= 3000 {
                eprintln!("directory seed {addr} unavailable, retrying");
            }
            tokio::select! {
                _=shutdown.changed()=>break,
                _=sleep(Duration::from_millis(backoff+jitter(backoff)))=>{}
            }
            backoff = (backoff * 2).min(3000);
        }
        self.view.revoke();
    }

    async fn connected(
        &mut self,
        client: &Client,
        addr: SocketAddr,
        backoff: &mut u64,
    ) -> Result<()> {
        let Answer::Identity {
            version,
            cluster,
            role,
            node,
            address,
        } = client
            .call(&Request::new(Call::Identity), Uuid::new_v4())
            .await?
        else {
            anyhow::bail!("directory identity refused")
        };
        let c = &self.credentials;
        ensure!(
            cluster == c.config.cluster
                && role == c.role
                && node == c.config.node
                && c.expected_address.is_none_or(|a| a == address),
            "directory certificate mapping mismatch"
        );
        if *self.epoch.get_or_insert(version.epoch) != version.epoch {
            self.view.revoke();
            eprintln!("directory epoch changed, restart required");
            // Never rejoin an old seed after observing a restored cluster.
            return std::future::pending().await;
        }
        if self.token.is_none() || self.registration.is_some() {
            self.register(client, version.epoch).await?;
        }
        let mut next = Instant::now();
        let mut full = true;
        loop {
            if self.ready.has_changed()? || Instant::now() >= next {
                let token = self.token.context("unregistered")?;
                let (request, trace, period) = match self.renewal {
                    Some(pending) => pending,
                    None => {
                        let ready = *self.ready.borrow_and_update();
                        self.seq = self.seq.checked_add(1).context("heartbeat exhausted")?;
                        let request = Request::new(Call::Renew {
                            token,
                            seq: self.seq,
                            ready: ready.mode.mask(self.credentials.ready_mask),
                        });
                        let pending = (request, Uuid::new_v4(), ready.period);
                        self.renewal = Some(pending);
                        pending
                    }
                };
                let sent = Instant::now();
                match control::call(client, &request, trace).await? {
                    Answer::Granted(grant) => {
                        self.renewal = None;
                        let deadline = grant.deadline(sent)?;
                        ensure!(deadline > Instant::now(), "late directory heartbeat");
                        {
                            let mut state = self.view.state.write().unwrap();
                            state.deadline = deadline;
                            state.renewed_at = Some(addr);
                            // The application may have changed its local ready
                            // state while this renewal was awaiting a reply.
                            if let Call::Renew { ready, .. } = request.call {
                                state.confirmed_period = (ready & 1 != 0).then_some(period);
                            }
                        }
                        // An idempotent retry can return a nearly expired grant.
                        let delay = (u64::from(RENEW_AFTER_MS) - jitter(1500))
                            .min(u64::from(grant.remaining_ms) / 2);
                        next = sent + Duration::from_millis(delay);
                        if self.ready.has_changed()? {
                            continue;
                        }
                    }
                    Answer::Denied => {
                        self.view.revoke();
                        self.renewal = None;
                        self.register(client, version.epoch).await?;
                        full = true;
                        continue;
                    }
                    _ => anyhow::bail!("renewal unavailable"),
                }
            }
            if matches!(role, Role::Gate | Role::Logic) {
                let desired = if role == Role::Logic {
                    Role::File
                } else {
                    Role::Msg
                };
                let token = self.token.context("unregistered")?;
                let from = if full {
                    None
                } else {
                    self.view
                        .state
                        .read()
                        .unwrap()
                        .endpoints
                        .as_ref()
                        .and_then(Cache::version)
                };
                let sent = Instant::now();
                let request = Request::new(Call::Discover { token, role: desired, from });
                match control::call(client, &request, Uuid::new_v4()).await? {
                    Answer::Directory(update) => {
                        let mut state = self.view.state.write().unwrap();
                        let cache = state
                            .endpoints
                            .get_or_insert_with(|| Cache::new(desired, version.epoch));
                        cache.apply(update, sent, Instant::now())?;
                        drop(state);
                        self.view.discovered.notify_waiters();
                        full = false;
                    }
                    Answer::Denied => {
                        self.view.revoke();
                        anyhow::bail!("directory discovery denied")
                    }
                    _ => anyhow::bail!("discovery unavailable"),
                }
            }
            *backoff = 200;
            let delay = next.saturating_duration_since(Instant::now());
            let delay = if matches!(role, Role::Gate | Role::Logic) {
                delay.min(Duration::from_millis(1500 + jitter(500)))
            } else {
                delay
            };
            tokio::select! {_=sleep(delay)=>{},result=self.ready.changed()=>{result?;next=Instant::now();}}
        }
    }

    async fn register(&mut self, client: &Client, epoch: Uuid) -> Result<()> {
        let grant = loop {
            // Preserve the same request across timeouts and replica changes.
            let (request, trace) = *self.registration.get_or_insert_with(|| {
                (
                    Request::new(Call::Register {
                        epoch,
                        boot: self.boot,
                        previous: self.token,
                    }),
                    Uuid::new_v4(),
                )
            });
            match client.call(&request, trace).await? {
                Answer::Granted(grant) => break grant,
                Answer::ExpiredProof(proof) => {
                    self.view.revoke();
                    // No deadline or readiness is installed from an expired proof.
                    self.token = Some(proof);
                    self.registration = None;
                }
                _ => anyhow::bail!("registration refused"),
            }
        };
        self.token = Some(grant.token);
        self.seq = 0;
        self.registration = None;
        self.view.revoke();
        let mut state = self.view.state.write().unwrap();
        state.grant = Some(grant.token);
        state.generation = grant.token.generation;
        state.epoch = grant.token.epoch;
        Ok(())
    }
}

struct LogicSeed {
    address: SocketAddr,
    publication: LookupSeed<Client>,
}

/// Keep publication traffic off the registration connection.
pub struct PublicationClient {
    seeds: Vec<LogicSeed>,
    name: String,
    ca: String,
    cert: String,
    key: String,
}
impl PublicationClient {
    pub fn new(cfg: &Settings) -> Result<Self> {
        ensure!(!cfg.seeds.is_empty(), "no Logic seed");
        Ok(Self {
            seeds: cfg
                .seeds
                .iter()
                .map(|addr| LogicSeed {
                    address: *addr,
                    publication: LookupSeed::new(),
                })
                .collect(),
            name: cfg.server_name.clone(),
            ca: std::fs::read_to_string(&cfg.ca)?,
            cert: std::fs::read_to_string(&cfg.certificate)?,
            key: private_key(&cfg.key)?,
        })
    }
    pub(crate) async fn download_access(
        &self,
        view: &View,
        q: crate::directory_link::download::Lookup,
        trace: Uuid,
    ) -> Result<crate::file_access::Access> {
        self.call(view, |client, grant| async move {
            client.download_access(q, grant, trace).await
        }).await
    }
    pub(crate) async fn claim_file(
        &self,
        view: &View,
        q: &crate::directory_link::claim::Claim,
        trace: Uuid,
    ) -> Result<Option<crate::file_upload::FileMetadata>> {
        self.call(view, |client, grant| async move {
            client.claim_file(q, grant, trace).await
        })
        .await
    }
    pub(crate) async fn issue_file(
        &self,
        view: &View,
        request: crate::directory_link::issuance::Request<'_>,
        trace: Uuid,
    ) -> Result<i64> {
        // A definitive application refusal must not be retried on another seed.
        self.call(view, |client, grant| async move {
            client.issue_file(request, grant, trace).await
        })
        .await?
        .context("issuance denied")
    }
    pub async fn retire_s3(
        &self,
        view: &View,
        query: &crate::directory_link::publish::Reservation,
        expires: i64,
        trace: Uuid,
    ) -> Result<crate::directory_link::publish::Retirement> {
        self.call(view, |client, grant| async move {
            client.retire_s3(query, expires, grant, trace).await
        }).await
    }
    pub async fn publish(
        &self,
        view: &View,
        query: &crate::directory_link::publish::Reservation,
        commit: Option<&crate::directory_link::publish::Commit>,
        trace: Uuid,
    ) -> Result<Option<crate::directory_link::publish::Outcome>> {
        self.call(view, |client, grant| async move {
            client.publish(query, commit, grant, trace).await
        })
        .await
    }
    pub async fn published(
        &self,
        view: &View,
        query: &crate::directory_link::Publication,
        trace: Uuid,
    ) -> Result<bool> {
        self.call(view, |client, grant| async move {
            client.published(query, grant, trace).await
        })
        .await
    }
    async fn call<T, F>(
        &self,
        view: &View,
        request: impl Fn(Arc<Client>, crate::directory::Token) -> F,
    ) -> Result<T>
    where
        F: std::future::Future<Output = Result<T>>,
    {
        ensure!(view.locally_ready(), "inactive File");
        // Prefer the server that actually renewed this lease. A failed first
        // seed must not consume half of every chunk's publication deadline.
        let (grant, preferred) = {
            let state = view.state.read().unwrap();
            (
                state.grant.context("missing registration")?,
                state.renewed_at,
            )
        };
        let first = self
            .seeds
            .iter()
            .position(|s| Some(s.address) == preferred)
            .unwrap_or(0);
        let end = tokio::time::Instant::now() + Duration::from_secs(3);
        for index in 0..self.seeds.len() {
            let seed = &self.seeds[(first + index) % self.seeds.len()];
            let now = tokio::time::Instant::now();
            if now >= end {
                break;
            }
            let until = if index + 1 == self.seeds.len() {
                end
            } else {
                now + (end - now) / 2
            };
            let current = || {
                ensure!(view.locally_ready() && view.projection_grant()? == grant, "File lease changed");
                Ok(())
            };
            current()?;
            let open = async {
                if let Some(link) = seed.publication.current() {
                    if !link.connected().await {
                        seed.publication.invalidate(&link, || {});
                    }
                }
                seed.publication.acquire(current, || {
                    Client::connect(seed.address, &self.name, &self.ca, &self.cert, &self.key)
                }).await
            };
            // Timing out behind another caller's handshake does not implicate
            // its connection. Only a dispatched call can evict its own link.
            let Ok(Ok(client)) = tokio::time::timeout_at(until, open).await else {
                continue;
            };
            current()?;
            if tokio::time::Instant::now() >= until {
                continue;
            }
            let response = request(client.clone(), grant);
            if let Ok(done) = seed.publication.response_until(&client, until, response).await {
                current()?;
                return Ok(done);
            }
        }
        anyhow::bail!("publication authority unavailable")
    }
}

// Keep only the Arc swap under a synchronous lock. Neither a handshake nor
// a request may hold it across an await, including during cancellation.
struct LookupSeed<T> {
    handshake: tokio::sync::Mutex<()>,
    cached: RwLock<Option<Arc<T>>>,
}

impl<T> LookupSeed<T> {
    fn new() -> Self {
        Self {
            handshake: tokio::sync::Mutex::new(()),
            cached: RwLock::new(None),
        }
    }

    fn current(&self) -> Option<Arc<T>> {
        self.cached.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    async fn acquire<F, Fut>(&self, check: impl Fn() -> Result<()>, connect: F) -> Result<Arc<T>>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        check()?;
        if let Some(client) = self.current() {
            return Ok(client);
        }
        let _guard = self.handshake.lock().await;
        check()?;
        if let Some(client) = self.current() {
            return Ok(client);
        }
        let client = Arc::new(connect().await?);
        *self.cached.write().unwrap_or_else(|e| e.into_inner()) = Some(client.clone());
        Ok(client)
    }

    async fn response_until<R>(
        &self,
        client: &Arc<T>,
        deadline: tokio::time::Instant,
        response: impl std::future::Future<Output = Result<R>>,
    ) -> Result<R> {
        let result = tokio::time::timeout_at(deadline, response).await;
        if match &result {
            Err(_) => true,
            Ok(Err(error)) => error.is::<msgtrans::TransportError>(),
            Ok(Ok(_)) => false,
        } {
            self.invalidate(client, || {});
        }
        result?
    }

    fn invalidate(&self, failed: &Arc<T>, rotate: impl FnOnce()) {
        let mut slot = self.cached.write().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|live| Arc::ptr_eq(live, failed)) {
            *slot = None;
            rotate();
        }
    }
}

// A blocked TLS handshake must not hold the retry path to a different seed.
// The hint is not an authority decision. Every attempt rechecks its Msg grant.
struct LookupSlots {
    preferred: AtomicUsize,
    clients: Vec<LookupSeed<Client>>,
}

impl LookupSlots {
    fn new(count: usize) -> Self {
        Self {
            preferred: AtomicUsize::new(0),
            clients: (0..count).map(|_| LookupSeed::new()).collect(),
        }
    }

    fn attempts(&self) -> impl FnMut() -> usize {
        let mut index = self.preferred.load(Ordering::Relaxed);
        let count = self.clients.len();
        move || {
            let selected = index;
            index = (index + 1) % count;
            selected
        }
    }

    fn failed(&self, index: usize) {
        let _ = self.preferred.compare_exchange(
            index,
            (index + 1) % self.clients.len(),
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
}


struct DeliveryBudget {
    pending: tokio::sync::Semaphore,
    calls: tokio::sync::Semaphore,
    notices: tokio::sync::Semaphore,
}

impl DeliveryBudget {
    fn new() -> Self {
        Self {
            pending: tokio::sync::Semaphore::new(64),
            calls: tokio::sync::Semaphore::new(6),
            notices: tokio::sync::Semaphore::new(1),
        }
    }

    async fn enter(
        &self,
        notice: bool,
        deadline: tokio::time::Instant,
    ) -> Result<tokio::sync::SemaphorePermit<'_>> {
        if notice {
            // One notice worker per serving Msg, including completion.
            return Ok(self.notices.try_acquire()?);
        }
        let _pending = self.pending.try_acquire()?;
        Ok(tokio::time::timeout_at(deadline, self.calls.acquire()).await??)
    }
}

// Only acquisition errors receive this marker, never request or reply errors.
#[derive(Debug)]
struct BeforeSend;
impl std::fmt::Display for BeforeSend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Logic connection unavailable before send")
    }
}

// Replay only channel snapshots, visible heads and receipt lookups. Position
// allocates a sequence value. A negative Logic reply is a completed exchange.
async fn moderation_exchange<F, Fut>(
    query: &crate::directory_link::moderation::Query<'_>,
    seeds: usize,
    deadline: tokio::time::Instant,
    current: impl Fn() -> bool,
    mut exchange: F,
) -> Result<bytes::Bytes>
where
    F: FnMut(tokio::time::Instant) -> Fut,
    Fut: std::future::Future<Output = Result<bytes::Bytes>>,
{
    use crate::directory_link::moderation::Query;
    let snapshot = matches!(query, Query::Channel(_, _));
    let position = matches!(query, Query::Position(..));
    let dial_only = matches!(query, Query::SystemSender(_) | Query::MessageStats | Query::AdminMessages(_) | Query::HistorySearch(_) | Query::HistoryPage(_) | Query::Difference(_) | Query::ExpireClientKeys(_));
    let mut retry = seeds > 1
        && (dial_only || snapshot || position || matches!(query, Query::Heads(..) | Query::LegacyReceipt(..) | Query::SubmitReceipt(..) | Query::Receipt(..) | Query::WireReceipt(..)));
    loop {
        ensure!(current(), "Msg lease changed");
        let now = tokio::time::Instant::now();
        ensure!(now < deadline, "Logic deadline elapsed");
        // Reserve 40% of the remaining RPC budget for one fresh transport.
        // Even a silent TLS peer must leave time to reach the next seed.
        // Msg drops its first wait before retrying. Logic can still be
        // finishing the read. Position may burn an unused event sequence ID,
        // but only the accepted reply enters Raft. Neither call advances PTS.
        let attempt = if retry {
            now + (deadline - now) * 3 / 5
        } else {
            deadline
        };
        let result = exchange(attempt).await;
        ensure!(current(), "Msg lease changed");
        if (snapshot || position || matches!(query, Query::Heads(..)))
            && (std::env::var_os("PRIVCHAT_SUBMIT_TIMING").is_some()
                || std::env::var_os("PRIVCHAT_LOOKUP_FAILURES").is_some())
        {
            let label = if snapshot {
                "msg_snapshot_failure"
            } else if position {
                "msg_position_failure"
            } else {
                "msg_heads_failure"
            };
            match &result {
                _ if tokio::time::Instant::now() >= deadline => eprintln!("{label} deadline"),
                Err(_) if tokio::time::Instant::now() >= attempt => eprintln!("{label} timeout"),
                Err(_) => eprintln!("{label} transport"),
                Ok(data) if position && data.len() != 32 => eprintln!("{label} refused"),
                Ok(data) if !position && data.first() != Some(&1) => eprintln!("{label} refused"),
                _ => (),
            }
        }
        ensure!(tokio::time::Instant::now() < deadline, "Logic deadline elapsed");
        if !retry || result.is_ok()
            || (dial_only && !result.as_ref().is_err_and(|e| e.is::<BeforeSend>()))
        {
            return result;
        }
        retry = false;
    }
}

mod foreground;

struct LookupPools {
    authorization: LookupSlots,
    peer: LookupSlots,
    stats: LookupSlots,
    delivery: LookupSlots,
    heads: LookupSlots,
    position: LookupSlots,
}

impl LookupPools {
    fn new(seeds: usize) -> Self {
        Self {
            authorization: LookupSlots::new(seeds),
            peer: LookupSlots::new(seeds),
            stats: LookupSlots::new(seeds),
            delivery: LookupSlots::new(seeds),
            heads: LookupSlots::new(seeds),
            position: LookupSlots::new(seeds),
        }
    }

    fn select(&self, query: &crate::directory_link::moderation::Query<'_>) -> &LookupSlots {
        use crate::directory_link::moderation::Query;
        match query {
            // A complete signaling journal can exceed 4 MiB. Its frame and
            // timeout must not block or evict the authorization connection.
            Query::CallPeer(..) => &self.peer,
            Query::Delivery(_) | Query::RecordDelivery(..) | Query::DispatchComplete(..) | Query::DispatchMaintenance(..) | Query::DispatchClaim(..) | Query::DispatchRecovery(..) | Query::DispatchBacklog(_) | Query::Notices(_) | Query::StandaloneNotices(_) => &self.delivery,
            Query::MessageStats | Query::AdminMessages(_) | Query::HistorySearch(_) | Query::HistoryPage(_) | Query::Difference(_) => &self.stats,
            Query::Position(..) => &self.position,
            Query::Heads(..) => &self.heads,
            _ => &self.authorization,
        }
    }
}

struct ModerationLink {
    pools: LookupPools,
    foreground: foreground::Foreground,
    tls: PublicationClient,
    delivery: DeliveryBudget,
    permits: tokio::sync::Semaphore,
}
impl View {
    pub fn enable_moderation(&mut self, settings: &Settings) -> Result<()> {
        let tls = PublicationClient::new(settings)?;
        self.moderation = Some(Arc::new(ModerationLink {
            pools: LookupPools::new(tls.seeds.len()),
            foreground: foreground::Foreground::new(),
            tls,
            delivery: DeliveryBudget::new(),
            permits: tokio::sync::Semaphore::new(32),
        }));
        Ok(())
    }
    pub fn enable_moderation_plans(&mut self, settings: &Settings) -> Result<()> {
        self.enable_moderation(settings)?;
        self.plan_moderation = true;
        Ok(())
    }
    pub fn remote_moderation_plans(&self) -> bool {
        self.plan_moderation
    }
    pub fn remote_moderation(&self) -> bool {
        self.moderation.is_some()
    }
    pub(crate) async fn moderation_call(
        &self,
        query: crate::directory_link::moderation::Query<'_>,
        trace: Uuid,
    ) -> Result<bytes::Bytes> {
        let link = self.moderation.as_ref().context("moderation disabled")?;
        use crate::directory_link::moderation::Query;
        let budget = if matches!(&query, Query::CallDelivery(_, 1..=8) | Query::CallSweep(_) | Query::ExpireClientKeys(_) | Query::CallEffect(..) | Query::MessageCommit(_) | Query::Revoke(..) | Query::Reaction(..) | Query::BotFollow(..) | Query::ProjectedMessage(_) | Query::PushDevice(..) | Query::PushPreference(..) | Query::Accounts(_) | Query::Administer(..) | Query::CreateAccount(..) | Query::VerifyBuiltin(_) | Query::OwnProfile(..) | Query::GroupJoin(..) | Query::MessageStats | Query::AdminMessages(_) | Query::HistorySearch(_) | Query::HistoryPage(_) | Query::Difference(_)) {
            Duration::from_millis(4500)
        } else {
            Duration::from_millis(500)
        };
        let started = tokio::time::Instant::now();
        let deadline = started + budget;
        let peer = matches!(&query, Query::CallPeer(..))
            && (std::env::var_os("PRIVCHAT_SUBMIT_TIMING").is_some()
                || std::env::var_os("PRIVCHAT_LOOKUP_FAILURES").is_some());
        let (grant, period) = if matches!(&query, Query::ExpireClientKeys(_) | Query::WriterReady(_) | Query::DispatchBacklog(_)) {
            let (token, period) = self.confirmed_serving().context("unconfirmed Msg serving period")?;
            (token, Some(period))
        } else {
            ensure!(self.locally_ready(), "Msg inactive");
            (self.projection_grant()?, None)
        };
        let current = || match period {
            Some(id) => self.confirmed_serving() == Some((grant, id)),
            None => self.locally_ready() && self.projection_grant().ok() == Some(grant),
        };
        // Queue delivery work before taking a shared RPC permit. Keep one
        // separate slot for completing a leased notification batch. Neither
        // path may bridge re-registration or reset its deadline while waiting.
        let delivery = match &query {
            Query::Delivery(_) | Query::RecordDelivery(..) | Query::DispatchComplete(..) | Query::DispatchMaintenance(..) | Query::DispatchClaim(..) | Query::DispatchRecovery(..) | Query::DispatchBacklog(_) => Some(link.delivery.enter(false, deadline).await?),
            Query::Notices(_) | Query::StandaloneNotices(_) => Some(link.delivery.enter(true, deadline).await?),
            _ => None,
        };
        // Delivery, notices and statistics have separate Logic admission budgets.
        // Other requests wait here before encoding or acquiring transport.
        let _foreground = if delivery.is_none() && !matches!(&query, Query::MessageStats | Query::AdminMessages(_)) {
            Some(link.foreground.enter(deadline).await.inspect_err(|_| {
                if peer {
                    eprintln!("msg_peer_failure traceId={} stage=queue elapsed_us={}", trace.simple(), started.elapsed().as_micros());
                }
                if std::env::var_os("PRIVCHAT_SUBMIT_TIMING").is_some()
                    || std::env::var_os("PRIVCHAT_LOOKUP_FAILURES").is_some()
                {
                    if tokio::time::Instant::now() >= deadline {
                        eprintln!("msg_foreground_failure deadline");
                    } else {
                        eprintln!("msg_foreground_failure refused");
                    }
                }
            })?)
        } else {
            None
        };
        let connection = link.pools.select(&query);
        let _permit = link.permits.try_acquire()?;
        ensure!(current(), "Msg lease changed");
        let data = query.encode(grant)?;
        let mut next = connection.attempts();
        moderation_exchange(&query, link.tls.seeds.len(), deadline, current, |attempt| {
            let data = &data;
            let index = next();
            let seed = &connection.clients[index];
            async move {
                let check = || {
                    ensure!(tokio::time::Instant::now() < attempt, "Logic attempt elapsed");
                    ensure!(current(), "Msg lease changed");
                    if attempt < deadline {
                        ensure!(connection.preferred.load(Ordering::Relaxed) == index,
                            "Logic seed rotated");
                    }
                    Ok(())
                };
                let tls = &link.tls;
                let dial = tokio::time::Instant::now();
                let connected = tokio::time::timeout_at(attempt, seed.acquire(check, || {
                    Client::connect(tls.seeds[index].address, &tls.name, &tls.ca, &tls.cert, &tls.key)
                })).await;
                if peer && !matches!(&connected, Ok(Ok(_))) {
                    eprintln!("msg_peer_failure traceId={} stage=acquire queue_us={} acquire_us={}",
                        trace.simple(), (dial - started).as_micros(), dial.elapsed().as_micros());
                }
                if !matches!(&connected, Ok(Ok(_))) && seed.current().is_none() {
                    connection.failed(index);
                }
                let client = connected.context(BeforeSend)?.context(BeforeSend)?;
                ensure!(current(), "Msg lease changed");
                let send = tokio::time::Instant::now();
                let remaining = attempt.saturating_duration_since(send);
                ensure!(!remaining.is_zero(), "Logic attempt elapsed");
                let result = tokio::time::timeout_at(
                    attempt,
                    client.moderation_request(data.clone(), trace, remaining),
                )
                .await;
                if peer && (!matches!(&result, Ok(Ok(_))) || tokio::time::Instant::now() >= deadline) {
                    eprintln!("msg_peer_failure traceId={} stage=exchange queue_us={} acquire_us={} exchange_us={} received={}",
                        trace.simple(), (dial - started).as_micros(), (send - dial).as_micros(),
                        send.elapsed().as_micros(), matches!(&result, Ok(Ok(_))));
                }
                if !matches!(&result, Ok(Ok(_))) {
                    seed.invalidate(&client, || connection.failed(index));
                }
                result?
            }
        })
        .await
    }
}

#[tokio::test]
async fn moderation_delivery_wait_does_not_consume_notice_capacity() -> Result<()> {
    let budget = DeliveryBudget::new();
    let held = budget.calls.acquire_many(6).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(10);
    let pending = budget.pending.acquire_many(64).await?;
    let notice = budget.enter(true, deadline).await?;
    assert!(budget.enter(true, deadline).await.is_err());
    drop(pending);
    assert!(budget.enter(false, deadline).await.is_err());
    assert_eq!(budget.pending.available_permits(), 64);
    drop((held, notice));
    assert_eq!(budget.calls.available_permits(), 6);
    assert_eq!(budget.notices.available_permits(), 1);
    Ok(())
}

#[tokio::test]
async fn snapshot_reconnect_is_bounded_and_fenced() {
    use crate::directory_link::moderation::Query;
    use std::cell::Cell;
    use tokio::time::Instant;
    let snapshot = Query::Channel(1, Some(2));
    for (query, seeds, allowed, refused, expected) in [
        (&Query::WireReceipt(7, "device", 9), 2, true, false, 2),
        (&Query::LegacyReceipt(7, "device", 9), 2, true, false, 2),
        (&Query::SubmitReceipt(7, "device", 9), 2, true, false, 2),
        (&Query::Receipt(7, "device", 9), 2, true, false, 2),
        (&Query::WireReceipt(7, "device", 9), 2, false, false, 1),
        (&Query::LegacyReceipt(7, "device", 9), 2, false, false, 1),
        (&Query::SubmitReceipt(7, "device", 9), 2, false, false, 1),
        (&Query::Receipt(7, "device", 9), 2, false, false, 1),
        (&Query::WireReceipt(7, "device", 9), 2, true, true, 1),
        (&Query::LegacyReceipt(7, "device", 9), 2, true, true, 1),
        (&Query::SubmitReceipt(7, "device", 9), 2, true, true, 1),
        (&Query::Receipt(7, "device", 9), 2, true, true, 1),
        (&Query::Heads(7, vec![1]), 2, true, false, 2),
        (&Query::Heads(7, vec![1]), 2, false, false, 1),
        (&Query::Heads(7, vec![1]), 2, true, true, 1),
        (&snapshot, 2, true, false, 2),
        (&snapshot, 3, true, true, 1),
        (&snapshot, 2, false, false, 1),
        (&snapshot, 1, true, false, 1),
        (&Query::Position(1, 2), 2, true, false, 2),
        (&Query::Position(1, 2), 2, false, false, 1),
        (&Query::Position(1, 2), 2, true, true, 1),
        (&Query::Position(1, 2), 1, true, false, 1),
        (&Query::SystemSender(b"check"), 2, true, false, 1),
        (&Query::SystemSender(b"check"), 2, true, true, 1),
        (&Query::MessageStats, 2, true, false, 1),
        (&Query::HistorySearch(b"query"), 2, true, false, 1),
        (&Query::HistorySearch(b"query"), 2, true, true, 1),
        (&Query::MessageStats, 2, true, true, 1),
        (&Query::ExpireClientKeys(false), 2, true, false, 1),
        (&Query::ExpireClientKeys(true), 2, true, false, 1),
        (&Query::LoginPlan(&[1]), 2, true, false, 1),
    ] {
        let count = Cell::new(0);
        let result = moderation_exchange(
            query,
            seeds,
            Instant::now() + Duration::from_secs(1),
            || allowed || count.get() == 0,
            |_| {
                count.set(count.get() + 1);
                std::future::ready(if refused {
                    Ok(bytes::Bytes::from_static(&[0]))
                } else if count.get() == 1 {
                    Err(anyhow::anyhow!("closed"))
                } else {
                    Ok(bytes::Bytes::from_static(&[1]))
                })
            },
        )
        .await;
        assert_eq!(count.get(), expected);
        assert_eq!(
            result.ok().map(|v| v[0]),
            if refused {
                Some(0)
            } else if expected == 2 {
                Some(1)
            } else {
                None
            }
        );
    }
    let mut calls = 0;
    assert!(moderation_exchange(
        &snapshot,
        3,
        Instant::now() + Duration::from_secs(1),
        || true,
        |_| {
            calls += 1;
            std::future::ready(Err(anyhow::anyhow!("offline")))
        }
    )
    .await
    .is_err());
    assert_eq!(calls, 2);
    assert!(moderation_exchange(
        &snapshot,
        2,
        Instant::now(),
        || true,
        |_| { std::future::ready(Ok(bytes::Bytes::new())) }
    )
    .await
    .is_err());
}

#[tokio::test]
async fn stalled_snapshot_leaves_time_for_another_seed_only_under_the_same_grant() -> Result<()> {
    use crate::directory_link::moderation::Query;
    use std::cell::Cell;
    use tokio::time::Instant;

    for valid in [true, false] {
        let calls = Cell::new(0);
        let started = Instant::now();
        let deadline = started + Duration::from_millis(500);
        let result = moderation_exchange(
            &Query::Channel(9, None),
            2,
            deadline,
            || valid || calls.get() == 0,
            |until| {
                let first = calls.replace(calls.get() + 1) == 0;
                async move {
                    if first {
                        assert!(until < deadline && until > started);
                        tokio::time::timeout_at(until, std::future::pending::<()>()).await?;
                    } else {
                        assert_eq!(until, deadline);
                    }
                    Ok(bytes::Bytes::from_static(&[1]))
                }
            },
        ).await;
        assert_eq!(calls.get(), if valid { 2 } else { 1 });
        assert_eq!(result.is_ok(), valid);
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    for (query, seeds) in [(Query::Channel(1, None), 1), (Query::LoginPlan(&[1]), 2)] {
        moderation_exchange(&query, seeds, deadline, || true, |until| {
            assert_eq!(until, deadline);
            std::future::ready(Ok(bytes::Bytes::new()))
        }).await?;
    }
    Ok(())
}

#[tokio::test]
async fn lost_position_reply_discards_only_the_first_event_id() -> Result<()> {
    use crate::directory_link::moderation::{position_reply, Query};
    use tokio::time::{timeout_at, Instant};
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut allocated = 40;
    let reply = moderation_exchange(
        &Query::Position(9, 3), 2, deadline, || true, |until| {
            allocated += 1;
            let event = allocated;
            async move {
                if event == 41 {
                    assert!(until < deadline);
                    timeout_at(until, std::future::pending::<()>()).await?;
                }
                assert_eq!(until, deadline);
                Ok(position_reply(9, 3, 7, event).into())
            }
        },
    ).await?;
    assert_eq!(allocated, 42);
    assert_eq!(&reply[..], position_reply(9, 3, 7, 42));
    Ok(())
}

#[tokio::test]
async fn blocked_seed_does_not_serialize_heads_retry() -> Result<()> {
    use crate::directory_link::moderation::Query;
    use tokio::time::{timeout_at, Instant};

    let slots = LookupSlots::new(2);
    let _handshake = slots.clients[0].handshake.lock().await;
    let mut next = slots.attempts();
    let mut concurrent = slots.attempts();
    assert_eq!(concurrent(), 0);
    let deadline = Instant::now() + Duration::from_millis(500);
    let reply = moderation_exchange(
        &Query::Heads(7, vec![1]),
        2,
        deadline,
        || true,
        |until| {
            let index = next();
            let slots = &slots;
            async move {
                match timeout_at(until, slots.clients[index].handshake.lock()).await {
                    Ok(_guard) => Ok(bytes::Bytes::from_static(&[1])),
                    Err(error) => {
                        slots.failed(index);
                        Err(error.into())
                    }
                }
            }
        },
    ).await?;
    assert_eq!(reply.as_ref(), &[1]);
    assert_eq!(concurrent(), 1);
    slots.failed(0);
    assert_eq!(slots.attempts()(), 1);
    assert_eq!(LookupSlots::new(1).attempts()(), 0);
    Ok(())
}

#[tokio::test]
async fn publication_timeout_evicts_only_the_dispatched_session() -> Result<()> {
    let seed = LookupSeed::new();
    let open = || seed.acquire(|| Ok(()), || async { Ok(1u8) });
    let old = open().await?;
    let deadline = || tokio::time::Instant::now() + Duration::from_millis(30);
    let stalled = || std::future::pending::<Result<bool>>();
    assert!(seed.response_until(&old, deadline(), stalled()).await.is_err());
    assert!(seed.current().is_none());
    let next = open().await?;
    assert!(!Arc::ptr_eq(&old, &next));
    assert!(seed.response_until(&old, deadline(), stalled()).await.is_err());
    assert!(Arc::ptr_eq(&next, &seed.current().unwrap()));
    assert!(!seed.response_until(&next, deadline(), async { Ok(false) }).await?);
    assert!(Arc::ptr_eq(&next, &seed.current().unwrap()));
    let error = msgtrans::TransportError::timeout_error("publication", Duration::from_millis(1));
    let response = std::future::ready(Err::<bool, _>(error.into()));
    assert!(seed.response_until(&next, deadline(), response).await.is_err());
    assert!(seed.current().is_none());
    Ok(())
}

#[tokio::test]
async fn delayed_failure_cannot_evict_or_rotate_a_reconnected_seed() -> Result<()> {
    let seed = LookupSeed::new();
    let open = || seed.acquire(|| Ok(()), || async { Ok(7u32) });
    let (one, two) = tokio::try_join!(open(), open())?;
    assert!(Arc::ptr_eq(&one, &two));
    let guard = seed.handshake.lock().await;
    let warm = seed.acquire(|| Ok(()), || async { anyhow::bail!("must reuse") });
    assert!(Arc::ptr_eq(&one, &timeout(Duration::from_secs(1), warm).await??));
    let mut rotations = 0;
    seed.invalidate(&one, || rotations += 1);
    assert!(seed.current().is_none());
    drop(guard);
    let replacement = open().await?;
    seed.invalidate(&two, || rotations += 1);
    assert_eq!(rotations, 1);
    assert!(Arc::ptr_eq(&replacement, &seed.current().unwrap()));
    assert!(!Arc::ptr_eq(&one, &replacement));
    Ok(())
}

#[tokio::test]
async fn queued_handshake_rechecks_grant_and_cancellation_releases_slot() -> Result<()> {
    use std::cell::Cell;
    let seed = LookupSeed::<u8>::new();
    let valid = Cell::new(true);
    let guard = seed.handshake.lock().await;
    let waiting = seed.acquire(
        || {
            ensure!(valid.get(), "expired");
            Ok(())
        },
        || async { panic!("expired caller started a connection") },
    );
    tokio::pin!(waiting);
    tokio::select! {
        biased;
        _ = &mut waiting => panic!("handshake should be queued"),
        _ = std::future::ready(()) => {}
    }
    valid.set(false);
    drop(guard);
    assert_eq!(waiting.await.unwrap_err().to_string(), "expired");
    {
        let silent = seed.acquire(|| Ok(()), std::future::pending);
        tokio::pin!(silent);
        tokio::select! {
            biased;
            _ = &mut silent => panic!("silent handshake completed"),
            _ = std::future::ready(()) => {}
        }
        assert!(seed.handshake.try_lock().is_err());
    }
    assert!(seed.current().is_none());
    assert!(seed.handshake.try_lock().is_ok());
    assert_eq!(*seed.acquire(|| Ok(()), || async { Ok(3) }).await?, 3);
    Ok(())
}

#[test]
fn routed_readiness_never_grants_coordinator_reads() {
    assert_eq!(Ready::Offline.mask(1), 0);
    assert_eq!(Ready::Serving.mask(1), 1);
    assert_eq!(Ready::Serving.mask(FILE_PRIVATE_OWNER), FILE_PRIVATE_OWNER);
    assert_eq!(Ready::Follower.mask(1), MSG_FOLLOWER_INGRESS);
    assert_eq!(Ready::Follower.mask(1) & 1, 0);
}

#[tokio::test]
async fn message_stats_dials_one_backup_only_before_sending() {
    use crate::directory_link::moderation::Query;
    use std::cell::Cell;
    for (query, seeds, current, expected) in [
        (Query::SystemSender(b"check"), 1, true, 1),
        (Query::SystemSender(b"check"), 3, true, 2),
        (Query::SystemSender(b"check"), 2, false, 1),
        (Query::MessageStats, 1, true, 1),
        (Query::MessageStats, 3, true, 2),
        (Query::MessageStats, 2, false, 1),
        (Query::ExpireClientKeys(false), 2, true, 2),
        (Query::ExpireClientKeys(true), 2, false, 1),
    ] {
        let calls = Cell::new(0);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let result = moderation_exchange(
            &query, seeds, deadline, || current || calls.get() == 0,
            |until| {
                calls.set(calls.get() + 1);
                assert!(until <= deadline);
                std::future::ready(Err(anyhow::anyhow!("dial failed").context(BeforeSend)))
            },
        ).await;
        assert!(result.is_err());
        assert_eq!(calls.get(), expected);
    }
}

#[cfg(test)]
fn serving_fixture() -> View {
    let (readiness, _rx) = watch::channel(Readiness::new(Ready::Serving));
    let boot = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let view = View {
        discovered: Default::default(),
        boot,
        moderation: None,
        plan_moderation: false,
        readiness,
        state: Arc::new(RwLock::new(State {
            renewed_at: None,
            confirmed_period: None,
            deadline: Instant::now() + Duration::from_secs(60),
            epoch,
            generation: 1,
            grant: Some(Token { epoch, boot, lease: Uuid::new_v4(), generation: 1 }),
            endpoints: None,
        })),
    };
    view
}

#[tokio::test]
async fn discovery_observes_refresh_even_between_lookup_and_first_poll() -> Result<()> {
    let view = serving_fixture();
    let end = tokio::time::Instant::now() + Duration::from_secs(1);
    assert_eq!(view.await_discovery(end, || Some(1)).await?, 1);
    let mut calls = 0;
    let found = view.await_discovery(end, || {
        calls += 1;
        if calls == 1 {
            view.discovered.notify_waiters();
            return None;
        }
        Some(2)
    }).await?;
    assert_eq!((found, calls), (2, 2));
    Ok(())
}

#[tokio::test]
async fn discovery_cannot_cross_lease_or_outlive_either_deadline() {
    let end = tokio::time::Instant::now() + Duration::from_secs(2);
    for replace in [false, true] {
        let view = serving_fixture();
        let mut wait = Box::pin(view.await_discovery(end, || None::<()>));
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(wait.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        }).await;
        if replace {
            view.state.write().unwrap().grant.as_mut().unwrap().generation += 1;
            view.discovered.notify_waiters();
        } else {
            view.revoke();
        }
        assert!(tokio::time::timeout(Duration::from_millis(200), wait).await.unwrap().is_err());
    }
    for expire_lease in [false, true] {
        let view = serving_fixture();
        let short = Instant::now() + Duration::from_millis(10);
        let deadline = if expire_lease {
            view.state.write().unwrap().deadline = short;
            end
        } else { short.into() };
        let wait = view.await_discovery(deadline, || None::<()>);
        assert!(tokio::time::timeout(Duration::from_millis(200), wait).await.unwrap().is_err());
    }
}

#[test]
fn retention_requires_confirmed_serving_lease() {
    let view = serving_fixture();
    assert!(view.locally_ready());
    assert!(!view.serving_confirmed());
    let first = view.readiness.borrow().period;
    view.state.write().unwrap().confirmed_period = Some(first);
    let queued = view.confirmed_serving().unwrap();
    view.set_ready(true);
    view.set_follower_ingress(true);
    assert!(view.confirmed_serving() == Some(queued));
    assert!(view.serving_confirmed());
    view.set_ready(false);
    assert!(!view.serving_confirmed());
    view.set_follower_ingress(true);
    view.set_ready(true);
    assert!(view.locally_ready());
    assert!(!view.serving_confirmed());
    let next = view.readiness.borrow().period;
    assert_ne!(first, next);
    // A delayed retry still refers to the original serving period.
    view.state.write().unwrap().confirmed_period = Some(first);
    assert!(!view.serving_confirmed());
    view.state.write().unwrap().confirmed_period = Some(next);
    assert!(view.serving_confirmed());
    assert!(view.confirmed_serving() != Some(queued));
    view.revoke();
    assert!(!view.serving_confirmed());
}

#[tokio::test]
async fn peer_failure_rotates_only_signaling_and_never_replays() {
    use crate::directory_link::moderation::Query;
    let pools = LookupPools::new(2);
    let query = Query::CallPeer(b"journal", true);
    let peer = pools.select(&query);
    let auth = pools.select(&Query::Channel(1, None));
    assert!(std::ptr::eq(peer, pools.select(&Query::CallPeer(b"signal", false))));
    for other in [auth, &pools.stats, &pools.position, &pools.heads, &pools.delivery] {
        assert!(!std::ptr::eq(peer, other));
    }
    let mut attempts = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    let result = moderation_exchange(&query, 2, deadline, || true, |until| {
        attempts += 1;
        assert_eq!(until, deadline);
        peer.failed(0);
        async { anyhow::bail!("lost reply") }
    }).await;
    assert!(result.is_err());
    assert_eq!(attempts, 1);
    assert_eq!(peer.attempts()(), 1);
    assert_eq!(auth.attempts()(), 0);

    let live = std::cell::Cell::new(true);
    let stale = moderation_exchange(&query, 2, deadline, || live.get(), |_| async {
        live.set(false);
        Ok(bytes::Bytes::from_static(b"late"))
    }).await;
    assert!(stale.unwrap_err().to_string().contains("lease changed"));
}

/// Authenticated Gate channel. Never move its publication to another transport.
pub struct CatalogLink {
    client: Client,
    routes: crate::gate_routes::Publication,
    token: Token,
    addr: SocketAddr,
    node: String,
    view: View,
}

impl CatalogLink {
    pub fn publication(&self) -> &crate::gate_routes::Publication {
        &self.routes
    }

    pub async fn connected(&self) -> bool {
        self.live() && self.client.connected().await
    }

    pub fn live(&self) -> bool {
        let state = self.view.state.read().unwrap();
        state.grant == Some(self.token) && state.renewed_at == Some(self.addr)
            && Instant::now() < state.deadline
    }

    /// Gate owns the live Msg link and must check its session at both boundaries.
    pub async fn forward(
        &self,
        method: u16,
        origin: &crate::Origin,
        trace: Uuid,
        budget: Duration,
        body: bytes::Bytes,
        current: impl Fn() -> bool,
    ) -> Result<bytes::Bytes> {
        self.forward_on(None,method,origin,trace,budget,body,current).await
    }

    pub async fn forward_on(
        &self,
        target: Option<&Target>,
        method: u16,
        origin: &crate::Origin,
        trace: Uuid,
        budget: Duration,
        body: bytes::Bytes,
        current: impl Fn() -> bool,
    ) -> Result<bytes::Bytes> {
        ensure!(origin.gate == self.node && origin.binding.is_some()
            && self.routes.contains(method)
            && self.live() && current(), "inactive Gate RPC binding");
        let writer = if method == crate::gate_routes::methods::DEVICE_PUSH_PREFERENCE_UPDATE.id() {
            let target=target.ok_or_else(||anyhow::anyhow!("missing bound Msg target"))?;
            ensure!(target.epoch==self.token.epoch,"different directory epoch");
            Some(crate::directory_link::catalog::Writer {node:target.node.clone(), generation:target.generation})
        } else { None };
        let req = crate::directory_link::catalog::Request {
            writer,
            token: self.token, method, origin: origin.clone(), trace, budget,
        };
        let result = self.client.catalog_rpc(&req, body).await?;
        ensure!(self.live() && current(), "retired Gate RPC response");
        Ok(result)
    }

    pub async fn shutdown(self) -> Result<()> {
        self.client.shutdown().await
    }
}
