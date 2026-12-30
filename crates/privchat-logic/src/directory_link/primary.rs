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

/// Verify database identity without comparing URLs, passwords, or host aliases.
/// PostgreSQL advisory locks are scoped to a single database. The witness
/// vanishes on rollback, disconnect or process exit, even on a failed check.
pub(super) async fn verify(pools: &[(&str, &PgPool)]) -> anyhow::Result<()> {
    if pools.len() < 2 {
        return Ok(());
    }
    let (anchor, first) = pools[0];
    let mut tx = first.begin().await?;
    let key = uuid::Uuid::new_v4().as_u128() as i64;
    let (pid, acquired): (i32, bool) = sqlx::query_as(
        "SELECT pg_catalog.pg_backend_pid(), pg_catalog.pg_try_advisory_xact_lock($1)",
    )
    .bind(key)
    .fetch_one(&mut *tx)
    .await?;
    anyhow::ensure!(acquired, "cannot establish Logic database identity");
    for &(role, pool) in &pools[1..] {
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM pg_catalog.pg_locks
             WHERE locktype='advisory' AND granted AND mode='ExclusiveLock'
             AND pid=$1 AND objsubid=1 AND classid::bigint=$2 AND objid::bigint=$3
             AND database=(SELECT oid FROM pg_catalog.pg_database
                           WHERE datname=pg_catalog.current_database()))",
        )
        .bind(pid)
        .bind((key as u64 >> 32) as i64)
        .bind(key & 0xffff_ffff)
        .fetch_one(pool)
        .await?;
        anyhow::ensure!(found, "Logic database mismatch between {anchor} and {role}");
    }
    tx.rollback().await?;
    Ok(())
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
        assert!(crate::remote_projection::Service::connect(&restricted)
            .await
            .is_err());
        let reads = connect(&url, Access::Read, 1).await?;
        let writes = connect(&url, Access::Write, 1).await?;
        let other = connect(&url.replace("/postgres?", "/other?"), Access::Write, 1).await?;
        verify(&[("reader", &reads), ("writer", &writes)]).await?;
        let mismatch = verify(&[("reader", &reads), ("writer", &other)])
            .await
            .unwrap_err();
        assert_eq!(
            mismatch.to_string(),
            "Logic database mismatch between reader and writer"
        );
        let held: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE locktype='advisory' AND pid=pg_backend_pid()",
        )
        .fetch_one(&reads)
        .await?;
        assert_eq!(held, 0);
        use crate::directory::Directory;
        use crate::directory_link::{
            verify_application_pools, ModerationService, PublicationService,
        };
        for pool in [&writes, &other] {
            let mut conn = pool.acquire().await?;
            crate::migrate::apply_pending(&mut conn, |_| {}).await?;
        }
        let other_url = url.replace("/postgres?", "/other?");
        let dir = Directory::connect(&other_url, "test".into()).await?;
        let files = PublicationService::connect(&url)
            .await?
            .with_writer(&url)
            .await?;
        let moderation = ModerationService::connect(&url)
            .await?
            .with_planner(&url)
            .await?;
        let projection = crate::remote_projection::Service::connect(&url).await?;
        verify_application_pools(&dir, Some(&moderation), Some(&files), Some(&projection)).await?;
        let wrong = crate::remote_projection::Service::connect(&other_url).await?;
        assert!(
            verify_application_pools(&dir, Some(&moderation), None, Some(&wrong))
                .await
                .is_err()
        );
        let standalone = ModerationService::connect(&url)
            .await?
            .with_admin_reads(&url)
            .await?
            .with_history(&url)
            .await?
            .with_login_writer(&url)
            .await?;
        assert!(
            verify_application_pools(&dir, Some(&standalone), None, None)
                .await
                .is_err()
        );
        let local = Directory::connect(&url, "test".into()).await?;
        verify_application_pools(&local, Some(&standalone), Some(&files), None).await?;
        Ok(())
    }
}
