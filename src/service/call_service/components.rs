//! Server-owned component configuration. Public views are constructed by allowlist.
use super::*;
use crate::error::ServerError;

// Shared by every call creator and service update, across processes using this database.
pub use store::CONFIG_LOCK;

use store::rtc::{self, Failure, Request};
pub use store::rtc::{RtcSettings, UpdateRtcSettings};

fn unavailable() -> ServerError {
    ServerError::ServiceUnavailable("Component configuration unavailable".into())
}
fn error(failure: Failure) -> ServerError {
    match failure {
        Failure::Conflict(message) => ServerError::Duplicate(message),
        Failure::Invalid(message) => ServerError::Validation(message),
        Failure::Unavailable => unavailable(),
    }
}

impl CallService {
    /// Expire durable leases even without credentials; false forbids worker media dispatch.
    pub async fn sweep_for_worker(&self) -> RpcResult<bool> {
        if std::env::var("PRIVCHAT_REMOTE_CALL_EFFECTS").as_deref() == Ok("1")
            && std::env::var("PRIVCHAT_REMOTE_CALL_SWEEP").as_deref() == Ok("1")
        {
            self.sweep().await?;
            return Ok(true);
        }
        match self.runtime().await {
            Ok(runtime) => {
                runtime.sweep().await?;
                Ok(true)
            }
            Err(_) => {
                tracing::warn!("Call runtime unavailable; expiring durable leases only");
                // Managed fields never change timeout policy. sweep only writes durable state
                // and pending effects; it never sends requests to this base service's SFU.
                self.sweep().await?;
                Ok(false)
            }
        }
    }

    pub async fn runtime_in(&self, tx: &mut Transaction<'_, Postgres>) -> RpcResult<Self> {
        self.runtime_revision_in(tx)
            .await
            .map(|(runtime, _)| runtime)
    }

    pub(super) async fn runtime_revision_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> RpcResult<(Self, Option<String>)> {
        store::lock_runtime(tx).await.map_err(db)?;
        let (revision, settings, managed) = rtc::current(tx, &self.config)
            .await
            .map_err(error)
            .map_err(RpcError::from)?;
        if !managed {
            return Ok((self.clone(), None));
        }
        // Enforce the deploy-owned boundary on old persisted rows too, before resolving any value.
        settings.validate_references(&self.config).map_err(|_| {
            RpcError::from_code(
                privchat_protocol::ErrorCode::ServiceUnavailable,
                "RTC runtime configuration unavailable".into(),
            )
        })?;
        let mut config = self.config.clone();
        settings.apply(&mut config);
        Self::from_environment(self.pool.clone(), config)
            .map(|mut runtime| {
                runtime.push_directory = self.push_directory.clone();
                (runtime, Some(revision))
            })
            .map_err(|_| {
                RpcError::from_code(
                    privchat_protocol::ErrorCode::ServiceUnavailable,
                    "RTC runtime credentials unavailable".into(),
                )
            })
    }
    pub async fn runtime(&self) -> RpcResult<Self> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let runtime = self.runtime_in(&mut tx).await?;
        tx.commit().await.map_err(db)?;
        Ok(runtime)
    }
    pub async fn runtime_capabilities(&self) -> RpcResult<CallCapabilitiesResponse> {
        match std::env::var("PRIVCHAT_REMOTE_RTC") {
            Ok(v) if v == "1" => (),
            Ok(v) if v == "0" => return Ok(self.runtime().await?.capabilities()),
            Err(std::env::VarError::NotPresent) => return Ok(self.runtime().await?.capabilities()),
            _ => return Err(unavailable().into()),
        }
        let view = self
            .push_directory
            .as_ref()
            .and_then(|manager| manager.session_reader.get())
            .ok_or_else(unavailable)?;
        let _guard = crate::regional::device_session_view()
            .await
            .map_err(|_| unavailable())?;
        let link = privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        };
        rtc::remote_capabilities(&link, crate::regional::enabled())
            .await
            .map_err(|_| unavailable().into())
    }

    async fn rtc_command(&self, request: Request) -> Result<Value, ServerError> {
        let result = match std::env::var("PRIVCHAT_REMOTE_RTC") {
            Ok(v) if v == "1" => {
                let view = self
                    .push_directory
                    .as_ref()
                    .and_then(|manager| manager.session_reader.get())
                    .ok_or_else(unavailable)?;
                let _guard = crate::regional::device_session_view()
                    .await
                    .map_err(|_| unavailable())?;
                let link = privchat_internal::directory_link::moderation::Remote {
                    view,
                    trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
                };
                rtc::remote(&link, crate::regional::enabled(), &request)
                    .await
                    .map_err(|_| unavailable())?
            }
            Ok(v) if v != "0" => return Err(unavailable()),
            Err(std::env::VarError::NotUnicode(_)) => return Err(unavailable()),
            _ => {
                let mut tx = self.pool.begin().await.map_err(|_| unavailable())?;
                let answer = rtc::execute(&mut tx, &self.config, request, true)
                    .await
                    .map_err(error)?;
                tx.commit().await.map_err(|_| unavailable())?;
                Ok(answer)
            }
        };
        Ok(result.map_err(error)?.into_json())
    }
    pub async fn component_view(&self, privileged: bool) -> Result<Value, ServerError> {
        self.rtc_command(if privileged {
            Request::Admin
        } else {
            Request::Public
        })
        .await
    }
    pub async fn update_rtc(&self, request: UpdateRtcSettings) -> Result<Value, ServerError> {
        self.rtc_command(Request::Update(request)).await
    }
}

#[cfg(test)]
use store::config::valid_managed_url;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_url_requires_wss_or_explicit_loopback_ws() {
        for raw in [
            "wss://rtc.example.com",
            "wss://rtc.example.com:443/rtc",
            "wss://[::1]:443",
            "ws://127.0.0.1:56780",
            "ws://localhost:80",
            "ws://[::1]:56780",
        ] {
            assert!(valid_managed_url(raw), "{raw}");
        }
        for raw in [
            "",
            "ws://external.example.com",
            "ws://192.168.1.1:80",
            "ws://127.0.0.1",
            "ws://localhost",
            "ws://127.1:80",
            "ws://2130706433:80",
            "ws://localhost.evil:80",
            "http://rtc.example.com",
            "wss://",
            "wss://rtc:0",
            "wss://rtc:99999",
            "wss://rtc:abc",
            "wss://rtc:",
            "wss://user:pass@rtc",
            "wss://@rtc",
            "wss://rtc?token=x",
            "wss://rtc/#fragment",
            "wss://rtc/\n",
            "wss://rtc/\u{7f}",
            "wss://rtc\\path",
            "wss://bad_host",
            "wss://rtc.",
        ] {
            assert!(!valid_managed_url(raw), "{raw:?}");
        }
    }

    #[test]
    fn disabled_settings_allow_blank_or_unresolved_but_not_malformed_fields() {
        let local = CallConfig {
            api_key_env: format!("UNSET_ALLOWED_KEY_{}", uuid::Uuid::new_v4().simple()),
            api_secret_env: format!("UNSET_ALLOWED_SECRET_{}", uuid::Uuid::new_v4().simple()),
            ..Default::default()
        };
        let mut settings = RtcSettings {
            enabled: false,
            livekit_url: String::new(),
            api_key_env: String::new(),
            api_secret_env: String::new(),
        };
        settings.validate(&local).unwrap();
        settings.enabled = true;
        settings.validate(&local).unwrap(); // Full CallConfig rejects this only if peer is also disabled.
        settings.enabled = false;
        settings.livekit_url = "wss://rtc.example.invalid".into();
        settings.api_key_env = local.api_key_env.clone();
        settings.api_secret_env = local.api_secret_env.clone();
        settings.validate(&local).unwrap();
        settings.enabled = true;
        assert!(settings.validate(&local).is_err());
        settings.enabled = false;
        settings.api_key_env = "not-an-env-name".into();
        assert!(settings.validate(&local).is_err());
        settings.api_key_env.clear();
        settings.livekit_url = "ws://external.example.invalid".into();
        assert!(settings.validate(&local).is_err());
        settings.livekit_url = "   ".into();
        assert!(settings.validate(&local).is_err());
    }

    #[test]
    fn enabled_peer_only_settings_do_not_require_livekit_dependencies() {
        let local = CallConfig {
            api_key_env: format!("UNSET_ALLOWED_KEY_{}", uuid::Uuid::new_v4().simple()),
            api_secret_env: format!("UNSET_ALLOWED_SECRET_{}", uuid::Uuid::new_v4().simple()),
            ..Default::default()
        };
        let mut settings = RtcSettings {
            enabled: true,
            livekit_url: String::new(),
            api_key_env: String::new(),
            api_secret_env: String::new(),
        };
        settings.validate(&local).unwrap();
        settings.api_key_env = local.api_key_env.clone();
        settings.api_secret_env = local.api_secret_env.clone();
        settings.validate(&local).unwrap();
        settings.livekit_url = "wss://rtc.example.invalid".into();
        assert!(
            settings.validate(&local).is_err(),
            "an enabled SFU must resolve its credential refs"
        );
        settings.api_key_env.clear();
        settings.api_secret_env.clear();
        assert!(
            settings.validate(&local).is_err(),
            "an enabled SFU must have credential refs"
        );
    }
}
