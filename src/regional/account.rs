use super::*;
pub(crate) fn db_error(error: anyhow::Error) -> crate::error::DatabaseError {
    crate::error::DatabaseError::Database(format!("account write failed: {error}"))
}

/// Hold the ordering guard through projection for both Logic deployments.
pub(crate) async fn update_privacy(
    reads: &privchat_logic::channel::entities::Reads<'_>,
    user: u64,
    update: privchat_logic::privacy::PrivacySettingsUpdate,
) -> Result<Option<privchat_logic::privacy::UserPrivacySettings>> {
    let Some(_guard) = order().await? else {
        return reads.write_privacy(user, update).await;
    };
    let Some((change, settings)) = reads.plan_privacy(user, &update).await? else {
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
