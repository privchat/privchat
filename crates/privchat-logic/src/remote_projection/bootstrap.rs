//! Msg verifies WAL outside the transaction. Logic rechecks all positions,
//! log terms and writer ownership before committing any of the slot changes.
use super::*;
use crate::{
    single_instance_guard::{SingleInstanceGuard, SINGLE_INSTANCE_ADVISORY_LOCK_KEY},
    startup::ProjectionStartup,
};
use privchat_internal::{
    directory_link::bootstrap::{Proof, Request},
    ports::ProjectionBootstrap,
};
use sha2::{Digest, Sha256};
use std::future::Future;

pub(crate) fn marker(cluster: &str, node: &str, boot: Uuid, term: i64) -> i64 {
    let mut h = Sha256::new();
    h.update(b"privchat-projection-writer-v1");
    for v in [cluster, node] {
        h.update((v.len() as u64).to_be_bytes());
        h.update(v.as_bytes());
    }
    h.update(boot.as_bytes());
    h.update(term.to_be_bytes());
    i64::from_be_bytes(h.finalize()[..8].try_into().unwrap())
}

// Standalone markers must never be usable as a Raft term.
pub(crate) fn audit_marker(cluster: &str, node: &str, boot: Uuid) -> i64 {
    marker(cluster, node, boot, -1)
}

pub(crate) async fn check_writer(conn: &mut sqlx::PgConnection, key: i64) -> Result<()> {
    let primary = SINGLE_INSTANCE_ADVISORY_LOCK_KEY;
    let held: bool = sqlx::query_scalar(
        "SELECT EXISTS (
        SELECT pid FROM pg_catalog.pg_locks
        WHERE locktype='advisory' AND granted AND mode='ExclusiveLock' AND objsubid=1
        AND database=(SELECT oid FROM pg_catalog.pg_database WHERE datname=current_database())
        AND (classid::bigint,objid::bigint) IN (($1,$2),($3,$4))
        GROUP BY pid HAVING count(*)=2)",
    )
    .bind(primary >> 32)
    .bind(primary & 0xffff_ffff)
    .bind((key as u64 >> 32) as i64)
    .bind(key & 0xffff_ffff)
    .fetch_one(conn)
    .await?;
    ensure!(
        held,
        FenceLost("projection writer does not own the coordinator session")
    );
    Ok(())
}

impl Service {
    pub(crate) async fn bootstrap(
        &self,
        d: &Directory,
        who: &Principal,
        data: &[u8],
    ) -> Result<Vec<u8>> {
        let (token, q) = Request::decode(data)?;
        d.require_projector(who, token).await?;
        let key = marker(d.cluster(), &who.node, token.boot, q.term);
        let pool = &self.0 .0;
        let mut conn = pool.acquire().await?;
        check_writer(&mut conn, key).await?;
        let exists: bool =
            sqlx::query_scalar("SELECT to_regclass('public.privchat_raft_cursor') IS NOT NULL")
                .fetch_one(&mut *conn)
                .await?;
        if q.proofs.is_empty() {
            if !exists {
                return q.receipt(true, &vec![(0, q.term); q.groups]);
            }
            let rows:Vec<(i16,i64,i64)>=sqlx::query_as("SELECT slot,persisted,term FROM public.privchat_raft_cursor ORDER BY slot LIMIT 17").fetch_all(&mut *conn).await?;
            ensure!(
                rows.len() == q.groups && rows[0].2 < q.term,
                FenceLost("stale startup or incomplete cursor set")
            );
            let mut slots = Vec::new();
            for (i, (slot, pos, previous)) in rows.into_iter().enumerate() {
                ensure!(
                    slot as usize == i + 1 && pos >= 0 && previous > 0,
                    FenceLost("invalid bootstrap cursor")
                );
                slots.push((
                    pos,
                    q.term
                        .max(previous.checked_add(1).context("term overflow")?),
                ));
            }
            return q.receipt(false, &slots);
        }
        drop(conn);
        ensure!(
            exists || q.fresh,
            FenceLost("missing original database baseline")
        );
        let mut startup = ProjectionStartup::begin_pool(pool.clone(), q.groups, async {
            ensure!(q.fresh, FenceLost("unverified empty database"));
            Ok(())
        })
        .await?;
        let slots: Vec<_> = q
            .proofs
            .iter()
            .map(|p| (p.position, p.writer_term))
            .collect();
        let previous: Option<i64> =
            sqlx::query_scalar("SELECT term FROM public.privchat_raft_cursor WHERE slot=1")
                .fetch_optional(&mut *startup.tx)
                .await?;
        if previous == Some(q.term) {
            // A lost finish reply cannot allocate a second set of slot terms.
            let rows:Vec<(i16,String,i64,i64,i64)>=sqlx::query_as("SELECT c.slot,c.identity,c.persisted,c.persisted_term,c.term
              FROM public.privchat_raft_cursor c JOIN public.privchat_raft_projector p USING(slot,term)
              WHERE p.cluster=$1 AND p.node=$2 AND p.boot=$3 AND p.group_count=$4 ORDER BY c.slot")
                .bind(d.cluster()).bind(&who.node).bind(token.boot).bind(q.groups as i16)
                .fetch_all(&mut *startup.tx).await?;
            ensure!(
                rows.len() == q.groups
                    && rows
                        .iter()
                        .zip(&q.proofs)
                        .enumerate()
                        .all(|(i, (r, p))| r.0 as usize == i + 1
                            && r.1 == p.identity
                            && (r.2, r.3, r.4) == (p.position, p.log_term, p.writer_term)),
                FenceLost("bootstrap receipt no longer matches")
            );
            check_writer(&mut startup.tx, key).await?;
            startup.tx.rollback().await?;
            return q.receipt(q.fresh, &slots);
        }
        ensure!(
            previous.is_none() == q.fresh,
            FenceLost("database changed during bootstrap")
        );
        for (i, p) in q.proofs.iter().enumerate() {
            let (next, term, ()) = startup
                .bind(i, p.identity.clone(), q.term, p.applied, |pos| async move {
                    ensure!(
                        pos == p.position,
                        FenceLost("cursor moved during WAL verification")
                    );
                    Ok((p.log_term, ()))
                })
                .await?;
            ensure!(
                term == p.writer_term,
                FenceLost("slot term changed during bootstrap")
            );
            startup = next;
        }
        ProjectionStore::bind_locked(&mut startup.tx, q.term, token.boot, d.cluster(), &who.node)
            .await?;
        check_writer(&mut startup.tx, key).await?;
        startup.commit().await?;
        q.receipt(q.fresh, &slots)
    }
}

impl Remote {
    pub async fn mark_writer(&self, guard: &SingleInstanceGuard, term: u64) -> Result<()> {
        guard
            .mark_writer(marker(
                &self.channel.cluster,
                &self.channel.node,
                self.view.boot_id(),
                term.try_into()?,
            ))
            .await
    }
    async fn handshake(&self, q: &Request, trace: Uuid) -> Result<(bool, Vec<(i64, i64)>)> {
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
                        let result = c.bootstrap(q, token, trace).await;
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
