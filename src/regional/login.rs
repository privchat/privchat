//! Login audit records use the device owner's partition. Only the token's
//! identifier is retained. Replaying a notification receipt never sends it.
use super::*;
use crate::repository::login_log_repository::{CreateLoginLogRequest, LoginLog};
use crate::repository::LoginLogRepository;

use privchat_logic::identity::login::planning::{Reply, Request};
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

async fn preview(repo: &LoginLogRepository, request: Request) -> Result<Reply> {
    let Some(view) = repo.planner.get() else {
        return request.execute(repo.pool()).await;
    };
    let remote = privchat_internal::directory_link::moderation::Remote {
        view,
        trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
    };
    let data = request.encode()?;
    let reply = remote.login_plan(&data).await?;
    request.decode_reply(&reply)
}

pub(crate) async fn create(
    repo: &LoginLogRepository,
    req: CreateLoginLogRequest,
    queue_notice: bool,
) -> Result<(LoginLog, bool)> {
    let _order = audit_order(&AUDIT, &ORDER).await?;
    let Reply::Login { row, created } = preview(repo, Request::Create(Box::new(req))).await? else {
        anyhow::bail!("unexpected login response")
    };
    if created {
        let audit = if queue_notice && row.is_new_device {
            LoginAudit::Queued(row.clone())
        } else {
            LoginAudit::Created(row.clone())
        };
        Image::LoginAudit(audit)
            .submit_projected()
            .await?;
    }
    Ok((*row, created))
}

pub(crate) async fn notify(
    repo: &LoginLogRepository,
    id: i64,
    method: &str,
    at: i64,
) -> Result<()> {
    let _order = audit_order(&AUDIT, &ORDER).await?;
    let query = Request::Notify {
        id,
        method: method.into(),
        at,
    };
    let Reply::Notification {
        user,
        id,
        method,
        at,
        submit,
    } = preview(repo, query).await?
    else {
        anyhow::bail!("unexpected notification response")
    };
    if submit {
        Image::LoginAudit(LoginAudit::Notified {
            user,
            id,
            method,
            at,
        })
        .submit_projected()
        .await?;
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
