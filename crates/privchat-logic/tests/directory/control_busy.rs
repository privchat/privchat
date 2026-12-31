//! Real mTLS directory traffic. PostgreSQL sequences survive the rollback
//! that converts a failed renewal into a Busy response on the wire.
use anyhow::Result;
use privchat_internal::{
    directory::Role,
    directory_agent::{Agent, Settings},
};
use sqlx::PgPool;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};

pub async fn exercise(pool: &PgPool, mut settings: Settings) -> Result<()> {
    let cluster = settings.cluster.clone();
    let mut db = pool.acquire().await?;
    sqlx::raw_sql("CREATE SEQUENCE fixture_renew_attempt;
        CREATE TABLE fixture_renew_result(attempt bigint,writer text,seq bigint,ready bigint);
        CREATE FUNCTION fixture_busy() RETURNS trigger LANGUAGE plpgsql AS $$
        DECLARE n bigint;
        BEGIN
            n := nextval('fixture_renew_attempt');
            IF n IN (1,3,4) THEN
                RAISE EXCEPTION 'injected transient directory failure' USING ERRCODE='55P03';
            END IF;
            INSERT INTO fixture_renew_result VALUES (n,current_setting('application_name'),NEW.seq,NEW.ready);
            RETURN NEW;
        END $$;").execute(&mut *db).await?;
    let trigger = format!(
        "CREATE TRIGGER fixture_busy BEFORE UPDATE OF seq ON privchat_service_slots
        FOR EACH ROW WHEN (NEW.cluster='{}' AND NEW.role=2 AND NEW.node='msg')
        EXECUTE FUNCTION fixture_busy()",
        uuid::Uuid::parse_str(&cluster)?
    );
    sqlx::query(&trigger).execute(&mut *db).await?;
    // Wait for the backup before triggering the second fault. Accept only
    // one TCP session at the first seed so a reconnect cannot fake reuse.
    let backup = settings.seeds[1];
    tokio::time::timeout(Duration::from_secs(10), async {
        while TcpStream::connect(backup).await.is_err() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await?;
    let first = settings.seeds[0];
    let relay = TcpListener::bind("127.0.0.1:0").await?;
    settings.seeds[0] = relay.local_addr()?;
    let forward = tokio::spawn(async move {
        let (mut downstream, _) = relay.accept().await?;
        drop(relay);
        let mut upstream = TcpStream::connect(first).await?;
        tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await
    });
    let agent = Agent::start(settings, Role::Msg, Some("127.0.0.1:9311".parse()?))?;
    let view = agent.view();
    tokio::time::timeout(Duration::from_secs(7), async {
        while !view.live() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let token = view.projection_grant()?;
    assert!(!forward.is_finished());
    view.set_ready(true);
    tokio::time::timeout(Duration::from_secs(7), async {
        while !view.serving_confirmed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert!(token == view.projection_grant()?);
    let rows: Vec<(i64, String, i64, i64)> =
        sqlx::query_as("SELECT * FROM fixture_renew_result ORDER BY attempt")
            .fetch_all(&mut *db)
            .await?;
    assert_eq!(
        rows,
        [(2, "logic-0".into(), 1, 0), (5, "logic-1".into(), 2, 1)]
    );
    // Hold all new acknowledgements while the same lease goes offline and
    // back to serving. No previous reply may authorize this new period.
    let mut barrier = pool.begin().await?;
    sqlx::query("LOCK TABLE privchat_service_slots IN SHARE MODE")
        .execute(&mut *barrier)
        .await?;
    view.set_ready(false);
    view.set_ready(true);
    assert!(view.locally_ready());
    assert!(!view.serving_confirmed());
    tokio::time::timeout(Duration::from_secs(1), async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted
             AND relation='privchat_service_slots'::regclass
             AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))",
        )
        .fetch_one(&mut *barrier)
        .await?
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(!view.serving_confirmed());
    barrier.commit().await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !view.serving_confirmed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert!(token == view.projection_grant()?);
    agent.shutdown().await;
    tokio::time::timeout(Duration::from_secs(3), forward).await???;
    sqlx::raw_sql("DROP TRIGGER fixture_busy ON privchat_service_slots;
        DROP FUNCTION fixture_busy(); DROP TABLE fixture_renew_result; DROP SEQUENCE fixture_renew_attempt;")
        .execute(&mut *db).await?;
    Ok(())
}
