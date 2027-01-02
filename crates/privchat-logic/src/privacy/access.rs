//! Embedded and linked paths use the same operation. Never retry a linked error locally.
use super::{plan, PrivacySettingsUpdate, UserPrivacySettings};
use crate::{channel::entities::Reads, identity::account::Account};
use anyhow::Result;

impl Reads<'_> {
    pub async fn platform_username_searchable(&self) -> Result<bool> {
        match self {
            Self::Linked(remote) => remote.platform_search(None).await,
            Self::Embedded(pool) => Ok(super::username_searchable(pool).await?.unwrap_or(true)),
        }
    }

    pub async fn set_platform_username_searchable(&self, enabled: bool) -> Result<()> {
        match self {
            Self::Linked(remote) => remote.platform_search(Some(enabled)).await.map(|_| ()),
            Self::Embedded(pool) => Ok(super::set_username_searchable(pool, enabled).await?),
        }
    }

    pub async fn privacy_settings(&self, user: u64) -> Result<UserPrivacySettings> {
        match self {
            Self::Linked(remote) => super::remote(remote, user).await,
            Self::Embedded(pool) => Ok(super::load(pool, user)
                .await?
                .unwrap_or_else(|| UserPrivacySettings::new(user))),
        }
    }

    pub async fn write_privacy(
        &self,
        user: u64,
        update: PrivacySettingsUpdate,
    ) -> Result<Option<UserPrivacySettings>> {
        match self {
            Self::Linked(remote) => plan::standalone(remote, user, &update).await,
            Self::Embedded(pool) => plan::write(pool, user, update).await,
        }
    }

    pub async fn plan_privacy(
        &self,
        user: u64,
        update: &PrivacySettingsUpdate,
    ) -> Result<Option<(Account, UserPrivacySettings)>> {
        match self {
            Self::Linked(remote) => plan::remote(remote, user, update).await,
            Self::Embedded(pool) => plan::embedded(pool, user, update).await,
        }
    }
}
