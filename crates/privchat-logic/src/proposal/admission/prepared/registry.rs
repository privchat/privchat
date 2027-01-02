//! An admission attempt has exactly one publisher, even if the reply to
//! PREPARE is lost. A replay is evidence for reconciliation only.
use super::{Owner, Payload, Sender, Ticket};
use crate::{message_commit::unique_file_ids_of, proposal::admission::Send};
use anyhow::{ensure, Result};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub struct Attempt {
    pub request_id: Uuid,
    /// Digest of the ordered, immutable message bodies, excluding transport metadata.
    pub content_digest: [u8; 32],
}

#[derive(Debug, PartialEq, Eq)]
pub struct Pending {
    pub ticket: Ticket,
    pub request_id: Uuid,
    pub channel: i64,
    pub messages: Vec<i64>,
    pub payload: Payload,
}

fn fingerprint(attempt: Attempt, batch: &[Send<'_>], service: Option<Sender>) -> Result<[u8; 32]> {
    let mut h = Sha256::new();
    match service {
        None => h.update(b"privchat-admission-v1"),
        Some(Sender::Internal) => h.update(b"privchat-admission-internal-v1"),
        Some(Sender::System) => h.update(b"privchat-admission-system-v1"),
        Some(Sender::Assistant(owner)) => {
            h.update(b"privchat-admission-assistant-v1");
            h.update(owner.to_be_bytes());
        }
        Some(Sender::Device(..)) => anyhow::bail!("unexpected service identity"),
    }
    h.update(attempt.content_digest);
    h.update([batch.len() as u8]);
    for row in batch {
        h.update(row.channel.to_be_bytes());
        h.update(row.sender.to_be_bytes());
        h.update(row.message.to_be_bytes());
        if let Some((device, version)) = row.device {
            h.update(device.as_bytes());
            h.update(version.to_be_bytes());
        }
        h.update(
            row.expected_type
                .ok_or_else(|| anyhow::anyhow!("missing channel type"))?
                .to_be_bytes(),
        );
        h.update([row.pending_head as u8]);
        let ids = unique_file_ids_of(row.attachments);
        h.update((ids.len() as u64).to_be_bytes());
        for id in ids {
            h.update(id.to_be_bytes());
        }
    }
    Ok(h.finalize().into())
}

impl Owner {
    pub(super) async fn register(
        self,
        pool: &PgPool,
        attempt: Attempt,
        batch: &[Send<'_>],
        service: Option<Sender>,
    ) -> Result<(Ticket, bool)> {
        ensure!(!attempt.request_id.is_nil(), "empty admission request");
        let hash = fingerprint(attempt, batch, service)?;
        let channel = batch[0].channel;
        let ids: Vec<i64> = batch.iter().map(|r| r.message as i64).collect();
        ensure!(
            ids.len() == 1 || ids[0] != ids[1],
            "duplicate message in admission batch"
        );
        let mut tx = pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        sqlx::query("SET LOCAL synchronous_commit=on")
            .execute(&mut *tx)
            .await?;
        let admitted: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock_shared($1)")
            .bind(super::WRITER_DRAIN)
            .fetch_one(&mut *tx)
            .await?;
        ensure!(admitted, "writer takeover in progress");
        self.check_generation(&mut tx).await?;
        let database = super::database(&mut tx).await?;
        let stale: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM pg_catalog.pg_prepared_xacts
             WHERE database=current_database() AND starts_with(gid,'pcadm1:')
             AND (owner<>current_user OR NOT starts_with(gid,$1)))",
        )
        .bind(self.prefix(database))
        .fetch_one(&mut *tx)
        .await?;
        ensure!(!stale, "unresolved earlier admission generation");
        let ticket = Ticket {
            owner: self,
            database,
            nonce: Uuid::new_v4(),
        };
        let inserted = sqlx::query(
            "INSERT INTO public.privchat_raft_admission_requests
            (request_id,gid,fingerprint,channel_id,message_ids) VALUES ($1,$2,$3,$4,$5)
            ON CONFLICT (request_id) DO NOTHING",
        )
        .bind(attempt.request_id)
        .bind(ticket.gid())
        .bind(hash.as_slice())
        .bind(channel)
        .bind(&ids)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        let ticket = if inserted {
            ticket
        } else {
            // READ COMMITTED refreshes the snapshot after a concurrent insert.
            let gid:Option<String>=sqlx::query_scalar("SELECT gid FROM public.privchat_raft_admission_requests
                WHERE request_id=$1 AND fingerprint=$2 AND channel_id=$3 AND message_ids=$4 AND role_name=current_user")
                .bind(attempt.request_id).bind(hash.as_slice()).bind(channel).bind(&ids).fetch_optional(&mut *tx).await?;
            self.parse_ticket(
                database,
                &gid.ok_or_else(|| anyhow::anyhow!("admission request conflict"))?,
            )?
        };
        tx.commit().await?;
        Ok((ticket, inserted))
    }

    pub(super) fn parse_ticket(self, db: i64, gid: &str) -> Result<Ticket> {
        let nonce = Uuid::parse_str(
            gid.strip_prefix(&self.prefix(db))
                .ok_or_else(|| anyhow::anyhow!("wrong admission generation"))?,
        )?;
        let ticket = Ticket {
            owner: self,
            database: db,
            nonce,
        };
        ensure!(
            ticket.gid() == gid && !nonce.is_nil(),
            "noncanonical admission ticket"
        );
        Ok(ticket)
    }

    pub async fn pending(self, pool: &PgPool) -> Result<Vec<Pending>> {
        let mut conn = pool.acquire().await?;
        let db = super::database(&mut conn).await?;
        scan(&mut conn, db, Some(self)).await
    }

    /// The successor owns the primary and marker after the writer drain.
    /// The projector itself may still point at the previous generation.
    pub async fn recovery_inventory(self, pool: &PgPool) -> Result<Vec<Pending>> {
        self.inventory(pool, false).await
    }

    pub(crate) async fn recover_unbound(self, pool: &PgPool) -> Result<Vec<Pending>> {
        let pending = self.inventory(pool, true).await?;
        if pending
            .iter()
            .all(|p| matches!(p.payload, Payload::Bound(_)))
        {
            return Ok(pending);
        }
        // Empty seals are durable. Cancellation, a concurrent retry or a lost
        // response can only leave closed tickets for the next pass.
        {
            let mut conn = pool.acquire().await?;
            for row in pending {
                if matches!(row.payload, Payload::Bound(_)) {
                    continue;
                }
                super::check_writer(&mut conn, self.marker).await?;
                sqlx::query(&format!("ROLLBACK PREPARED '{}'", row.ticket.gid()))
                    .persistent(false)
                    .execute(&mut *conn)
                    .await?;
            }
        }
        self.recovery_inventory(pool).await
    }

    async fn inventory(self, pool: &PgPool, close: bool) -> Result<Vec<Pending>> {
        let mut tx = pool.begin().await?;
        super::check_writer(&mut tx, self.marker).await?;
        // Refuse a partial view even when the caller races the startup drain.
        let drained: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
            .bind(super::WRITER_DRAIN)
            .fetch_one(&mut *tx)
            .await?;
        ensure!(drained, "writer drain incomplete");
        let db = super::database(&mut tx).await?;
        // An empty installation need not have admission tables yet.
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_catalog.pg_prepared_xacts
             WHERE database=current_database() AND starts_with(gid,'pcadm1:')",
        )
        .fetch_one(&mut *tx)
        .await?;
        ensure!(count <= 4096, "oversize recovery inventory");
        let pending = if count == 0 {
            Vec::new()
        } else {
            scan(&mut tx, db, None).await?
        };
        ensure!(
            pending.len() == count as usize,
            "inventory changed during recovery"
        );
        if close {
            ensure!(
                pending.iter().all(|row| row.ticket.owner.term < self.term),
                privchat_internal::ports::FenceLost("non-prior admission")
            );
            let ids: Vec<_> = pending
                .iter()
                .filter(|row| row.payload == Payload::Unbound)
                .map(|row| row.request_id)
                .collect();
            if !ids.is_empty() {
                // Binding also takes the shared drain lock. Any unexpected
                // unique conflict aborts the whole close, never overwrites.
                sqlx::query("SET LOCAL synchronous_commit=on")
                    .execute(&mut *tx)
                    .await?;
                let inserted = sqlx::query(
                    "INSERT INTO public.privchat_raft_admission_payloads(request_id,digests)
                     SELECT id, ''::bytea FROM unnest($1::uuid[]) AS u(id)",
                )
                .bind(&ids)
                .execute(&mut *tx)
                .await?;
                ensure!(
                    inserted.rows_affected() == ids.len() as u64,
                    "incomplete admission close"
                );
            }
        }
        super::check_writer(&mut tx, self.marker).await?;
        tx.commit().await?;
        Ok(pending)
    }
}

fn generation(gid: &str) -> Result<Owner> {
    let mut parts = gid.split(':').skip(2);
    let mut next = || {
        parts
            .next()
            .ok_or_else(|| anyhow::anyhow!("incomplete admission ticket"))
    };
    let marker = next()?.parse()?;
    let boot = Uuid::parse_str(next()?)?;
    let term = next()?.parse()?;
    ensure!(!boot.is_nil() && term > 0, "invalid admission generation");
    Ok(Owner { marker, boot, term })
}

pub(super) async fn scan(
    conn: &mut sqlx::PgConnection,
    db: i64,
    scope: Option<Owner>,
) -> Result<Vec<Pending>> {
    let prefix = scope.map_or_else(|| "pcadm1:".to_owned(), |owner| owner.prefix(db));
    // Never silently skip an orphan or a different database role during recovery.
    let rows = sqlx::query_as::<
        _,
        (
            String,
            Option<Uuid>,
            Option<i64>,
            Option<Vec<i64>>,
            Option<Vec<u8>>,
        ),
    >(
        "SELECT p.gid,r.request_id,r.channel_id,r.message_ids,b.digests
         FROM pg_catalog.pg_prepared_xacts p LEFT JOIN public.privchat_raft_admission_requests r
         ON r.gid=p.gid AND r.role_name=p.owner AND p.owner=current_user
         LEFT JOIN public.privchat_raft_admission_payloads b ON b.request_id=r.request_id
         WHERE p.database=current_database() AND starts_with(p.gid,$1)",
    )
    .bind(prefix)
    .fetch_all(conn)
    .await?;
    rows.into_iter()
        .map(|(gid, id, ch, ids, bytes)| {
            let (Some(request_id), Some(channel), Some(messages)) = (id, ch, ids) else {
                anyhow::bail!("unregistered prepared admission or wrong role")
            };
            let owner = generation(&gid)?;
            Ok(Pending {
                ticket: owner.parse_ticket(db, &gid)?,
                request_id,
                channel,
                payload: Payload::decode(bytes, owner, request_id, channel, &messages)?,
                messages,
            })
        })
        .collect()
}
