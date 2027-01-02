use super::*;
use privchat_logic::privacy::{plan, PrivacySettingsUpdate, UserPrivacySettings};

pub(crate) async fn embedded_privacy(
    pool: &sqlx::PgPool,
    user: u64,
    update: PrivacySettingsUpdate,
) -> Result<Option<UserPrivacySettings>> {
    let Some(_guard) = order().await? else {
        return plan::write(pool, user, update).await;
    };
    let Some((change, settings)) = plan::embedded(pool, user, &update).await? else {
        return Ok(None);
    };
    Image::Account(Box::new(change)).submit_projected().await?;
    Ok(Some(settings))
}

pub(crate) fn db_error(error: anyhow::Error) -> crate::error::DatabaseError {
    crate::error::DatabaseError::Database(format!("account write failed: {error}"))
}

/// Keep the same account ordering and projection barrier as embedded writes.
/// Logic returns a predecessor-bound delta without modifying the user row.
pub(crate) async fn update_privacy(
    view: &privchat_internal::directory_agent::View,
    user: u64,
    update: &privchat_logic::privacy::PrivacySettingsUpdate,
) -> Result<Option<privchat_logic::privacy::UserPrivacySettings>> {
    let _guard = order().await?.context("regional privacy writer inactive")?;
    let remote = privchat_internal::directory_link::moderation::Remote {
        view,
        trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
    };
    let Some((change, settings)) =
        privchat_logic::privacy::plan::remote(&remote, user, update).await?
    else {
        return Ok(None);
    };
    Image::Account(Box::new(change)).submit_projected().await?;
    Ok(Some(settings))
}

pub(crate) async fn rotate_qr(
    reads: &privchat_logic::channel::entities::Reads<'_>,
    user: u64,
    key: &str,
) -> Result<privchat_logic::channel::user_qr::Reply> {
    use privchat_logic::channel::user_qr::{Reply, Request};
    let Some(_guard) = order().await? else {
        return reads.user_qr(Request::Rotate(user, key.into())).await;
    };
    match reads.user_qr(Request::Plan(user, key.into())).await? {
        Reply::Planned(old, previous, next, at) => {
            anyhow::ensure!(old != key, "unchanged QR plan");
            let change = privchat_logic::identity::account::Account::qr_change(
                user as i64,
                previous,
                next,
                at,
                key.into(),
            )?;
            Image::Account(Box::new(change)).submit_projected().await?;
            Ok(Reply::Rotated(old))
        }
        reply @ (Reply::Missing | Reply::Conflict) => Ok(reply),
        _ => anyhow::bail!("unexpected account QR plan"),
    }
}
