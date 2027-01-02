//! Standalone Msg to Logic. Only the open-ended metadata value uses JSON.
//! The canonical event remains FlatBuffers and the envelope is bounded binary.
pub mod lookup;
use super::*;
use anyhow::{ensure, Result};
use bincode::Options;
use chrono::{DateTime, Utc};
use privchat_internal::directory_link::moderation::{Remote, MAX_COMMIT};
use privchat_protocol::{ContentMessageType, MediaRole};
use serde::{Deserialize, Serialize};
use serde_json::Value;

fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_limit(MAX_COMMIT as u64)
        .reject_trailing_bytes()
}

mod metadata {
    use super::*;
    pub fn serialize<S: serde::Serializer>(v: &Value, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(&serde_json::to_vec(v).map_err(serde::ser::Error::custom)?)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Value, D::Error> {
        serde_json::from_slice(<&[u8]>::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Message")]
struct WireMessage {
    message_id: u64,
    channel_id: u64,
    sender_id: u64,
    pts: Option<i64>,
    local_message_id: Option<u64>,
    content: String,
    message_type: ContentMessageType,
    #[serde(with = "metadata")]
    metadata: Value,
    reply_to_message_id: Option<u64>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    deleted: bool,
    deleted_at: Option<DateTime<Utc>>,
    revoked: bool,
    revoked_at: Option<DateTime<Utc>>,
    revoked_by: Option<u64>,
    read_detail_expires_at: Option<DateTime<Utc>>,
}
#[derive(Serialize, Deserialize)]
struct Request {
    #[serde(with = "WireMessage")]
    message: Message,
    key: Option<String>,
    claim: Option<ClientRegistryClaim>,
    refs: Vec<(u64, i16, i32)>,
    kind: i16,
    event: Vec<u8>,
    username: Option<String>,
    guard: Option<SenderGuard>,
}
#[derive(Serialize, Deserialize)]
enum Reply {
    Success {
        #[serde(with = "WireMessage")]
        message: Message,
        head: Option<crate::timeline::CommittedHead>,
        event_id: Option<u64>,
        schema: Option<u16>,
        event: Option<Vec<u8>>,
    },
    SessionChanged,
    Validation(String),
    Authorization(String),
    NotFound(String),
}

fn encode(r: AtomicMessageCommitRequest, guard: Option<SenderGuard>) -> Result<Vec<u8>> {
    let event = r
        .event
        .encode_fb()
        .map_err(|_| anyhow::anyhow!("invalid canonical event"))?;
    Ok(codec().serialize(&Request {
        message: r.message,
        key: r.dedup_key,
        claim: r.client_registry_claim,
        refs: r
            .attachment_refs
            .iter()
            .map(|v| (v.file_id, v.role.as_i16(), v.ordinal))
            .collect(),
        kind: r.channel_type,
        event,
        username: r.sender_username,
        guard,
    })?)
}

fn decode(data: &[u8]) -> Result<(AtomicMessageCommitRequest, Option<SenderGuard>)> {
    ensure!((1..=MAX_COMMIT).contains(&data.len()), "invalid frame size");
    let r: Request = codec().deserialize(data)?;
    let m = &r.message;
    ensure!(
        m.message_id > 0
            && m.sender_id > 0
            && m.channel_id > 0
            && m.pts.is_none()
            && !m.deleted
            && !m.revoked,
        "invalid fresh message"
    );
    ensure!(
        r.claim.is_none() || matches!(r.guard, Some(SenderGuard::Device(..))),
        "missing device"
    );
    ensure!(r.key.is_none() || r.claim.is_none(), "multiple claim types");
    let event = CanonicalTimelineEvent::decode_fb(&r.event)
        .map_err(|_| anyhow::anyhow!("invalid event"))?;
    let CanonicalTimelineEvent::NewMessage(new) = &event else {
        anyhow::bail!("wrong event type")
    };
    ensure!(new.message_type == m.message_type, "wrong message type");
    let mut refs = Vec::new();
    for (file_id, role, ordinal) in r.refs {
        ensure!(file_id > 0 && ordinal >= 0, "invalid attachment");
        let role = match role {
            0 => MediaRole::Original,
            1 => MediaRole::Thumbnail,
            _ => anyhow::bail!("unknown media role"),
        };
        refs.push(MediaRef {
            file_id,
            role,
            ordinal,
        });
    }
    if let Some(metadata) = &new.payload.metadata {
        ensure!(
            metadata
                .attachment_refs()
                .iter()
                .all(|item| refs.contains(item)),
            "missing canonical attachment"
        );
    }
    Ok((
        AtomicMessageCommitRequest {
            message: r.message,
            dedup_key: r.key,
            client_registry_claim: r.claim,
            attachment_refs: refs,
            channel_type: r.kind,
            event,
            sender_username: r.username,
        },
        r.guard,
    ))
}

// Encode before the final lease check and commit. Never commit an error reply.
pub(crate) async fn serve(
    tx: &mut Transaction<'_, Postgres>,
    data: &[u8],
) -> Result<(bool, Vec<u8>)> {
    let (request, guard) = decode(data)?;
    let reply = match guarded_commit(tx, request, guard).await {
        Ok(r) => Reply::Success {
            message: r.message,
            head: r.head,
            event_id: r.event_id,
            schema: r.event_schema_version,
            event: r.canonical_event,
        },
        Err(CommitError::SessionChanged) => Reply::SessionChanged,
        Err(CommitError::Authorization(e)) => Reply::Authorization(e),
        Err(CommitError::NotFound(e)) => Reply::NotFound(e),
        Err(CommitError::Validation(e)) => Reply::Validation(e),
        Err(CommitError::Database(_)) => anyhow::bail!("message transaction failed"),
    };
    Ok((
        matches!(reply, Reply::Success { .. }),
        codec().serialize(&reply)?,
    ))
}

pub async fn commit(
    remote: Remote<'_>,
    request: AtomicMessageCommitRequest,
    guard: Option<SenderGuard>,
) -> Result<AtomicMessageCommitResult, CommitError> {
    let subject = (request.message.channel_id, request.message.sender_id);
    let id = request.message.message_id;
    let data = encode(request, guard)
        .map_err(|_| CommitError::Validation("invalid or oversized message commit".into()))?;
    let unknown = || CommitError::Database("Logic message outcome unknown".into());
    let bytes = remote.message_commit(&data).await.map_err(|_| unknown())?;
    if bytes.len() > MAX_COMMIT {
        return Err(unknown());
    }
    match codec()
        .deserialize::<Reply>(&bytes)
        .map_err(|_| unknown())?
    {
        Reply::SessionChanged => Err(CommitError::SessionChanged),
        Reply::Validation(e) => Err(CommitError::Validation(e)),
        Reply::NotFound(e) => Err(CommitError::NotFound(e)),
        Reply::Authorization(e) => Err(CommitError::Authorization(e)),
        Reply::Success {
            message,
            head,
            event_id,
            schema,
            event,
        } => {
            let inserted = event_id.is_some();
            if (message.channel_id, message.sender_id) != subject
                || message.pts.unwrap_or_default() <= 0
                || inserted != schema.is_some()
                || inserted != event.is_some()
                || (inserted && message.message_id != id)
                || (!inserted && head.is_some())
            {
                return Err(unknown());
            }
            Ok(AtomicMessageCommitResult {
                message,
                head,
                inserted,
                event_id,
                event_schema_version: schema,
                canonical_event: event,
            })
        }
    }
}

#[test]
fn roundtrip_rejects_trailing_and_unfenced_device_claims() -> Result<()> {
    let mut message = Message::new(2, 3, "test".into(), ContentMessageType::Text);
    message.message_id = 4;
    message.metadata = serde_json::json!({"nested":[true,42]});
    let device = uuid::Uuid::new_v4();
    let r = AtomicMessageCommitRequest {
        message,
        dedup_key: None,
        client_registry_claim: Some(ClientRegistryClaim {
            device_id: device.to_string(),
            decision: "accepted".into(),
        }),
        attachment_refs: vec![],
        channel_type: 1,
        event: CanonicalTimelineEvent::NewMessage(privchat_protocol::NewMessageEvent {
            message_type: ContentMessageType::Text,
            payload: privchat_protocol::MessagePayloadEnvelope::from_legacy(
                &privchat_protocol::LocalMessagePayloadEnvelope {
                    content: "test".into(),
                    ..Default::default()
                },
                ContentMessageType::Text,
            ),
        }),
        sender_username: None,
    };
    assert!(decode(&encode(r.clone(), None)?).is_err());
    let mut raw = encode(r.clone(), Some(SenderGuard::Device(device, 1)))?;
    let (decoded, _) = decode(&raw)?;
    assert_eq!(decoded.message.metadata, r.message.metadata);
    assert_eq!(
        decoded.event.encode_fb().unwrap(),
        r.event.encode_fb().unwrap()
    );
    assert!(decode(&raw[..raw.len() - 1]).is_err());
    raw.push(0);
    assert!(decode(&raw).is_err());
    Ok(())
}
