//! Durable call state. Row locks serialize devices; commands and effects commit with state.
use super::call_config::CallConfig;
use crate::rpc::error::{RpcError, RpcResult};
use privchat_protocol::rpc::call::*;
use privchat_internal::directory_agent::View;
use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;
use privchat_logic::call_store::{self as store, reads::Lookup};
pub mod components;
mod peer;
mod push;
pub use push::{
    CallHttpPushProvider, CallPushNotification, CallPushProvider, CallPushResult, CallPushWorker,
};

fn db(_: sqlx::Error) -> RpcError {
    RpcError::from_code(
        privchat_protocol::ErrorCode::ServiceUnavailable,
        "Call storage unavailable".into(),
    )
}
fn encode<T: Serialize>(value: T) -> RpcResult<Value> {
    serde_json::to_value(value).map_err(|_| RpcError::internal("Call encoding failed"))
}

#[derive(Clone)]
enum Backend {
    Embedded(store::embedded::Store),
    Linked(Option<View>),
}

#[derive(Clone)]
pub struct CallService {
    backend: Backend,
    pub config: CallConfig,
    credentials: Option<(String, String)>,
    turn_secret: Option<String>,
}
impl CallService {
    /// Bind ownership before RPC registration. The directory may be populated
    /// later, but a missing lease never selects embedded storage.
    pub fn for_server(
        pool: impl FnOnce() -> PgPool,
        config: CallConfig,
        directory: Option<std::sync::Arc<crate::auth::DeviceManagerDb>>,
    ) -> Self {
        match directory {
            Some(manager) => Self {
                backend: Backend::Linked(manager.sessions.view().cloned()), config, credentials: None, turn_secret: None,
            },
            None => Self::configured(pool(), config),
        }
    }

    pub(crate) fn remote_calls(&self) -> bool {
        matches!(self.backend, Backend::Linked(_))
    }

    pub(crate) fn call_view(&self) -> Option<&View> {
        match &self.backend {
            Backend::Linked(view) => view.as_ref(),
            Backend::Embedded(_) => None,
        }
    }

    fn embedded_store(&self) -> Option<&store::embedded::Store> {
        match &self.backend {
            Backend::Embedded(pool) => Some(pool),
            Backend::Linked(_) => None,
        }
    }

    // Keep local policy available for a later managed enable, while failing closed at startup.
    pub fn configured(pool: PgPool, config: CallConfig) -> Self {
        Self::from_environment(pool.clone(), config.clone()).unwrap_or_else(|_| {
            tracing::error!("Local call configuration unavailable; calls disabled until a valid managed apply");
            let mut config = config;
            config.enabled = false;
            Self { backend: Backend::Embedded(pool.into()), config, credentials: None, turn_secret: None }
        })
    }
    pub fn new(
        pool: impl Into<store::embedded::Store>,
        config: CallConfig,
        credentials: Option<(String, String)>,
    ) -> anyhow::Result<Self> {
        let secret = if config.enabled && config.peer.enabled && config.peer.allow_turn {
            std::env::var(&config.peer.turn_secret_env).ok()
        } else {
            None
        };
        Self::with_peer_secret(pool, config, credentials, secret)
    }
    pub fn with_peer_secret(
        pool: impl Into<store::embedded::Store>,
        config: CallConfig,
        credentials: Option<(String, String)>,
        turn_secret: Option<String>,
    ) -> anyhow::Result<Self> {
        config.validate()?;
        if config.enabled && !config.livekit_url.is_empty() {
            anyhow::ensure!(
                credentials
                    .as_ref()
                    .is_some_and(|(k, s)| !k.is_empty() && !s.is_empty()),
                "LiveKit credentials unavailable"
            );
        }
        let turn_secret =
            turn_secret.filter(|_| config.enabled && config.peer.enabled && config.peer.allow_turn);
        if config.enabled && config.peer.enabled && config.peer.allow_turn {
            anyhow::ensure!(
                turn_secret.as_ref().is_some_and(|s| s.len() >= 16),
                "TURN secret unavailable or too short"
            );
        }
        Ok(Self {
            backend: Backend::Embedded(pool.into()),
            config,
            credentials,
            turn_secret,
        })
    }
    pub fn from_environment(pool: impl Into<store::embedded::Store>, config: CallConfig) -> anyhow::Result<Self> {
        let credentials = if config.enabled {
            Some((
                std::env::var(&config.api_key_env).unwrap_or_default(),
                std::env::var(&config.api_secret_env).unwrap_or_default(),
            ))
        } else {
            None
        };
        Self::new(pool, config, credentials)
    }
    pub fn capabilities(&self) -> CallCapabilitiesResponse {
        CallCapabilitiesResponse {
            enabled: self.config.enabled,
            peer_enabled: self.config.enabled && self.config.peer.enabled,
            livekit_enabled: self.config.enabled
                && !self.config.livekit_url.is_empty()
                && self.credentials.is_some(),
            audio_participant_limit: self.config.audio_participant_limit,
            video_participant_limit: self.config.video_participant_limit,
            ringing_timeout_seconds: self.config.ringing_timeout_seconds,
            heartbeat_lease_seconds: self.config.heartbeat_lease_seconds,
        }
    }
    fn enabled(&self) -> RpcResult<()> {
        if !self.config.enabled {
            return Err(RpcError::from_code(
                privchat_protocol::ErrorCode::ServiceUnavailable,
                "Calls disabled".into(),
            ));
        }
        Ok(())
    }
    fn membership_error(e: privchat_logic::call_push::MembershipError) -> RpcError {
        use privchat_logic::call_push::MembershipError;
        match e {
            MembershipError::Database(e)=>db(e),
            MembershipError::Missing=>RpcError::not_found("Channel unavailable"),
            MembershipError::Unsupported=>RpcError::validation("Calls require a direct or group channel"),
        }
    }
    pub async fn invite(
        &self,
        actor: u64,
        device: &str,
        req: CallInviteRequest,
    ) -> RpcResult<Value> {
        use store::invite::{self, Invite, Outcome};
        let input = Invite {
            actor,
            device: device.into(),
            id: crate::infra::next_message_id(),
            req,
        };
        let unavailable = || RpcError::from_code(
            privchat_protocol::ErrorCode::ServiceUnavailable,
            "Call invitation unavailable".into(),
        );
        let answer = if self.remote_calls() {
            let view = self.call_view()
                .ok_or_else(unavailable)?;
            let _guard = crate::regional::device_session_view().await.map_err(|_| unavailable())?;
            let link = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            invite::remote(&link, crate::regional::enabled(), &input).await.map_err(|_| unavailable())?
        } else {
            let (operation, runtime) = self.embedded_runtime().await?;
            runtime.enabled()?;
            operation.invite(&input, &runtime.config).await.map_err(|_| unavailable())?
        };
        match answer {
            Outcome::Accepted(value) => encode(value),
            Outcome::Invalid(msg) => Err(RpcError::validation(msg)),
            Outcome::Denied(msg) => Err(RpcError::forbidden(msg)),
            Outcome::Missing => Err(RpcError::not_found("Channel unavailable")),
            Outcome::PeerDisabled => Err(RpcError::from_code(
                privchat_protocol::ErrorCode::ServiceUnavailable,
                "Direct peer calls unavailable; peer transport must be enabled".into(),
            )),
        }
    }
    pub async fn mutate(
        &self,
        route: &str,
        actor: u64,
        device: &str,
        req: CallMutationRequest,
    ) -> RpcResult<Value> {
        use store::mutation::{self, Mutation, Outcome};
        let input = Mutation { actor, device: device.into(), route: route.into(), req };
        let unavailable = || RpcError::from_code(
            privchat_protocol::ErrorCode::ServiceUnavailable,
            "Call command unavailable".into(),
        );
        let answer = if self.remote_calls() {
            let view = self.call_view()
                .ok_or_else(unavailable)?;
            let _guard = crate::regional::device_session_view().await.map_err(|_| unavailable())?;
            let link = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            mutation::remote(&link, crate::regional::enabled(), &input).await.map_err(|_| unavailable())?
        } else {
            let (operation, runtime) = self.embedded_runtime().await?;
            runtime.enabled()?;
            operation.mutate(&runtime.media(), &input).await.map_err(|_| unavailable())?
        };
        match answer {
            Outcome::Changed(value) => encode(value),
            Outcome::Joined(value) => encode(value),
            Outcome::Invalid(msg) => Err(RpcError::validation(msg)),
            Outcome::Denied(msg) => Err(RpcError::forbidden(msg)),
            Outcome::Missing(msg) => Err(RpcError::not_found(msg)),
        }
    }
    async fn remote_read(&self, actor: u64, call: Option<u64>) -> RpcResult<Option<Lookup>> {
        let unavailable = || RpcError::from_code(
            privchat_protocol::ErrorCode::ServiceUnavailable,
            "Call lookup unavailable".into(),
        );
        if !self.remote_calls() {
            return Ok(None);
        }
        if !self.runtime_capabilities().await?.enabled {
            return Err(unavailable());
        }
        let view = self.call_view()
            .ok_or_else(unavailable)?;
        let _guard = crate::regional::device_session_view().await.map_err(|_| unavailable())?;
        let link = privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        };
        store::reads::remote(&link, crate::regional::enabled(), actor, call)
            .await.map(Some).map_err(|_| unavailable())
    }

    async fn lookup(&self, actor: u64, call: Option<u64>) -> RpcResult<Lookup> {
        if let Some(answer) = self.remote_read(actor, call).await? {
            return Ok(answer);
        }
        let (operation, runtime) = self.embedded_runtime().await?;
        runtime.enabled()?;
        operation.lookup(actor, call).await.map_err(Self::membership_error)
    }

    pub async fn get(&self, actor: u64, id: u64) -> RpcResult<CallSnapshot> {
        let result = self.lookup(actor, Some(id)).await?;
        match result {
            Lookup::Found(call) => Ok(call),
            Lookup::Missing => Err(RpcError::not_found("Call unavailable")),
            Lookup::Denied => Err(RpcError::forbidden("Call unavailable to this user")),
            Lookup::Active(_) => Err(RpcError::internal("Unexpected call list")),
        }
    }

    pub async fn active(&self, actor: u64) -> RpcResult<CallActiveResponse> {
        let Lookup::Active(calls) = self.lookup(actor, None).await? else {
            return Err(RpcError::internal("Unexpected call snapshot"));
        };
        Ok(CallActiveResponse { calls })
    }

    pub async fn sweep(&self) -> RpcResult<()> {
        if self.remote_calls() {
            let unavailable = || RpcError::from_code(
                privchat_protocol::ErrorCode::ServiceUnavailable,
                "Call sweep unavailable".into(),
            );
            // Membership and device changes must be visible before expiry
            // decides who left and reconciles the notification outbox.
            let _view = crate::regional::device_session_view().await.map_err(|_| unavailable())?;
            let view = self.call_view()
                .ok_or_else(unavailable)?;
            let link = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            link.call_sweep(crate::regional::enabled()).await.map_err(|_| unavailable())?;
            return Ok(());
        }
        self.embedded_store().ok_or_else(|| RpcError::internal("Missing embedded call backend"))?.sweep().await.map_err(Self::membership_error)
    }

    fn media(&self) -> store::mutation::Media<'_> {
        store::mutation::Media {
            config: &self.config,
            credentials: &self.credentials,
            turn_secret: &self.turn_secret,
        }
    }
    pub fn room(call: &CallSnapshot) -> String {
        store::mutation::Media::room(call)
    }
    pub fn join_token(&self, call: &CallSnapshot, actor: u64, device: &str, expires: i64) -> RpcResult<String> {
        if call.transport != CallTransport::Livekit {
            return Err(RpcError::forbidden("Peer calls do not receive SFU credentials"));
        }
        self.media().join_token(call, actor, device, expires)
            .map_err(|_| RpcError::internal("Call credential generation failed"))
    }
    pub async fn media_cleanup(
        &self,
        call: &CallSnapshot,
        identity: Option<&str>,
    ) -> RpcResult<()> {
        if call.transport == CallTransport::Webrtc {
            return Ok(());
        }
        let (operation, runtime) = self.embedded_runtime().await?;
        let service = &runtime;
        service.media().cleanup(call, identity).await.map_err(|_| RpcError::internal("LiveKit cleanup failed"))?;
        operation.release().await.map_err(db)?;
        Ok(())
    }
}
