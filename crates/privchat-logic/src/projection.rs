use anyhow::Result;
use sqlx::PgPool;

pub struct PostgresRepair(pub PgPool);

#[async_trait::async_trait]
impl privchat_internal::ports::SequenceRepair for PostgresRepair {
    /// Reconcile live and deleted IDs after the quorum prefix is durable.
    async fn repair_sequences(&self, term: u64) -> Result<()> {
        let mut tx = self.0.begin().await?;
        // Serialize repairs with coordinator handoff. A stale repair must
        // never reset a sequence after the next coordinator admits requests.
        sqlx::query(
            "SELECT slot FROM public.privchat_raft_cursor WHERE slot=1 AND term=$1 FOR UPDATE",
        )
        .bind(i64::try_from(term)?)
        .fetch_one(&mut *tx)
        .await?;
        // SQL identifiers come exclusively from this static list. Never use
        // names from a journal entry or a peer.
        for (sequence, live, retired) in [
            (
                "privchat_commit_log_id_seq",
                "SELECT max(id) FROM privchat_commit_log",
                None,
            ),
            (
                "privchat_channel_read_cursor_sync_version_seq",
                "SELECT max(sync_version) FROM privchat_channel_read_cursor",
                None,
            ),
            (
                "privchat_channels_channel_id_seq",
                "SELECT max(channel_id) FROM privchat_channels",
                Some("channel_id"),
            ),
            (
                "privchat_login_logs_log_id_seq",
                "SELECT max(log_id) FROM privchat_login_logs",
                None,
            ),
            (
                "privchat_user_devices_id_seq",
                "SELECT max(id) FROM privchat_user_devices",
                Some("device_id"),
            ),
            (
                "privchat_users_user_id_seq",
                "SELECT max(user_id) FROM privchat_users",
                None,
            ),
            (
                "privchat_user_entity_sync_version_seq",
                "SELECT max(sync_version) FROM privchat_users",
                None,
            ),
            (
                "privchat_friend_sync_version_seq",
                "SELECT max(sync_version) FROM privchat_friendships",
                None,
            ),
            (
                "privchat_group_sync_version_seq",
                "SELECT max(sync_version) FROM privchat_groups",
                Some("group_version"),
            ),
            (
                "privchat_group_member_sync_version_seq",
                "SELECT max(sync_version) FROM privchat_group_members",
                Some("member_version"),
            ),
            (
                "privchat_channel_entity_sync_version_seq",
                "SELECT greatest((SELECT max(sync_version) FROM privchat_channels),
                          (SELECT max(sync_version) FROM privchat_user_channels))",
                Some("entity_version"),
            ),
        ] {
            let floor = match retired {
                Some(column) => format!("SELECT max({column}) FROM public.privchat_raft_retired"),
                None => "NULL::bigint".to_owned(),
            };
            let statement = format!(
                "SELECT setval('{sequence}',high,true)
             FROM (SELECT greatest(({live}),({floor})) AS high) AS limits, {sequence}
             WHERE high >= last_value"
            );
            sqlx::query(&statement).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

use anyhow::ensure;
use sqlx::{Postgres, Transaction};
use std::time::Duration;
#[derive(Debug)]
pub struct FenceLost(pub &'static str);
impl std::fmt::Display for FenceLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for FenceLost {}

/// Embedded adapter. Lock and advance share the transaction applying the images.
pub struct ProjectionCursor {
    slot: i16,
    term: i64,
    from: u64,
    log_term: i64,
}

impl ProjectionCursor {
    pub async fn lock(
        tx: &mut Transaction<'_, Postgres>,
        identity: String,
        slot: i16,
        term: i64,
        deadline: Duration,
    ) -> Result<Self> {
        // Bound backend lock and statement waits too, even if the client
        // disappears. Preserve any tighter timeout configured by the DBA.
        sqlx::query("SELECT set_config('statement_timeout',
            LEAST(NULLIF((EXTRACT(EPOCH FROM current_setting('statement_timeout')::interval)*1000)::int,0), $1)::text, true)")
            .bind(deadline.as_millis() as i32).execute(&mut **tx).await?;
        let (from, log_term): (i64, i64) = sqlx::query_as(
            "SELECT persisted, persisted_term FROM privchat_raft_cursor
            WHERE slot=$3 AND identity=$1 AND term=$2 FOR UPDATE",
        )
        .bind(identity)
        .bind(term)
        .bind(slot)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(FenceLost(
            "projection identity or term no longer owns cursor",
        ))?;
        let from = u64::try_from(from).map_err(|_| FenceLost("invalid projection cursor"))?;

        Ok(Self {
            slot,
            term,
            from,
            log_term,
        })
    }
    pub fn position(&self) -> (u64, i64) {
        (self.from, self.log_term)
    }
    pub async fn advance(
        self,
        tx: &mut Transaction<'_, Postgres>,
        next: u64,
        last_term: i64,
    ) -> Result<()> {
        ensure!(
            next > self.from,
            FenceLost("non-advancing projection cursor")
        );
        let n = sqlx::query(
            "UPDATE privchat_raft_cursor SET persisted=$1,persisted_term=$5
             WHERE slot=$4 AND term=$2 AND persisted=$3",
        )
        .bind(i64::try_from(next)?)
        .bind(self.term)
        .bind(self.from as i64)
        .bind(self.slot)
        .bind(last_term)
        .execute(&mut **tx)
        .await?;
        ensure!(n.rows_affected() == 1, FenceLost("stale PG writer"));

        Ok(())
    }
}
