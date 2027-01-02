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
    pub(crate) async fn apply(self, tx: &mut Transaction<'_, Postgres>) -> Result<Status> {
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

pub async fn reconcile(tx: &mut Transaction<'_, Postgres>, stored: &StoredCall) -> sqlx::Result<()> {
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

pub mod provider;
use async_trait::async_trait;
use serde_json::Value;

#[derive(Clone)]
pub struct CallPushNotification {
    pub platform: CallPushPlatform,
    pub token: String,
    pub ordinary_apns_token: Option<String>,
    pub incoming: bool,
    pub delivery_id: Uuid,
    pub data: BTreeMap<String, String>,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallPushResult {
    Accepted,
    Retry,
    InvalidToken,
    Rejected,
    NoControlToken,
}

#[async_trait]
pub trait CallPushProvider: Send + Sync {
    fn supports(&self, platform: CallPushPlatform) -> bool;
    async fn send(&self, notification: &CallPushNotification) -> CallPushResult;
}

#[derive(Debug, thiserror::Error)]
pub enum MembershipError {
    #[error("call database unavailable")]
    Database(#[from] sqlx::Error),
    #[error("channel unavailable")]
    Missing,
    #[error("unsupported channel")]
    Unsupported,
}

pub async fn members(
    tx: &mut Transaction<'_, Postgres>,
    channel: u64,
) -> Result<(i16, BTreeMap<u64, (i16, bool)>), MembershipError> {
    let row = sqlx::query("SELECT channel_type,direct_user1_id,direct_user2_id,group_id FROM privchat_channels WHERE channel_id=$1 FOR SHARE")
            .bind(channel as i64).fetch_optional(&mut **tx).await?.ok_or(MembershipError::Missing)?;
    let kind: i16 = row.get("channel_type");
    let mut members = BTreeMap::new();
    if kind == 0 {
        for name in ["direct_user1_id", "direct_user2_id"] {
            if let Some(id) = row.get::<Option<i64>, _>(name) {
                members.insert(id as u64, (2, false));
            }
        }
    } else if kind == 1 {
        let rows = sqlx::query("SELECT m.user_id,m.role,m.mute_until,m.permissions,g.all_muted,g.allow_member_post FROM privchat_group_members m JOIN privchat_groups g ON g.group_id=m.group_id WHERE m.group_id=$1 AND m.left_at IS NULL AND g.status=0 FOR SHARE OF m,g")
                .bind(row.get::<Option<i64>,_>("group_id")).fetch_all(&mut **tx).await?;
        for r in rows {
            let role = r.get::<Option<i16>, _>("role").unwrap_or(2);
            let mute = r
                .get::<Option<i64>, _>("mute_until")
                .is_some_and(|until| until == 0 || until > now());
            let policy = role > 1
                && (r.get::<bool, _>("all_muted") || !r.get::<bool, _>("allow_member_post"));
            let perms = r
                .get::<Option<Value>, _>("permissions")
                .unwrap_or(json!({}));
            members.insert(
                r.get::<i64, _>("user_id") as u64,
                (
                    role,
                    mute || policy
                        || perms.get("can_send_message").and_then(Value::as_bool) == Some(false),
                ),
            );
        }
    } else {
        return Err(MembershipError::Unsupported);
    }
    Ok((kind, members))
}
pub async fn blocked(tx: &mut Transaction<'_, Postgres>, a: u64, b: u64) -> sqlx::Result<bool> {
    let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_blacklist WHERE (user_id=$1 AND blocked_user_id=$2) OR (user_id=$2 AND blocked_user_id=$1))")
            .bind(a as i64).bind(b as i64).fetch_one(&mut **tx).await?;
    Ok(blocked)
}

pub(crate) struct InvalidToken {
    user: i64,
    device: Uuid,
    token: String,
    version: i64,
}
impl InvalidToken {
    pub(crate) async fn remove(self, pool: &PgPool) -> Result<()> {
        sqlx::query("DELETE FROM privchat_call_push_devices WHERE user_id=$1 AND device_id=$2 AND token=$3 AND session_version=$4")
            .bind(self.user).bind(self.device).bind(self.token).bind(self.version).execute(pool).await?;
        Ok(())
    }
}

pub async fn dispatch(
    pool: &PgPool,
    provider: &dyn CallPushProvider,
    max_attempts: u32,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let (worked, invalid) = dispatch_in(&mut tx, provider, max_attempts).await?;
    tx.commit().await?;
    if let Some(token) = invalid {
        token.remove(pool).await?;
    }
    Ok(worked)
}

pub(crate) async fn dispatch_in(
    tx: &mut Transaction<'_, Postgres>,
    provider: &dyn CallPushProvider,
    max_attempts: u32,
) -> Result<(bool, Option<InvalidToken>)> {
    ensure!(
        (1..=8).contains(&max_attempts),
        "invalid call delivery retry limit"
    );
    // Match call-command lock order: call before outbox. This avoids deadlocking an answer.
    let row=sqlx::query("SELECT q.id,c.document FROM privchat_call_push_outbox q JOIN privchat_calls c ON c.call_id=q.call_id WHERE q.status='pending' AND q.next_attempt_at<=$1 ORDER BY q.id FOR UPDATE OF c SKIP LOCKED LIMIT 1")
            .bind(now()).fetch_optional(&mut **tx).await?;
    let Some(row) = row else {
        return Ok((false, None));
    };
    let id: i64 = row.get("id");
    let stored: StoredCall = serde_json::from_value(row.get("document"))?;
    let q = sqlx::query("SELECT user_id,device_id,kind,expires_at,status,attempts FROM privchat_call_push_outbox WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_one(&mut **tx)
        .await?;
    if q.get::<String, _>("status") != "pending" {
        return Ok((true, None));
    }
    let user = q.get::<i64, _>("user_id") as u64;
    let device: Uuid = q.get("device_id");
    let incoming = q.get::<String, _>("kind") == "incoming";
    let expiry: i64 = q.get("expires_at");
    let (_, members) = members(tx, stored.call.channel_id).await?;
    let mut authorized = members.contains_key(&user);
    if incoming && blocked(tx, stored.call.initiator_id, user).await? {
        authorized = false;
    }
    let winner = stored.call.state != CallState::Ended
        && stored
            .claims
            .get(&user)
            .is_some_and(|c| c.device == device.to_string());
    let stale = expiry <= now()
        || !authorized
        || (incoming && !eligible(&stored.call, user, now()))
        || (!incoming && winner);
    if stale {
        sqlx::query("UPDATE privchat_call_push_outbox SET status=$2,last_error='stale_or_unauthorized' WHERE id=$1").bind(id).bind(if expiry<=now(){"expired"}else{"cancelled"}).execute(&mut **tx).await?;

        return Ok((true, None));
    }
    let registration=sqlx::query("SELECT r.platform,r.token,r.session_version,(SELECT u.push_token FROM privchat_user_devices u WHERE u.user_id=r.user_id AND u.device_id=r.device_id::text AND u.vendor='apns' AND u.apns_armed=true) AS ordinary_token FROM privchat_call_push_devices r JOIN privchat_devices d ON d.device_id=r.device_id AND d.user_id=r.user_id AND d.session_version=r.session_version JOIN privchat_users u ON u.user_id=r.user_id WHERE r.user_id=$1 AND r.device_id=$2 AND d.session_state=0 AND u.status=0")
            .bind(user as i64).bind(device).fetch_optional(&mut **tx).await?;
    let Some(r) = registration else {
        sqlx::query("UPDATE privchat_call_push_outbox SET status='cancelled',last_error='device_unavailable' WHERE id=$1").bind(id).execute(&mut **tx).await?;

        return Ok((true, None));
    };
    let platform = if r.get::<String, _>("platform") == "apns_voip" {
        CallPushPlatform::ApnsVoip
    } else {
        CallPushPlatform::Fcm
    };
    let mut data = BTreeMap::new();
    for (k, v) in [
        ("schema_version", "1".into()),
        (
            "type",
            if incoming {
                "call.incoming"
            } else {
                "call.cancel"
            }
            .into(),
        ),
        (
            "call_uuid",
            Uuid::new_v5(
                &Uuid::NAMESPACE_URL,
                format!("privchat:call:{}", stored.call.call_id).as_bytes(),
            )
            .to_string(),
        ),
        ("call_id", stored.call.call_id.to_string()),
        ("channel_id", stored.call.channel_id.to_string()),
        ("initiator_id", stored.call.initiator_id.to_string()),
        ("recipient_user_id", user.to_string()),
        (
            "media_kind",
            if stored.call.media_kind == CallMediaKind::Video {
                "video"
            } else {
                "audio"
            }
            .into(),
        ),
        (
            "transport",
            if stored.call.transport == CallTransport::Webrtc {
                "webrtc"
            } else {
                "livekit"
            }
            .into(),
        ),
        ("version", stored.call.version.to_string()),
        ("expires_at_ms", expiry.to_string()),
    ] {
        data.insert(k.to_owned(), v);
    }
    let n = CallPushNotification {
        platform,
        token: r.get("token"),
        ordinary_apns_token: r.get("ordinary_token"),
        incoming,
        delivery_id: Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("privchat:call-push:{id}").as_bytes(),
        ),
        data,
        expires_at_ms: expiry,
    };
    let attempts = q.get::<i32, _>("attempts") + 1;
    // Bound the entire operation, including OAuth refresh; never hold an answer behind a 15s provider timeout.
    let result = tokio::time::timeout(
        std::time::Duration::from_millis((expiry - now()).clamp(1, 3000) as u64),
        provider.send(&n),
    )
    .await
    .unwrap_or(CallPushResult::Retry);
    let (status, error) = match result {
        CallPushResult::Accepted => ("sent", None),
        CallPushResult::NoControlToken => ("unavailable", Some("no_control_token")),
        CallPushResult::InvalidToken => ("failed", Some("invalid_token")),
        CallPushResult::Rejected => ("failed", Some("provider_rejected")),
        CallPushResult::Retry if attempts >= max_attempts as i32 => {
            ("failed", Some("retry_exhausted"))
        }
        CallPushResult::Retry => ("pending", Some("transient_provider_error")),
    };
    sqlx::query("UPDATE privchat_call_push_outbox SET status=$2,attempts=$3,next_attempt_at=$4,last_error=$5 WHERE id=$1")
            .bind(id).bind(status).bind(attempts).bind(now()+1000*(1i64<<attempts.min(3))).bind(error).execute(&mut **tx).await?;
    // Registration takes token/device rows before active call rows. Release the call/outbox
    // locks before invalidation, and compare the exact token/version so rotation cannot be erased.

    let invalid = (result == CallPushResult::InvalidToken && incoming).then(|| InvalidToken {
        user: user as i64,
        device,
        token: n.token,
        version: r.get("session_version"),
    });
    Ok((true, invalid))
}
