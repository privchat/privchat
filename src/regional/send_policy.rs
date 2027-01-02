//! Recheck mutable policy under ORDER after the projection barrier. Never
//! re-evaluate policy when replaying a previously accepted event.
use super::*;

#[cfg(test)]
mod tests {
    use privchat_logic::proposal::send_allowed as allowed;
    use super::*;

    #[tokio::test]
    #[ignore = "requires migrated isolated PostgreSQL"]
    async fn regional_proposal_rechecks_policy_in_postgres() -> Result<()> {
        let pool = sqlx::PgPool::connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?).await?;
        super::proposal_lock_tests::verify(&pool).await?;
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
        let uuid = crate::auth::parse_device_id(&device)?;
        let session = |sender, version| Some(proposal::ProposalSession {
            sender, device: uuid, version,
        });
        for pending in [false, true] {
            assert!(proposal::lock_recipients(&mut tx, ch, Some(0), pending, session(a, 2))
                .await?.is_none());
        }
        sqlx::query("UPDATE privchat_devices SET session_state=0 WHERE user_id=$1")
            .bind(a).execute(&mut *tx).await?;
        for pending in [false, true] {
            for rejected in [session(a, 1), session(b, 2)] {
                assert!(proposal::lock_recipients(&mut tx, ch, Some(0), pending, rejected)
                    .await?.is_none());
            }
            let expected = proposal::lock_recipients(&mut tx, ch, Some(0), pending, None)
                .await?.unwrap();
            assert_eq!(expected.2, ids);
            let actual = proposal::lock_recipients(&mut tx, ch, Some(0), pending, session(a, 2))
                .await?.unwrap();
            assert_eq!(actual, expected);
            assert!(proposal::lock_recipients(&mut tx, -1, Some(0), pending, session(a, 2))
                .await.is_err());
            assert!(proposal::lock_recipients(&mut tx, ch, Some(1), pending, session(a, 2))
                .await.is_err());
        }
        use proposal::admission::{check, Decision, Send};
        use privchat_protocol::{MediaRef, MediaRole};
        let files = [9, 0, 9].map(|file_id| MediaRef {
            file_id,
            role: MediaRole::Original,
            ordinal: 0,
        });
        let request = |version, attachments| Send {
            channel: ch,
            sender: a as u64,
            message: 77,
            expected_type: Some(0),
            pending_head: false,
            device: Some((uuid, version)),
            attachments,
        };
        assert!(matches!(check(&mut tx, request(1, &files), |_| true).await?,
            Decision::StaleDevice));
        assert!(matches!(check(&mut tx, request(2, &files), |_| true).await?,
            Decision::InvalidAttachment(0)));
        assert!(matches!(check(&mut tx, request(2, &[]), |_| false).await?,
            Decision::Accepted { channel_type: 0, recipients, .. } if recipients == ids));
        assert!(allowed(&mut tx, ch, a, 0, &ids).await?);
        sqlx::query("UPDATE privchat_users SET privacy_settings=$2 WHERE user_id=$1")
            .bind(b)
            .bind(serde_json::json!({"allow_receive_message_from_non_friend": null}))
            .execute(&mut *tx)
            .await?;
        assert!(allowed(&mut tx, ch, a, 0, &ids).await.is_err());
        sqlx::query("UPDATE privchat_users SET privacy_settings='{\"allow_receive_message_from_non_friend\":false}' WHERE user_id=$1")
            .bind(b).execute(&mut *tx).await?;
        assert!(!allowed(&mut tx, ch, a, 0, &ids).await?);
        assert!(matches!(check(&mut tx, request(2, &files), |_| false).await?,
            Decision::Denied { .. }));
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
    // In Raft mode the caller holds the ordering guard and has crossed its projection
    // barrier. A retry is a read of an existing receipt, never a new proposal.
    pub(crate) async fn check_receipt(
        &self,
        repo: &super::PgMessageRepository,
        sender: u64,
    ) -> crate::error::Result<()> {
        let view = if super::enabled() { repo.receipt_view() } else { repo.commit_view() };
        if let Some(view) = view {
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
        let mut tx = repo.embedded_pool()?.begin().await.map_err(failure)?;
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


#[cfg(test)]
#[path = "proposal_lock_tests.rs"]
mod proposal_lock_tests;
