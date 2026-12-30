//! Process-wide single-instance gate for the CODEX-9 local delivery worker.
//!
//! The advisory lock deliberately uses a dedicated PostgreSQL connection. A
//! pooled connection can be returned to the pool and release the lock while
//! the server is still alive, which would invalidate the single-instance
//! guarantee.

use sqlx::{Connection, PgConnection};
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::{error, info};

/// Stable application-wide advisory-lock key. It must not be reused by an
/// unrelated service in the same PostgreSQL database.
pub const SINGLE_INSTANCE_ADVISORY_LOCK_KEY: i64 = 0x5052_4956_4348_4154;

#[derive(Debug, Error)]
pub enum SingleInstanceGuardError {
    #[error("another PrivChat server instance already owns the PostgreSQL advisory lock")]
    AlreadyHeld,
    #[error("single-instance advisory lock database operation failed: {0}")]
    Database(#[from] sqlx::Error),
}

// New writers drain admitted remote transactions before inspecting the database.
pub(crate) const WRITER_DRAIN: i64 = 0x5043_4155_4449_5401;

pub struct SingleInstanceGuard {
    connection: Arc<Mutex<Option<PgConnection>>>,
    monitor: JoinHandle<()>,
}

// Inspect the existing exclusive bigint lock without incrementing its
// session acquisition count. A successful ping alone cannot prove ownership.
async fn owns_lock(connection: &mut PgConnection, key: i64) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_locks
         WHERE locktype='advisory' AND pid=pg_backend_pid() AND granted
         AND mode='ExclusiveLock' AND objsubid=1
         AND classid::bigint=$1 AND objid::bigint=$2)",
    )
    .bind((key as u64 >> 32) as i64)
    .bind(key & 0xffff_ffff)
    .fetch_one(connection)
    .await
}

impl SingleInstanceGuard {
    /// Associate the coordinator with this exact session, without sending the
    /// database credentials or a connection handle to another process.
    #[cfg(feature = "directory-link")]
    pub(crate) async fn mark_writer(&self, key: i64) -> anyhow::Result<()> {
        let mut session = self.connection.lock().await;
        let conn = session
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("writer session closed"))?;
        anyhow::ensure!(
            key != SINGLE_INSTANCE_ADVISORY_LOCK_KEY
                && owns_lock(conn, SINGLE_INSTANCE_ADVISORY_LOCK_KEY).await?,
            "missing coordinator lock"
        );
        if !owns_lock(conn, key).await? {
            let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
                .bind(key)
                .fetch_one(conn)
                .await?;
            anyhow::ensure!(acquired, "projection session already marked");
        }
        Ok(())
    }

    pub async fn acquire(
        database_url: &str,
    ) -> std::result::Result<Self, SingleInstanceGuardError> {
        Self::acquire_with_key(database_url, SINGLE_INSTANCE_ADVISORY_LOCK_KEY).await
    }

    async fn acquire_with_key(
        database_url: &str,
        lock_key: i64,
    ) -> std::result::Result<Self, SingleInstanceGuardError> {
        let mut connection = PgConnection::connect(database_url).await?;
        let acquired = sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
            .bind(lock_key)
            .fetch_one(&mut connection)
            .await?;
        if !acquired {
            return Err(SingleInstanceGuardError::AlreadyHeld);
        }

        if lock_key == SINGLE_INSTANCE_ADVISORY_LOCK_KEY {
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(WRITER_DRAIN)
                .execute(&mut connection)
                .await?;
        }
        let connection = Arc::new(Mutex::new(Some(connection)));
        let monitor_connection = Arc::clone(&connection);
        let monitor = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let result = tokio::time::timeout(Duration::from_secs(5), async {
                    let mut connection = monitor_connection.lock().await;
                    match connection.as_mut() {
                        Some(connection) => owns_lock(connection, lock_key).await,
                        None => Ok(false),
                    }
                })
                .await;
                if !matches!(result, Ok(Ok(true))) {
                    error!(
                        ?result,
                        "cannot confirm single-instance advisory lock; terminating"
                    );
                    // Continuing after losing the session-level lock would
                    // permit a second instance to run the dispatch worker.
                    std::process::exit(1);
                }
            }
        });

        info!("single-instance PostgreSQL advisory lock acquired");
        Ok(Self {
            connection,
            monitor,
        })
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        self.monitor.abort();
        if let Ok(mut connection) = self.connection.try_lock() {
            connection.take();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn advisory_lock_is_exclusive_for_a_database_session() {
        let Ok(database_url) =
            std::env::var("PRIVCHAT_TEST_DATABASE_URL").or_else(|_| std::env::var("DATABASE_URL"))
        else {
            eprintln!("skip single-instance advisory lock test: DATABASE_URL not configured");
            return;
        };
        let key = SINGLE_INSTANCE_ADVISORY_LOCK_KEY ^ std::process::id() as i64;
        let first = SingleInstanceGuard::acquire_with_key(&database_url, key)
            .await
            .expect("first session acquires advisory lock");
        let second = SingleInstanceGuard::acquire_with_key(&database_url, key).await;
        assert!(matches!(second, Err(SingleInstanceGuardError::AlreadyHeld)));
        drop(first);

        let replacement = tokio::time::timeout(
            Duration::from_secs(2),
            SingleInstanceGuard::acquire_with_key(&database_url, key),
        )
        .await
        .expect("replacement acquisition must not hang")
        .expect("replacement acquires the lock after the first process exits");
        // Exercise a live but unlocked connection without triggering the
        // process-wide failure handler in the unit-test process.
        replacement.monitor.abort();
        {
            let mut guard = replacement.connection.lock().await;
            let connection = guard.as_mut().unwrap();
            assert!(owns_lock(connection, key).await.unwrap());
            assert!(!owns_lock(connection, key ^ 1).await.unwrap());
            assert!(
                sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
                    .bind(key)
                    .fetch_one(&mut *connection)
                    .await
                    .unwrap()
            );
            assert!(!owns_lock(connection, key).await.unwrap());
        }
        drop(replacement);
    }
}
