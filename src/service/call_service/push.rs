//! Call-only durable delivery. Never route through the chat PushPayload/message fallback.
use super::*;
use async_trait::async_trait;
use std::sync::Arc;
use uuid::Uuid;

mod provider;
pub use provider::CallHttpPushProvider;

pub use privchat_logic::call_push::{CallPushNotification, CallPushProvider, CallPushResult};

use privchat_logic::call_push::{self, Binding, Status};

fn device_uuid(device: &str) -> RpcResult<Uuid> {
    crate::auth::parse_device_id(device)
        .map_err(|_| RpcError::validation("Registered device UUID required"))
}

impl CallService {
    pub async fn register_push_device(
        &self,
        actor: u64,
        device: &str,
        authenticated_session_version: i64,
        request: CallPushRegisterRequest,
    ) -> RpcResult<CallPushRegistrationResponse> {
        self.enabled()?;
        self.register_enabled_push(actor, device, authenticated_session_version, request).await
    }

    pub(crate) async fn register_current_push_device(
        &self,
        actor: u64,
        device: &str,
        version: i64,
        request: CallPushRegisterRequest,
    ) -> RpcResult<CallPushRegistrationResponse> {
        if !self.runtime_capabilities().await?.enabled {
            return Err(RpcError::from_code(
                privchat_protocol::ErrorCode::ServiceUnavailable,
                "Calls disabled".into(),
            ));
        }
        self.register_enabled_push(actor, device, version, request).await
    }

    async fn register_enabled_push(
        &self,
        actor: u64,
        device: &str,
        authenticated_session_version: i64,
        request: CallPushRegisterRequest,
    ) -> RpcResult<CallPushRegistrationResponse> {
        if !self.config.push.enabled {
            return Err(RpcError::from_code(
                privchat_protocol::ErrorCode::ServiceUnavailable,
                "Call push disabled".into(),
            ));
        }
        let device = device_uuid(device)?;
        self.bind_push(actor, device, authenticated_session_version, Some(request))
            .await
    }

    pub async fn unregister_push_device(
        &self,
        actor: u64,
        device: &str,
    ) -> RpcResult<CallPushRegistrationResponse> {
        let device = device_uuid(device)?;
        self.bind_push(actor, device, 0, None).await
    }

    pub(crate) async fn unregister_push_session(
        &self,
        actor: u64,
        device: &str,
        version: i64,
    ) -> RpcResult<CallPushRegistrationResponse> {
        if version <= 0 {
            return Err(RpcError::unauthorized("Authenticated session required"));
        }
        self.bind_push(actor, device_uuid(device)?, version, None)
            .await
    }

    async fn bind_push(
        &self,
        actor: u64,
        device: Uuid,
        version: i64,
        registration: Option<CallPushRegisterRequest>,
    ) -> RpcResult<CallPushRegistrationResponse> {
        let unavailable = || {
            RpcError::from_code(
                privchat_protocol::ErrorCode::ServiceUnavailable,
                "Call storage unavailable".into(),
            )
        };
        let q = Binding {
            actor: i64::try_from(actor).map_err(|_| RpcError::validation("Invalid owner"))?,
            device,
            version,
            registration,
        };
        let _guard = crate::regional::device_session_view()
            .await
            .map_err(|_| unavailable())?;
        let result = if let Some(view) = self
            .push_directory
            .as_ref()
            .and_then(|manager| manager.session_reader.get())
        {
            let link = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(Uuid::new_v4),
            };
            call_push::remote(&link, q, crate::regional::enabled()).await
        } else {
            q.execute(&self.pool).await
        }
        .map_err(|_| unavailable())?;
        match result {
            Status::Registered | Status::Removed => Ok(CallPushRegistrationResponse {
                registered: result == Status::Registered,
            }),
            Status::Inactive => Err(RpcError::forbidden("Active owned device required")),
            Status::Stale => Err(RpcError::unauthorized(
                "Device session changed; authenticate again",
            )),
            Status::Invalid => Err(RpcError::validation("Invalid call push token")),
            Status::Platform => Err(RpcError::validation(
                "Call push platform does not match authenticated device",
            )),
        }
    }
}

pub struct CallPushWorker {
    service: CallService,
    provider: Option<Arc<dyn CallPushProvider>>,
}
impl CallPushWorker {
    pub fn from_config(
        service: CallService,
        config: &crate::config::PushConfig,
    ) -> anyhow::Result<Self> {
        if let Some(mode) = std::env::var_os("PRIVCHAT_REMOTE_CALL_PUSH") {
            if mode == "1" {
                return Ok(Self {
                    service,
                    provider: None,
                });
            }
            anyhow::ensure!(mode == "0", "invalid remote call delivery setting");
        }
        Ok(Self::new(
            service,
            Arc::new(CallHttpPushProvider::from_config(config)?),
        ))
    }
    pub fn new(service: CallService, provider: Arc<dyn CallPushProvider>) -> Self {
        Self {
            service,
            provider: Some(provider),
        }
    }
    pub fn supports(&self, platform: CallPushPlatform) -> bool {
        self.provider.as_ref().is_some_and(|p| p.supports(platform))
    }

    async fn remote(&self, attempts: u8) -> anyhow::Result<u8> {
        let view = self
            .service
            .push_directory
            .as_ref()
            .and_then(|manager| manager.session_reader.get())
            .ok_or_else(|| {
                anyhow::anyhow!("remote call delivery requires a configured Logic writer")
            })?;
        let link = privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(Uuid::new_v4),
        };
        link.call_delivery(crate::regional::enabled(), attempts)
            .await
    }

    pub(crate) async fn available(&self, platform: CallPushPlatform) -> bool {
        if self.provider.is_some() {
            return self.supports(platform);
        }
        let flag = match platform {
            CallPushPlatform::ApnsVoip => 1,
            CallPushPlatform::Fcm => 2,
        };
        self.remote(0).await.is_ok_and(|mask| mask & flag != 0)
    }

    pub async fn dispatch_one(&self) -> anyhow::Result<bool> {
        let attempts = self.service.config.push.max_attempts;
        match &self.provider {
            Some(provider) => {
                call_push::dispatch(&self.service.pool, provider.as_ref(), attempts).await
            }
            None => Ok(self.remote(attempts.try_into()?).await? == 1),
        }
    }
}
