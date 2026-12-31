//! Optional call control plane. Secrets are resolved from environment, never serialized.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CallConfig {
    pub push: CallPushSettings,
    pub peer: CallPeerSettings,
    pub enabled: bool,
    pub livekit_url: String,
    pub api_key_env: String,
    pub api_secret_env: String,
    pub token_ttl_seconds: u32,
    pub ringing_timeout_seconds: u32,
    pub heartbeat_lease_seconds: u32,
    pub audio_participant_limit: u32,
    pub video_participant_limit: u32,
}
impl Default for CallConfig {
    fn default() -> Self {
        Self {
            push: CallPushSettings::default(),
            peer: CallPeerSettings::default(),
            enabled: false,
            livekit_url: String::new(),
            api_key_env: "PRIVCHAT_LIVEKIT_API_KEY".into(),
            api_secret_env: "PRIVCHAT_LIVEKIT_API_SECRET".into(),
            token_ttl_seconds: 60,
            ringing_timeout_seconds: 45,
            heartbeat_lease_seconds: 60,
            audio_participant_limit: 16,
            video_participant_limit: 9,
        }
    }
}
impl CallConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        self.peer.validate()?;
        anyhow::ensure!(
            (1..=8).contains(&self.push.max_attempts),
            "call.push.max_attempts must be 1..8"
        );
        if !self.livekit_url.is_empty() || !self.peer.enabled {
            let url = url::Url::parse(&self.livekit_url)?;
            anyhow::ensure!(
                matches!(url.scheme(), "ws" | "wss") && url.host_str().is_some(),
                "call.livekit_url must be ws(s)"
            );
            anyhow::ensure!(
                url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "call URL must not contain credentials, query or fragment"
            );
        }
        anyhow::ensure!(
            (10..=300).contains(&self.token_ttl_seconds),
            "call token TTL must be 10..300 seconds"
        );
        anyhow::ensure!(
            (5..=300).contains(&self.ringing_timeout_seconds),
            "call ringing timeout must be 5..300 seconds"
        );
        anyhow::ensure!(
            (10..=300).contains(&self.heartbeat_lease_seconds),
            "call heartbeat lease must be 10..300 seconds"
        );
        anyhow::ensure!(
            (2..=128).contains(&self.audio_participant_limit)
                && (2..=128).contains(&self.video_participant_limit),
            "call participant limits must be 2..128"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CallPushSettings {
    pub enabled: bool,
    pub max_attempts: u32,
}
impl Default for CallPushSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            max_attempts: 4,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CallPeerSettings {
    pub enabled: bool,
    pub allow_turn: bool,
    pub stun_urls: Vec<String>,
    pub turn_urls: Vec<String>,
    pub turn_secret_env: String,
    pub credential_ttl_seconds: u32,
    pub journal_ttl_seconds: u32,
}
impl Default for CallPeerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_turn: false,
            stun_urls: Vec::new(),
            turn_urls: Vec::new(),
            turn_secret_env: "PRIVCHAT_TURN_SECRET".into(),
            credential_ttl_seconds: 600,
            journal_ttl_seconds: 300,
        }
    }
}
impl CallPeerSettings {
    fn validate(&self) -> anyhow::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if self.allow_turn {
            anyhow::ensure!(
                !self.turn_urls.is_empty(),
                "Enabled TURN requires fallback URLs"
            );
        }
        let turn_urls = if self.allow_turn {
            self.turn_urls.as_slice()
        } else {
            &[]
        };
        anyhow::ensure!(
            self.stun_urls.len() + turn_urls.len() <= 16,
            "Too many ICE URLs"
        );
        for (urls, schemes) in [
            (self.stun_urls.as_slice(), &["stun", "stuns"][..]),
            (turn_urls, &["turn", "turns"][..]),
        ] {
            for raw in urls {
                let (scheme, rest) = raw
                    .split_once(':')
                    .ok_or_else(|| anyhow::anyhow!("Invalid ICE URL"))?;
                anyhow::ensure!(
                    schemes.contains(&scheme)
                        && !rest.is_empty()
                        && raw.len() <= 512
                        && !rest.contains('@')
                        && !rest.contains('#')
                        && !rest.contains('/')
                        && !raw.chars().any(char::is_whitespace),
                    "Invalid ICE URL"
                );
                if let Some((_, query)) = rest.split_once('?') {
                    anyhow::ensure!(
                        schemes.contains(&"turn")
                            && matches!(query, "transport=udp" | "transport=tcp"),
                        "Invalid ICE transport"
                    );
                }
            }
        }
        if self.allow_turn {
            anyhow::ensure!(
                (60..=3600).contains(&self.credential_ttl_seconds),
                "TURN credential TTL must be 60..3600 seconds"
            );
        }
        anyhow::ensure!(
            (60..=900).contains(&self.journal_ttl_seconds),
            "Peer journal TTL must be 60..900 seconds"
        );
        Ok(())
    }
}

pub fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
}

pub fn valid_managed_url(raw: &str) -> bool {
    // Match the application's HTTPS-equivalent policy without DNS-based loopback guesses.
    if raw.len() > 2048
        || raw.chars().any(|c| c.is_whitespace() || c.is_control())
        || raw.contains(['@', '?', '#', '\\'])
    {
        return false;
    }
    if !raw.starts_with("wss://")
        && !["ws://127.0.0.1:", "ws://localhost:", "ws://[::1]:"]
            .iter()
            .any(|prefix| raw.starts_with(prefix))
    {
        return false;
    }
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    let authority = raw.split_once("://").unwrap().1.split('/').next().unwrap();
    if authority.ends_with(':')
        || url.port() == Some(0)
        || !authority.is_ascii()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    match url.host() {
        Some(url::Host::Domain(host)) => {
            host.len() <= 253
                && host.split('.').all(|label| {
                    !label.is_empty()
                        && label.len() <= 63
                        && label.as_bytes()[0].is_ascii_alphanumeric()
                        && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
        }
        Some(_) => true,
        None => false,
    }
}
