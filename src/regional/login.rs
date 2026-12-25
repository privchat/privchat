//! Login audit records use the device owner's partition. Only the token's
//! identifier is retained. Replaying a notification receipt never sends it.
use super::*;
use crate::repository::login_log_repository::{CreateLoginLogRequest, LoginLog};
use sqlx::PgPool;

#[derive(Serialize, Deserialize)]
pub enum LoginAudit {
    Created(Box<LoginLog>),
    Notified {
        user: i64,
        id: i64,
        method: String,
        at: i64,
    },
}
impl LoginAudit {
    pub fn user(&self) -> i64 {
        match self {
            Self::Created(row) => row.user_id,
            Self::Notified { user, .. } => *user,
        }
    }
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(self.user() > 0, "invalid audit user");
        match self {
            Self::Created(row) => ensure!(
                row.log_id > 0
                    && !row.token_jti.is_empty()
                    && row.created_at > 0
                    && row.token_first_used_at > 0
                    && !row.notification_sent
                    && row.notification_sent_at.is_none()
                    && row.notification_method.is_none(),
                "invalid audit record"
            ),
            Self::Notified { id, method, at, .. } => ensure!(
                *id > 0 && *at > 0 && !method.is_empty(),
                "invalid notification receipt"
            ),
        }
        Ok(())
    }
    pub(super) async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        match self {
            Self::Created(row) => {
                let inserted=sqlx::query("INSERT INTO privchat_login_logs
                (log_id,user_id,device_id,token_jti,token_created_at,token_first_used_at,
                 device_type,device_name,device_model,os_version,app_id,app_version,ip_address,
                 user_agent,login_method,auth_source,status,risk_score,is_new_device,is_new_location,
                 risk_factors,metadata,created_at)
                VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23)
                ON CONFLICT(log_id) DO NOTHING")
                    .bind(row.log_id).bind(row.user_id).bind(row.device_id).bind(&row.token_jti)
                    .bind(row.token_created_at).bind(row.token_first_used_at).bind(&row.device_type)
                    .bind(&row.device_name).bind(&row.device_model).bind(&row.os_version).bind(&row.app_id)
                    .bind(&row.app_version).bind(&row.ip_address).bind(&row.user_agent).bind(&row.login_method)
                    .bind(&row.auth_source).bind(row.status).bind(row.risk_score).bind(row.is_new_device)
                    .bind(row.is_new_location).bind(&row.risk_factors).bind(&row.metadata).bind(row.created_at)
                    .execute(&mut **tx).await?;
                if inserted.rows_affected() == 0 {
                    let mut old = sqlx::query_as::<_, LoginLog>(
                        "SELECT * FROM privchat_login_logs WHERE log_id=$1 FOR UPDATE",
                    )
                    .bind(row.log_id)
                    .fetch_one(&mut **tx)
                    .await?;
                    old.notification_sent = false;
                    old.notification_method = None;
                    old.notification_sent_at = None;
                    ensure!(
                        serde_json::to_value(old)? == serde_json::to_value(row)?,
                        "audit ID collision"
                    );
                }
            }
            Self::Notified {
                user,
                id,
                method,
                at,
            } => {
                let n=sqlx::query("UPDATE privchat_login_logs SET notification_sent=true,notification_method=$3,notification_sent_at=$4
                    WHERE log_id=$1 AND user_id=$2 AND NOT notification_sent")
                    .bind(id).bind(user).bind(method).bind(at).execute(&mut **tx).await?;
                if n.rows_affected() == 0 {
                    let same:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_login_logs
                        WHERE log_id=$1 AND user_id=$2 AND notification_sent AND notification_method=$3 AND notification_sent_at=$4)")
                        .bind(id).bind(user).bind(method).bind(at).fetch_one(&mut **tx).await?;
                    ensure!(same, "missing or conflicting audit receipt");
                }
            }
        }
        Ok(())
    }
}

// Token uniqueness and first-device detection span different keys. Serialize
// both audit operations together, but let unrelated sends and receipts proceed.
// Acquire the private mutex first so queued logins never pin the global lock.
static AUDIT: Mutex<()> = Mutex::const_new(());

async fn audit_order<'a>(
    audit: &'a Mutex<()>,
    business: &'a RwLock<()>,
) -> Result<(MutexGuard<'a, ()>, RwLockReadGuard<'a, ()>)> {
    let guards = tokio::time::timeout(std::time::Duration::from_secs(6), async {
        let serial = audit.lock().await;
        let shared = business.read().await;
        (serial, shared)
    })
    .await
    .context("regional login audit lock timed out")?;
    barrier().await?;
    Ok(guards)
}

pub(crate) async fn create(pool: &PgPool, req: CreateLoginLogRequest) -> Result<(LoginLog, bool)> {
    let _order = audit_order(&AUDIT, &ORDER).await?;
    let mut tx = pool.begin().await?;
    if let Some(old) = sqlx::query_as::<_, LoginLog>(
        "SELECT * FROM privchat_login_logs WHERE token_jti=$1 ORDER BY log_id LIMIT 1",
    )
    .bind(&req.token_jti)
    .fetch_optional(&mut *tx)
    .await?
    {
        ensure!(
            old.user_id == req.user_id && old.device_id == req.device_id,
            "audit identity mismatch"
        );
        return Ok((old, false));
    }
    let (log_id, now, is_new_device): (i64, i64, bool) = sqlx::query_as(
        "SELECT nextval('privchat_login_logs_log_id_seq'),now_millis(),
        NOT EXISTS(SELECT 1 FROM privchat_login_logs WHERE user_id=$1 AND device_id=$2)",
    )
    .bind(req.user_id)
    .bind(req.device_id)
    .fetch_one(&mut *tx)
    .await?;
    let row = LoginLog {
        log_id,
        user_id: req.user_id,
        device_id: req.device_id,
        token_jti: req.token_jti,
        token_created_at: req.token_created_at,
        token_first_used_at: now,
        device_type: req.device_type,
        device_name: req.device_name,
        device_model: req.device_model,
        os_version: req.os_version,
        app_id: req.app_id,
        app_version: req.app_version,
        ip_address: req.ip_address,
        user_agent: req.user_agent,
        login_method: req.login_method,
        auth_source: req.auth_source,
        status: req.status,
        risk_score: req.risk_score,
        risk_factors: req.risk_factors.map(serde_json::to_value).transpose()?,
        is_new_device,
        is_new_location: req.is_new_location,
        notification_sent: false,
        notification_method: None,
        notification_sent_at: None,
        metadata: req.metadata,
        created_at: now,
    };
    let image = Image::LoginAudit(LoginAudit::Created(Box::new(row.clone())));
    image.persist(&mut tx).await?;
    tx.rollback().await?;
    image.submit_projected().await?;
    Ok((row, true))
}
pub(crate) async fn notify(pool: &PgPool, id: i64, method: &str, at: i64) -> Result<()> {
    let _order = audit_order(&AUDIT, &ORDER).await?;
    let mut tx = pool.begin().await?;
    let row = sqlx::query_as::<_, LoginLog>(
        "SELECT * FROM privchat_login_logs WHERE log_id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let image = Image::LoginAudit(LoginAudit::Notified {
        user: row.user_id,
        id,
        method: method.into(),
        at,
    });
    image.persist(&mut tx).await?;
    tx.rollback().await?;
    if !row.notification_sent {
        image.submit_projected().await?;
    }
    Ok(())
}

#[tokio::test]
async fn audit_serializes_login_changes_but_shares_with_message_traffic() -> Result<()> {
    let audit = Mutex::new(());
    let business = RwLock::new(());
    let sender = business.read().await;
    let guards = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        audit_order(&audit, &business),
    )
    .await??;
    drop(sender);
    assert!(audit.try_lock().is_err());
    assert!(business.try_write().is_err());
    assert!(business.try_read().is_ok());
    drop(guards);
    assert!(audit.try_lock().is_ok());
    assert!(business.try_write().is_ok());
    Ok(())
}
