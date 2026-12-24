//! Recheck mutable policy under ORDER after the projection barrier. Never
//! re-evaluate policy when replaying a previously accepted event.
use super::*;

async fn direct_allowed(
    tx: &mut Transaction<'_, Postgres>,
    channel: i64,
    sender: i64,
    peer: i64,
) -> Result<bool> {
    let (owner_pair,assistant,blocked,friends,removed,privacy):
        (bool,bool,bool,bool,bool,Value)=sqlx::query_as(
        "SELECT COALESCE(c.create_source=$4 AND c.create_source_id=
              (CASE WHEN s.user_type=0 AND p.user_type=3 THEN s.user_id
                    WHEN p.user_type=0 AND s.user_type=3 THEN p.user_id END)::text,false),
           3 IN (s.user_type,p.user_type),
           EXISTS(SELECT FROM privchat_blacklist WHERE (user_id,blocked_user_id) IN (($1,$2),($2,$1))),
           EXISTS(SELECT FROM privchat_friendships WHERE (user_id,friend_id) IN (($1,$2),($2,$1)) AND status=1),
           EXISTS(SELECT FROM privchat_friendships WHERE (user_id,friend_id) IN (($1,$2),($2,$1)) AND status=2),
           COALESCE(p.privacy_settings,'{}'::jsonb)
         FROM privchat_channels c
         JOIN privchat_users s ON s.user_id=$1 AND s.status=0
         JOIN privchat_users p ON p.user_id=$2 AND p.status=0
         WHERE c.channel_id=$3 AND c.channel_type=0
           AND (c.direct_user1_id,c.direct_user2_id) IN (($1,$2),($2,$1))
         FOR SHARE OF s,p")
        .bind(sender).bind(peer).bind(channel).bind(crate::service::assistant_direct::SOURCE)
        .fetch_optional(&mut **tx).await?.unwrap_or_default();
    if blocked || privacy.is_null() {
        return Ok(false);
    }
    if assistant {
        return Ok(owner_pair);
    }
    if friends || peer == sender {
        return Ok(true);
    }
    Ok(!removed
        && crate::service::PrivacyService::settings_from_stored(peer as u64, Some(privacy))?
            .allow_receive_message_from_non_friend)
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
    let active: Option<bool> =
        sqlx::query_scalar("SELECT status=0 FROM privchat_users WHERE user_id=$1 FOR SHARE")
            .bind(sender)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(active == Some(true)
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
        pool: &sqlx::PgPool,
        sender: u64,
    ) -> crate::error::Result<()> {
        let mut tx = pool.begin().await.map_err(failure)?;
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
        let active: Option<bool> = sqlx::query_scalar(
            "SELECT session_state=0 AND session_version=$3
            FROM privchat_devices WHERE user_id=$1 AND device_id=$2 FOR SHARE",
        )
        .bind(sender as i64)
        .bind(device)
        .bind(self.version)
        .fetch_optional(&mut **tx)
        .await
        .map_err(failure)?;
        if active != Some(true) {
            return Err(denied());
        }
        Ok(())
    }
}
