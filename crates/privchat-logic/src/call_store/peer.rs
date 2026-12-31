//! Private WebRTC journal. Do not log SDP, ICE or encoded requests.
use crate::call_push::{blocked, members, MembershipError, StoredCall};
use crate::call_store::{self as store, config::CallConfig, now};
use privchat_protocol::rpc::call::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Serialize, Deserialize)]
pub enum Operation {
    Signal(CallPeerSignalRequest),
    Events(CallPeerEventsRequest),
}
#[derive(Serialize, Deserialize)]
pub struct Request {
    pub actor: u64,
    pub device: String,
    pub op: Operation,
}
#[derive(Serialize, Deserialize)]
pub enum Fault {
    Invalid(String),
    Denied(String),
    Missing,
    Storage,
}
impl Fault {
    fn forbidden(message: &str) -> Self {
        Self::Denied(message.into())
    }
    fn validation(message: &str) -> Self {
        Self::Invalid(message.into())
    }
}
impl From<sqlx::Error> for Fault {
    fn from(_: sqlx::Error) -> Self {
        Self::Storage
    }
}
type Result<T> = std::result::Result<T, Fault>;
pub type Outcome = Result<CallPeerEventsResponse>;

pub async fn execute(tx: &mut store::Tx<'_>, config: &CallConfig, req: Request) -> Outcome {
    let Request { actor, device, op } = req;
    let call = match &op {
        Operation::Signal(r) => r.call_id,
        Operation::Events(r) => r.call_id,
    };
    if device.is_empty()
        || device.len() > 256
        || [actor, call]
            .iter()
            .any(|&id| id == 0 || id > i64::MAX as u64)
    {
        return Err(Fault::validation("Invalid peer identity"));
    }
    if !config.enabled || !config.peer.enabled {
        return Err(Fault::forbidden("Peer transport unavailable"));
    }
    match op {
        Operation::Signal(r) => {
            peer_signal(tx, config.peer.journal_ttl_seconds, actor, &device, r).await
        }
        Operation::Events(r) => peer_events(tx, actor, &device, r).await,
    }
}

async fn authorize_peer(
    tx: &mut store::Tx<'_>,
    actor: u64,
    device: &str,
    call: u64,
) -> Result<StoredCall> {
    let row = store::load(tx, call).await?.ok_or(Fault::Missing)?;
    let mut stored: StoredCall = serde_json::from_value(row).map_err(|_| Fault::Storage)?;
    if stored.call.call_id != call {
        return Err(Fault::Storage);
    }
    let (kind, members) = members(tx, stored.call.channel_id)
        .await
        .map_err(|e| match e {
            MembershipError::Missing => Fault::Missing,
            MembershipError::Unsupported => Fault::forbidden("Peer channel unavailable"),
            MembershipError::Database(_) => Fault::Storage,
        })?;
    if kind != 0 {
        return Err(Fault::forbidden("Peer channel unavailable"));
    }
    if !members.contains_key(&actor) {
        return Err(Fault::forbidden("Not a channel member"));
    }
    store::expire_with_members(tx, &mut stored, &members)
        .await
        .map_err(|_| Fault::Storage)?;
    if stored.call.state == CallState::Ended
        || stored.call.transport != CallTransport::Webrtc
        || stored.channel_type != 0
    {
        return Err(Fault::forbidden(
            "Peer signalling unavailable for this call",
        ));
    }
    if !stored
        .claims
        .get(&actor)
        .is_some_and(|c| c.device == device && c.lease_until > now())
        || !stored
            .call
            .participants
            .iter()
            .any(|p| p.user_id == actor && p.state == CallParticipantState::Joined)
    {
        return Err(Fault::forbidden(
            "Only the joined winning device may signal",
        ));
    }
    for peer in &stored.call.participants {
        if peer.user_id != actor {
            if blocked(tx, actor, peer.user_id).await? {
                return Err(Fault::forbidden("Call blocked by contact policy"));
            }
        }
    }
    Ok(stored)
}

async fn peer_rate(
    tx: &mut store::Tx<'_>,
    call: u64,
    actor: u64,
    op: &str,
    limit: i32,
) -> Result<()> {
    let count = store::peer_count(tx, call, actor, op).await?;
    if count > limit {
        return Err(Fault::validation("Peer signalling rate limit; retry later"));
    }
    Ok(())
}

fn peer_event(row: store::PeerEvent) -> Result<CallPeerEvent> {
    Ok(CallPeerEvent {
        seq: row.seq as u64,
        revision: row.revision as u32,
        kind: match row.kind.as_str() {
            "offer" => CallPeerSignalKind::Offer,
            "answer" => CallPeerSignalKind::Answer,
            "ice" => CallPeerSignalKind::Ice,
            _ => return Err(Fault::Storage),
        },
        payload: row.payload,
        from_user_id: row.from_user_id as u64,
    })
}

async fn peer_signal(
    tx: &mut store::Tx<'_>,
    ttl: u32,
    actor: u64,
    device: &str,
    req: CallPeerSignalRequest,
) -> Result<CallPeerEventsResponse> {
    if device.is_empty()
        || device.len() > 256
        || req.command_id.trim().is_empty()
        || req.command_id.len() > 128
        || req.revision == 0
    {
        return Err(Fault::validation("Invalid peer command or revision"));
    }
    let limit = if req.kind == CallPeerSignalKind::Ice {
        8192
    } else {
        65536
    };
    if req.payload.trim().is_empty() || req.payload.len() > limit {
        return Err(Fault::validation(
            "Peer payload empty or exceeds size limit",
        ));
    }
    if req.kind == CallPeerSignalKind::Ice {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Candidate {
            candidate: String,
            sdp_mid: Option<String>,
            sdp_m_line_index: u16,
        }
        let c: Candidate = serde_json::from_str(&req.payload)
            .map_err(|_| Fault::validation("Invalid ICE candidate envelope"))?;
        if c.candidate.len() > 8192
            || c.sdp_mid.as_ref().is_some_and(|s| s.len() > 256)
            || c.sdp_m_line_index > 255
        {
            return Err(Fault::validation("Invalid ICE candidate fields"));
        }
    }
    store::lock_command(tx, actor, device, &req.command_id).await?;
    let mut stored = authorize_peer(tx, actor, device, req.call_id).await?;
    peer_rate(tx, req.call_id, actor, "signal", 60).await?;
    let fingerprint = hex::encode(Sha256::digest(
        serde_json::to_vec(&req).map_err(|_| Fault::validation("Invalid peer command"))?,
    ));
    let existing = store::peer_command(tx, actor, device, &req.command_id).await?;
    if let Some(row) = existing {
        if row.fingerprint != fingerprint || row.call_id != req.call_id as i64 {
            return Err(Fault::validation(
                "command_id reused with a different peer request",
            ));
        }
        if row.expires_at <= now() || req.revision != stored.peer_revision {
            return Err(Fault::validation(
                "Peer replay expired or revision superseded",
            ));
        }
        let event = store::peer_event(tx, req.call_id, row.seq)
            .await?
            .ok_or_else(|| Fault::validation("Peer replay expired"))?;
        let response = CallPeerEventsResponse {
            events: vec![peer_event(event)?],
            next_seq: row.seq as u64,
        };

        return Ok(response);
    }
    // Prevent a peer command from reusing a control-plane command's identity.
    let used = store::control_exists(tx, actor, device, &req.command_id).await?;
    if used {
        return Err(Fault::validation("command_id already used by call control"));
    }
    match req.kind {
        CallPeerSignalKind::Offer => {
            if actor != stored.call.initiator_id
                || stored.peer_revision.checked_add(1) != Some(req.revision)
            {
                return Err(Fault::forbidden(
                    "Only initiator may offer the next revision",
                ));
            }
            stored.peer_revision = req.revision;
            stored.peer_answered = false;
        }
        CallPeerSignalKind::Answer => {
            if actor == stored.call.initiator_id
                || req.revision != stored.peer_revision
                || stored.peer_answered
            {
                return Err(Fault::forbidden(
                    "Answer must match the unanswered live revision",
                ));
            }
            stored.peer_answered = true;
        }
        CallPeerSignalKind::Ice => {
            if req.revision != stored.peer_revision {
                return Err(Fault::validation("ICE must match live revision"));
            }
        }
    }
    if !store::peer_capacity(tx, req.call_id).await? {
        return Err(Fault::validation("Peer journal full; retry after expiry"));
    }
    stored.peer_seq = stored
        .peer_seq
        .checked_add(1)
        .filter(|v| *v <= i64::MAX as u64)
        .ok_or(Fault::Storage)?;
    let expires = now() + i64::from(ttl) * 1000;
    store::append_peer(
        tx,
        actor,
        device,
        &req,
        stored.peer_seq,
        &fingerprint,
        expires,
    )
    .await?;
    let rows = sqlx::query("UPDATE privchat_calls SET document=$2,updated_at=$3 WHERE call_id=$1")
        .bind(req.call_id as i64)
        .bind(sqlx::types::Json(&stored))
        .bind(now())
        .execute(&mut **tx)
        .await?;
    if rows.rows_affected() != 1 {
        return Err(Fault::Storage);
    }
    store::save_effects(tx, &stored, false).await?;
    let response = CallPeerEventsResponse {
        events: vec![CallPeerEvent {
            seq: stored.peer_seq,
            revision: req.revision,
            kind: req.kind,
            payload: req.payload,
            from_user_id: actor,
        }],
        next_seq: stored.peer_seq,
    };

    Ok(response)
}

async fn peer_events(
    tx: &mut store::Tx<'_>,
    actor: u64,
    device: &str,
    req: CallPeerEventsRequest,
) -> Result<CallPeerEventsResponse> {
    let stored = authorize_peer(tx, actor, device, req.call_id).await?;
    peer_rate(tx, req.call_id, actor, "events", 40).await?;
    if req.after_seq > stored.peer_seq {
        return Err(Fault::validation("Peer cursor exceeds current sequence"));
    }
    let rows =
        store::peer_events(tx, req.call_id, req.after_seq, actor, stored.peer_revision).await?;
    let first = rows
        .first()
        .map(|r| r.seq as u64)
        .unwrap_or(stored.peer_seq + 1);
    if req.after_seq != 0 && req.after_seq + 1 < first {
        return Err(Fault::validation(
            "Peer journal expired; restart negotiation and read after_seq=0",
        ));
    }
    if req.after_seq == 0
        && stored.peer_revision > 0
        && !rows
            .iter()
            .any(|r| r.revision == i64::from(stored.peer_revision) && r.kind == "offer")
    {
        return Err(Fault::validation(
            "Peer offer expired; initiator must restart negotiation",
        ));
    }
    let events = rows
        .into_iter()
        .filter(|r| {
            r.seq as u64 > req.after_seq
                && r.from_user_id != actor as i64
                && r.revision == i64::from(stored.peer_revision)
        })
        .map(peer_event)
        .collect::<Result<Vec<_>>>()?;

    Ok(CallPeerEventsResponse {
        events,
        next_seq: stored.peer_seq,
    })
}

#[cfg(feature = "directory-link")]
mod wire;
#[cfg(feature = "directory-link")]
pub use wire::remote;
#[cfg(feature = "directory-link")]
pub(crate) use wire::serve;
