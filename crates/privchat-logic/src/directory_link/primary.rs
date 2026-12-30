//! Check the physical endpoint on every connection, including replacements
//! acquired after failover. A pool-level startup probe covers only one socket.
use sqlx::{postgres::PgPoolOptions, PgPool};
use std::time::Duration;

#[derive(Clone, Copy)]
pub(crate) enum Access {
    Read,
    Write,
}

pub(crate) async fn connect(url: &str, access: Access, limit: u32) -> sqlx::Result<PgPool> {
    PgPoolOptions::new()
        .max_connections(limit)
        .acquire_timeout(Duration::from_secs(3))
        .after_connect(move |conn, _| Box::pin(async move {
            if matches!(access, Access::Read) {
                sqlx::query("SET default_transaction_read_only = on")
                    .execute(&mut *conn)
                    .await?;
            }
            let (standby, read_only): (bool, bool) = sqlx::query_as(
                "SELECT pg_catalog.pg_is_in_recovery(), current_setting('transaction_read_only')::boolean",
            )
            .fetch_one(conn)
            .await?;
            if standby || read_only != matches!(access, Access::Read) {
                return Err(sqlx::Error::Protocol(
                    "Logic requires a primary with the configured transaction mode".into(),
                ));
            }
            Ok(())
        }))
        .connect(url)
        .await
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[tokio::test]
    #[ignore = "requires isolated primary and physical standby sockets (scripts/test_logic_primary.py)"]
    async fn replacement_connections_reject_standby_and_recover() -> anyhow::Result<()> {
        let primary = std::env::var("PRIVCHAT_TEST_PRIMARY_SOCKET")?;
        let replica = std::env::var("PRIVCHAT_TEST_REPLICA_SOCKET")?;
        let dir = tempfile::tempdir_in("/tmp")?;
        let route = dir.path().join("pg");
        let url = format!(
            "postgres://fixture@localhost/postgres?host={}",
            route.display()
        );
        for access in [Access::Read, Access::Write] {
            symlink(&primary, &route)?;
            let pool = connect(&url, access, 1).await?;
            let mut first = pool.acquire().await?;
            let mode: String = sqlx::query_scalar("SHOW transaction_read_only")
                .fetch_one(&mut *first)
                .await?;
            assert_eq!(mode == "on", matches!(access, Access::Read));
            std::fs::remove_file(&route)?;
            symlink(&replica, &route)?;
            first.close().await?;
            // Prove the standby is reachable through the redirected socket.
            let probe = PgPool::connect(&url).await?;
            assert!(
                sqlx::query_scalar::<_, bool>("SELECT pg_is_in_recovery()")
                    .fetch_one(&probe)
                    .await?
            );
            probe.close().await;
            assert!(matches!(
                pool.acquire().await,
                Err(sqlx::Error::PoolTimedOut)
            ));
            std::fs::remove_file(&route)?;
            symlink(&primary, &route)?;
            let (standby, read_only): (bool, bool) = sqlx::query_as(
                "SELECT pg_is_in_recovery(),current_setting('transaction_read_only')::boolean",
            )
            .fetch_one(&pool)
            .await?;
            assert!(!standby);
            assert_eq!(read_only, matches!(access, Access::Read));
            pool.close().await;
            std::fs::remove_file(&route)?;
        }
        // A writable server may still route the projection role to a
        // read-only session. Never silently override its transaction mode.
        symlink(&primary, &route)?;
        let restricted = format!("{url}&options=-c%20default_transaction_read_only%3Don");
        let probe = PgPool::connect(&restricted).await?;
        let flags: (bool, bool) = sqlx::query_as(
            "SELECT pg_is_in_recovery(),current_setting('transaction_read_only')::boolean",
        )
        .fetch_one(&probe)
        .await?;
        assert_eq!(flags, (false, true));
        probe.close().await;
        assert!(crate::remote_projection::Service::connect(&restricted).await.is_err());
        let _projection = crate::remote_projection::Service::connect(&url).await?;
        Ok(())
    }
}
