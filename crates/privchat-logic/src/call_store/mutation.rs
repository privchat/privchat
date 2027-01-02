//! Device-bound call transitions and media grants. Requests never contain signing keys.
use super::{config::CallConfig, now, Replay, Tx};
use crate::call_push::{blocked, members, DeviceClaim, MembershipError, StoredCall};
use anyhow::{anyhow, ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use hmac::{Hmac, Mac};
use privchat_protocol::rpc::call::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha1::Sha1;

#[derive(Serialize, Deserialize)]
pub struct Mutation {
    pub actor: u64,
    pub device: String,
    pub route: String,
    pub req: CallMutationRequest,
}
#[derive(Serialize, Deserialize)]
pub enum Outcome {
    Changed(CallResponse),
    Joined(CallJoinResponse),
    Invalid(String),
    Denied(String),
    Missing(String),
}
fn invalid(s: &str) -> Outcome {
    Outcome::Invalid(s.into())
}
fn denied(s: &str) -> Outcome {
    Outcome::Denied(s.into())
}
fn decode(route: &str, value: Value) -> Result<Outcome> {
    Ok(if route == "join" {
        Outcome::Joined(serde_json::from_value(value)?)
    } else {
        Outcome::Changed(serde_json::from_value(value)?)
    })
}
pub struct Media<'a> {
    pub config: &'a CallConfig,
    pub credentials: &'a Option<(String, String)>,
    pub turn_secret: &'a Option<String>,
}
impl Media<'_> {
    pub(super) fn peer_config(&self, call: &CallSnapshot, actor: u64) -> Result<CallPeerConfig> {
        if !self.config.peer.enabled {
            return Err(anyhow!("Peer transport unavailable"));
        }
        let mut credential_expires_at_ms = 0;
        let mut ice_servers = Vec::new();
        if !self.config.peer.stun_urls.is_empty() {
            ice_servers.push(CallIceServer {
                urls: self.config.peer.stun_urls.clone(),
                username: None,
                credential: None,
            });
        }
        if self.config.peer.allow_turn {
            let secret = self
                .turn_secret
                .as_ref()
                .ok_or_else(|| anyhow!("TURN unavailable"))?;
            let expires = now() / 1000 + i64::from(self.config.peer.credential_ttl_seconds);
            let username = format!("{expires}:{}:{actor}", call.call_id);
            let mut mac = Hmac::<Sha1>::new_from_slice(secret.as_bytes())
                .map_err(|_| anyhow!("TURN credential failure"))?;
            mac.update(username.as_bytes());
            let credential = STANDARD.encode(mac.finalize().into_bytes());
            ice_servers.push(CallIceServer {
                urls: self.config.peer.turn_urls.clone(),
                username: Some(username),
                credential: Some(credential),
            });
            credential_expires_at_ms = expires * 1000;
        }
        Ok(CallPeerConfig {
            self_user_id: actor,
            peer_user_id: call
                .participants
                .iter()
                .find(|p| p.user_id != actor)
                .ok_or_else(|| anyhow!("Peer missing"))?
                .user_id,
            offerer: actor == call.initiator_id,
            ice_servers,
            credential_expires_at_ms,
        })
    }

    pub fn room(call: &CallSnapshot) -> String {
        format!("pc-{}-{}", call.channel_id, call.call_id)
    }
    fn identity(&self, call: u64, actor: u64, device: &str) -> String {
        super::identity(call, actor, device)
    }
    fn token(&self, claims: Value) -> Result<String> {
        let (_, secret) = self
            .credentials
            .as_ref()
            .ok_or_else(|| anyhow!("LiveKit unavailable"))?;
        jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
        )
        .map_err(|_| anyhow!("Call credential generation failed"))
    }
    pub async fn cleanup(&self, call: &CallSnapshot, identity: Option<&str>) -> Result<()> {
        if call.transport == CallTransport::Webrtc {
            return Ok(());
        }
        let (key, _) = self
            .credentials
            .as_ref()
            .ok_or_else(|| anyhow!("LiveKit unavailable"))?;
        let grant = if identity.is_some() {
            json!({"roomAdmin":true,"room":Self::room(call)})
        } else {
            json!({"roomCreate":true})
        };
        let token =
            self.token(json!({"iss":key,"nbf":now()/1000-5,"exp":now()/1000+60,"video":grant}))?;
        let method = if identity.is_some() {
            "RemoveParticipant"
        } else {
            "DeleteRoom"
        };
        let mut base = url::Url::parse(&self.config.livekit_url)
            .map_err(|_| anyhow!("Invalid LiveKit URL"))?;
        let scheme = if base.scheme() == "wss" {
            "https"
        } else {
            "http"
        };
        base.set_scheme(scheme)
            .map_err(|_| anyhow!("Invalid LiveKit URL"))?;
        base.set_path(&format!("/twirp/livekit.RoomService/{method}"));
        let body = match identity {
            Some(id) => json!({"room":Self::room(call),"identity":id}),
            None => json!({"room":Self::room(call)}),
        };
        let response = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?
            .post(base)
            .timeout(std::time::Duration::from_secs(5))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .map_err(|_| anyhow!("LiveKit cleanup unavailable"))?;
        if response.status().is_success() {
            return Ok(());
        }
        // Only Twirp not_found is an idempotent success, not every HTTP 404.
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if body.get("code").and_then(Value::as_str) == Some("not_found") {
            Ok(())
        } else {
            Err(anyhow!("LiveKit cleanup rejected"))
        }
    }
    pub fn join_token(
        &self,
        call: &CallSnapshot,
        actor: u64,
        device: &str,
        expires: i64,
    ) -> Result<String> {
        if call.transport != CallTransport::Livekit {
            return Err(anyhow!("Peer calls do not receive SFU credentials",));
        }
        let (key, _) = self
            .credentials
            .as_ref()
            .ok_or_else(|| anyhow!("LiveKit unavailable"))?;
        let sources = if call.media_kind == CallMediaKind::Audio {
            vec!["microphone"]
        } else {
            vec!["microphone", "camera"]
        };
        self.token(json!({"iss":key,"sub":self.identity(call.call_id,actor,device),"nbf":now()/1000-5,"exp":expires/1000,
            "video":{"roomJoin":true,"room":Self::room(call),"canSubscribe":true,"canPublish":true,"canPublishData":false,"canPublishSources":sources}}))
    }
}
pub async fn execute(tx: &mut Tx<'_>, service: &Media<'_>, input: &Mutation) -> Result<Outcome> {
    let actor = input.actor;
    let device = input.device.as_str();
    let req = &input.req;
    let route = input.route.as_str();
    let key = &req.command_id;
    if !matches!(
        route,
        "join" | "heartbeat" | "reject" | "cancel" | "leave" | "end"
    ) || device.is_empty()
        || device.len() > 256
        || key.trim().is_empty()
        || key.len() > 128
        || [actor, req.call_id]
            .iter()
            .any(|&id| id == 0 || id > i64::MAX as u64)
    {
        return Ok(invalid("Invalid call operation, identity or command_id"));
    }
    super::lock_command(tx, actor, device, key).await?;
    let fingerprint = super::invite::fingerprint(route, &serde_json::to_value(req)?);
    let replay = match super::replay(tx, actor, device, key).await? {
        Replay::Peer => return Ok(invalid("command_id already used by peer signalling")),
        Replay::Control(old, _) if old != fingerprint => {
            return Ok(invalid("command_id reused with a different request"))
        }
        Replay::Control(_, v) => Some(v),
        Replay::New => None,
    };
    let Some(document) = super::load(tx, req.call_id).await? else {
        return Ok(Outcome::Missing("Call unavailable".into()));
    };
    let mut stored: StoredCall = serde_json::from_value(document)?;
    ensure!(
        stored.call.call_id == req.call_id,
        "invalid stored call identity"
    );
    let (_, members) = match members(tx, stored.call.channel_id).await {
        Ok(m) => m,
        Err(MembershipError::Missing) => return Ok(Outcome::Missing("Channel unavailable".into())),
        Err(MembershipError::Unsupported) => {
            return Ok(invalid("Calls require a direct or group channel"))
        }
        Err(MembershipError::Database(e)) => return Err(e.into()),
    };
    let Some(&(role, muted)) = members.get(&actor) else {
        return Ok(denied("Not a channel member"));
    };
    let Some(position) = stored
        .call
        .participants
        .iter()
        .position(|p| p.user_id == actor)
    else {
        return Ok(denied("Not invited to call"));
    };
    if route == "join" && stored.call.transport == CallTransport::Webrtc && !req.supports_peer {
        return Ok(invalid("This direct call requires a peer-capable client"));
    }
    if let Some(mut response) = replay {
        if route == "join" {
            // Replayed credentials require the whole call to remain live, not
            // just this device's lease. The peer may have expired since acceptance.
            super::expire_with_members(tx, &mut stored, &members).await?;
            if stored.call.state == CallState::Ended
                || (stored.call.state == CallState::Ringing && stored.call.expires_at_ms <= now())
                || muted
                || stored
                    .claims
                    .get(&actor)
                    .is_none_or(|c| c.device != device || c.lease_until <= now())
                || stored.call.participants[position].state != CallParticipantState::Joined
            {
                return Ok(denied("Call credential no longer authorized"));
            }
            for peer in &stored.call.participants {
                if peer.user_id != actor && peer.state == CallParticipantState::Joined {
                    if blocked(tx, actor, peer.user_id).await? {
                        return Ok(denied("Call blocked by contact policy"));
                    }
                }
            }
            if stored.call.transport == CallTransport::Webrtc && !service.config.peer.allow_turn {
                // A policy change must also suppress credentials cached by an older command.
                response["peer"] = serde_json::to_value(service.peer_config(&stored.call, actor)?)?;
            }
        }

        return decode(route, response);
    }
    super::expire_with_members(tx, &mut stored, &members).await?;
    if stored.call.state == CallState::Ended {
        return Ok(invalid("Call has ended; reconcile using call/get"));
    }
    let participant = &stored.call.participants[position];
    let owns = stored
        .claims
        .get(&actor)
        .is_some_and(|c| c.device == device);
    let claimed_elsewhere = stored
        .claims
        .get(&actor)
        .is_some_and(|c| c.device != device);
    let mut notify = true;
    match route {
        "join" => {
            if muted {
                return Ok(denied("Member cannot join calls"));
            }
            if claimed_elsewhere {
                return Ok(denied("Call accepted on another device"));
            }
            // Joining an already active SFU call on the claiming device only
            // renews its lease and media credentials, not its membership.
            if owns
                && participant.state == CallParticipantState::Joined
                && stored.call.state == CallState::Active
                && stored.call.transport == CallTransport::Livekit
            {
                notify = false;
            }
            if matches!(
                participant.state,
                CallParticipantState::Left | CallParticipantState::Rejected
            ) {
                // A late join may have expired this invitation above. Persist
                // its released occupancy and notification even though admission fails.

                return Ok(denied("Participant already left or rejected"));
            }
            let busy = super::busy(tx, actor, Some(req.call_id)).await?;
            if busy {
                return Ok(invalid("User is busy in another call"));
            }
            for peer in &stored.call.participants {
                if peer.user_id != actor
                    && matches!(
                        peer.state,
                        CallParticipantState::Joined | CallParticipantState::Invited
                    )
                {
                    if blocked(tx, actor, peer.user_id).await? {
                        return Ok(denied("Call blocked by contact policy"));
                    }
                }
            }
            // Occupancy/contact locks may have waited beyond the deadline
            // checked above. Decide acceptance against the clock at the grant.
            if stored.call.expires_at_ms <= now()
                && (stored.call.state == CallState::Ringing
                    || stored.call.participants[position].state == CallParticipantState::Invited)
            {
                super::expire_with_members(tx, &mut stored, &members).await?;

                return Ok(invalid("Call invitation expired; reconcile using call/get"));
            }
            stored.call.participants[position].state = CallParticipantState::Joined;
            stored.claims.insert(
                actor,
                DeviceClaim {
                    device: device.into(),
                    lease_until: now() + i64::from(service.config.heartbeat_lease_seconds) * 1000,
                },
            );
            if actor != stored.call.initiator_id && stored.call.state == CallState::Ringing {
                stored.call.state = CallState::Active;
                stored.call.answered_at_ms = Some(now());
            }
        }
        "heartbeat" => {
            if !owns || participant.state != CallParticipantState::Joined {
                return Ok(denied("Only the accepting device can heartbeat"));
            }
            stored.claims.get_mut(&actor).unwrap().lease_until =
                now() + i64::from(service.config.heartbeat_lease_seconds) * 1000;
            notify = false;
        }
        "reject" => {
            if actor == stored.call.initiator_id
                || participant.state != CallParticipantState::Invited
            {
                return Ok(invalid("Only an unanswered invite can be rejected"));
            }
            stored.call.participants[position].state = CallParticipantState::Rejected;
            if stored.channel_type == 0
                || !stored
                    .call
                    .participants
                    .iter()
                    .any(|p| p.state == CallParticipantState::Invited)
                    && stored.call.state == CallState::Ringing
            {
                super::finish(&mut stored, CallEndReason::Rejected);
            }
        }
        "cancel" => {
            if actor != stored.call.initiator_id || !owns || stored.call.state != CallState::Ringing
            {
                return Ok(denied("Only the initiating device can cancel ringing"));
            }
            super::finish(&mut stored, CallEndReason::Cancelled);
        }
        "leave" | "end" => {
            if !owns || participant.state != CallParticipantState::Joined {
                return Ok(denied("Only the accepting device may leave or end"));
            }
            if route == "end"
                && stored.channel_type == 1
                && actor != stored.call.initiator_id
                && role > 1
            {
                return Ok(denied("Only initiator or group administrator may end"));
            }
            stored.call.participants[position].state = CallParticipantState::Left;
            if route == "end"
                || stored.channel_type == 0
                || !stored
                    .call
                    .participants
                    .iter()
                    .any(|p| p.state == CallParticipantState::Joined)
            {
                super::finish(&mut stored, CallEndReason::Normal);
            } else {
                super::effect(
                    tx,
                    &stored.call,
                    "remove_participant",
                    json!({"identity":service.identity(stored.call.call_id,actor,device)}),
                )
                .await?;
            }
        }
        _ => return Ok(invalid("Unknown call operation")),
    }
    if notify {
        stored.call.version += 1;
    }
    let response = if route == "join" {
        let expires = now() + i64::from(service.config.token_ttl_seconds) * 1000;
        let peer = if stored.call.transport == CallTransport::Webrtc {
            Some(service.peer_config(&stored.call, actor)?)
        } else {
            None
        };
        serde_json::to_value(CallJoinResponse {
            call: stored.call.clone(),
            url: if peer.is_none() {
                service.config.livekit_url.clone()
            } else {
                String::new()
            },
            token: if peer.is_none() {
                service.join_token(&stored.call, actor, device, expires)?
            } else {
                String::new()
            },
            expires_at_ms: if peer.is_none() { expires } else { 0 },
            peer,
        })?
    } else {
        serde_json::to_value(CallResponse {
            call: stored.call.clone(),
        })?
    };

    let updated = sqlx::query(
        "UPDATE privchat_calls SET state=$2,document=$3,updated_at=$4 WHERE call_id=$1",
    )
    .bind(req.call_id as i64)
    .bind(super::state_name(&stored.call.state))
    .bind(sqlx::types::Json(&stored))
    .bind(now())
    .execute(&mut **tx)
    .await?;
    ensure!(updated.rows_affected() == 1, "missing locked call");
    super::save_effects(tx, &stored, notify).await?;
    super::record(tx, actor, device, key, &fingerprint, &response).await?;
    decode(route, response)
}
#[cfg(feature = "directory-link")]
mod wire;
#[cfg(feature = "directory-link")]
pub use wire::remote;
#[cfg(feature = "directory-link")]
pub(crate) use wire::{credentials, runtime, serve};
