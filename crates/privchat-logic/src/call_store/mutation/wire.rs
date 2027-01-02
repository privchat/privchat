use super::*;
use crate::call_store::{
    config::{valid_env_name, valid_managed_url},
    lock_runtime, rtc_settings,
};
use bincode::Options;
use privchat_internal::directory_link::moderation::Remote;
use uuid::Uuid;

fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(65536)
        .reject_trailing_bytes()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Settings {
    enabled: bool,
    livekit_url: String,
    api_key_env: String,
    api_secret_env: String,
}

// Environment references are pinned by the operator. Never dereference
// names supplied by an RPC or an unverified managed settings row.
fn required(name: &str) -> Result<String> {
    ensure!(valid_env_name(name), "invalid media credential name");
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| anyhow!("media credential unavailable"))
}
type Credentials = (Option<(String, String)>, Option<String>);

pub(crate) fn credentials(config: &CallConfig) -> Result<Credentials> {
    let credentials = if !config.livekit_url.is_empty() {
        Some((
            required(&config.api_key_env)?,
            required(&config.api_secret_env)?,
        ))
    } else {
        None
    };
    let turn_secret = if config.peer.enabled && config.peer.allow_turn {
        let key = required(&config.peer.turn_secret_env)?;
        ensure!(key.len() >= 16, "invalid TURN configuration");
        Some(key)
    } else {
        None
    };
    Ok((credentials, turn_secret))
}

pub(crate) async fn serve(
    tx: &mut Tx<'_>,
    data: &[u8],
    regional: bool,
    local: &CallConfig,
) -> Result<Vec<u8>> {
    let (nonce, mode, input): (Uuid, bool, Mutation) = codec().deserialize(data)?;
    ensure!(mode == regional, "invalid mutation mode");
    let config = runtime(tx, local).await?;
    let (credentials, turn_secret) = credentials(&config)?;
    let media = Media {
        config: &config,
        credentials: &credentials,
        turn_secret: &turn_secret,
    };
    let answer = execute(tx, &media, &input).await?;
    Ok(codec().serialize(&(nonce, mode, answer))?)
}
pub async fn remote(link: &Remote<'_>, regional: bool, input: &Mutation) -> Result<Outcome> {
    let nonce = Uuid::new_v4();
    let request = codec().serialize(&(nonce, regional, input))?;
    let bytes = link.call_mutation(&request, regional).await?;
    let (echo, mode, result): (Uuid, bool, Outcome) = codec().deserialize(&bytes)?;
    ensure!(
        nonce == echo && regional == mode,
        "call command reply mismatch"
    );
    let snapshot = match &result {
        Outcome::Changed(r) => {
            ensure!(input.route != "join", "missing join grant");
            Some(&r.call)
        }
        Outcome::Joined(r) => {
            ensure!(input.route == "join", "unexpected join grant");
            Some(&r.call)
        }
        _ => None,
    };
    if let Some(call) = snapshot {
        ensure!(
            call.call_id == input.req.call_id
                && call.participants.iter().any(|p| p.user_id == input.actor),
            "unexpected call subject"
        );
    }
    Ok(result)
}

pub(crate) async fn runtime(tx: &mut Tx<'_>, local: &CallConfig) -> Result<CallConfig> {
    lock_runtime(tx).await?;
    let mut config = local.clone();
    if let Some((_, row)) = rtc_settings(tx).await? {
        let settings: Settings = serde_json::from_value(row)?;
        ensure!(
            settings.livekit_url.is_empty() || valid_managed_url(&settings.livekit_url),
            "invalid managed RTC URL"
        );
        for (name, pinned) in [
            (&settings.api_key_env, &local.api_key_env),
            (&settings.api_secret_env, &local.api_secret_env),
        ] {
            ensure!(
                (name.is_empty() && settings.livekit_url.is_empty())
                    || (name == pinned && valid_env_name(name)),
                "managed RTC credential reference rejected"
            );
        }
        config.enabled = settings.enabled;
        config.livekit_url = settings.livekit_url;
    }
    ensure!(config.enabled, "calls disabled");
    config.validate()?;
    Ok(config)
}
