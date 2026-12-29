//! Login audit records use the device owner's partition. Only the token's
//! identifier is retained. Replaying a notification receipt never sends it.
use super::*;
use crate::repository::login_log_repository::{CreateLoginLogRequest, LoginLog};
use sqlx::PgPool;

use privchat_logic::identity::login as storage;
pub use privchat_logic::identity::login::LoginAudit;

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
    let (row, created) = storage::plan(&mut tx, req).await?;
    if !created {
        return Ok((row, false));
    }
    let image = Image::LoginAudit(LoginAudit::Created(Box::new(row.clone())));
    image.persist(&mut tx).await?;
    tx.rollback().await?;
    image.submit_projected().await?;
    Ok((row, true))
}
pub(crate) async fn notify(pool: &PgPool, id: i64, method: &str, at: i64) -> Result<()> {
    let _order = audit_order(&AUDIT, &ORDER).await?;
    let mut tx = pool.begin().await?;
    let row = storage::lock(&mut tx, id).await?;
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
