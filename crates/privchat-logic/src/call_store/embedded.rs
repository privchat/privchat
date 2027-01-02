//! Local Logic keeps the runtime lock until the selected operation completes.
use super::{config::CallConfig, invite, mutation, peer, reads, rtc, PendingEffect, Tx};
use crate::call_push::MembershipError;
use sqlx::PgPool;

pub struct Runtime(Tx<'static>);

impl Runtime {
    pub async fn begin(
        pool: &PgPool,
        local: &CallConfig,
    ) -> Result<(Self, Option<CallConfig>), rtc::Failure> {
        let mut tx = pool.begin().await?;
        super::lock_runtime(&mut tx).await?;
        let (_, settings, managed) = rtc::current(&mut tx, local).await?;
        let config = if managed {
            settings
                .validate_references(local)
                .map_err(|_| rtc::Failure::Unavailable)?;
            let mut config = local.clone();
            settings.apply(&mut config);
            Some(config)
        } else {
            None
        };
        Ok((Self(tx), config))
    }

    pub async fn release(self) -> sqlx::Result<()> {
        self.0.commit().await
    }

    pub async fn invite(
        mut self,
        request: &invite::Invite,
        config: &CallConfig,
    ) -> anyhow::Result<invite::Outcome> {
        let outcome = invite::execute(&mut self.0, request, config).await?;
        self.release().await?;
        Ok(outcome)
    }

    pub async fn mutate(
        mut self,
        media: &mutation::Media<'_>,
        request: &mutation::Mutation,
    ) -> anyhow::Result<mutation::Outcome> {
        let outcome = mutation::execute(&mut self.0, media, request).await?;
        self.release().await?;
        Ok(outcome)
    }

    pub async fn signal(mut self, config: &CallConfig, request: peer::Request) -> peer::Outcome {
        let outcome = peer::execute(&mut self.0, config, request).await;
        if !matches!(outcome, Err(peer::Fault::Storage)) {
            self.release().await.map_err(|_| peer::Fault::Storage)?;
        }
        outcome
    }

    pub async fn lookup(
        mut self,
        actor: u64,
        call: Option<u64>,
    ) -> Result<reads::Lookup, MembershipError> {
        let result = reads::lookup(&mut self.0, actor, call).await?;
        self.release().await?;
        Ok(result)
    }

    pub async fn claim(mut self) -> sqlx::Result<Option<Claim>> {
        Ok(super::next_effect(&mut self.0).await?.map(|effect| Claim {
            runtime: self,
            effect,
        }))
    }
}

/// Hold the row lock through delivery. Dropping the claim rolls back any link.
pub struct Claim {
    runtime: Runtime,
    effect: PendingEffect,
}

impl Claim {
    pub fn effect(&self) -> &PendingEffect {
        &self.effect
    }

    pub async fn link_history(&mut self, message: u64) -> sqlx::Result<()> {
        self.effect.link_history(&mut self.runtime.0, message).await
    }

    pub async fn finish(mut self, completed: bool) -> sqlx::Result<()> {
        self.effect.finish(&mut self.runtime.0, completed).await?;
        self.runtime.release().await
    }
}

pub async fn sweep(pool: &PgPool) -> Result<(), MembershipError> {
    let mut tx = pool.begin().await?;
    super::sweep_peer(&mut tx).await?;
    tx.commit().await?;
    for id in super::sweep_candidates(pool).await? {
        let mut tx = pool.begin().await?;
        super::sweep_one(&mut tx, id).await?;
        tx.commit().await?;
    }
    Ok(())
}

pub async fn component(pool: &PgPool, config: &CallConfig, request: rtc::Request) -> rtc::Outcome {
    let mut tx = pool.begin().await?;
    let answer = rtc::execute(&mut tx, config, request, true).await?;
    tx.commit().await?;
    Ok(answer)
}
