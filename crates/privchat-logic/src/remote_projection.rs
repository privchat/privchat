//! Dedicated mTLS listener and client for the single-region projection path.
use crate::{
    batch::ProjectionStore,
    directory::{Directory, Principal},
    image::Image,
    prefix::PreparedPrefix,
};
use anyhow::{ensure, Context, Result};
use privchat_internal::{
    directory_agent::{private_key, Settings, View},
    directory_link::{
        projection::{Query, RecoveredRoutes, Recovery, Write, MAX_GROUPS},
        Client,
    },
    ports::{FenceLost, ProjectionSource, ProjectionTarget},
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use uuid::Uuid;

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
        let reason = match err.downcast_ref::<sqlx::Error>() {
            Some(sqlx::Error::Database(db)) if db.code().as_deref() == Some("55P03") => "lock",
            Some(sqlx::Error::Database(db)) if db.code().as_deref() == Some("40P01") => "deadlock",
            Some(sqlx::Error::Database(db)) => match db.code().as_deref() {
                Some("40001") => "serialization",
                Some("57014") => "cancelled",
                Some("23505") => "unique",
                Some("23503") => "foreign_key",
                _ => "database",
            },
            Some(sqlx::Error::PoolTimedOut) => "pool",
            Some(sqlx::Error::Io(_)) => "connection",
            Some(sqlx::Error::RowNotFound) => "missing_row",
            _ if err.is::<tokio::time::error::Elapsed>() => "deadline",
            _ if err.is::<FenceLost>() => "fenced",
            _ => "failed",
        };
        eprintln!("projection_stage {group} {stage} {reason}");
    }
    result
}

impl ProjectionStore {
    async fn bind_locked(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        coordinator_term: i64,
        boot: Uuid,
        cluster: &str,
        node: &str,
    ) -> Result<()> {
        let rows: Vec<(i16, i64)> = sqlx::query_as(
            "SELECT slot,term FROM public.privchat_raft_cursor ORDER BY slot FOR UPDATE",
        )
        .fetch_all(&mut **tx)
        .await?;
        ensure!(
            coordinator_term > 0
                && rows.first() == Some(&(1, coordinator_term))
                && rows.len().is_power_of_two()
                && rows.len() <= 16
                && !boot.is_nil()
                && !cluster.is_empty()
                && !node.is_empty(),
            FenceLost("invalid projection coordinator")
        );
        sqlx::query("CREATE TABLE IF NOT EXISTS public.privchat_raft_projector(slot smallint PRIMARY KEY REFERENCES public.privchat_raft_cursor(slot) ON DELETE CASCADE,term bigint NOT NULL, boot uuid NOT NULL, group_count smallint NOT NULL, cluster text NOT NULL, node text NOT NULL)").execute(&mut **tx).await?;
        sqlx::query("ALTER TABLE public.privchat_raft_projector ADD COLUMN IF NOT EXISTS recovered_term bigint NOT NULL DEFAULT 0").execute(&mut **tx).await?;
        for (i, &(slot, term)) in rows.iter().enumerate() {
            ensure!(slot as usize == i + 1, "incomplete projection slots");
            let n=sqlx::query("INSERT INTO public.privchat_raft_projector AS p (slot,term,boot,group_count,cluster,node) VALUES ($1,$2,$3,$4,$5,$6)
                ON CONFLICT(slot) DO UPDATE SET term=excluded.term,boot=excluded.boot,group_count=excluded.group_count,cluster=excluded.cluster,node=excluded.node
                WHERE p.term<excluded.term OR (p.term=excluded.term AND p.boot=excluded.boot AND p.group_count=excluded.group_count AND p.cluster=excluded.cluster AND p.node=excluded.node)")
                .bind(slot).bind(term).bind(boot).bind(rows.len() as i16).bind(cluster).bind(node).execute(&mut **tx).await?;
            ensure!(
                n.rows_affected() == 1,
                FenceLost("projection boot already bound")
            );
        }

        Ok(())
    }
}

pub struct Service(ProjectionStore);
impl Service {
    pub(crate) fn database(&self) -> &sqlx::PgPool {
        &self.0 .0
    }

    pub async fn connect(url: &str) -> Result<Self> {
        use crate::directory_link::primary::{connect, Access};
        let pool = connect(url, Access::Write, 17).await?;
        Ok(Self(pool.into()))
    }
    pub(crate) async fn recover(
        &self,
        d: &Directory,
        who: &Principal,
        data: &[u8],
    ) -> Result<Vec<u8>> {
        let (token, q) = Recovery::decode(data)?;
        d.require_projector(who, token).await?;
        let mut tx = self.0 .0.begin().await?;
        // Lock in the same slot order as bootstrap, before touching bindings.
        let cursors: Vec<(i16, i64, i64)> = sqlx::query_as(
            "SELECT slot,term,persisted FROM public.privchat_raft_cursor ORDER BY slot FOR UPDATE",
        )
        .fetch_all(&mut *tx)
        .await?;
        ensure!(
            cursors.len() == q.positions.len() && cursors[0].1 == q.term,
            FenceLost("recovery coordinator changed")
        );
        let bindings: Vec<(i16, i64, i64)> = sqlx::query_as(
            "SELECT slot,term,recovered_term FROM public.privchat_raft_projector
            WHERE cluster=$1 AND node=$2 AND boot=$3 AND group_count=$4 ORDER BY slot FOR UPDATE",
        )
        .bind(d.cluster())
        .bind(&who.node)
        .bind(token.boot)
        .bind(cursors.len() as i16)
        .fetch_all(&mut *tx)
        .await?;
        ensure!(
            bindings.len() == cursors.len(),
            FenceLost("incomplete recovery binding")
        );
        for (i, &(slot, term, index)) in cursors.iter().enumerate() {
            ensure!(
                slot as usize == i + 1
                    && bindings[i].0 == slot
                    && bindings[i].1 == term
                    && index >= q.positions[i] as i64,
                FenceLost("stale recovery prefix")
            );
        }
        let rows = if cursors.len() > 1 {
            crate::batch::read_directory(&mut tx).await?
        } else {
            Vec::new()
        };
        let reply = q.reply(&rows)?;
        // PostgreSQL setval is not rolled back. It only raises floors.
        // After a lost reply a duplicate must never repair an active writer.
        ensure!(
            bindings[0].2 <= q.term,
            FenceLost("invalid recovery marker")
        );
        if bindings[0].2 < q.term {
            crate::projection::repair_locked(&mut tx).await?;
            sqlx::query("UPDATE public.privchat_raft_projector SET recovered_term=$1 WHERE slot=1")
                .bind(q.term)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(reply)
    }

    pub(crate) async fn apply(
        &self,
        d: &Directory,
        who: &Principal,
        data: &[u8],
    ) -> Result<(u64, i64)> {
        let (token, q) = Query::decode(data)?;
        observe(q.group, "grant", d.require_projector(who, token)).await?;
        // Binding is immutable for this slot term. apply_prefix rechecks that
        // very term and identity under the cursor lock before applying any row.
        let groups:i16=observe(q.group, "binding", async { sqlx::query_scalar("SELECT group_count FROM public.privchat_raft_projector WHERE slot=$1 AND term=$2 AND boot=$3 AND cluster=$4 AND node=$5")
            .bind((q.group+1) as i16).bind(q.term).bind(token.boot).bind(d.cluster()).bind(&who.node).fetch_optional(&self.0.0).await?.ok_or_else(|| FenceLost("unbound projection boot").into()) }).await?;
        let prefix = q
            .write
            .map(|w| -> Result<_> {
                let mut entries = Vec::with_capacity(w.entries.len());
                for (route, raw) in w.entries {
                    entries.push((route, serde_json::from_slice(&raw)?));
                }
                Ok(PreparedPrefix {
                    previous: w.previous,
                    last_term: w.last_term,
                    entries,
                })
            })
            .transpose()?;
        let stage = if prefix.is_some() { "apply" } else { "cursor" };
        observe(
            q.group,
            stage,
            self.0.apply_prefix(
                q.identity,
                groups.try_into()?,
                q.group,
                q.term,
                Duration::from_secs(60),
                prefix,
            ),
        )
        .await
    }
}

// A cursor read can race ahead of a submitted write. Only the unchanged
// starting cursor is inconclusive. A different prefix or log term fences us.
fn confirms_cursor(
    write: Option<((u64, i64), (u64, i64))>,
    observed: (u64, i64),
) -> Result<bool> {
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
            let pos = if reads == 1 { (20, 5) } else { last.unwrap_or((20, 5)) };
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
        assert!(confirms_cursor(batch, invalid).unwrap_err().is::<FenceLost>());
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
impl Remote {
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
        let selected = if next == 0 { c.seeds.len() - 1 } else { next - 1 };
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
            slot.client.clone().context("missing projection connection")?
        };
        Ok(client)
    }
    async fn invalidate(&self, group: usize, client: &Arc<Client>) {
        let mut slot = self.channel.slots[group].lock().await;
        if slot.client.as_ref().is_some_and(|old| Arc::ptr_eq(old, client)) {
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
        ensure!(expected.is_some() == q.write.is_some(), "missing projection expectation");
        let token = self.view.projection_grant()?;
        let client = observe(q.group, "connect", self.client(q.group)).await?;
        let stage = if q.write.is_some() { "write_rpc" } else { "cursor_rpc" };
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
                        ensure!(self.view.projection_grant()? == token, "projection lease changed");
                        observe(q.group, "probe_cursor", fresh.projection(&read, token, trace, deadline)).await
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

impl ProjectionTarget<Image> for Remote {
    async fn project<S: ProjectionSource<Image = Image>>(
        &self,
        identity: String,
        group: usize,
        term: i64,
        deadline: Duration,
        source: &mut S,
    ) -> Result<u64> {
        let connection = self.channel.slots.get(group).context("invalid projection group")?;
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
                entries.push((source.route(&ctx, &image)?, serde_json::to_vec(&image)?));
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
            let receipt = self.request(&query, trace, deadline, Some(expected)).await?;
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

pub(crate) mod bootstrap;
pub use bootstrap::RemoteStartup;
