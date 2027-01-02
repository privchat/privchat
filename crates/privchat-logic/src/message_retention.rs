//! Only expiring standalone client retry keys are eligible. Business keys and
//! the regional client registry have independent lifetimes.
#[cfg(feature = "directory-link")]
use sqlx::PgPool;
use sqlx::{Postgres, Transaction};

pub const MESSAGE_DEDUP_RETENTION_SQL: &str = "WITH expired AS (
        SELECT dedup_key FROM privchat_message_dedup
        WHERE created_at < $1 AND dedup_key LIKE 'client:%'
        ORDER BY created_at, dedup_key LIMIT $2 FOR UPDATE SKIP LOCKED
     )
     DELETE FROM privchat_message_dedup AS d USING expired
     WHERE d.dedup_key=expired.dedup_key";

pub async fn batch(tx: &mut Transaction<'_, Postgres>) -> sqlx::Result<u32> {
    let cutoff: i64 = sqlx::query_scalar(
        "SELECT floor(extract(epoch FROM statement_timestamp())*1000)::bigint - 604800000",
    )
    .fetch_one(&mut **tx)
    .await?;
    let deleted = sqlx::query(MESSAGE_DEDUP_RETENTION_SQL)
        .bind(cutoff)
        .bind(10_000_i64)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    Ok(deleted as u32)
}

#[cfg(feature = "directory-link")]
pub enum Worker {
    Embedded(PgPool),
    Linked(privchat_internal::directory_agent::View),
}

#[cfg(feature = "directory-link")]
impl Worker {
    pub async fn expire_batch(&self) -> anyhow::Result<u32> {
        match self {
            Self::Linked(view) => {
                let remote = privchat_internal::directory_link::moderation::Remote {
                    view,
                    trace: uuid::Uuid::new_v4(),
                };
                remote
                    .expire_client_keys(view.remote_moderation_plans())
                    .await
            }
            Self::Embedded(pool) => {
                let mut tx = pool.begin().await?;
                let count = batch(&mut tx).await?;
                tx.commit().await?;
                Ok(count)
            }
        }
    }

    pub async fn run(self) {
        use std::time::Duration;
        if let Self::Linked(view) = &self {
            while !view.serving_confirmed() {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        let mut interval = tokio::time::interval(Duration::from_secs(3600));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let mut total = 0;
            for _ in 0..20 {
                let result = self.expire_batch().await;
                match result {
                    Ok(n) => {
                        total += n;
                        if n < 10_000 {
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error=%e, "client retry retention stopped");
                        break;
                    }
                }
            }
            if total > 0 {
                tracing::info!(total, "expired client retry keys removed");
            }
        }
    }
}
