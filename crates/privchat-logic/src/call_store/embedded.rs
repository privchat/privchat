//! Local Logic keeps the runtime lock until the selected operation completes.
use super::{config::CallConfig, invite, mutation, peer, reads, rtc, PendingEffect, Tx};
use crate::call_push::MembershipError;
use sqlx::PgPool;

#[derive(Clone)]
pub struct Store(PgPool);

impl From<PgPool> for Store {
    fn from(pool: PgPool) -> Self {
        Self(pool)
    }
}

impl Store {
    pub async fn runtime(&self, local: &CallConfig) -> Result<(Runtime, Option<CallConfig>), rtc::Failure> {
        Runtime::begin(&self.0, local).await
    }

    pub async fn sweep(&self) -> Result<(), MembershipError> {
        sweep(&self.0).await
    }

    pub async fn component(&self, config: &CallConfig, request: rtc::Request) -> rtc::Outcome {
        component(&self.0, config, request).await
    }

    pub async fn bind(&self, binding: crate::call_push::Binding) -> anyhow::Result<crate::call_push::Status> {
        binding.execute(&self.0).await
    }

    pub async fn dispatch(&self, provider: &dyn crate::call_push::CallPushProvider, attempts: u32) -> anyhow::Result<bool> {
        crate::call_push::dispatch(&self.0, provider, attempts).await
    }
}

pub struct Runtime(Tx<'static>);

impl Runtime {
    async fn begin(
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

async fn sweep(pool: &PgPool) -> Result<(), MembershipError> {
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

async fn component(pool: &PgPool, config: &CallConfig, request: rtc::Request) -> rtc::Outcome {
    let mut tx = pool.begin().await?;
    let answer = rtc::execute(&mut tx, config, request, true).await?;
    tx.commit().await?;
    Ok(answer)
}
