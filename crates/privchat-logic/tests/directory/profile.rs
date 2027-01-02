//! Insert a block between the initial visibility probe and the final projection.
use anyhow::Result;
use privchat_logic::{
    channel::entities::Reads,
    privacy::{
        detail::{Card, Conversation, Evidence, Qr, Search},
        profile::Failure,
        UserPrivacySettings,
    },
};
use privchat_protocol::rpc::account::user::AccountUserDetailRequest;
use sqlx::PgPool;

struct DuringRead<'a> {
    pool: &'a PgPool,
    viewer: u64,
    target: u64,
}

impl Evidence for DuringRead<'_> {
    type Error = anyhow::Error;
    fn forbidden(message: String) -> Self::Error {
        anyhow::Error::msg(message)
    }
    fn missing(message: String) -> Self::Error {
        anyhow::Error::msg(message)
    }
    async fn settings(&self, user: u64) -> Result<UserPrivacySettings> {
        assert_eq!(user, self.target);
        sqlx::query("INSERT INTO privchat_blacklist(user_id,blocked_user_id) VALUES($1,$2)")
            .bind(user as i64)
            .bind(self.viewer as i64)
            .execute(self.pool)
            .await?;
        Ok(UserPrivacySettings::new(user))
    }
    async fn card(&self, id: u64) -> Result<Option<Card>> {
        assert_eq!(id, 19);
        Ok(Some(Card {
            receiver_id: self.viewer,
            target_user_id: self.target,
            used: false,
        }))
    }
    async fn search(&self, _: u64) -> Result<Option<Search>> {
        unreachable!()
    }
    async fn qr(&self, _: &str) -> Option<Qr> {
        unreachable!()
    }
    async fn conversation(&self, _: u64, _: u64, _: u64) -> Result<Conversation> {
        unreachable!()
    }
    async fn group(&self, _: u64, _: u64, _: u64) -> Result<Option<bool>> {
        unreachable!()
    }
}

pub async fn verify(pool: &PgPool, reads: &Reads<'_>, viewer: u64, target: u64) -> Result<()> {
    let evidence = DuringRead {
        pool,
        viewer,
        target,
    };
    let request = || AccountUserDetailRequest {
        user_id: target,
        target_user_id: target,
        source: "card_share".into(),
        source_id: "19".into(),
    };
    let (profile, grant) = reads
        .profile_detail(target, request(), &evidence, || 17)
        .await
        .unwrap();
    assert_eq!(profile["grant_id"], "17");
    assert_eq!(grant.viewer_id, target);
    let result = reads
        .profile_detail(viewer, request(), &evidence, || {
            panic!("grant issued after block")
        })
        .await;
    let Err(Failure::Read(error)) = result else {
        panic!("expected a changed projection")
    };
    assert_eq!(error.to_string(), "detail access changed");
    let removed =
        sqlx::query("DELETE FROM privchat_blacklist WHERE user_id=$1 AND blocked_user_id=$2")
            .bind(target as i64)
            .bind(viewer as i64)
            .execute(pool)
            .await?;
    assert_eq!(removed.rows_affected(), 1);
    Ok(())
}
