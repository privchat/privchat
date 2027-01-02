use super::*;
use privchat_internal::{directory_link::admissions::settlement::Proof, ports::FenceLost};
use std::collections::HashMap;

impl Owner {
    pub(crate) async fn settle(self, pool: &PgPool, cluster: &str, proof: &Proof) -> Result<()> {
        proof.validate()?;
        ensure!(self.term == proof.term, FenceLost("wrong settlement term"));
        let mut tx = pool.begin().await?;
        check_writer(&mut tx, self.marker).await?;
        let drained: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
            .bind(WRITER_DRAIN)
            .fetch_one(&mut *tx)
            .await?;
        ensure!(drained, FenceLost("settlement drain incomplete"));
        sqlx::query("SET LOCAL synchronous_commit=on")
            .execute(&mut *tx)
            .await?;
        let rows=sqlx::query_as::<_,(i16,String,i64,i64,i64,String,Uuid,i64)>(
            "SELECT c.slot,c.identity,c.persisted,c.persisted_term,c.term,p.node,p.boot,p.recovered_term
            FROM public.privchat_raft_cursor c JOIN public.privchat_raft_projector p USING(slot,term)
            WHERE p.cluster=$1 AND p.group_count=$2 ORDER BY c.slot FOR UPDATE OF c,p")
            .bind(cluster).bind(proof.groups.len() as i16).fetch_all(&mut *tx).await?;
        let total: i64 = sqlx::query_scalar("SELECT count(*) FROM public.privchat_raft_cursor")
            .fetch_one(&mut *tx)
            .await?;
        ensure!(
            rows.len() == proof.groups.len() && total == rows.len() as i64,
            FenceLost("incomplete prior layout")
        );
        let prior = &rows[0];
        ensure!(
            prior.4 > 0 && prior.4 < self.term && prior.7 == prior.4,
            FenceLost("unrecovered previous writer")
        );
        let previous = Owner::new(cluster, &prior.5, prior.6, prior.4)?;
        for (i, (r, g)) in rows.iter().zip(&proof.groups).enumerate() {
            ensure!(
                r.0 as usize == i + 1
                    && r.1 == g.identity
                    && r.2 >= 0
                    && r.2 <= g.applied
                    && (r.2 == 0) == (r.3 == 0)
                    && (0..=g.term).contains(&r.3)
                    && (r.2 != g.applied || r.3 == g.term)
                    && r.5 == prior.5
                    && r.6 == prior.6,
                FenceLost("foreign or regressed group")
            );
        }
        let db = database(&mut tx).await?;
        let pending = super::registry::scan(&mut tx, db, None).await?;
        let mut claims: HashMap<_, _> = pending
            .iter()
            .map(|p| (*p.request_id.as_bytes(), p))
            .collect();
        ensure!(
            claims.len() <= proof.prefixes.len() && claims.len() == pending.len(),
            FenceLost("changed admission set")
        );
        for (q, p) in proof.inventory.bound.iter().zip(&proof.prefixes) {
            let Some(item) = claims.remove(&q.request) else {
                // A lost response may leave only a subset of the original
                // locks. An empty inventory alone is never a receipt.
                let request = Uuid::from_bytes(q.request);
                let gid: Option<String> = sqlx::query_scalar(
                    "SELECT r.gid FROM public.privchat_raft_admission_requests r
                     JOIN public.privchat_raft_admission_payloads b USING(request_id)
                     JOIN public.privchat_raft_admission_settlements s USING(request_id)
                     WHERE r.request_id=$1 AND r.role_name=current_user AND r.channel_id=$2
                     AND r.message_ids=$3 AND b.digests=$4 AND s.applied_count=$5
                     AND s.group_id=$6 AND s.first_index=$7 AND s.log_term=$8 AND s.first_pts=$9",
                )
                .bind(request)
                .bind(q.channel)
                .bind(q.messages.iter().map(|m| m.0).collect::<Vec<_>>())
                .bind(q.messages.iter().flat_map(|m| m.1).collect::<Vec<_>>())
                .bind(i16::from(p.count))
                .bind(i16::from(p.group))
                .bind(p.index)
                .bind(p.term)
                .bind(p.pts)
                .fetch_optional(&mut *tx)
                .await?;
                let gid = gid.ok_or(FenceLost("unknown or conflicting settlement replay"))?;
                ensure!(
                    q.writer_term == previous.term as u64,
                    FenceLost("wrong replay term")
                );
                previous.parse_ticket(db, &gid)?;
                continue;
            };
            ensure!(
                item.ticket.owner == previous && matches!(&item.payload,Payload::Bound(c) if c==q),
                FenceLost("wrong settlement binding")
            );
            let n = sqlx::query(
                "INSERT INTO public.privchat_raft_admission_settlements
                (request_id,recovery_term,applied_count,group_id,first_index,log_term,first_pts)
                VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(request_id) DO NOTHING",
            )
            .bind(item.request_id)
            .bind(self.term)
            .bind(i16::from(p.count))
            .bind(i16::from(p.group))
            .bind(p.index)
            .bind(p.term)
            .bind(p.pts)
            .execute(&mut *tx)
            .await?;
            if n.rows_affected() == 0 {
                let old: (i16, i16, i64, i64, i64) = sqlx::query_as(
                    "SELECT applied_count,group_id,first_index,log_term,first_pts
                    FROM public.privchat_raft_admission_settlements WHERE request_id=$1",
                )
                .bind(item.request_id)
                .fetch_one(&mut *tx)
                .await?;
                ensure!(
                    old == (
                        i16::from(p.count),
                        i16::from(p.group),
                        p.index,
                        p.term,
                        p.pts
                    ),
                    FenceLost("conflicting applied prefix")
                );
            }
        }
        ensure!(claims.is_empty(), FenceLost("incomplete settlement set"));
        check_writer(&mut tx, self.marker).await?;
        tx.commit().await?;
        // Only durable outcomes can outlive a lost connection here.
        let mut conn = pool.acquire().await?;
        for row in pending {
            check_writer(&mut conn, self.marker).await?;
            sqlx::query(&format!("ROLLBACK PREPARED '{}'", row.ticket.gid()))
                .persistent(false)
                .execute(&mut *conn)
                .await?;
        }
        check_writer(&mut conn, self.marker).await
    }
}
