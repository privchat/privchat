//! Exercise audit replay with synthetic records in two isolated databases.
mod common;
#[path = "common/recording_authority.rs"]
mod recording;
use anyhow::Result;
#[path = "common/regional_device.rs"]
mod devices;
use devices::{fixture, sample, USER};
use privchat::{auth::DeviceManagerDb, regional};
use recording::{project, Recorder};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};

use privchat::repository::{CreateLoginLogRequest, LoginLogRepository};
async fn rows(pool: &PgPool) -> Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT to_jsonb(l)::text FROM privchat_login_logs l ORDER BY log_id")
            .fetch_all(pool)
            .await?,
    )
}
#[tokio::test]
async fn login_audit_order_reconnect_and_notification_replay() -> Result<()> {
    let (_a, src) = fixture("audit_source").await?;
    let (_b, dst) = fixture("audit_restore").await?;
    let recorder = Arc::new(Recorder {
        pool: src.clone(),
        log: Mutex::new(vec![]),
    });
    regional::install(recorder.clone())?;
    let device = sample();
    DeviceManagerDb::new(privchat_logic::identity::sessions::Sessions::embedded(Arc::new(src.clone())))
        .register_or_update_device(&device)
        .await?;
    let logs = LoginLogRepository::new(Arc::new(src.clone()));
    let mut req = CreateLoginLogRequest {
        user_id: USER as i64,
        device_id: privchat::auth::parse_device_id(&device.device_id)?,
        token_jti: "audit-id-1".into(),
        token_created_at: 123,
        device_type: "linux".into(),
        device_name: Some("fixture".into()),
        device_model: None,
        os_version: None,
        app_id: "fixture".into(),
        app_version: None,
        ip_address: "192.0.2.1".into(),
        user_agent: None,
        login_method: "connect".into(),
        auth_source: None,
        status: 0,
        risk_score: 5,
        is_new_device: false,
        is_new_location: false,
        risk_factors: None,
        metadata: None,
    };
    sqlx::query("ALTER TABLE privchat_login_logs ADD CONSTRAINT reject_audit CHECK(false)")
        .execute(&src)
        .await?;
    assert!(logs.create(req.clone()).await.is_err());
    assert!(!logs.is_token_logged(&req.token_jti).await?);
    assert!(rows(&src).await?.is_empty());
    assert_eq!(recorder.log.lock().unwrap().len(), 1);
    sqlx::query("ALTER TABLE privchat_login_logs DROP CONSTRAINT reject_audit")
        .execute(&src)
        .await?;
    let (a, b) = tokio::try_join!(logs.create(req.clone()), logs.create(req.clone()))?;
    assert_eq!(a.log_id, b.log_id);
    assert!(a.is_new_device);
    let mut mismatch = req.clone();
    mismatch.device_id = privchat::auth::parse_device_id(&sample().device_id)?;
    assert!(logs.create(mismatch).await.is_err());
    logs.mark_notification_sent(a.log_id, "push", 200).await?;
    logs.mark_notification_sent(a.log_id, "push", 200).await?;
    assert!(logs
        .mark_notification_sent(a.log_id, "chat", 201)
        .await
        .is_err());
    req.token_jti = "audit-id-2".into();
    req.risk_factors = Some(vec!["fixture".into()]);
    assert!(!logs.create(req).await?.is_new_device);
    let journal = recorder.log.lock().unwrap().clone();
    assert_eq!(journal.len(), 4);
    // A crash after projection but before notification must preserve exactly
    // one job. Replaying the creation after a receipt must not resurrect it.
    {
        use privchat_logic::identity::login::{planning, LoginAudit};
        use regional::Image;
        let (_c, recovered) = fixture("audit_queued").await?;
        project(&recovered, &journal[0]).await?;
        let Image::LoginAudit(LoginAudit::Created(row)) = serde_json::from_slice(&journal[1])? else {
            anyhow::bail!("missing login creation")
        };
        let ack = serde_json::to_vec(&Image::LoginAudit(LoginAudit::Notified {
            user: row.user_id, id: row.log_id, method: "system".into(), at: 987,
        }))?;
        let queued = serde_json::to_vec(&Image::LoginAudit(LoginAudit::Queued(row)))?;
        project(&recovered, &queued).await?;
        project(&recovered, &queued).await?;
        for expected in [1, 0] {
            let data = planning::claim_notices(&recovered).await?;
            let planning::Reply::Notices(rows) = planning::Request::ClaimNotices.decode_reply(&data)? else {
                anyhow::bail!("missing notices")
            };
            assert_eq!(rows.len(), expected);
        }
        project(&recovered, &ack).await?;
        project(&recovered, &queued).await?;
        project(&recovered, &ack).await?;
        let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM privchat_login_notices")
            .fetch_one(&recovered).await?;
        assert_eq!(pending, 0);
    }
    assert!(project(&dst, &journal[1]).await.is_err());
    project(&dst, &journal[0]).await?;
    assert!(project(&dst, &journal[2]).await.is_err());
    for entry in &journal[1..] {
        project(&dst, entry).await?;
    }
    for entry in &journal[1..] {
        project(&dst, entry).await?;
    }
    assert_eq!(rows(&src).await?, rows(&dst).await?);
    assert_eq!(rows(&dst).await?.len(), 2);
    sqlx::query("UPDATE privchat_login_logs SET risk_score=80 WHERE log_id=$1")
        .bind(a.log_id)
        .execute(&dst)
        .await?;
    assert!(project(&dst, &journal[1]).await.is_err());
    Ok(())
}

#[tokio::test]
async fn system_sender_demotion_serializes_with_admission() -> Result<()> {
    use privchat_logic::identity::system_sender::lock_authorized;
    let (_db, pool) = fixture("sender_role").await?;
    let update = "UPDATE privchat_users SET user_type=$1 WHERE user_id=$2";
    sqlx::query(update).bind(2_i16).bind(USER as i64).execute(&pool).await?;

    let mut admitted = pool.begin().await?;
    assert!(lock_authorized(&mut admitted, USER).await?);
    let mut demotion = pool.begin().await?;
    sqlx::query("SET LOCAL lock_timeout='150ms'").execute(&mut *demotion).await?;
    let blocked = sqlx::query(update).bind(0_i16).bind(USER as i64)
        .execute(&mut *demotion).await.unwrap_err();
    assert_eq!(blocked.as_database_error().unwrap().code().as_deref(), Some("55P03"));
    demotion.rollback().await?;
    admitted.commit().await?;

    let mut demotion = pool.begin().await?;
    sqlx::query(update).bind(0_i16).bind(USER as i64).execute(&mut *demotion).await?;
    let mut racing = pool.begin().await?;
    let blocked = lock_authorized(&mut racing, USER).await.unwrap_err();
    let db = blocked.downcast_ref::<sqlx::Error>().unwrap().as_database_error().unwrap();
    assert_eq!(db.code().as_deref(), Some("55P03"));
    racing.rollback().await?;
    demotion.commit().await?;
    let mut rejected = pool.begin().await?;
    assert!(!lock_authorized(&mut rejected, USER).await?);
    rejected.rollback().await?;
    Ok(())
}
