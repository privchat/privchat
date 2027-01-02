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
    #[error("PostgreSQL writer admission timed out during {0}")]
    Timeout(&'static str),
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
    pub(crate) async fn validate_application(
        &self,
        identity: &std::sync::OnceLock<uuid::Uuid>,
        regional: bool,
    ) -> anyhow::Result<()> {
        let mut session = self.connection.lock().await;
        let conn = session.as_mut().ok_or_else(|| anyhow::anyhow!("closed writer"))?;
        anyhow::ensure!(owns_lock(conn, SINGLE_INSTANCE_ADVISORY_LOCK_KEY).await?, "writer lock lost");
        crate::database::verify_primary_connection(conn, identity, false).await?;
        if !regional {
            anyhow::ensure!(
                !sqlx::query_scalar::<_, bool>(crate::startup::HAS_RAFT_METADATA)
                    .fetch_one(conn).await?,
                "Raft database requires regional Msg"
            );
        }
        Ok(())
    }

    /// Associate the coordinator with this exact session, without sending the
    /// database credentials or a connection handle to another process.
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

    /// Keep the elected Raft task alive while PostgreSQL fails over. No
    /// application tasks may start until this returns the owning session.
    pub async fn wait_for_writer(database_url: &str) -> Self {
        loop {
            let reason = match Self::acquire(database_url).await {
                Ok(guard) => return guard,
                Err(SingleInstanceGuardError::AlreadyHeld) => "held",
                Err(SingleInstanceGuardError::Timeout(stage)) => stage,
                Err(SingleInstanceGuardError::Database(sqlx::Error::Database(ref e)))
                    if e.code().as_deref() == Some("55P03") =>
                {
                    "writer drain"
                }
                Err(SingleInstanceGuardError::Database(_)) => "database",
            };
            eprintln!("waiting for previous PostgreSQL writer: {reason}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn acquire_with_key(
        database_url: &str,
        lock_key: i64,
    ) -> std::result::Result<Self, SingleInstanceGuardError> {
        // No monitor exists until admission succeeds. Use one deadline across
        // all steps and drop this dedicated session on any failed attempt.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut connection = tokio::time::timeout_at(deadline, PgConnection::connect(database_url))
            .await
            .map_err(|_| SingleInstanceGuardError::Timeout("connect"))??;
        let acquired = tokio::time::timeout_at(
            deadline,
            sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
                .bind(lock_key)
                .fetch_one(&mut connection),
        )
        .await
        .map_err(|_| SingleInstanceGuardError::Timeout("advisory lock"))??;
        if !acquired {
            return Err(SingleInstanceGuardError::AlreadyHeld);
        }

        if lock_key == SINGLE_INSTANCE_ADVISORY_LOCK_KEY {
            tokio::time::timeout_at(deadline, async {
                // Also bound the server-side wait. A disconnected backend
                // blocked on a lock can otherwise retain its session lock.
                let mut tx = connection.begin().await?;
                sqlx::query("SET LOCAL lock_timeout = '3s'")
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("SELECT pg_advisory_xact_lock($1)")
                    .bind(WRITER_DRAIN)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await
            })
            .await
            .map_err(|_| SingleInstanceGuardError::Timeout("writer drain"))??;
        }
        let connection = Arc::new(Mutex::new(Some(connection)));
        let monitor_connection = Arc::clone(&connection);
        let monitor = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                // One deadline covers both waiting for the session and checking
                // the lock. Distinguish local contention from a lost backend.
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                let reason = match tokio::time::timeout_at(deadline, monitor_connection.lock())
                    .await
                {
                    Err(_) => "session_timeout",
                    Ok(mut guard) => match guard.as_mut() {
                        None => "session_missing",
                        Some(conn) => {
                            match tokio::time::timeout_at(deadline, owns_lock(conn, lock_key)).await
                            {
                                Ok(Ok(true)) => continue,
                                Ok(Ok(false)) => "ownership_lost",
                                Ok(Err(sqlx::Error::Io(_))) => "connection_error",
                                Ok(Err(_)) => "query_error",
                                Err(_) => "query_timeout",
                            }
                        }
                    },
                };
                // The soak only retains allowlisted counters. Write the
                // category before exit even when tracing is buffered.
                use std::io::Write;
                let _ = writeln!(std::io::stderr().lock(), "writer_lock_failure {reason}");
                error!(
                    reason,
                    "cannot confirm single-instance advisory lock; terminating"
                );
                // Continuing after losing the session-level lock would
                // permit a second instance to run the dispatch worker.
                std::process::exit(1);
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
    #[ignore = "requires an isolated PostgreSQL database with migration 018 only"]
    async fn writer_only_admission_and_release() -> anyhow::Result<()> {
        use crate::database::ApplicationProbe;
        let url = std::env::var("PRIVCHAT_TEST_DATABASE_URL")?;
        let guard = Arc::new(SingleInstanceGuard::acquire(&url).await?);
        let probe = ApplicationProbe::writer_only(&guard, false).await?;
        assert!(probe.ready().await);
        assert!(SingleInstanceGuard::acquire(&url).await.is_err());
        // Exercise both branches on the same session. No fixture changes survive.
        {
            let mut session = guard.connection.lock().await;
            let conn = session.as_mut().unwrap();
            sqlx::query("BEGIN").execute(&mut *conn).await?;
            sqlx::query("CREATE TABLE public.privchat_raft_cursor (id bigint)")
                .execute(conn).await?;
        }
        assert!(!probe.ready().await);
        assert!(ApplicationProbe::writer_only(&guard, false).await.is_err());
        let regional = ApplicationProbe::writer_only(&guard, true).await?;
        assert!(regional.ready().await);
        {
            let mut session = guard.connection.lock().await;
            let conn = session.as_mut().unwrap();
            sqlx::query("UPDATE public.privchat_database_identity SET database_id = gen_random_uuid()")
                .execute(&mut *conn).await?;
        }
        assert!(!regional.ready().await);
        sqlx::query("ROLLBACK").execute(guard.connection.lock().await.as_mut().unwrap()).await?;
        assert!(probe.ready().await);
        drop(guard);
        assert!(!probe.ready().await);
        let guard = Arc::new(SingleInstanceGuard::acquire(&url).await?);
        assert!(ApplicationProbe::writer_only(&guard, true).await?.ready().await);
        Ok(())
    }

    #[tokio::test]
    async fn silent_postgres_does_not_hang_admission() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "postgres://test@{}/test?sslmode=disable",
            listener.local_addr().unwrap()
        );
        let (attempt, socket) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(8), SingleInstanceGuard::acquire(&url)),
            tokio::time::timeout(Duration::from_secs(8), listener.accept()),
        );
        let _socket = socket.unwrap().unwrap();
        assert!(matches!(
            attempt.unwrap(),
            Err(SingleInstanceGuardError::Timeout("connect"))
        ));
    }

    #[tokio::test]
    #[ignore = "requires an isolated PRIVCHAT_TEST_DATABASE_URL with no active writer"]
    async fn blocked_writer_drain_releases_session_before_retry() -> anyhow::Result<()> {
        let url = std::env::var("PRIVCHAT_TEST_DATABASE_URL")?;
        let mut db = PgConnection::connect(&url).await?;
        let mut blocker = db.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
            .bind(WRITER_DRAIN)
            .execute(&mut *blocker)
            .await?;
        let attempt =
            tokio::time::timeout(Duration::from_secs(7), SingleInstanceGuard::acquire(&url))
                .await?;
        assert!(
            matches!(attempt, Err(SingleInstanceGuardError::Database(sqlx::Error::Database(ref e)))
                if e.code().as_deref() == Some("55P03"))
        );
        // The failed attempt must release its session even while the old
        // transaction is still open.
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let free: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
                    .bind(SINGLE_INSTANCE_ADVISORY_LOCK_KEY)
                    .fetch_one(&mut *blocker)
                    .await?;
                if free {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await??;
        blocker.rollback().await?;
        let owner = SingleInstanceGuard::acquire(&url).await?;
        assert!(matches!(
            SingleInstanceGuard::acquire(&url).await,
            Err(SingleInstanceGuardError::AlreadyHeld)
        ));
        let waiting = SingleInstanceGuard::wait_for_writer(&url);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut waiting)
                .await
                .is_err()
        );
        drop(owner);
        let replacement = tokio::time::timeout(Duration::from_secs(3), waiting).await?;
        assert!(matches!(
            SingleInstanceGuard::acquire(&url).await,
            Err(SingleInstanceGuardError::AlreadyHeld)
        ));
        drop(replacement);
        Ok(())
    }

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
