//! Final WAL identity is immutable. A close without a payload must win the
//! same unique key as binding before the prepared transaction can be released.
use super::{database, Owner, Ticket, WRITER_DRAIN};
use anyhow::{ensure, Context, Result};
use privchat_internal::admission_claim::Claim;
use sqlx::{Connection, PgPool};
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub enum Payload {
    Unbound,
    Closed,
    Bound(Claim),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Binding {
    First,
    Replay,
}

impl Payload {
    pub(super) fn decode(
        bytes: Option<Vec<u8>>,
        owner: Owner,
        request: Uuid,
        channel: i64,
        ids: &[i64],
    ) -> Result<Self> {
        let Some(bytes) = bytes else {
            return Ok(Self::Unbound);
        };
        if bytes.is_empty() {
            return Ok(Self::Closed);
        }
        ensure!(
            (1..=2).contains(&ids.len()) && bytes.len() == 32 * ids.len(),
            "incomplete WAL binding"
        );
        let messages = ids
            .iter()
            .zip(bytes.chunks_exact(32))
            .map(|(&id, hash)| (id, hash.try_into().expect("fixed digest width")))
            .collect();
        Ok(Self::Bound(Claim {
            request: *request.as_bytes(),
            writer_term: owner.term.try_into()?,
            channel,
            messages,
        }))
    }
}

impl Owner {
    /// Only First may proceed to replication. A replay never conveys a
    /// second permission, even if the first response was lost.
    pub async fn bind_payloads(
        self,
        pool: &PgPool,
        ticket: Ticket,
        claim: &Claim,
    ) -> Result<Binding> {
        ensure!(ticket.owner == self, "wrong binding generation");
        let mut conn = pool.acquire().await?;
        let binding = ticket.seal(&mut conn, Some(claim), false).await?;
        self.check_generation(&mut conn).await?;
        Ok(binding)
    }
}

impl Ticket {
    pub(super) async fn seal(
        self,
        conn: &mut sqlx::PgConnection,
        claim: Option<&Claim>,
        resolving: bool,
    ) -> Result<Binding> {
        let mut tx = conn
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        sqlx::query("SET LOCAL synchronous_commit=on")
            .execute(&mut *tx)
            .await?;
        let admitted: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock_shared($1)")
            .bind(WRITER_DRAIN)
            .fetch_one(&mut *tx)
            .await?;
        ensure!(admitted, "writer takeover in progress");
        if !resolving {
            self.owner.check_generation(&mut tx).await?;
        }
        ensure!(
            self.database == database(&mut tx).await?,
            "wrong admission database"
        );
        let (id, channel, messages): (Uuid, i64, Vec<i64>) = sqlx::query_as(
            "SELECT r.request_id,r.channel_id,r.message_ids FROM pg_catalog.pg_prepared_xacts p
             JOIN public.privchat_raft_admission_requests r ON r.gid=p.gid AND r.role_name=p.owner
             WHERE p.database=current_database() AND p.owner=current_user AND p.gid=$1",
        )
        .bind(self.gid())
        .fetch_optional(&mut *tx)
        .await?
        .context("missing registered admission")?;
        let bytes = match claim {
            Some(q) => {
                ensure!(
                    q.request == *id.as_bytes()
                        && q.writer_term == self.owner.term as u64
                        && q.channel == channel
                        && q.messages.iter().map(|m| m.0).eq(messages),
                    "WAL binding identity mismatch"
                );
                q.messages
                    .iter()
                    .flat_map(|(_, digest)| *digest)
                    .collect::<Vec<_>>()
            }
            None => {
                ensure!(resolving, "missing WAL binding");
                Vec::new()
            }
        };
        // A recovery operation cannot fabricate a missing positive binding.
        let first = if resolving && claim.is_some() {
            false
        } else {
            sqlx::query(
                "INSERT INTO public.privchat_raft_admission_payloads (request_id,digests)
                VALUES ($1,$2) ON CONFLICT (request_id) DO NOTHING",
            )
            .bind(id)
            .bind(&bytes)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1
        };
        if !first {
            let same: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM public.privchat_raft_admission_payloads
                WHERE request_id=$1 AND digests=$2)",
            )
            .bind(id)
            .bind(&bytes)
            .fetch_one(&mut *tx)
            .await?;
            ensure!(same, "conflicting or missing WAL binding");
        }
        tx.commit().await?;
        Ok(if first {
            Binding::First
        } else {
            Binding::Replay
        })
    }
}
