//! Device and refresh operations must change authority together before serving.
use super::{
    device::{self, command},
    refresh::store,
};
use crate::channel::device_list::{self, AdminDevice, AdminQuery, DeviceRow};
use anyhow::{ensure, Result};
use privchat_internal::{directory_agent::View, directory_link::moderation::Remote};
use sqlx::PgPool;
use std::sync::{Arc, Mutex, OnceLock};
use uuid::Uuid;

pub struct Sessions {
    local: Mutex<Option<Arc<PgPool>>>,
    remote: OnceLock<View>,
}

impl Sessions {
    pub fn embedded(pool: Arc<PgPool>) -> Arc<Self> {
        Arc::new(Self {
            local: Mutex::new(Some(pool)),
            remote: OnceLock::new(),
        })
    }

    pub fn configure(&self, view: View) -> Result<()> {
        let mut local = self
            .local
            .lock()
            .map_err(|_| anyhow::anyhow!("session configuration unavailable"))?;
        ensure!(
            self.remote.set(view).is_ok(),
            "duplicate session configuration"
        );
        *local = None;
        Ok(())
    }

    pub fn view(&self) -> Option<&View> {
        self.remote.get()
    }

    fn local(&self) -> Result<Arc<PgPool>> {
        self.local
            .lock()
            .ok()
            .and_then(|local| local.clone())
            .ok_or_else(|| anyhow::anyhow!("embedded sessions disabled"))
    }

    pub async fn session(
        &self,
        user: i64,
        device: Uuid,
        trace: Uuid,
    ) -> Result<Option<(i64, i16)>> {
        if let Some(view) = self.view() {
            return Remote { view, trace }.device_session(user, device).await;
        }
        device::session(self.local()?.as_ref(), user, device).await
    }

    pub async fn device(
        &self,
        q: &command::Command,
        regional: bool,
        trace: Uuid,
    ) -> Result<command::Reply> {
        if let Some(view) = self.view() {
            return command::remote(&Remote { view, trace }, q, regional).await;
        }
        command::execute(self.local()?.as_ref(), q, regional).await
    }

    pub async fn refresh(
        &self,
        q: &store::Command,
        regional: bool,
        trace: Uuid,
    ) -> Result<store::Reply> {
        if let Some(view) = self.view() {
            return store::remote(&Remote { view, trace }, q, regional).await;
        }
        store::execute(self.local()?.as_ref(), q, regional).await
    }

    pub async fn devices(&self, user: i64, trace: Uuid) -> Result<Vec<DeviceRow>> {
        if let Some(view) = self.view() {
            return device_list::remote_list(&Remote { view, trace }, user).await;
        }
        device_list::load(self.local()?.as_ref(), user).await
    }

    pub async fn admin(&self, q: AdminQuery, trace: Uuid) -> Result<(Vec<AdminDevice>, u32)> {
        if let Some(view) = self.view() {
            return device_list::remote_admin(&Remote { view, trace }, q).await;
        }
        q.load(self.local()?.as_ref()).await
    }
}
