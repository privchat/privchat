//! Shared admission and command journal for embedded and independent Logic.
use super::{now, Replay, Tx};
use crate::call_push::{blocked, members, DeviceClaim, MembershipError, StoredCall};
use anyhow::Result;
use privchat_protocol::rpc::call::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Serialize, Deserialize)]
pub struct Invite {
    pub actor: u64,
    pub device: String,
    pub id: u64,
    pub req: CallInviteRequest,
}
#[derive(Serialize, Deserialize)]
pub enum Outcome {
    Accepted(CallResponse),
    Invalid(String),
    Denied(String),
    Missing,
    PeerDisabled,
}
fn invalid(msg: &str) -> Outcome {
    Outcome::Invalid(msg.into())
}
fn denied(msg: &str) -> Outcome {
    Outcome::Denied(msg.into())
}
pub fn fingerprint(route: &str, body: &Value) -> String {
    // Preserve fingerprints of pre-peer commands when the additive flag is absent/false.
    let mut body = body.clone();
    if body.get("supports_peer").and_then(Value::as_bool) == Some(false) {
        body.as_object_mut().unwrap().remove("supports_peer");
    }
    hex::encode(Sha256::digest(format!("{route}:{body}")))
}
pub async fn execute(tx: &mut Tx<'_>, input: &Invite, config: &super::config::CallConfig) -> Result<Outcome> {
    anyhow::ensure!(config.enabled, "calls disabled");
    let limit = match input.req.media_kind {
        CallMediaKind::Audio => config.audio_participant_limit,
        CallMediaKind::Video => config.video_participant_limit,
    };
    let actor = input.actor;
    let device = input.device.as_str();
    let req = &input.req;
    let key = &req.command_id;
    if device.is_empty()
        || device.len() > 256
        || key.trim().is_empty()
        || key.len() > 128
        || [actor, input.id, req.channel_id]
            .iter()
            .any(|&id| id == 0 || id > i64::MAX as u64)
    {
        return Ok(invalid("Invalid call identity or command_id"));
    }
    super::lock_command(tx, actor, device, key).await?;
    let fingerprint = fingerprint("invite", &serde_json::to_value(req)?);
    let replay = match super::replay(tx, actor, device, key).await? {
        Replay::Peer => return Ok(invalid("command_id already used by peer signalling")),
        Replay::Control(old, _) if old != fingerprint => {
            return Ok(invalid("command_id reused with a different request"))
        }
        Replay::Control(_, v) => Some(v),
        Replay::New => None,
    };
    let (kind, members) = match members(tx, req.channel_id).await {
        Ok(m) => m,
        Err(MembershipError::Missing) => return Ok(Outcome::Missing),
        Err(MembershipError::Unsupported) => {
            return Ok(invalid("Calls require a direct or group channel"))
        }
        Err(MembershipError::Database(e)) => return Err(e.into()),
    };
    match members.get(&actor) {
        None => return Ok(denied("Not a channel member")),
        Some((_, true)) => return Ok(denied("Member cannot initiate calls")),
        _ => (),
    }
    if let Some(value) = replay {
        return Ok(Outcome::Accepted(serde_json::from_value(value)?));
    }
    if kind == 0 && !config.peer.enabled {
        return Ok(Outcome::PeerDisabled);
    }
    let transport = if kind == 0 {
        CallTransport::Webrtc
    } else {
        CallTransport::Livekit
    };
    if transport == CallTransport::Webrtc && !req.supports_peer {
        return Ok(invalid("This direct call requires a peer-capable client"));
    }
    if transport == CallTransport::Livekit && config.livekit_url.is_empty() {
        return Ok(invalid("LiveKit is unavailable for this call"));
    }
    let mut targets: BTreeSet<u64> = if req.invitee_ids.is_empty() {
        members.keys().copied().collect()
    } else {
        req.invitee_ids.iter().copied().collect()
    };
    targets.remove(&actor);
    if targets.is_empty() || targets.len() + 1 > limit as usize {
        return Ok(invalid("Invitee count exceeds call limit or is empty"));
    }
    for &target in &targets {
        if !members.contains_key(&target) {
            return Ok(denied("Invitee is not a channel member"));
        }
        if blocked(tx, actor, target).await? {
            return Ok(denied("Call blocked by contact policy"));
        }
    }
    // Cross-call busy arbitration uses a deterministic per-user lock order.
    let all: BTreeSet<_> = targets.iter().copied().chain([actor]).collect();
    for user in &all {
        let busy = super::busy(tx, *user, None).await?;
        if busy {
            return Ok(invalid("User is busy in another call"));
        }
    }
    let id = input.id;
    let timestamp = now();
    let participants = all
        .iter()
        .map(|&user_id| CallParticipant {
            user_id,
            state: if user_id == actor {
                CallParticipantState::Joined
            } else {
                CallParticipantState::Invited
            },
        })
        .collect();
    let stored = StoredCall {
        peer_revision: 0,
        peer_answered: false,
        peer_seq: 0,
        call: CallSnapshot {
            transport,
            call_id: id,
            channel_id: req.channel_id,
            initiator_id: actor,
            media_kind: req.media_kind,
            state: CallState::Ringing,
            end_reason: None,
            version: 1,
            created_at_ms: timestamp,
            answered_at_ms: None,
            ended_at_ms: None,
            expires_at_ms: timestamp + i64::from(config.ringing_timeout_seconds) * 1000,
            participants,
        },
        channel_type: kind,
        claims: BTreeMap::from([(
            actor,
            DeviceClaim {
                device: device.into(),
                lease_until: timestamp + i64::from(config.heartbeat_lease_seconds) * 1000,
            },
        )]),
    };

    sqlx::query("INSERT INTO privchat_calls(call_id,channel_id,state,document,updated_at) VALUES($1,$2,'ringing',$3,$4)")
.bind(id as i64).bind(req.channel_id as i64).bind(sqlx::types::Json(&stored)).bind(timestamp).execute(&mut **tx).await?;
    super::save_effects(tx, &stored, true).await?;
    let response = CallResponse { call: stored.call };
    super::record(
        tx,
        actor,
        device,
        key,
        &fingerprint,
        &serde_json::to_value(&response)?,
    )
    .await?;
    Ok(Outcome::Accepted(response))
}
#[cfg(feature = "directory-link")]
mod wire {
    use super::*;
    use anyhow::ensure;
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
    pub(crate) async fn serve(tx: &mut Tx<'_>, data: &[u8], regional: bool, local: &crate::call_store::config::CallConfig) -> Result<Vec<u8>> {
        let (nonce, mode, input): (Uuid, bool, Invite) = codec().deserialize(data)?;
        ensure!(mode == regional, "invalid invite mode");
        let config = crate::call_store::mutation::runtime(tx, local).await?;
        // Reject unavailable media credentials before journaling the invitation.
        crate::call_store::mutation::credentials(&config)?;
        let result = execute(tx, &input, &config).await?;
        Ok(codec().serialize(&(nonce, mode, result))?)
    }
    pub async fn remote(link: &Remote<'_>, regional: bool, input: &Invite) -> Result<Outcome> {
        let nonce = Uuid::new_v4();
        let data = codec().serialize(&(nonce, regional, input))?;
        let reply = link.call_invite(&data, regional).await?;
        let (echo, mode, outcome): (Uuid, bool, Outcome) = codec().deserialize(&reply)?;
        ensure!(nonce == echo && regional == mode, "invite reply mismatch");
        if let Outcome::Accepted(r) = &outcome {
            ensure!(
                r.call.call_id > 0
                    && r.call.initiator_id == input.actor
                    && r.call.channel_id == input.req.channel_id
                    && r.call.media_kind == input.req.media_kind,
                "invite snapshot mismatch"
            );
        }
        Ok(outcome)
    }
}
#[cfg(feature = "directory-link")]
pub use wire::remote;
#[cfg(feature = "directory-link")]
pub(crate) use wire::serve;
