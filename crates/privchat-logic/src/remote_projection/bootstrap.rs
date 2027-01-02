//! Msg verifies WAL outside the transaction. Logic rechecks all positions,
//! log terms and writer ownership before committing any of the slot changes.
use super::*;
use crate::{
    single_instance_guard::{SingleInstanceGuard, SINGLE_INSTANCE_ADVISORY_LOCK_KEY},
    startup::ProjectionStartup,
};
use privchat_internal::directory_link::bootstrap::Request;
use sha2::{Digest, Sha256};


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

/// Standalone permission marker. Never issued by a frozen Msg or a regional coordinator.
pub(crate) fn privacy_marker(cluster: &str, node: &str, boot: Uuid) -> i64 {
    marker(cluster, node, boot, -2)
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

// An applied prefix cannot prove that an individual admission was resolved.
// Consult the system catalog even when the application schema is brand new,
// the admission role differs, or a control record has gone missing.
pub(super) async fn require_settled(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<()> {
    let drained: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(crate::single_instance_guard::WRITER_DRAIN)
        .fetch_one(&mut **tx)
        .await?;
    ensure!(drained, FenceLost("admission drain incomplete"));
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM pg_catalog.pg_prepared_xacts
          WHERE database=current_database() AND starts_with(gid,'pcadm1:'))",
    )
    .fetch_one(&mut **tx)
    .await?;
    ensure!(!pending, FenceLost("unresolved regional admissions"));
    Ok(())
}

impl Service {
    pub(crate) async fn permit(&self, d: &Directory, who: &Principal, data: &[u8]) -> Result<Vec<u8>> {
        use crate::proposal::admission::prepared::Owner;
        use privchat_internal::directory_link::admissions::permit;
        let (token, q) = permit::Request::decode(data)?;
        d.require_projector(who, token).await?;
        let owner = Owner::new(d.cluster(), &who.node, token.boot, q.term)?;
        let reply = owner.permit(self.database(), &q).await?;
        d.require_projector(who, token).await?;
        q.receipt(reply)
    }


    pub(crate) async fn settle(&self, d: &Directory, who: &Principal, data: &[u8]) -> Result<Vec<u8>> {
        use crate::proposal::admission::prepared::Owner;
        use privchat_internal::directory_link::admissions::settlement::Proof;
        let (token, proof) = Proof::decode(data)?;
        d.require_projector(who, token).await?;
        let owner = Owner::new(d.cluster(), &who.node, token.boot, proof.term)?;
        owner.settle(self.database(), d.cluster(), &proof).await?;
        d.require_projector(who, token).await?;
        Ok(proof.receipt())
    }

    pub(crate) async fn recover_admissions(
        &self,
        d: &Directory,
        who: &Principal,
        data: &[u8],
    ) -> Result<Vec<u8>> {
        use crate::proposal::admission::prepared::{Owner, Payload};
        use privchat_internal::directory_link::admissions;
        let (token, term) = admissions::request(data)?;
        d.require_projector(who, token).await?;
        let owner = Owner::new(d.cluster(), &who.node, token.boot, term)?;
        let mut result = admissions::Inventory::default();
        for row in owner.recover_unbound(&self.0 .0).await? {
            ensure!(row.ticket.writer_term() < term, FenceLost("non-prior admission"));
            match row.payload {
                Payload::Bound(q) => result.bound.push(q),
                Payload::Closed => result.closed += 1,
                Payload::Unbound => result.unbound += 1,
            }
        }
        d.require_projector(who, token).await?;
        result.encode(term)
    }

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
            use sqlx::Acquire;
            let mut probe = conn.begin().await?;
            require_settled(&mut probe).await?;
            probe.commit().await?;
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
        require_settled(&mut startup.tx).await?;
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

impl privchat_internal::remote_projection::WriterSession for SingleInstanceGuard {
    async fn mark_projection(&self, remote: &Remote, term: i64) -> Result<()> {
        ensure!(term >= 0, "invalid projection term");
        let (cluster, node, boot) = remote.writer_identity();
        self.mark_writer(marker(cluster, node, boot, term)).await
    }
}
