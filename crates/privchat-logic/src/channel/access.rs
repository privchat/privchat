//! A request pins the Logic grant across pages, batches and membership checks.
use crate::{
    approval::{Answer, Read},
    membership::{Change, Membership},
};
use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use privchat_internal::{
    directory::Token, directory_agent::View, directory_link::moderation::Remote,
};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Clone)]
pub struct Access(Backend);
#[derive(Clone)]
enum Backend {
    Embedded(PgPool),
    #[cfg(feature = "directory-link")]
    Linked(View),
}

impl Access {
    pub fn embedded(pool: PgPool) -> Self {
        Self(Backend::Embedded(pool))
    }

    #[cfg(feature = "directory-link")]
    pub fn bind(view: Option<View>, regional: bool, pool: impl FnOnce() -> PgPool) -> Result<Self> {
        let Some(view) = view else {
            return Ok(Self::embedded(pool()));
        };
        ensure!(
            view.remote_moderation() && view.remote_moderation_plans() == regional,
            "channel authority mode mismatch"
        );
        Ok(Self(Backend::Linked(view)))
    }

    pub fn request(&self, trace: Uuid) -> Result<Request<'_>> {
        match &self.0 {
            Backend::Embedded(pool) => Ok(Request(Endpoint::Embedded(pool))),
            #[cfg(feature = "directory-link")]
            Backend::Linked(view) => {
                ensure!(view.locally_ready(), "channel authority inactive");
                Ok(Request(Endpoint::Linked(
                    Remote { view, trace },
                    view.projection_grant()?,
                )))
            }
        }
    }
}

pub struct Request<'a>(Endpoint<'a>);
enum Endpoint<'a> {
    Embedded(&'a PgPool),
    #[cfg(feature = "directory-link")]
    Linked(Remote<'a>, Token),
}

impl Request<'_> {
    pub(crate) fn pool(&self) -> Result<&PgPool> {
        match &self.0 {
            Endpoint::Embedded(pool) => Ok(pool),
            #[cfg(feature = "directory-link")]
            Endpoint::Linked(..) => anyhow::bail!("remote channel authority has no pool"),
        }
    }

    pub fn regional(&self) -> bool {
        match &self.0 {
            Endpoint::Embedded(_) => false,
            #[cfg(feature = "directory-link")]
            Endpoint::Linked(remote, _) => remote.view.remote_moderation_plans(),
        }
    }

    #[cfg(feature = "directory-link")]
    pub(crate) fn remote(&self) -> Result<Option<&Remote<'_>>> {
        match &self.0 {
            Endpoint::Embedded(_) => Ok(None),
            Endpoint::Linked(remote, grant) => {
                ensure!(
                    remote.view.locally_ready() && remote.view.projection_grant()? == *grant,
                    "channel authority lease changed"
                );
                Ok(Some(remote))
            }
        }
    }

    pub async fn approval(&self, query: Read) -> Result<Answer> {
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote()? {
            let data = remote.approval(&query.encode()?).await?;
            self.remote()?;
            return query.decode_reply(&data);
        }
        query.execute(self.pool()?).await
    }

    /// Msg holds ORDER through this preview and the subsequent projection.
    pub async fn preflight(
        &self,
        channel: i64,
        user: i64,
        change: Change,
    ) -> Result<Option<Membership>> {
        #[cfg(feature = "directory-link")]
        if let Some(client) = self.remote()? {
            ensure!(
                self.regional(),
                "standalone writer cannot preview membership"
            );
            let result = if let Some(action) = change.moderation_action() {
                client
                    .plan(channel, user, action)
                    .await?
                    .map(|plan| Membership::from_moderation(channel, user, action, plan))
                    .transpose()?
            } else {
                let reply = client
                    .membership(channel, user, &change.encode_extended()?)
                    .await?;
                Membership::from_extended(channel, user, change, &reply)?
            };
            self.remote()?;
            return Ok(result);
        }
        let mut tx = self.pool()?.begin().await?;
        let plan = Membership::plan(&mut tx, channel, user, change).await?;
        if let Some(command) = &plan {
            command.persist(&mut tx).await?;
        }
        tx.rollback().await?;
        Ok(plan)
    }
}

impl Access {
    pub fn entities(&self, trace: Uuid) -> super::entities::Reads<'_> {
        match &self.0 {
            Backend::Embedded(pool) => super::entities::Reads::Embedded(pool),
            #[cfg(feature = "directory-link")]
            Backend::Linked(view) => super::entities::Reads::Linked(Remote { view, trace }),
        }
    }
}

impl Request<'_> {
    pub async fn group(
        &self,
        intent: &super::GroupIntent,
        plan: bool,
    ) -> Result<super::CreateGroup> {
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote()? {
            ensure!(self.regional() == plan, "group authority mode mismatch");
            let result = if plan {
                intent.remote(remote).await?
            } else {
                intent.commit_remote(remote).await?
            };
            self.remote()?;
            return Ok(result);
        }
        if plan {
            intent.preview(self.pool()?).await
        } else {
            intent.commit(self.pool()?).await
        }
    }

    /// A standalone write has already committed and never returns a Raft command.
    pub async fn preference(
        &self,
        channel: i64,
        user: i64,
        op: u8,
        plan: bool,
    ) -> Result<Option<super::preference::Change>> {
        use super::preference;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote()? {
            ensure!(
                self.regional() == plan,
                "preference authority mode mismatch"
            );
            let change = if plan {
                preference::remote(remote, channel, user, op).await?
            } else {
                remote.write_preference(channel, user, op).await?;
                None
            };
            self.remote()?;
            return Ok(change);
        }
        if plan {
            return preference::Change::preview(self.pool()?, channel, user, op).await;
        }
        preference::standalone(self.pool()?, channel, user, op).await?;
        Ok(None)
    }
}

impl Request<'_> {
    /// The preview and its mute audience must use the same authority grant.
    pub async fn mute_audience(
        &self,
        channel: i64,
        target: privchat_internal::moderation::Target,
    ) -> Result<privchat_internal::moderation::Audience> {
        use privchat_internal::moderation::Moderation;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote()? {
            ensure!(self.regional(), "mute preview requires regional authority");
            let audience = remote.load(channel, target).await?;
            self.remote()?;
            return Ok(audience);
        }
        crate::moderation::Reads(self.pool()?)
            .load(channel, target)
            .await
    }
}

impl Request<'_> {
    pub async fn confirmed_refusal(&self, channel: i64, sender: i64) -> Result<i64> {
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.remote()? {
            ensure!(
                self.regional(),
                "refusal confirmation requires regional authority"
            );
            let version = link.confirmed_refusal(channel, sender).await?;
            self.remote()?;
            return Ok(version);
        }
        crate::proposal::confirmed_refusal(self.pool()?, channel, sender).await
    }
}
