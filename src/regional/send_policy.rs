//! Recheck mutable policy under ORDER after the projection barrier. Never
//! re-evaluate policy when replaying a previously accepted event.
use super::*;

async fn direct_allowed(
    tx: &mut Transaction<'_, Postgres>,
    channel: i64,
    sender: i64,
    peer: i64,
) -> Result<bool> {
    proposal::direct_allowed(
        tx,
        channel,
        sender,
        peer,
        crate::service::assistant_direct::SOURCE,
        |privacy| {
            Ok(
                crate::service::PrivacyService::settings_from_stored(peer as u64, Some(privacy))?
                    .allow_receive_message_from_non_friend,
            )
        },
    )
    .await
}

pub(super) async fn allowed(
    tx: &mut Transaction<'_, Postgres>,
    channel: i64,
    sender: i64,
    ty: i16,
    recipients: &[i64],
) -> Result<bool> {
    if !recipients.contains(&sender) {
        return Ok(false);
    }
    if ty == 0 {
        let peer = recipients
            .iter()
            .copied()
            .find(|id| *id != sender)
            .unwrap_or(sender);
        return direct_allowed(tx, channel, sender, peer).await;
    }
    Ok(proposal::active_sender(tx, sender).await?
        && (ty != 1
            || group_post_allowed(tx, channel, sender, chrono::Utc::now().timestamp_millis())
                .await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires migrated isolated PostgreSQL"]
    async fn regional_proposal_rechecks_policy_in_postgres() -> Result<()> {
        let pool = sqlx::PgPool::connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?).await?;
        let mut tx = pool.begin().await?;
        let ids = [99334001_i64, 99334002];
        let [a, b] = ids;
        for id in ids {
            sqlx::query("INSERT INTO privchat_users(user_id,username,qr_key) VALUES($1,$2,$3)")
                .bind(id)
                .bind(format!("sender_{id}"))
                .bind(crate::rpc::qr::generate_qr_key())
                .execute(&mut *tx)
                .await?;
        }
        let device = crate::auth::generate_device_id();
        sqlx::query(
            "INSERT INTO privchat_devices(device_id,user_id,device_type) VALUES($1,$2,'test')",
        )
        .bind(crate::auth::parse_device_id(&device)?)
        .bind(a)
        .execute(&mut *tx)
        .await?;
        let fence = DeviceFence {
            device: &device,
            version: 1,
        };
        fence.check(&mut tx, a as u64).await?;
        assert!(fence.check(&mut tx, b as u64).await.is_err());
        sqlx::query("UPDATE privchat_devices SET session_version=2 WHERE user_id=$1")
            .bind(a)
            .execute(&mut *tx)
            .await?;
        assert!(fence.check(&mut tx, a as u64).await.is_err());
        let current = DeviceFence {
            device: &device,
            version: 2,
        };
        current.check(&mut tx, a as u64).await?;
        sqlx::query("UPDATE privchat_devices SET session_state=1 WHERE user_id=$1")
            .bind(a)
            .execute(&mut *tx)
            .await?;
        assert!(current.check(&mut tx, a as u64).await.is_err());
        let ch = 99334003_i64;
        sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id,direct_user2_id,created_at,updated_at) VALUES($1,0,$2,$3,1,1)")
            .bind(ch).bind(a).bind(b).execute(&mut *tx).await?;
        assert!(allowed(&mut tx, ch, a, 0, &ids).await?);
        sqlx::query("UPDATE privchat_users SET privacy_settings='{\"allow_receive_message_from_non_friend\":false}' WHERE user_id=$1")
            .bind(b).execute(&mut *tx).await?;
        assert!(!allowed(&mut tx, ch, a, 0, &ids).await?);
        sqlx::query("INSERT INTO privchat_friendships(user_id,friend_id,status) VALUES($1,$2,1)")
            .bind(a)
            .bind(b)
            .execute(&mut *tx)
            .await?;
        assert!(allowed(&mut tx, ch, a, 0, &ids).await?);
        sqlx::query("INSERT INTO privchat_blacklist(user_id,blocked_user_id) VALUES($1,$2)")
            .bind(b)
            .bind(a)
            .execute(&mut *tx)
            .await?;
        for sender in ids {
            assert!(!allowed(&mut tx, ch, sender, 0, &ids).await?);
        }
        sqlx::query("DELETE FROM privchat_blacklist WHERE user_id=$1")
            .bind(b)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE privchat_friendships SET status=2 WHERE user_id=$1")
            .bind(a)
            .execute(&mut *tx)
            .await?;
        assert!(!allowed(&mut tx, ch, b, 0, &ids).await?);
        sqlx::query("UPDATE privchat_friendships SET status=1 WHERE user_id=$1")
            .bind(a)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE privchat_users SET status=2 WHERE user_id=$1")
            .bind(a)
            .execute(&mut *tx)
            .await?;
        assert!(!allowed(&mut tx, ch, a, 0, &ids).await?);
        tx.rollback().await?;
        Ok(())
    }
}

/// Constructed only from the authenticated connection, even when local_message_id is zero.
pub(crate) struct DeviceFence<'a> {
    pub device: &'a str,
    pub version: i64,
}

impl DeviceFence<'_> {
    // Caller holds the regional ordering guard and has crossed its projection
    // barrier. A retry is a read of an existing receipt, never a new proposal.
    pub(crate) async fn check_receipt(
        &self,
        repo: &super::PgMessageRepository,
        sender: u64,
    ) -> crate::error::Result<()> {
        if let Some(view) = repo.receipt_view.get() {
            let denied =
                || crate::error::ServerError::Unauthorized("Device session changed".into());
            let device = crate::auth::parse_device_id(self.device).map_err(|_| denied())?;
            let remote = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            return remote
                .receipt_session(sender as i64, self.version, device)
                .await
                .map_err(failure)?
                .then_some(())
                .ok_or_else(denied);
        }
        let mut tx = repo.pool().begin().await.map_err(failure)?;
        self.check(&mut tx, sender).await?;
        tx.rollback().await.map_err(failure)
    }

    pub(super) async fn check(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        sender: u64,
    ) -> crate::error::Result<()> {
        let denied = || crate::error::ServerError::Unauthorized("Device session changed".into());
        let device = crate::auth::parse_device_id(self.device).map_err(|_| denied())?;
        // Hold the row until the proposal receipt. A concurrent kick/version bump
        // either precedes this read or waits until the submission is decided.
        if !privchat_logic::proposal::session_active(tx, sender as i64, device, self.version)
            .await
            .map_err(failure)?
        {
            return Err(denied());
        }
        Ok(())
    }
}
