//! Two independent connections exercise device-before-channel ordering.
use super::proposal::{lock_recipients, ProposalSession};
use anyhow::{ensure, Result};
use sqlx::PgPool;
use uuid::Uuid;

pub(super) async fn verify(pool: &PgPool) -> Result<()> {
    let device = Uuid::new_v4();
    let schema = format!("proposal_{}", device.simple());
    let mut setup = pool.begin().await?;
    sqlx::raw_sql(&format!(
        "CREATE SCHEMA {schema}; SET LOCAL search_path={schema};
         CREATE TABLE privchat_devices (user_id bigint,device_id uuid,session_state smallint,session_version bigint);
         CREATE TABLE privchat_channels (channel_id bigint PRIMARY KEY,channel_type smallint,membership_version bigint,direct_user1_id bigint,direct_user2_id bigint);
         INSERT INTO privchat_channels VALUES(7,0,1,41,42);"
    )).execute(&mut *setup).await?;
    sqlx::query("INSERT INTO privchat_devices VALUES(41,$1,0,2)")
        .bind(device)
        .execute(&mut *setup)
        .await?;
    setup.commit().await?;
    let result = check(pool, &schema, device).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(pool)
        .await?;
    result
}

async fn check(pool: &PgPool, schema: &str, device: Uuid) -> Result<()> {
    let session = |version| {
        Some(ProposalSession {
            sender: 41,
            device,
            version,
        })
    };
    let settings = format!("SET LOCAL search_path={schema}; SET LOCAL lock_timeout='500ms'");
    use super::proposal::admission::{Admission, Decision, Send};
    let options = pool.connect_options().as_ref().clone()
        .options([("search_path", schema), ("lock_timeout", "500ms")]);
    let admissions = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    let repo = super::PgMessageRepository::new(std::sync::Arc::new(admissions.clone()));
    let id = device.to_string();
    let fence = super::DeviceFence { device: &id, version: 2 };
    fence.check_receipt(&repo, 41).await?;
    for (sender, version) in [(42, 2), (41, 1)] {
        let stale = super::DeviceFence { device: &id, version };
        ensure!(matches!(
            stale.check_receipt(&repo, sender).await,
            Err(crate::error::ServerError::Unauthorized(_))
        ));
    }
    for pending in [false, true] {
        let mut writer = Admission::begin(&admissions).await?;
        let request = Send {
            channel: 7,
            sender: 41,
            message: 123,
            expected_type: Some(0),
            pending_head: pending,
            device: Some((device, 2)),
            attachments: &[],
        };
        ensure!(matches!(writer.authorize(request, |_| true).await?,
            Decision::Accepted { membership_version: 1, .. }));
        for (sql, blocked) in [
            (
                "SELECT 1 FROM privchat_devices FOR NO KEY UPDATE NOWAIT",
                true,
            ),
            ("SELECT 1 FROM privchat_channels FOR UPDATE NOWAIT", true),
            (
                "SELECT 1 FROM privchat_channels FOR NO KEY UPDATE NOWAIT",
                !pending,
            ),
        ] {
            let mut peer = pool.begin().await?;
            sqlx::raw_sql(&settings).execute(&mut *peer).await?;
            let result = sqlx::query(sql).fetch_one(&mut *peer).await;
            peer.rollback().await?;
            match result {
                Ok(_) => ensure!(!blocked, "missing proposal lock: {sql}"),
                Err(sqlx::Error::Database(e))
                    if blocked && e.code().as_deref() == Some("55P03") =>
                {
                    ()
                }
                Err(e) => return Err(e.into()),
            }
        }
        // Model the client disconnecting after Raft took the proposal.
        // A second PostgreSQL connection must still see the row lock.
        let order = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        let held = order.clone().lock_owned().await;
        let (started, received) = tokio::sync::oneshot::channel();
        let (applied, receipt) = tokio::sync::oneshot::channel();
        let caller = tokio::spawn(writer.submit(held, async move {
            started.send(()).unwrap();
            receipt.await.unwrap();
        }));
        received.await?;
        caller.abort();
        ensure!(caller.await.unwrap_err().is_cancelled());
        ensure!(order.try_lock().is_err(), "order released on caller drop");
        let mut peer = pool.begin().await?;
        sqlx::raw_sql(&settings).execute(&mut *peer).await?;
        let blocked = sqlx::query("SELECT 1 FROM privchat_channels FOR UPDATE NOWAIT")
            .fetch_one(&mut *peer)
            .await;
        ensure!(matches!(blocked, Err(sqlx::Error::Database(ref e))
            if e.code().as_deref() == Some("55P03")), "admission lost before receipt");
        peer.rollback().await?;
        applied.send(()).map_err(|_| anyhow::anyhow!("receipt abandoned"))?;
        let wait = std::time::Duration::from_secs(2);
        drop(tokio::time::timeout(wait, order.lock()).await?);
        // Reusing the only admission connection drains its queued rollback.
        let next = tokio::time::timeout(wait, Admission::begin(&admissions)).await??;
        let (held, value) = next.submit(order.clone().lock_owned().await, async { 7 }).await;
        ensure!(value == 7 && order.try_lock().is_err());
        drop(held);
        let never = Admission::begin(&admissions).await?;
        drop(never.submit((), async { panic!("cancelled before handoff") }));
        drop(tokio::time::timeout(wait, admissions.acquire()).await??);

        let mut holder = pool.begin().await?;
        sqlx::raw_sql(&settings).execute(&mut *holder).await?;
        sqlx::query("SELECT 1 FROM privchat_channels FOR UPDATE")
            .fetch_one(&mut *holder)
            .await?;
        let mut stale = pool.begin().await?;
        sqlx::raw_sql(&settings).execute(&mut *stale).await?;
        ensure!(lock_recipients(&mut stale, 7, Some(0), pending, session(1))
            .await?
            .is_none());
        stale.rollback().await?;
        holder.rollback().await?;
    }
    Ok(())
}
