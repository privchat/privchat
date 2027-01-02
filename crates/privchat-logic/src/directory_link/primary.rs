//! Check the physical endpoint on every connection, including replacements
//! acquired after failover. A pool-level startup probe covers only one socket.
use sqlx::{postgres::PgPoolOptions, PgPool};
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

#[derive(Clone, Copy)]
pub(crate) enum Access {
    Read,
    Write,
}

pub(crate) async fn connect(url: &str, access: Access, limit: u32) -> sqlx::Result<PgPool> {
    connect_pool(url, access, limit, false).await
}

pub(super) async fn message_counts(url: &str) -> sqlx::Result<PgPool> {
    let pool = connect_pool(url, Access::Read, 1, true).await?;
    sqlx::query("SELECT m.*,u.username,u.display_name,u.avatar_url,c.pts,c.server_msg_id,c.message_type
        FROM privchat_messages m LEFT JOIN privchat_users u ON u.user_id=m.sender_id
        LEFT JOIN privchat_commit_log c ON c.channel_id=m.channel_id LIMIT 0")
        .execute(&pool).await?;
    Ok(pool)
}

async fn connect_pool(url: &str, access: Access, limit: u32, stats: bool) -> sqlx::Result<PgPool> {
    let identity = Arc::new(OnceLock::new());
    PgPoolOptions::new()
        .max_connections(limit)
        .acquire_timeout(Duration::from_secs(3))
        .after_connect(move |conn, _| {
            let identity = identity.clone();
            Box::pin(async move {
                crate::database::verify_primary_connection(
                    &mut *conn,
                    &identity,
                    matches!(access, Access::Read),
                )
                .await?;
                if stats {
                    // Bound server-side work even when the caller has gone away.
                    sqlx::query("SELECT set_config('statement_timeout',
                        least(nullif(setting::bigint,0),3500)::text,false)
                        FROM pg_catalog.pg_settings WHERE name='statement_timeout'")
                        .fetch_one(conn).await?;
                }
                Ok(())
            })
        })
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
    #[ignore = "requires migrated isolated PRIVCHAT_TEST_DATABASE_URL"]
    async fn message_stats_pool_limits_survive_replacement() -> anyhow::Result<()> {
        let url = std::env::var("PRIVCHAT_TEST_DATABASE_URL")?;
        for (limit, expected) in [(0, 3500), (257, 257), (9000, 3500)] {
            let sep = if url.contains('?') { '&' } else { '?' };
            let endpoint = format!("{url}{sep}options=-c%20statement_timeout%3D{limit}");
            let pool = message_counts(&endpoint).await?;
            for _ in 0..2 {
                let mut conn = pool.acquire().await?;
                assert!(pool.try_acquire().is_none());
                let row: (bool, i32) = sqlx::query_as(
                    "SELECT current_setting('transaction_read_only')::boolean, setting::int
                       FROM pg_settings WHERE name='statement_timeout'",
                )
                .fetch_one(&mut *conn)
                .await?;
                assert_eq!(row, (true, expected));
                conn.close().await?;
            }
            pool.close().await;
        }
        Ok(())
    }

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
        let other_url = url.replace("/postgres?", "/other?");
        symlink(&primary, &route)?;
        for source in [&url, &other_url] {
            let raw = PgPool::connect(source).await?;
            let mut conn = raw.acquire().await?;
            crate::migrate::apply_pending(&mut conn, |_| {}).await?;
            drop(conn);
            raw.close().await;
        }
        let control = PgPool::connect(&url).await?;
        let original: uuid::Uuid =
            sqlx::query_scalar("SELECT database_id FROM public.privchat_database_identity")
                .fetch_one(&control)
                .await?;
        sqlx::query("CREATE ROLE identity_reader LOGIN")
            .execute(&control)
            .await?;
        let restricted_reader = url.replace("fixture@", "identity_reader@");
        let least = connect(&restricted_reader, Access::Read, 1).await?;
        assert_eq!(
            sqlx::query_scalar::<_, uuid::Uuid>(
                "SELECT database_id FROM public.privchat_database_identity"
            )
            .fetch_one(&least)
            .await?,
            original
        );
        least.close().await;
        let restricted_writer = PgPool::connect(&restricted_reader).await?;
        assert!(
            !sqlx::query_scalar::<_, bool>(
                "SELECT has_table_privilege('public.privchat_database_identity', 'UPDATE')"
            )
            .fetch_one(&restricted_writer)
            .await?
        );
        restricted_writer.close().await;
        std::fs::remove_file(&route)?;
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
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let id = sqlx::query_scalar::<_, uuid::Uuid>(
                        "SELECT database_id FROM public.privchat_database_identity",
                    )
                    .fetch_one(&probe)
                    .await;
                    if matches!(id, Ok(id) if id == original) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await?;
            probe.close().await;
            assert!(matches!(
                pool.acquire().await,
                Err(sqlx::Error::PoolTimedOut)
            ));
            std::fs::remove_file(&route)?;
            symlink(&primary, &route)?;
            // Change only the isolated fixture's identity. A writable primary
            // with a different identity must not satisfy a replacement request.
            sqlx::query(
                "UPDATE public.privchat_database_identity SET database_id=gen_random_uuid()",
            )
            .execute(&control)
            .await?;
            let rejected = pool.acquire().await;
            sqlx::query("UPDATE public.privchat_database_identity SET database_id=$1")
                .bind(original)
                .execute(&control)
                .await?;
            assert!(matches!(rejected, Err(sqlx::Error::PoolTimedOut)));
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
        use crate::database::{Database, DatabaseConfig};
        use crate::single_instance_guard::SingleInstanceGuard;
        let mut cfg = DatabaseConfig {
            max_connections: 1,
            min_connections: 0,
            acquire_timeout_seconds: 2,
            statement_timeout_ms: 0,
            ..Default::default()
        };
        let guard = SingleInstanceGuard::acquire(&url).await?;
        let other_guard = SingleInstanceGuard::acquire(&other_url).await?;
        // Even a writable clone with the same UUID and its own single-writer
        // lock must not be mistaken for the original writer session.
        let clone = PgPool::connect(&other_url).await?;
        let prior: uuid::Uuid =
            sqlx::query_scalar("SELECT database_id FROM public.privchat_database_identity")
                .fetch_one(&clone)
                .await?;
        let change = "UPDATE public.privchat_database_identity SET database_id=$1";
        sqlx::query(change).bind(original).execute(&clone).await?;
        assert!(
            Database::open_application(&other_url, &cfg, Some(&guard), true)
                .await
                .is_err()
        );
        sqlx::query(change).bind(prior).execute(&clone).await?;
        clone.close().await;
        drop(other_guard);
        let app = Database::open_application(&url, &cfg, Some(&guard), false).await?;
        let local = app.projection_source().connect(2).await?;
        assert_eq!(local.options().get_max_connections(), 3);
        local.acquire().await?.close().await?;
        let first = app.pool().acquire().await?;
        sqlx::query(change)
            .bind(uuid::Uuid::new_v4())
            .execute(&control)
            .await?;
        first.close().await?;
        assert!(matches!(
            app.pool().acquire().await,
            Err(sqlx::Error::PoolTimedOut)
        ));
        sqlx::query(change).bind(original).execute(&control).await?;
        app.pool().acquire().await?.close().await?;
        std::fs::remove_file(&route)?;
        symlink(&replica, &route)?;
        assert!(matches!(
            app.pool().acquire().await,
            Err(sqlx::Error::PoolTimedOut)
        ));
        std::fs::remove_file(&route)?;
        symlink(&primary, &route)?;
        app.pool().acquire().await?.close().await?;
        drop(guard);
        let successor = SingleInstanceGuard::acquire(&url).await?;
        assert!(matches!(
            app.pool().acquire().await,
            Err(sqlx::Error::PoolTimedOut)
        ));
        assert!(
            tokio::time::timeout(Duration::from_secs(1), local.acquire())
                .await
                .is_err()
        );
        local.close().await;
        app.pool().close().await;
        cfg.statement_timeout_ms = 1234;
        let next = Database::open_application(&url, &cfg, Some(&successor), true).await?;
        let timeout: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(next.pool())
            .await?;
        assert_eq!(timeout, "1234ms");
        next.pool().close().await;
        drop(successor);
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
