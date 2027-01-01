//! PostgreSQL operations for the embedded login audit service.
use super::{plan, CreateLoginLogRequest, LoginAudit, LoginLog};
use anyhow::Result;
use sqlx::PgPool;
use uuid::Uuid;

/// Single-writer deployments have no Raft proposal barrier. Serialize retries
/// by token and concurrent refreshes by device, always in that order. Separate
/// lock namespaces keep hash collisions from inverting the lock order.
pub async fn create(pool: &PgPool, req: CreateLoginLogRequest) -> Result<(LoginLog, bool)> {
    // The query after a lock wait must see the previous holder's commit.
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    lock_identity(&mut tx, &req).await?;
    let (row, created) = plan(&mut tx, req).await?;
    if created {
        let audit = LoginAudit::Created(Box::new(row.clone()));
        audit.validate()?;
        super::persist(&audit, &mut tx).await?;
    }
    tx.commit().await?;
    Ok((row, created))
}

pub(crate) async fn lock_identity(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    req: &CreateLoginLogRequest,
) -> Result<()> {
    // A dependent SELECT enforces lock order in one database round trip.
    sqlx::query(
        "WITH token_lock AS (SELECT pg_advisory_xact_lock(1279346500, hashtext($1)))
         SELECT pg_advisory_xact_lock(1279346501, hashtext($2)) FROM token_lock",
    )
    .bind(&req.token_jti)
    .bind(req.device_id.to_string())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn notify(pool: &PgPool, id: i64, method: &str, at: i64) -> Result<()> {
    let mut tx = pool.begin().await?;
    let row = super::lock(&mut tx, id).await?;
    let audit = LoginAudit::Notified {
        user: row.user_id,
        id,
        method: method.into(),
        at,
    };
    audit.validate()?;
    super::persist(&audit, &mut tx).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn prior_device(pool: &PgPool, user: i64, device: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM privchat_login_logs WHERE user_id=$1 AND device_id=$2)",
    )
    .bind(user)
    .bind(device)
    .fetch_one(pool)
    .await?)
}

pub async fn token_owner(pool: &PgPool, token: &str) -> Result<Option<(i64, Uuid)>> {
    Ok(sqlx::query_as("SELECT user_id, device_id FROM privchat_login_logs WHERE token_jti=$1 ORDER BY log_id LIMIT 1")
        .bind(token).fetch_optional(pool).await?)
}

pub async fn recent_ips(pool: &PgPool, user: i64, since: i64) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar("SELECT DISTINCT ip_address FROM privchat_login_logs WHERE user_id=$1 AND created_at >= $2 ORDER BY ip_address")
        .bind(user).bind(since).fetch_all(pool).await?)
}

pub async fn suspicious(pool: &PgPool, limit: i64) -> Result<Vec<LoginLog>> {
    Ok(sqlx::query("SELECT * FROM privchat_login_logs WHERE status=1 OR risk_score>70 ORDER BY created_at DESC, log_id DESC LIMIT $1")
        .bind(limit).try_map(super::login_row).fetch_all(pool).await?)
}
