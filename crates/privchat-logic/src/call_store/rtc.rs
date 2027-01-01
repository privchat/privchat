//! Public RTC discovery and operator-only configuration with revision checks.
use super::{
    config::{valid_env_name, valid_managed_url, CallConfig},
    Tx,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RtcSettings {
    pub enabled: bool,
    pub livekit_url: String,
    pub api_key_env: String,
    pub api_secret_env: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateRtcSettings {
    pub expected_revision: String,
    pub settings: RtcSettings,
}

impl RtcSettings {
    fn local(config: &CallConfig) -> Self {
        Self {
            enabled: config.enabled,
            livekit_url: config.livekit_url.clone(),
            api_key_env: config.api_key_env.clone(),
            api_secret_env: config.api_secret_env.clone(),
        }
    }
    pub fn apply(&self, config: &mut CallConfig) {
        config.enabled = self.enabled;
        config.livekit_url = self.livekit_url.clone();
        config.api_key_env = self.api_key_env.clone();
        config.api_secret_env = self.api_secret_env.clone();
    }
    pub fn validate(&self, local: &CallConfig) -> Result<(), Failure> {
        let invalid = || Failure::Invalid("Invalid RTC URL or environment reference".into());
        if !self.livekit_url.is_empty() && !valid_managed_url(&self.livekit_url) {
            return Err(invalid());
        }
        self.validate_references(local)
    }
    pub fn validate_references(&self, local: &CallConfig) -> Result<(), Failure> {
        let invalid =
            || Failure::Invalid("RTC environment reference is not allowed for this role".into());
        // These role-specific names come only from deploy-owned config, never from settings.
        // Peer-only calls need no SFU. Full transport/TURN validation remains in CallConfig.
        let needs_livekit = self.enabled && !self.livekit_url.is_empty();
        for (name, allowed) in [
            (&self.api_key_env, &local.api_key_env),
            (&self.api_secret_env, &local.api_secret_env),
        ] {
            if name.is_empty() && !needs_livekit {
                continue;
            }
            if !valid_env_name(name) || name != allowed {
                return Err(invalid());
            }
            if needs_livekit && !std::env::var(name).is_ok_and(|v| !v.trim().is_empty()) {
                return Err(Failure::Invalid(
                    "RTC credential environment unavailable".into(),
                ));
            }
        }
        Ok(())
    }
}

fn safe_url(raw: &str) -> String {
    url::Url::parse(raw)
        .ok()
        .filter(|u| {
            matches!(u.scheme(), "ws" | "wss")
                && u.host_str().is_some()
                && u.username().is_empty()
                && u.password().is_none()
                && u.query().is_none()
                && u.fragment().is_none()
        })
        .map(|_| raw.to_owned())
        .unwrap_or_default()
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    Public,
    Admin,
    Update(UpdateRtcSettings),
    Capabilities,
}
#[derive(Debug, Serialize, Deserialize)]
pub enum Failure {
    Conflict(String),
    Invalid(String),
    Unavailable,
}
impl From<sqlx::Error> for Failure {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}
#[derive(Serialize, Deserialize)]
pub struct View {
    pub revision: String,
    enabled: bool,
    url: String,
    peer: bool,
    allow_turn: bool,
    admin: Option<(RtcSettings, bool)>,
}
impl View {
    pub fn into_json(self) -> Value {
        let mut view = json!({"schemaVersion":1,"revision":self.revision,"maxAgeSeconds":300,"components":{"rtc":{
        "schemaVersion":1,"enabled":self.enabled,"livekitUrl":self.url,"peerEnabled":self.peer,"allowTurn":self.allow_turn
        }}});
        if let Some((settings, available)) = self.admin {
            view["settings"] = json!(settings);
            view["runtimeAvailable"] = json!(available);
        }
        view
    }
}
pub type Outcome = Result<View, Failure>;
pub async fn current(
    tx: &mut Tx<'_>,
    local: &CallConfig,
) -> Result<(String, RtcSettings, bool), Failure> {
    if let Some((revision, row)) = super::rtc_settings(tx).await? {
        return Ok((
            revision,
            serde_json::from_value(row).map_err(|_| Failure::Unavailable)?,
            true,
        ));
    }
    let bytes = serde_json::to_vec(local).map_err(|_| Failure::Unavailable)?;
    Ok((
        format!("local-{}", hex::encode(Sha256::digest(bytes))),
        RtcSettings::local(local),
        false,
    ))
}

fn ready(local: &CallConfig, settings: &RtcSettings, managed: bool) -> bool {
    if managed && settings.validate(local).is_err() {
        return false;
    }
    let mut config = local.clone();
    settings.apply(&mut config);
    if config.validate().is_err() {
        return false;
    }
    if !config.enabled {
        return true;
    }
    if !managed
        && !config.livekit_url.is_empty()
        && [&config.api_key_env, &config.api_secret_env]
            .iter()
            .any(|key| !std::env::var(key).is_ok_and(|v| !v.trim().is_empty()))
    {
        return false;
    }
    !config.peer.enabled
        || !config.peer.allow_turn
        || std::env::var(&config.peer.turn_secret_env).is_ok_and(|v| v.len() >= 16)
}

pub async fn execute(
    tx: &mut Tx<'_>,
    local: &CallConfig,
    request: Request,
    local_runtime_ready: bool,
) -> Outcome {
    if matches!(request, Request::Capabilities) {
        return Err(Failure::Unavailable);
    }
    let privileged = !matches!(request, Request::Public);
    if matches!(request, Request::Update(_)) {
        if !super::try_lock_config(tx).await? {
            return Err(Failure::Conflict(
                "RTC configuration busy; retry after reading current revision".into(),
            ));
        }
    } else {
        super::lock_runtime(tx).await?;
    }
    let (mut revision, mut settings, managed) = current(tx, local).await?;
    let available = if let Request::Update(update) = request {
        if update.expected_revision != revision {
            return Err(Failure::Conflict(
                "RTC configuration revision conflict".into(),
            ));
        }
        update.settings.validate(local)?;
        if !ready(local, &update.settings, true) {
            return Err(Failure::Invalid(
                "RTC runtime configuration unavailable".into(),
            ));
        }
        if super::rtc_busy(tx, update.settings.enabled).await? {
            return Err(Failure::Conflict(
                "RTC configuration cannot change while calls or required call effects are active"
                    .into(),
            ));
        }
        settings = update.settings;
        revision = uuid::Uuid::new_v4().to_string();
        let value = serde_json::to_value(&settings).map_err(|_| Failure::Unavailable)?;
        super::save_rtc(tx, &revision, value).await?;
        true
    } else {
        // Embedded CallService can have explicit in-process credentials.
        (!managed && local_runtime_ready) || ready(local, &settings, managed)
    };
    if !privileged && !available {
        return Err(Failure::Unavailable);
    }
    settings.livekit_url = safe_url(&settings.livekit_url);
    for (name, allowed) in [
        (&mut settings.api_key_env, &local.api_key_env),
        (&mut settings.api_secret_env, &local.api_secret_env),
    ] {
        if !valid_env_name(name) || name != allowed {
            name.clear();
        }
    }
    Ok(View {
        revision,
        enabled: settings.enabled,
        url: settings.livekit_url.clone(),
        peer: settings.enabled && local.peer.enabled,
        allow_turn: local.peer.allow_turn,
        admin: privileged.then_some((settings, available)),
    })
}

#[cfg(feature = "directory-link")]
mod wire;
#[cfg(feature = "directory-link")]
pub use wire::{remote, remote_capabilities};
#[cfg(feature = "directory-link")]
pub(crate) use wire::{public_capabilities, serve};
