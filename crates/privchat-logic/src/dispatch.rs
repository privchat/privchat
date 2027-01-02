//! PostgreSQL owns recipient leases and terminal state. Payloads are returned
//! once per event within each bounded claim, after locking individual recipients.
pub mod backlog;
use sqlx::{FromRow, PgPool, Row};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Database(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Duplicate(String),
}
type Result<T> = std::result::Result<T, Error>;

pub const MAX_ATTEMPTS: i32 = 8;
const LEASE_DURATION_MS: i64 = 30_000;
pub const DISPATCHED_RETENTION_MS: i64 = 24 * 60 * 60 * 1_000;
pub const DEAD_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1_000;

#[cfg(feature = "directory-link")]
pub mod claim;
#[cfg(feature = "directory-link")]
pub mod recovery;

#[derive(Debug, Clone, FromRow)]
#[cfg_attr(
    feature = "directory-link",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct Payload {
    pub event_id: i64,
    pub pts: i64,
    pub server_msg_id: i64,
    pub local_message_id: Option<i64>,
    pub channel_id: i64,
    /// Wire channel type from commit_log (Direct=1, Group=2, Room=3).
    pub channel_type: i16,
    pub message_type: String,
    #[cfg_attr(feature = "directory-link", serde(with = "claim::json"))]
    pub content: serde_json::Value,
    pub server_timestamp: i64,
    pub sender_id: i64,
    pub event_schema_version: Option<i16>,
    pub canonical_event: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy)]
pub struct Lease {
    pub event_id: i64,
    pub user_id: i64,
    pub attempts: i32,
    pub lease_token: i64,
    pub server_msg_id: i64,
    pub channel_id: i64,
    /// Wire channel type from commit_log (Direct=1, Group=2, Room=3).
    pub channel_type: i16,
    pub sender_id: i64,
}

#[derive(FromRow)]
pub struct ClaimedEvent {
    #[sqlx(flatten)]
    payload: Payload,
    users: Vec<i64>,
    attempts: Vec<i32>,
    lease_token: i64,
}

impl ClaimedEvent {
    pub fn into_parts(self) -> (Payload, impl ExactSizeIterator<Item = Lease>) {
        let Self {
            payload,
            users,
            attempts,
            lease_token,
        } = self;
        let leases = users
            .into_iter()
            .zip(attempts)
            .map(move |(user_id, attempts)| Lease {
                user_id,
                attempts,
                lease_token,
                event_id: payload.event_id,
                server_msg_id: payload.server_msg_id,
                channel_id: payload.channel_id,
                channel_type: payload.channel_type,
                sender_id: payload.sender_id,
            });
        (payload, leases)
    }
}

#[cfg(feature = "directory-link")]
pub mod wire;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Completion<'a> {
    pub event_id: i64,
    pub user_id: i64,
    pub lease_token: i64,
    pub attempts: i32,
    pub state: i16,
    pub retry_at: i64,
    #[serde(borrow)]
    pub error: Option<&'a str>,
}

#[derive(sqlx::FromRow)]
pub struct RecoveryAudit {
    pub event_id: i64,
    pub user_id: i64,
    pub channel_id: i64,
    pub wire_channel_type: i16,
    pub notified_sessions: Option<i32>,
}

pub struct Store<'a>(pub(crate) &'a PgPool);
impl Store<'_> {
    pub async fn claim_recovery_hint(
        &self,
        request_id: uuid::Uuid,
        event_id: i64,
        user_id: i64,
        key_fingerprint: &str,
    ) -> Result<(RecoveryAudit, bool)> {
        let mut conn = self
            .0
            .acquire()
            .await
            .map_err(|e| Error::Database(e.to_string()))?;
        Self::claim_hint_in(&mut conn, request_id, event_id, user_id, key_fingerprint).await
    }

    async fn claim_hint_in(
        conn: &mut sqlx::PgConnection,
        request_id: uuid::Uuid,
        event_id: i64,
        user_id: i64,
        key_fingerprint: &str,
    ) -> Result<(RecoveryAudit, bool)> {
        let inserted = sqlx::query_as::<_, RecoveryAudit>(
            r#"
            INSERT INTO privchat_timeline_recovery_audit
              (request_id, event_id, user_id, channel_id, wire_channel_type, service_key_fingerprint, created_at)
            SELECT $1, r.event_id, r.user_id, c.channel_id, c.channel_type + 1, $4, $5
            FROM privchat_message_dispatch_recipient r
            JOIN privchat_message_dispatch_outbox o ON o.event_id = r.event_id
            JOIN privchat_channels c ON c.channel_id = o.channel_id
            WHERE r.event_id = $2 AND r.user_id = $3 AND r.state = 3
              AND ( (c.channel_type = 0 AND r.user_id IN (c.direct_user1_id, c.direct_user2_id))
                 OR (c.channel_type = 1 AND EXISTS (
                     SELECT 1 FROM privchat_group_members gm
                     WHERE gm.group_id = c.group_id AND gm.user_id = r.user_id AND gm.left_at IS NULL
                 )))
            ON CONFLICT (request_id) DO NOTHING
            RETURNING event_id, user_id, channel_id, wire_channel_type, notified_sessions
            "#,
        )
        .bind(request_id)
        .bind(event_id)
        .bind(user_id)
        .bind(key_fingerprint)
        .bind(chrono::Utc::now().timestamp_millis())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| Error::Database(format!("record timeline recovery: {e}")))?;
        if let Some(audit) = inserted {
            return Ok((audit, true));
        }
        let previous = sqlx::query_as::<_, RecoveryAudit>(
            "SELECT event_id, user_id, channel_id, wire_channel_type, notified_sessions
             FROM privchat_timeline_recovery_audit WHERE request_id = $1",
        )
        .bind(request_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| Error::Database(format!("read timeline recovery audit: {e}")))?
        .ok_or_else(|| Error::NotFound("Eligible dead recipient not found".into()))?;
        if previous.event_id != event_id || previous.user_id != user_id {
            return Err(Error::Duplicate("Recovery request ID already used".into()));
        }
        Ok((previous, false))
    }

    pub async fn record_recovery_result(
        &self,
        request_id: uuid::Uuid,
        event_id: i64,
        user_id: i64,
        notified_sessions: i32,
    ) -> Result<()> {
        let mut conn = self
            .0
            .acquire()
            .await
            .map_err(|e| Error::Database(e.to_string()))?;
        Self::finish_hint_in(&mut conn, request_id, event_id, user_id, notified_sessions).await
    }

    async fn finish_hint_in(
        conn: &mut sqlx::PgConnection,
        request_id: uuid::Uuid,
        event_id: i64,
        user_id: i64,
        notified_sessions: i32,
    ) -> Result<()> {
        let updated = sqlx::query(
            "UPDATE privchat_timeline_recovery_audit SET notified_sessions = $2
             WHERE request_id = $1 AND event_id=$3 AND user_id=$4 AND notified_sessions IS NULL",
        )
        .bind(request_id)
        .bind(notified_sessions)
        .bind(event_id)
        .bind(user_id)
        .execute(&mut *conn)
        .await
        .map_err(|e| Error::Database(format!("complete timeline recovery audit: {e}")))?;
        if updated.rows_affected() == 1 {
            return Ok(());
        }
        let prior=sqlx::query_as::<_, (i64,i64,Option<i32>)>(
            "SELECT event_id,user_id,notified_sessions FROM privchat_timeline_recovery_audit WHERE request_id=$1"
        ).bind(request_id).fetch_optional(conn).await.map_err(|e|Error::Database(e.to_string()))?
        .ok_or_else(||Error::NotFound("Recovery request not found".into()))?;
        if prior != (event_id, user_id, Some(notified_sessions)) {
            return Err(Error::Duplicate("Recovery request ID already used".into()));
        }
        Ok(())
    }

    pub async fn claim(
        &self,
        owner: &str,
        limit: i64,
        event_id: Option<i64>,
        lease_token: i64,
    ) -> Result<Vec<ClaimedEvent>> {
        let mut conn = self
            .0
            .acquire()
            .await
            .map_err(|e| Error::Database(e.to_string()))?;
        Self::claim_in(&mut conn, owner, limit, event_id, lease_token, None).await
    }

    async fn claim_in(
        tx: &mut sqlx::PgConnection,
        owner: &str,
        limit: i64,
        event_id: Option<i64>,
        lease_token: i64,
        budget: Option<i64>,
    ) -> Result<Vec<ClaimedEvent>> {
        let rows = sqlx::query_as::<_, ClaimedEvent>(
            r#"
            WITH candidates AS (
                SELECT r.event_id, r.user_id
                FROM privchat_message_dispatch_recipient r
                JOIN privchat_message_dispatch_outbox o ON o.event_id = r.event_id
                WHERE r.state = 0
                  AND r.attempts < $1
                  AND o.status = 0
                  AND r.next_attempt_at <= (extract(epoch FROM statement_timestamp()) * 1000)::bigint
                  AND (r.lease_until IS NULL OR r.lease_until < (extract(epoch FROM statement_timestamp()) * 1000)::bigint)
                  AND ($5::BIGINT IS NULL OR r.event_id = $5)
                ORDER BY r.event_id, r.user_id
                FOR UPDATE OF r SKIP LOCKED
                LIMIT $2
            ), sizes AS MATERIALIZED (
                -- Charge each event once, not once per team member. Embedded
                -- claims skip the payload sizing join via the NULL budget.
                SELECT c.id, 128::bigint + octet_length(c.message_type)
                       + octet_length(c.content::text)
                       + coalesce(octet_length(c.canonical_event),0) AS cost
                FROM (SELECT DISTINCT event_id FROM candidates) d
                JOIN privchat_commit_log c ON c.id=d.event_id
                WHERE $7::bigint IS NOT NULL
            ), fitting AS (
                SELECT id, sum(cost) OVER (ORDER BY id) AS bytes
                FROM sizes WHERE cost <= $7
            ), oversized AS (
                -- Do not consume a delivery attempt for an event that cannot
                -- fit even on its own. Defer it so later events can progress.
                UPDATE privchat_message_dispatch_recipient r
                SET next_attempt_at=(extract(epoch FROM statement_timestamp())*1000)::bigint+60000,
                    last_error='dispatch event exceeds transport budget'
                FROM candidates c JOIN sizes s ON s.id=c.event_id
                WHERE r.event_id=c.event_id AND r.user_id=c.user_id AND s.cost > $7
            ), claimed AS (
                UPDATE privchat_message_dispatch_recipient r
                SET lease_owner = $3,
                    lease_until = (extract(epoch FROM statement_timestamp()) * 1000)::bigint + $4::bigint,
                    lease_token = $6,
                    attempts = r.attempts + 1
                FROM candidates c
                WHERE r.event_id = c.event_id AND r.user_id = c.user_id
                  AND ($7 IS NULL OR c.event_id IN (SELECT id FROM fitting WHERE bytes <= $7))
                RETURNING r.event_id, r.user_id, r.attempts, r.lease_token
            ), batches AS (
                SELECT event_id, lease_token,
                       array_agg(user_id ORDER BY user_id) AS users,
                       array_agg(attempts ORDER BY user_id) AS attempts
                FROM claimed GROUP BY event_id, lease_token
            )
            SELECT b.event_id, b.users, b.attempts, b.lease_token,
                   c.pts, c.server_msg_id, c.local_message_id, c.channel_id, c.channel_type,
                   c.message_type, c.content, c.server_timestamp, c.sender_id,
                   c.event_schema_version, c.canonical_event
            FROM batches b JOIN privchat_commit_log c ON c.id=b.event_id
            ORDER BY b.event_id
            "#,
        )
        .bind(MAX_ATTEMPTS)
        .bind(limit.clamp(1, 1_000))
        .bind(owner)
        .bind(LEASE_DURATION_MS)
        .bind(event_id)
        .bind(lease_token)
        .bind(budget)
        .fetch_all(tx)
        .await
        .map_err(|e| Error::Database(format!("claim dispatch recipients failed: {e}")))?;
        Ok(rows)
    }

    pub async fn complete(&self, completions: &[Completion<'_>]) -> Result<Vec<bool>> {
        if completions.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.begin_completion().await?;
        let result = Self::complete_in(&mut tx, completions).await?;
        tx.commit()
            .await
            .map_err(|e| Error::Database(format!("commit dispatch completion failed: {e}")))?;
        Ok(result)
    }

    async fn complete_in(
        tx: &mut sqlx::PgConnection,
        completions: &[Completion<'_>],
    ) -> Result<Vec<bool>> {
        let mut event_ids = Vec::with_capacity(completions.len());
        let mut user_ids = Vec::with_capacity(completions.len());
        let mut lease_tokens = Vec::with_capacity(completions.len());
        let mut attempts = Vec::with_capacity(completions.len());
        let mut seen = std::collections::HashSet::with_capacity(completions.len());
        let mut states = Vec::with_capacity(completions.len());
        let mut errors = Vec::with_capacity(completions.len());
        let mut retry_times = Vec::with_capacity(completions.len());

        for entry in completions {
            // A many-to-one UPDATE ... FROM would choose an arbitrary result
            // and report success twice through the ordinal join.
            if !seen.insert((entry.event_id, entry.user_id)) {
                return Err(Error::Duplicate("duplicate dispatch completion".into()));
            }
            attempts.push(entry.attempts);
            event_ids.push(entry.event_id);
            user_ids.push(entry.user_id);
            lease_tokens.push(entry.lease_token);
            states.push(entry.state);
            errors.push(entry.error);
            retry_times.push(entry.retry_at);
        }
        let rows = sqlx::query(
            r#"
            WITH input AS (
                SELECT *
                FROM UNNEST(
                    $1::BIGINT[], $2::BIGINT[], $3::BIGINT[], $4::SMALLINT[],
                    $5::TEXT[], $6::BIGINT[], $7::INTEGER[]
                ) WITH ORDINALITY AS i(
                    event_id, user_id, lease_token, state, last_error,
                    next_attempt_at, attempts, ordinal
                )
            ), locked AS MATERIALIZED (
                -- Lock before checking wall time. A stalled UPDATE may
                -- otherwise have evaluated its predicate before waiting.
                SELECT i.*, r.lease_until
                FROM input i JOIN privchat_message_dispatch_recipient r
                  ON r.event_id = i.event_id AND r.user_id = i.user_id
                WHERE r.state = 0 AND r.lease_token = i.lease_token
                  AND r.attempts = i.attempts AND r.lease_owner IS NOT NULL
                ORDER BY r.event_id, r.user_id
                FOR UPDATE OF r
            ), updated AS (
                UPDATE privchat_message_dispatch_recipient r
                SET state = i.state,
                    last_error = i.last_error,
                    next_attempt_at = i.next_attempt_at,
                    lease_owner = NULL,
                    lease_until = NULL
                FROM locked i
                WHERE r.event_id = i.event_id AND r.user_id = i.user_id
                  AND i.lease_until >= (extract(epoch FROM clock_timestamp()) * 1000)::bigint
                RETURNING r.event_id, r.user_id, r.state
            ), parents AS MATERIALIZED (
                SELECT o.event_id
                FROM privchat_message_dispatch_outbox o
                WHERE o.event_id IN (SELECT event_id FROM updated WHERE state <> 0)
                ORDER BY o.event_id FOR NO KEY UPDATE OF o
            )
            SELECT i.ordinal, (u.event_id IS NOT NULL) AS updated, p.event_id AS parent
            FROM input i
            LEFT JOIN updated u
              ON u.event_id = i.event_id AND u.user_id = i.user_id
            LEFT JOIN parents p ON p.event_id = u.event_id
            ORDER BY i.ordinal
            "#,
        )
        .bind(&event_ids)
        .bind(&user_ids)
        .bind(&lease_tokens)
        .bind(&states)
        .bind(&errors)
        .bind(&retry_times)
        .bind(&attempts)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| Error::Database(format!("complete dispatch recipients failed: {e}")))?;

        let parents = rows
            .iter()
            .filter_map(|row| row.get::<Option<i64>, _>("parent"))
            .collect();
        Self::finish_completion(tx, parents).await?;
        Ok(rows.iter().map(|row| row.get("updated")).collect())
    }

    /// A dead worker cannot finish its final attempt, and another worker
    /// must not claim attempt nine. Expire only after the lease is gone.
    pub async fn expire_exhausted_leases(&self, limit: i64) -> Result<u64> {
        let mut tx = self.begin_completion().await?;
        let count = Self::expire_in(&mut tx, limit).await?;
        tx.commit()
            .await
            .map_err(|e| Error::Database(format!("commit dispatch expiry failed: {e}")))?;
        Ok(count)
    }

    async fn expire_in(tx: &mut sqlx::PgConnection, limit: i64) -> Result<u64> {
        let events = sqlx::query_scalar::<_, i64>(
            r#"
            WITH expired AS (
                SELECT event_id, user_id
                FROM privchat_message_dispatch_recipient
                WHERE state = 0 AND attempts >= $1
                  AND (lease_until IS NULL OR lease_until < (extract(epoch FROM statement_timestamp()) * 1000)::bigint)
                ORDER BY event_id, user_id
                FOR UPDATE SKIP LOCKED
                LIMIT $2
            ), updated AS (
                UPDATE privchat_message_dispatch_recipient r
                SET state = 3, lease_owner = NULL, lease_until = NULL,
                    last_error = 'final delivery lease expired',
                    next_attempt_at = 0
                FROM expired e
                WHERE r.event_id = e.event_id AND r.user_id = e.user_id
                RETURNING r.event_id
            ), parents AS MATERIALIZED (
                SELECT o.event_id
                FROM privchat_message_dispatch_outbox o
                WHERE o.event_id IN (SELECT event_id FROM updated)
                ORDER BY o.event_id FOR NO KEY UPDATE OF o
            )
            SELECT p.event_id FROM updated JOIN parents p USING (event_id)
            "#,
        )
        .bind(MAX_ATTEMPTS)
        .bind(limit.clamp(1, 1_000))
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| Error::Database(format!("expire final dispatch leases failed: {e}")))?;
        let count = events.len() as u64;
        Self::finish_completion(tx, events).await?;
        Ok(count)
    }

    pub async fn reconcile_terminal_parents(&self, limit: i64) -> Result<u64> {
        Self::reconcile_in(
            &mut *self
                .0
                .acquire()
                .await
                .map_err(|e| Error::Database(e.to_string()))?,
            limit,
        )
        .await
    }

    async fn reconcile_in(tx: &mut sqlx::PgConnection, limit: i64) -> Result<u64> {
        let result = sqlx::query(
            r#"
            WITH candidates AS (
                SELECT o.event_id
                FROM privchat_message_dispatch_outbox o
                WHERE o.status = 0
                  AND NOT EXISTS (
                      SELECT 1 FROM privchat_message_dispatch_recipient r
                      WHERE r.event_id = o.event_id AND r.state = 0
                  )
                ORDER BY o.event_id
                FOR UPDATE SKIP LOCKED
                LIMIT $1
            )
            UPDATE privchat_message_dispatch_outbox o
            SET status = CASE WHEN EXISTS (
                    SELECT 1 FROM privchat_message_dispatch_recipient r
                    WHERE r.event_id = o.event_id AND r.state = 3
                ) THEN 2 ELSE 1 END,
                dispatched_at = CASE WHEN NOT EXISTS (
                    SELECT 1 FROM privchat_message_dispatch_recipient r
                    WHERE r.event_id = o.event_id AND r.state = 3
                ) THEN COALESCE(o.dispatched_at, (extract(epoch FROM statement_timestamp()) * 1000)::bigint) ELSE o.dispatched_at END
            FROM candidates c
            WHERE o.event_id = c.event_id
            "#,
        )
        .bind(limit.clamp(1, 1_000))
        .execute(tx)
        .await
        .map_err(|e| Error::Database(format!("reconcile dispatch parents failed: {e}")))?;
        Ok(result.rows_affected())
    }

    async fn begin_completion(&self) -> Result<sqlx::Transaction<'_, sqlx::Postgres>> {
        self.0
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await
            .map_err(|e| Error::Database(format!("begin dispatch completion failed: {e}")))
    }

    // The first statement locks affected parents in event order, once per
    // batch. This second statement needs a fresh snapshot after the lock wait
    // to see sibling completions committed by the previous parent holder.
    async fn finish_completion(tx: &mut sqlx::PgConnection, mut event_ids: Vec<i64>) -> Result<()> {
        if !event_ids.is_empty() {
            event_ids.sort_unstable();
            event_ids.dedup();
            let now = chrono::Utc::now().timestamp_millis();
            sqlx::query(
                r#"
                UPDATE privchat_message_dispatch_outbox o
                SET status = CASE WHEN EXISTS (
                        SELECT 1 FROM privchat_message_dispatch_recipient r
                        WHERE r.event_id = o.event_id AND r.state = 3
                    ) THEN 2 ELSE 1 END,
                    dispatched_at = CASE WHEN NOT EXISTS (
                        SELECT 1 FROM privchat_message_dispatch_recipient r
                        WHERE r.event_id = o.event_id AND r.state = 3
                    ) THEN COALESCE(o.dispatched_at, $2) ELSE o.dispatched_at END
                WHERE o.event_id = ANY($1::BIGINT[])
                  AND o.status = 0
                  AND NOT EXISTS (
                      SELECT 1 FROM privchat_message_dispatch_recipient r
                      WHERE r.event_id = o.event_id AND r.state = 0
                  )
                "#,
            )
            .bind(&event_ids)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| Error::Database(format!("reconcile dispatch events failed: {e}")))?;
        }
        Ok(())
    }

    pub async fn cleanup_retained(&self, now_ms: i64, limit: i64) -> Result<u64> {
        Self::cleanup_in(
            &mut *self
                .0
                .acquire()
                .await
                .map_err(|e| Error::Database(e.to_string()))?,
            now_ms,
            limit,
        )
        .await
    }

    async fn cleanup_in(tx: &mut sqlx::PgConnection, now_ms: i64, limit: i64) -> Result<u64> {
        let result = sqlx::query(
            r#"
            WITH expired AS (
                SELECT event_id
                FROM privchat_message_dispatch_outbox
                WHERE (status = 1 AND created_at < $1)
                   OR (status = 2 AND created_at < $2)
                ORDER BY created_at, event_id
                FOR UPDATE SKIP LOCKED
                LIMIT $3
            )
            DELETE FROM privchat_message_dispatch_outbox o
            USING expired e
            WHERE o.event_id = e.event_id
            "#,
        )
        .bind(now_ms - DISPATCHED_RETENTION_MS)
        .bind(now_ms - DEAD_RETENTION_MS)
        .bind(limit.clamp(1, 10_000))
        .execute(tx)
        .await
        .map_err(|e| Error::Database(format!("cleanup dispatch outbox failed: {e}")))?;
        Ok(result.rows_affected())
    }
}
