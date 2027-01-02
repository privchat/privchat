//! Single-region Msg projection transport. Logic validates the encoded business image.
use crate::{
    directory_agent::{private_key, Settings, View},
    directory_link::{
        projection::{Query, RecoveredRoutes, Recovery, Write, MAX_GROUPS},
        Client,
    },
    ports::{FenceLost, ProjectionSource, ProjectionTarget},
};
use anyhow::{ensure, Context, Result};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use uuid::Uuid;

use crate::{
    directory_link::bootstrap::{Proof, Request},
    ports::ProjectionBootstrap,
};
use std::future::Future;

/// A writer session is owned by the application. The client supplies the
/// authenticated identity and term, never a database connection.
pub trait WriterSession {
    fn mark_projection(
        &self,
        remote: &Remote,
        term: i64,
    ) -> impl Future<Output = Result<()>> + Send;
}

// In acceptance runs emit a marker while work is still pending, so a
// foreground failure can identify the stage before the worker times out.
// Keep polling the same operation. In particular never cancel or repeat a COMMIT.
async fn observe<T>(
    group: usize,
    stage: &'static str,
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("PRIVCHAT_LOOKUP_FAILURES").is_some()) {
        return work.await;
    }
    tokio::pin!(work);
    let result = match tokio::time::timeout(Duration::from_secs(1), &mut work).await {
        Ok(result) => result,
        Err(_) => {
            eprintln!("projection_stage {group} {stage} pending");
            work.await
        }
    };
    if let Err(err) = &result {
        let reason = if err.is::<FenceLost>() {
            "fenced"
        } else if err.is::<tokio::time::error::Elapsed>() {
            "deadline"
        } else {
            "failed"
        };
        eprintln!("projection_stage {group} {stage} {reason}");
    }
    result
}

// A cursor read can race ahead of a submitted write. Only the unchanged
// starting cursor is inconclusive. A different prefix or log term fences us.
fn confirms_cursor(write: Option<((u64, i64), (u64, i64))>, observed: (u64, i64)) -> Result<bool> {
    match write {
        None => Ok(true),
        Some((_, expected)) if observed == expected => Ok(true),
        Some((previous, _)) if observed == previous => Ok(false),
        _ => Err(FenceLost("unexpected remote projection prefix").into()),
    }
}

// A probe may overtake the original write. Reuse its authenticated socket
// for at most three further reads while the original RPC remains in flight.
async fn probe_cursor<F, R>(
    write: Option<((u64, i64), (u64, i64))>,
    mut read: F,
) -> Result<Option<(u64, i64)>>
where
    F: FnMut() -> R,
    R: std::future::Future<Output = Result<(u64, i64)>>,
{
    for delay in [0, 250, 500, 1000] {
        if delay != 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        let pos = read().await?;
        if confirms_cursor(write, pos)? {
            return Ok(Some(pos));
        }
    }
    Ok(None)
}

#[tokio::test]
async fn remote_projection_probe_rechecks_only_the_predecessor() -> Result<()> {
    let write = Some(((20, 5), (23, 6)));
    for (last, expected_reads) in [(Some((23, 6)), 2), (None, 4), (Some((23, 5)), 2)] {
        let mut reads = 0;
        let result = probe_cursor(write, || {
            reads += 1;
            let pos = if reads == 1 {
                (20, 5)
            } else {
                last.unwrap_or((20, 5))
            };
            std::future::ready(Ok(pos))
        })
        .await;
        assert_eq!(reads, expected_reads);
        if last == Some((23, 5)) {
            assert!(result.unwrap_err().is::<FenceLost>());
        } else {
            assert_eq!(result?, last);
        }
    }
    Ok(())
}

#[test]
fn remote_projection_probe_requires_exact_prefix_and_term() -> Result<()> {
    let batch = Some(((20, 5), (23, 6)));
    assert!(confirms_cursor(None, (0, 0))?);
    assert!(!confirms_cursor(batch, (20, 5))?);
    assert!(confirms_cursor(batch, (23, 6))?);
    for invalid in [(19, 5), (20, 6), (21, 5), (23, 5), (24, 6)] {
        assert!(confirms_cursor(batch, invalid)
            .unwrap_err()
            .is::<FenceLost>());
    }
    Ok(())
}

#[derive(Default)]
struct Connection {
    next_seed: usize,
    client: Option<Arc<Client>>,
}

struct Channel {
    cluster: String,
    node: String,
    seeds: Vec<SocketAddr>,
    name: String,
    ca: String,
    cert: String,
    key: String,
    // Connect lazily. A stalled TLS handshake or saturated msgtrans socket
    // must not hold up another group's cursor check. Bootstrap uses group 0.
    slots: [tokio::sync::Mutex<Connection>; MAX_GROUPS],
}
#[derive(Clone)]
pub struct Remote {
    channel: Arc<Channel>,
    view: View,
}
/// Installed once on the elected Msg client, before opening ingress.
#[derive(Clone)]
pub struct DevicePermits {
    pub remote: Remote,
    pub term: u64,
    pub retire: fn() -> !,
    pub claim: fn([u8; 16], u64, &[&[u8]]) -> Result<crate::admission_claim::Claim>,
}

impl Remote {
    pub fn plans_enabled(&self) -> bool {
        self.view.remote_moderation_plans()
    }

    pub fn new(view: View, settings: &Settings, seeds: Vec<SocketAddr>) -> Result<Self> {
        ensure!(
            !seeds.is_empty()
                && seeds
                    .iter()
                    .all(|a| a.port() != 0 && !a.ip().is_unspecified()),
            "invalid projection seeds"
        );
        Ok(Self {
            view,
            channel: Arc::new(Channel {
                cluster: settings.cluster.clone(),
                node: settings.node.clone(),
                seeds,
                name: settings.server_name.clone(),
                ca: std::fs::read_to_string(&settings.ca)?,
                cert: std::fs::read_to_string(&settings.certificate)?,
                key: private_key(&settings.key)?,
                slots: Default::default(),
            }),
        })
    }
    // Called after fencing, before workers start. If bootstrap failed over
    // to a backup, other groups must not all probe the dead primary first.
    async fn seed_workers(&self, groups: usize) {
        let c = &self.channel;
        let next = c.slots[0].lock().await.next_seed;
        let selected = if next == 0 {
            c.seeds.len() - 1
        } else {
            next - 1
        };
        for slot in c.slots.iter().take(groups).skip(1) {
            let mut state = slot.lock().await;
            if state.client.is_none() {
                state.next_seed = selected;
            }
        }
    }

    async fn client(&self, group: usize) -> Result<Arc<Client>> {
        let c = &self.channel;
        let client = {
            let mut slot = c.slots[group].lock().await;
            if slot.client.is_none() {
                let addr = c.seeds[slot.next_seed];
                slot.next_seed = (slot.next_seed + 1) % c.seeds.len();
                slot.client = Some(Arc::new(
                    Client::connect(addr, &c.name, &c.ca, &c.cert, &c.key).await?,
                ));
            }
            slot.client
                .clone()
                .context("missing projection connection")?
        };
        Ok(client)
    }
    async fn invalidate(&self, group: usize, client: &Arc<Client>) {
        let mut slot = self.channel.slots[group].lock().await;
        if slot
            .client
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, client))
        {
            slot.client = None;
        }
    }
    pub async fn recover(&self, term: u64, positions: Vec<u64>) -> Result<RecoveredRoutes> {
        let q = Recovery {
            term: term.try_into()?,
            positions,
        };
        let trace = Uuid::new_v4();
        let budget = Duration::from_secs(60);
        let attempt = || async {
            let token = self.view.projection_grant()?;
            let client = self.client(0).await?;
            let result = client.recover_projection(&q, token, trace, budget).await;
            if result.is_err() {
                self.invalidate(0, &client).await;
            }
            ensure!(
                self.view.projection_grant()? == token,
                "recovery lease changed"
            );
            result
        };
        // Reuse one request identity and one total budget across seed changes.
        // A fence rejection is definitive, even when another seed is reachable.
        let attempts = self.channel.seeds.len().max(2);
        let run = async {
            for _ in 1..attempts {
                match attempt().await {
                    Err(e) if !e.is::<FenceLost>() => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    outcome => return outcome,
                }
            }
            attempt().await
        };
        tokio::time::timeout(budget, run)
            .await
            .context("remote recovery timeout")?
    }
    // A lost reply must not stall a healthy projector until the full
    // transaction timeout. Probe on one independent connection without
    // resending the batch. The outer project deadline covers both futures.
    async fn request(
        &self,
        q: &Query,
        trace: Uuid,
        deadline: Duration,
        expected: Option<(u64, i64)>,
    ) -> Result<(u64, i64)> {
        ensure!(
            expected.is_some() == q.write.is_some(),
            "missing projection expectation"
        );
        let token = self.view.projection_grant()?;
        let client = observe(q.group, "connect", self.client(q.group)).await?;
        let stage = if q.write.is_some() {
            "write_rpc"
        } else {
            "cursor_rpc"
        };
        let primary = observe(q.group, stage, client.projection(q, token, trace, deadline));
        tokio::pin!(primary);
        let result = match tokio::time::timeout(Duration::from_secs(2), &mut primary).await {
            Ok(answer) => answer,
            Err(_) => {
                let probe = async {
                    let c = &self.channel;
                    let seed = c.slots[q.group].lock().await.next_seed;
                    let fresh = observe(
                        q.group,
                        "probe_connect",
                        Client::connect(c.seeds[seed], &c.name, &c.ca, &c.cert, &c.key),
                    )
                    .await?;
                    let read = Query {
                        identity: q.identity.clone(),
                        group: q.group,
                        term: q.term,
                        write: None,
                    };
                    let write = q.write.as_ref().map(|w| w.previous).zip(expected);
                    let confirmed = probe_cursor(write, || async {
                        ensure!(
                            self.view.projection_grant()? == token,
                            "projection lease changed"
                        );
                        observe(
                            q.group,
                            "probe_cursor",
                            fresh.projection(&read, token, trace, deadline),
                        )
                        .await
                    })
                    .await?;
                    Ok::<_, anyhow::Error>(confirmed.map(|pos| (pos, Arc::new(fresh))))
                };
                tokio::select! {
                    biased;
                    answer = &mut primary => answer,
                    checked = probe => match checked {
                        Ok(Some((pos, fresh))) => {
                            let mut slot = self.channel.slots[q.group].lock().await;
                            if slot.client.as_ref().is_some_and(|old| Arc::ptr_eq(old, &client)) {
                                slot.client = Some(fresh);
                                slot.next_seed = (slot.next_seed + 1) % self.channel.seeds.len();
                            }
                            Ok(pos)
                        }
                        Err(e) if e.is::<FenceLost>() => Err(e),
                        // No independent proof. Keep waiting for the original RPC.
                        _ => primary.await,
                    }
                }
            }
        };
        if result.is_err() {
            self.invalidate(q.group, &client).await;
        }
        ensure!(
            self.view.projection_grant()? == token,
            "projection lease changed"
        );
        result
    }
}

impl<I: crate::ports::ProjectionWire> ProjectionTarget<I> for Remote {
    async fn project<S: ProjectionSource<Image = I>>(
        &self,
        identity: String,
        group: usize,
        term: i64,
        deadline: Duration,
        source: &mut S,
    ) -> Result<u64> {
        let connection = self
            .channel
            .slots
            .get(group)
            .context("invalid projection group")?;
        let work = async {
            let trace = Uuid::new_v4();
            let mut query = Query {
                identity,
                group,
                term,
                write: None,
            };
            let previous = self.request(&query, trace, deadline, None).await?;
            let Some(batch) = observe(group, "journal", source.read_prefix(previous)).await? else {
                return Ok(previous.0);
            };
            let mut entries = Vec::with_capacity(batch.entries.len());
            for (ctx, image) in batch.entries {
                entries.push((source.route(&ctx, &image)?, image.into_wire()?));
            }
            let index = previous
                .0
                .checked_add(entries.len() as u64)
                .context("projection index overflow")?;
            let expected = (index, batch.last_term);
            query.write = Some(Write {
                previous,
                last_term: batch.last_term,
                entries,
            });
            source.attempting(expected)?;
            let receipt = self
                .request(&query, trace, deadline, Some(expected))
                .await?;
            ensure!(receipt == expected, FenceLost("unexpected remote receipt"));
            Ok(index)
        };
        match tokio::time::timeout(deadline, work).await {
            Ok(result) => result,
            Err(_) => {
                if let Ok(mut slot) = connection.try_lock() {
                    slot.client = None;
                }
                anyhow::bail!("projection deadline exceeded, rechecking durable cursor")
            }
        }
    }
}

impl Remote {
    pub fn writer_identity(&self) -> (&str, &str, Uuid) {
        (&self.channel.cluster, &self.channel.node, self.view.boot_id())
    }

    pub async fn mark_writer(&self, guard: &impl WriterSession, term: u64) -> Result<()> {
        guard.mark_projection(self, term.try_into()?).await
    }
    async fn handshake(&self, q: &Request, trace: Uuid) -> Result<(bool, Vec<(i64, i64)>)> {
        self.startup_call(|c, token| async move { c.bootstrap(q, token, trace).await }).await
    }

    // A timeout may mean PREPARE or payload binding already succeeded.
    // Do not run the bootstrap retry loop for single-use authorizations.
    pub async fn permit(
        &self,
        q: &crate::directory_link::admissions::permit::Request,
        trace: Uuid,
    ) -> Result<crate::directory_link::admissions::permit::Reply> {
        let token = self.view.projection_grant()?;
        let c = self.client(0).await?;
        let reply = c.permit(q, token, trace).await;
        if reply.is_err() {
            self.invalidate(0, &c).await;
        }
        ensure!(self.view.projection_grant()? == token, "permit lease changed");
        reply
    }

    pub async fn settle_admissions(
        &self,
        proof: &crate::directory_link::admissions::settlement::Proof,
    ) -> Result<()> {
        let trace = Uuid::new_v4();
        let term = u64::try_from(proof.term)?;
        self.startup_call(|c, token| async move {
            c.settle(proof, token, trace).await
        }).await?;
        // A retry after a lost receipt can find a smaller (or empty) set.
        // No new work may start until a separately fenced probe sees zero.
        let remaining = self.recover_admissions(term).await?;
        if remaining.count() != 0 {
            return Err(FenceLost("incomplete admission release").into());
        }
        Ok(())
    }

    pub async fn recover_admissions(&self, term: u64) -> Result<crate::directory_link::admissions::Inventory> {
        let trace = Uuid::new_v4();
        let term = i64::try_from(term)?;
        self.startup_call(|c, token| async move { c.recover_admissions(term, token, trace).await }).await
    }

    async fn startup_call<T, F: Future<Output = Result<T>> + Send>(
        &self,
        call: impl Fn(Arc<Client>, crate::directory::Token) -> F + Send,
    ) -> Result<T> {
        let run = async {
            let mut attempts = self.channel.seeds.len().max(2);
            loop {
                // Directory renewal starts independently of Raft elections.
                // Never publish readiness just to get a bootstrap lease.
                let Ok(token) = self.view.projection_grant() else {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let result = match self.client(0).await {
                    Err(e) => Err(e),
                    Ok(c) => {
                        let result = call(c.clone(), token).await;
                        if result.is_err() {
                            self.invalidate(0, &c).await;
                        }
                        result
                    }
                };
                attempts -= 1;
                if result.as_ref().is_err_and(|e| !e.is::<FenceLost>()) && attempts > 0 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                ensure!(
                    self.view.projection_grant()? == token,
                    "bootstrap lease changed"
                );
                return result;
            }
        };
        tokio::time::timeout(Duration::from_secs(65), run)
            .await
            .context("bootstrap timeout")?
    }
}

pub struct RemoteStartup {
    remote: Remote,
    trace: Uuid,
    q: Request,
    slots: Vec<(i64, i64)>,
}
impl ProjectionBootstrap for RemoteStartup {
    type Source = (Remote, i64);
    type Store = Remote;
    async fn open(
        source: &Self::Source,
        groups: usize,
        verify_empty: impl Future<Output = Result<()>> + Send,
    ) -> Result<Self> {
        let (remote, term) = source;
        let trace = Uuid::new_v4();
        let mut q = Request {
            term: *term,
            groups,
            fresh: false,
            proofs: Vec::new(),
        };
        let (fresh, slots) = remote.handshake(&q, trace).await?;
        if fresh {
            verify_empty.await?;
        }
        q.fresh = fresh;
        Ok(Self {
            remote: remote.clone(),
            trace,
            q,
            slots,
        })
    }
    async fn fence<T: Send, F>(
        mut self,
        group: usize,
        identity: String,
        term: i64,
        applied: i64,
        verify: impl FnOnce(i64) -> F + Send,
    ) -> Result<(Self, i64, T)>
    where
        F: Future<Output = Result<(i64, T)>> + Send,
    {
        ensure!(
            group == self.q.proofs.len() && term == self.q.term,
            "invalid bootstrap order"
        );
        let (position, writer_term) = *self.slots.get(group).context("unknown projection slot")?;
        ensure!(
            position <= applied,
            FenceLost("database ahead of applied WAL")
        );
        let (log_term, value) = verify(position).await?;
        self.q.proofs.push(Proof {
            identity,
            applied,
            position,
            log_term,
            writer_term,
        });
        Ok((self, writer_term, value))
    }
    async fn finish(self) -> Result<Remote> {
        ensure!(self.q.proofs.len() == self.q.groups, "incomplete bootstrap");
        self.remote.handshake(&self.q, self.trace).await?;
        self.remote.seed_workers(self.q.groups).await;
        Ok(self.remote)
    }
}
