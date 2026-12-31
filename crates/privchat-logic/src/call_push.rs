//! Call token binding and outbox reconciliation share one transaction.
use anyhow::{ensure, Result};
use privchat_protocol::rpc::call::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Row, Transaction};
use std::collections::BTreeMap;
use uuid::Uuid;

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Clone, Serialize, Deserialize)]
pub struct DeviceClaim {
    pub device: String,
    pub lease_until: i64,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct StoredCall {
    #[serde(default)]
    pub peer_revision: u32,
    #[serde(default)]
    pub peer_answered: bool,
    #[serde(default)]
    pub peer_seq: u64,
    pub call: CallSnapshot,
    pub channel_type: i16,
    pub claims: BTreeMap<u64, DeviceClaim>,
}

fn platform_name(platform: CallPushPlatform) -> &'static str {
    match platform {
        CallPushPlatform::ApnsVoip => "apns_voip",
        CallPushPlatform::Fcm => "fcm",
    }
}

// Tokens are credentials. Never derive Debug or echo the request in a reply.
#[derive(Serialize, Deserialize)]
pub struct Binding {
    pub actor: i64,
    pub device: Uuid,
    pub version: i64,
    pub registration: Option<CallPushRegisterRequest>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub enum Status {
    Registered,
    Removed,
    Inactive,
    Stale,
    Platform,
    Invalid,
}

impl Binding {
    pub async fn execute(self, pool: &PgPool) -> Result<Status> {
        let mut tx = pool.begin().await?;
        let result = self.apply(&mut tx).await?;
        tx.commit().await?;
        Ok(result)
    }
    async fn apply(self, tx: &mut Transaction<'_, Postgres>) -> Result<Status> {
        let Self {
            actor,
            device,
            version,
            registration,
        } = self;
        ensure!(actor > 0 && !device.is_nil(), "invalid device owner");
        let Some(mut request) = registration else {
            if version != 0 {
                let current:Option<i64>=sqlx::query_scalar("SELECT session_version FROM privchat_devices WHERE device_id=$1 AND user_id=$2 AND session_state=0 FOR SHARE")
                    .bind(device).bind(actor).fetch_optional(&mut **tx).await?;
                if current != Some(version) {
                    return Ok(Status::Stale);
                }
            }
            sqlx::query("DELETE FROM privchat_call_push_devices WHERE user_id=$1 AND device_id=$2")
                .bind(actor)
                .bind(device)
                .execute(&mut **tx)
                .await?;
            sqlx::query("UPDATE privchat_call_push_outbox SET status='cancelled',last_error='unregistered' WHERE user_id=$1 AND device_id=$2 AND status='pending'")
            .bind(actor).bind(device).execute(&mut **tx).await?;

            return Ok(Status::Removed);
        };
        let valid = match request.platform {
            CallPushPlatform::ApnsVoip => {
                (32..=512).contains(&request.token.len())
                    && request.token.len() % 2 == 0
                    && request.token.bytes().all(|c| c.is_ascii_hexdigit())
            }
            CallPushPlatform::Fcm => {
                (1..=2048).contains(&request.token.len())
                    && request.token.bytes().all(|c| c.is_ascii_graphic())
            }
        };

        if !valid {
            return Ok(Status::Invalid);
        }
        if request.platform == CallPushPlatform::ApnsVoip {
            request.token.make_ascii_lowercase();
        }
        let row:Option<(i64,String)>=sqlx::query_as("SELECT /* call push binding */ session_version,device_type FROM privchat_devices WHERE device_id=$1 AND user_id=$2 AND session_state=0 FOR SHARE")
            .bind(device).bind(actor).fetch_optional(&mut **tx).await?;
        let Some((current, kind)) = row else {
            return Ok(Status::Inactive);
        };
        if version <= 0 || current != version {
            return Ok(Status::Stale);
        }
        if !matches!(
            (request.platform, kind.to_ascii_lowercase().as_str()),
            (CallPushPlatform::ApnsVoip, "ios") | (CallPushPlatform::Fcm, "android")
        ) {
            return Ok(Status::Platform);
        }
        // A physical token re-bound after an account switch must stop targeting the old account.
        let token_hash = hex::encode(Sha256::digest(request.token.as_bytes()));
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
            .bind(format!("call-push-token:{token_hash}"))
            .execute(&mut **tx)
            .await?;
        sqlx::query("DELETE FROM privchat_call_push_devices WHERE platform=$1 AND token=$2 AND (user_id<>$3 OR device_id<>$4)")
            .bind(platform_name(request.platform)).bind(&request.token).bind(actor).bind(device).execute(&mut **tx).await?;
        sqlx::query("INSERT INTO privchat_call_push_devices(user_id,device_id,platform,token,session_version,updated_at) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(user_id,device_id) DO UPDATE SET platform=EXCLUDED.platform,token=EXCLUDED.token,session_version=EXCLUDED.session_version,updated_at=EXCLUDED.updated_at")
            .bind(actor).bind(device).bind(platform_name(request.platform)).bind(request.token).bind(version).bind(now()).execute(&mut **tx).await?;
        let calls = sqlx::query("SELECT document FROM privchat_calls WHERE state<>'ended' AND document->'call'->'participants' @> $1::jsonb ORDER BY call_id FOR UPDATE")
            .bind(json!([{"user_id":actor}])).fetch_all(&mut **tx).await?;
        for row in calls {
            let stored: StoredCall = serde_json::from_value(row.get("document"))?;
            reconcile(tx, &stored).await?;
            sqlx::query("UPDATE privchat_call_push_outbox SET status='pending',attempts=0,next_attempt_at=0,last_error=NULL WHERE call_id=$1 AND user_id=$2 AND device_id=$3 AND kind='incoming' AND status IN ('failed','unavailable') AND expires_at>$4")
                .bind(stored.call.call_id as i64).bind(actor).bind(device).bind(now()).execute(&mut **tx).await?;
        }

        Ok(Status::Registered)
    }
}

pub fn eligible(call: &CallSnapshot, user: u64, timestamp: i64) -> bool {
    call.state != CallState::Ended
        && call.expires_at_ms > timestamp
        && user != call.initiator_id
        && call
            .participants
            .iter()
            .any(|p| p.user_id == user && p.state == CallParticipantState::Invited)
}

pub async fn reconcile(tx: &mut Transaction<'_, Postgres>, stored: &StoredCall) -> Result<()> {
    let call = &stored.call;
    let timestamp = now();
    for p in &call.participants {
        if eligible(call, p.user_id, timestamp) {
            sqlx::query("INSERT INTO privchat_call_push_outbox(call_id,user_id,device_id,kind,call_version,expires_at) SELECT $1,r.user_id,r.device_id,'incoming',$2,$3 FROM privchat_call_push_devices r JOIN privchat_devices d ON d.device_id=r.device_id AND d.user_id=r.user_id AND d.session_version=r.session_version WHERE r.user_id=$4 AND d.session_state=0 ON CONFLICT DO NOTHING")
                .bind(call.call_id as i64).bind(call.version as i64).bind(call.expires_at_ms).bind(p.user_id as i64).execute(&mut **tx).await?;
        } else {
            sqlx::query("UPDATE privchat_call_push_outbox SET status='cancelled',last_error='call_state_changed' WHERE call_id=$1 AND user_id=$2 AND kind='incoming' AND status='pending'")
                .bind(call.call_id as i64).bind(p.user_id as i64).execute(&mut **tx).await?;
            let winner =
                if call.state != CallState::Ended && p.state == CallParticipantState::Joined {
                    stored
                        .claims
                        .get(&p.user_id)
                        .and_then(|c| Uuid::parse_str(&c.device).ok())
                } else {
                    None
                };
            // Include uncommitted/unknown provider outcomes after a crash; cancel data is never VoIP.
            sqlx::query("INSERT INTO privchat_call_push_outbox(call_id,user_id,device_id,kind,call_version,expires_at) SELECT call_id,user_id,device_id,'cancel',$3,$4 FROM privchat_call_push_outbox WHERE call_id=$1 AND user_id=$2 AND kind='incoming' AND ($5::uuid IS NULL OR device_id<>$5) ON CONFLICT(call_id,user_id,device_id,kind) DO UPDATE SET call_version=EXCLUDED.call_version")
                .bind(call.call_id as i64).bind(p.user_id as i64).bind(call.version as i64).bind(timestamp+30000).bind(winner).execute(&mut **tx).await?;
        }
    }
    Ok(())
}

#[cfg(feature = "directory-link")]
fn codec() -> impl bincode::Options {
    use bincode::Options;
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(4096)
        .reject_trailing_bytes()
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(
    tx: &mut Transaction<'_, Postgres>,
    data: &[u8],
    regional: bool,
) -> Result<Vec<u8>> {
    use bincode::Options;
    let (nonce, binding): (Uuid, Binding) = codec().deserialize(data)?;
    ensure!(
        !nonce.is_nil() && binding.version > 0,
        "missing binding session"
    );
    let status = binding.apply(tx).await?;
    Ok(codec().serialize(&(nonce, regional, status))?)
}

#[cfg(feature = "directory-link")]
pub async fn remote(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    binding: Binding,
    regional: bool,
) -> Result<Status> {
    use bincode::Options;
    let nonce = Uuid::new_v4();
    let register = binding.registration.is_some();
    let data = link
        .call_binding(&codec().serialize(&(nonce, binding))?, regional)
        .await?;
    let (echo, mode, status): (Uuid, bool, Status) = codec().deserialize(&data)?;
    ensure!(
        nonce == echo
            && regional == mode
            && (if register {
                status != Status::Removed
            } else {
                matches!(status, Status::Removed | Status::Stale)
            }),
        "invalid call binding reply"
    );
    Ok(status)
}
