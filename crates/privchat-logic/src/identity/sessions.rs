//! Device and refresh operations must change authority together before serving.
use super::{
    device::{self, command},
    refresh::store,
};
use crate::channel::device_list::{self, AdminDevice, AdminQuery, DeviceRow};
use anyhow::{ensure, Result};
use privchat_internal::{directory_agent::View, directory_link::moderation::Remote};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

enum Backend {
    Local(Arc<PgPool>),
    Remote(View),
}
pub struct Sessions(Backend);

impl Sessions {
    pub fn embedded(pool: Arc<PgPool>) -> Arc<Self> {
        Arc::new(Self(Backend::Local(pool)))
    }

    pub fn bind(view: Option<View>, pool: impl FnOnce() -> Arc<PgPool>) -> Result<Arc<Self>> {
        let Some(view) = view else {
            return Ok(Self::embedded(pool()));
        };
        ensure!(view.remote_moderation(), "missing device and refresh link");
        Ok(Arc::new(Self(Backend::Remote(view))))
    }

    pub fn view(&self) -> Option<&View> {
        match &self.0 {
            Backend::Local(_) => None,
            Backend::Remote(view) => Some(view),
        }
    }

    pub async fn session(
        &self,
        user: i64,
        device: Uuid,
        trace: Uuid,
    ) -> Result<Option<(i64, i16)>> {
        match &self.0 {
            Backend::Local(pool) => device::session(pool, user, device).await,
            Backend::Remote(view) => Remote { view, trace }.device_session(user, device).await,
        }
    }

    pub async fn device(
        &self,
        q: &command::Command,
        regional: bool,
        trace: Uuid,
    ) -> Result<command::Reply> {
        match &self.0 {
            Backend::Local(pool) => command::execute(pool, q, regional).await,
            Backend::Remote(view) => {
                ensure!(
                    regional == view.remote_moderation_plans(),
                    "device writer mode mismatch"
                );
                command::remote(&Remote { view, trace }, q, regional).await
            }
        }
    }

    pub async fn refresh(
        &self,
        q: &store::Command,
        regional: bool,
        trace: Uuid,
    ) -> Result<store::Reply> {
        match &self.0 {
            Backend::Local(pool) => store::execute(pool, q, regional).await,
            Backend::Remote(view) => {
                ensure!(
                    matches!(q, store::Command::Lookup(_))
                        || regional == view.remote_moderation_plans(),
                    "refresh writer mode mismatch"
                );
                store::remote(&Remote { view, trace }, q, regional).await
            }
        }
    }

    pub async fn devices(&self, user: i64, trace: Uuid) -> Result<Vec<DeviceRow>> {
        match &self.0 {
            Backend::Local(pool) => device_list::load(pool, user).await,
            Backend::Remote(view) => device_list::remote_list(&Remote { view, trace }, user).await,
        }
    }

    pub async fn admin(&self, q: AdminQuery, trace: Uuid) -> Result<(Vec<AdminDevice>, u32)> {
        match &self.0 {
            Backend::Local(pool) => q.load(pool).await,
            Backend::Remote(view) => device_list::remote_admin(&Remote { view, trace }, q).await,
        }
    }
}
