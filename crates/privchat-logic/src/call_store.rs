//! PostgreSQL call state, replay protection, and transactional side effects.
//! Callers retain the transaction across authorization, mutation and recording.
use crate::call_push::StoredCall;
use privchat_protocol::rpc::call::*;
use serde_json::{json, Value};
use sqlx::{PgPool, Postgres, Transaction};

type Tx<'a> = Transaction<'a, Postgres>;
type Result<T> = sqlx::Result<T>;

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

// Control and peer commands must contend on the same key, including the
// first request when neither journal has a row yet.
pub async fn lock_command(tx: &mut Tx<'_>, actor: u64, device: &str, id: &str) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("call-command:{actor}:{device}:{id}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub enum Replay {
    Peer,
    Control(String, Value),
    New,
}
pub async fn replay(tx: &mut Tx<'_>, actor: u64, device: &str, id: &str) -> Result<Replay> {
    let peer: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_call_peer_commands WHERE user_id=$1 AND device_id=$2 AND command_id=$3)")
        .bind(actor as i64).bind(device).bind(id).fetch_one(&mut **tx).await?;
    if peer {
        return Ok(Replay::Peer);
    }
    let prior: Option<(String,Value)> = sqlx::query_as("SELECT fingerprint,response FROM privchat_call_commands WHERE user_id=$1 AND device_id=$2 AND command_id=$3")
        .bind(actor as i64).bind(device).bind(id).fetch_optional(&mut **tx).await?;
    Ok(match prior {
        Some((key, value)) => Replay::Control(key, value),
        None => Replay::New,
    })
}
pub async fn load(tx: &mut Tx<'_>, id: u64) -> Result<Option<Value>> {
    sqlx::query_scalar("SELECT document FROM privchat_calls WHERE call_id=$1 FOR UPDATE")
        .bind(id as i64)
        .fetch_optional(&mut **tx)
        .await
}
pub async fn busy(tx: &mut Tx<'_>, user: u64, except: Option<u64>) -> Result<bool> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("call-user:{user}"))
        .execute(&mut **tx)
        .await?;
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_calls WHERE ($1::bigint IS NULL OR call_id <> $1)
        AND state <> 'ended' AND (document->'call'->'participants' @> $2::jsonb OR document->'call'->'participants' @> $3::jsonb))")
        .bind(except.map(|id|id as i64)).bind(json!([{"user_id":user,"state":"joined"}]))
        .bind(json!([{"user_id":user,"state":"invited"}])).fetch_one(&mut **tx).await
}
pub async fn active<'e>(
    pool: impl sqlx::Executor<'e, Database = Postgres>,
    actor: u64,
) -> Result<Vec<i64>> {
    sqlx::query_scalar("SELECT call_id FROM privchat_calls WHERE state <> 'ended' AND document->'call'->'participants' @> $1::jsonb ORDER BY call_id")
        .bind(json!([{"user_id":actor}])).fetch_all(pool).await
}
pub async fn sweep_candidates(pool: &PgPool) -> Result<Vec<i64>> {
    sqlx::query_scalar("SELECT call_id FROM privchat_calls WHERE state <> 'ended' ORDER BY updated_at,call_id LIMIT 100")
        .fetch_all(pool).await
}
pub async fn touch(tx: &mut Tx<'_>, id: i64) -> Result<()> {
    sqlx::query("UPDATE privchat_calls SET updated_at=$2 WHERE call_id=$1")
        .bind(id)
        .bind(now())
        .execute(&mut **tx)
        .await?;
    Ok(())
}
pub async fn record(
    tx: &mut Transaction<'_, Postgres>,
    actor: u64,
    device: &str,
    id: &str,
    fingerprint: &str,
    response: &Value,
) -> Result<()> {
    sqlx::query("INSERT INTO privchat_call_commands(user_id,device_id,command_id,fingerprint,response,created_at) VALUES($1,$2,$3,$4,$5,$6)")
            .bind(actor as i64).bind(device).bind(id).bind(fingerprint).bind(response).bind(now()).execute(&mut **tx).await?;
    Ok(())
}
pub async fn effect(
    tx: &mut Transaction<'_, Postgres>,
    call: &CallSnapshot,
    kind: &str,
    payload: Value,
) -> Result<()> {
    sqlx::query("INSERT INTO privchat_call_effects(call_id,version,kind,payload) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING")
            .bind(call.call_id as i64).bind(call.version as i64).bind(kind).bind(payload).execute(&mut **tx).await?;
    Ok(())
}
fn state_name(state: &CallState) -> &'static str {
    match state {
        CallState::Ringing => "ringing",
        CallState::Active => "active",
        CallState::Ended => "ended",
    }
}

pub async fn save(
    tx: &mut Transaction<'_, Postgres>,
    stored: &StoredCall,
    notify: bool,
) -> Result<()> {
    let state = state_name(&stored.call.state);
    sqlx::query("INSERT INTO privchat_calls(call_id,channel_id,state,document,updated_at) VALUES($1,$2,$3,$4,$5) ON CONFLICT(call_id) DO UPDATE SET state=EXCLUDED.state,document=EXCLUDED.document,updated_at=EXCLUDED.updated_at")
            .bind(stored.call.call_id as i64).bind(stored.call.channel_id as i64).bind(state).bind(sqlx::types::Json(stored)).bind(now()).execute(&mut **tx).await?;
    save_effects(tx, stored, notify).await
}
async fn save_effects(tx: &mut Tx<'_>, stored: &StoredCall, notify: bool) -> Result<()> {
    crate::call_push::reconcile(tx, stored).await?;
    if notify {
        effect(tx, &stored.call, "state", json!({})).await?;
    }
    if stored.call.state == CallState::Ended {
        effect(tx, &stored.call, "history", json!({})).await?;
        if stored.call.transport == CallTransport::Livekit {
            effect(tx, &stored.call, "delete_room", json!({})).await?;
        } else {
            clear_peer(tx, stored.call.call_id).await?;
        }
    }
    Ok(())
}
async fn clear_peer(tx: &mut Transaction<'_, Postgres>, call: u64) -> Result<()> {
    for table in [
        "privchat_call_peer_events",
        "privchat_call_peer_commands",
        "privchat_call_peer_rates",
    ] {
        sqlx::query(&format!("DELETE FROM {table} WHERE call_id=$1"))
            .bind(call as i64)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

pub async fn sweep_peer(tx: &mut Tx<'_>) -> Result<()> {
    for table in ["privchat_call_peer_events", "privchat_call_peer_commands"] {
        sqlx::query(&format!("DELETE FROM {table} WHERE expires_at <= $1"))
            .bind(now())
            .execute(&mut **tx)
            .await?;
    }
    sqlx::query("DELETE FROM privchat_call_peer_rates WHERE bucket < $1")
        .bind(now() / 10000 - 2)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn peer_count(tx: &mut Tx<'_>, call: u64, actor: u64, op: &str) -> Result<i32> {
    sqlx::query_scalar("INSERT INTO privchat_call_peer_rates(call_id,user_id,operation,bucket,count) VALUES($1,$2,$3,$4,1) ON CONFLICT(call_id,user_id,operation) DO UPDATE SET bucket=EXCLUDED.bucket,count=CASE WHEN privchat_call_peer_rates.bucket=EXCLUDED.bucket THEN privchat_call_peer_rates.count+1 ELSE 1 END RETURNING count")
        .bind(call as i64).bind(actor as i64).bind(op).bind(now()/10000).fetch_one(&mut **tx).await
}

#[derive(sqlx::FromRow)]
pub struct PeerCommand {
    pub call_id: i64,
    pub fingerprint: String,
    pub seq: i64,
    pub expires_at: i64,
}
#[derive(sqlx::FromRow)]
pub struct PeerEvent {
    pub seq: i64,
    pub revision: i64,
    pub kind: String,
    pub payload: String,
    pub from_user_id: i64,
}
pub async fn peer_command(
    tx: &mut Tx<'_>,
    actor: u64,
    device: &str,
    id: &str,
) -> Result<Option<PeerCommand>> {
    sqlx::query_as("SELECT call_id,fingerprint,seq,expires_at FROM privchat_call_peer_commands WHERE user_id=$1 AND device_id=$2 AND command_id=$3")
        .bind(actor as i64).bind(device).bind(id).fetch_optional(&mut **tx).await
}
pub async fn control_exists(tx: &mut Tx<'_>, actor: u64, device: &str, id: &str) -> Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_call_commands WHERE user_id=$1 AND device_id=$2 AND command_id=$3)")
        .bind(actor as i64).bind(device).bind(id).fetch_one(&mut **tx).await
}
pub async fn peer_event(tx: &mut Tx<'_>, call: u64, seq: i64) -> Result<Option<PeerEvent>> {
    sqlx::query_as("SELECT seq,revision,kind,payload,from_user_id FROM privchat_call_peer_events WHERE call_id=$1 AND seq=$2 AND expires_at>$3")
        .bind(call as i64).bind(seq).bind(now()).fetch_optional(&mut **tx).await
}
pub async fn peer_events(tx: &mut Tx<'_>, call: u64) -> Result<Vec<PeerEvent>> {
    sqlx::query_as("SELECT seq,revision,kind,payload,from_user_id FROM privchat_call_peer_events WHERE call_id=$1 AND expires_at>$2 ORDER BY seq LIMIT 512")
        .bind(call as i64).bind(now()).fetch_all(&mut **tx).await
}
pub async fn peer_capacity(tx: &mut Tx<'_>, call: u64) -> Result<bool> {
    sqlx::query("DELETE FROM privchat_call_peer_events WHERE call_id=$1 AND expires_at<=$2")
        .bind(call as i64)
        .bind(now())
        .execute(&mut **tx)
        .await?;
    sqlx::query_scalar("SELECT count(*) < 512 FROM privchat_call_peer_events WHERE call_id=$1")
        .bind(call as i64)
        .fetch_one(&mut **tx)
        .await
}
pub async fn append_peer(
    tx: &mut Tx<'_>,
    actor: u64,
    device: &str,
    req: &CallPeerSignalRequest,
    seq: u64,
    fingerprint: &str,
    expires: i64,
) -> Result<()> {
    let kind = match req.kind {
        CallPeerSignalKind::Offer => "offer",
        CallPeerSignalKind::Answer => "answer",
        CallPeerSignalKind::Ice => "ice",
    };
    sqlx::query("INSERT INTO privchat_call_peer_events(call_id,seq,revision,kind,payload,from_user_id,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7)")
        .bind(req.call_id as i64).bind(seq as i64).bind(i64::from(req.revision)).bind(kind).bind(&req.payload).bind(actor as i64).bind(expires).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO privchat_call_peer_commands(call_id,user_id,device_id,command_id,fingerprint,seq,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7)")
        .bind(req.call_id as i64).bind(actor as i64).bind(device).bind(&req.command_id).bind(fingerprint).bind(seq as i64).bind(expires).execute(&mut **tx).await?;
    Ok(())
}

pub const CONFIG_LOCK: i64 = 0x7076_6368_7274_6301;
pub async fn rtc_settings(tx: &mut Tx<'_>) -> Result<Option<(String, Value)>> {
    sqlx::query_as("SELECT revision,settings FROM privchat_component_config WHERE component='rtc'")
        .fetch_optional(&mut **tx)
        .await
}
pub async fn lock_runtime(tx: &mut Tx<'_>) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(CONFIG_LOCK)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
pub async fn try_lock_config(tx: &mut Tx<'_>) -> Result<bool> {
    sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(CONFIG_LOCK)
        .fetch_one(&mut **tx)
        .await
}
pub async fn rtc_busy(tx: &mut Tx<'_>, enabled: bool) -> Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_calls WHERE state <> 'ended') OR EXISTS(SELECT 1 FROM privchat_call_effects e JOIN privchat_calls c USING(call_id) WHERE NOT e.completed AND (NOT $1 OR (e.kind IN ('delete_room','remove_participant') AND c.document->'call'->>'transport' = 'livekit')))")
        .bind(enabled).fetch_one(&mut **tx).await
}
pub async fn save_rtc(tx: &mut Tx<'_>, revision: &str, settings: Value) -> Result<()> {
    sqlx::query("INSERT INTO privchat_component_config(component,revision,settings) VALUES('rtc',$1,$2) ON CONFLICT(component) DO UPDATE SET revision=EXCLUDED.revision,settings=EXCLUDED.settings")
        .bind(revision).bind(settings).execute(&mut **tx).await?;
    Ok(())
}

/// The caller holds the effect row lock through dispatch and completion.
pub struct PendingEffect {
    id: i64,
    call_id: i64,
    pub kind: String,
    pub payload: Value,
    pub document: Value,
    pub history_message_id: Option<i64>,
}

pub async fn next_effect(tx: &mut Tx<'_>) -> Result<Option<PendingEffect>> {
    let row: Option<(i64, i64, String, Value)> = sqlx::query_as(
        "SELECT id,call_id,kind,payload FROM privchat_call_effects
         WHERE NOT completed AND next_attempt_at <= $1 ORDER BY id FOR UPDATE SKIP LOCKED LIMIT 1",
    )
    .bind(now())
    .fetch_optional(&mut **tx)
    .await?;
    let Some((id, call_id, kind, payload)) = row else {
        return Ok(None);
    };
    let (document, history_message_id) =
        sqlx::query_as("SELECT document,history_message_id FROM privchat_calls WHERE call_id=$1")
            .bind(call_id)
            .fetch_one(&mut **tx)
            .await?;
    Ok(Some(PendingEffect {
        id,
        call_id,
        kind,
        payload,
        document,
        history_message_id,
    }))
}

impl PendingEffect {
    pub async fn link_history(&self, tx: &mut Tx<'_>, message_id: u64) -> Result<()> {
        sqlx::query("UPDATE privchat_calls SET history_message_id=$2 WHERE call_id=$1")
            .bind(self.call_id)
            .bind(message_id as i64)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    pub async fn finish(self, tx: &mut Tx<'_>, completed: bool) -> Result<()> {
        sqlx::query("UPDATE privchat_call_effects SET completed=$2,next_attempt_at=$3 WHERE id=$1")
            .bind(self.id)
            .bind(completed)
            .bind(now() + 5000)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }
}

pub fn identity(call: u64, actor: u64, device: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(format!("{call}:{actor}:{device}")))
}

// Never block the rest of a sweep on a call being answered. A skipped row
// retains its old timestamp and remains eligible on the next pass.
pub async fn sweep_one(
    tx: &mut Tx<'_>,
    id: i64,
) -> std::result::Result<bool, crate::call_push::MembershipError> {
    let row: Option<sqlx::types::Json<StoredCall>> = sqlx::query_scalar(
        "SELECT document FROM privchat_calls
         WHERE call_id=$1 AND state <> 'ended' FOR UPDATE SKIP LOCKED",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(sqlx::types::Json(mut stored)) = row else {
        return Ok(false);
    };
    if stored.call.call_id as i64 != id {
        return Err(sqlx::Error::Protocol("call document identity mismatch".into()).into());
    }
    let changed = expire(tx, &mut stored).await?;
    if !changed {
        touch(tx, id).await?;
    }
    Ok(changed)
}
pub fn finish(stored: &mut StoredCall, reason: CallEndReason) {
    stored.call.state = CallState::Ended;
    stored.call.end_reason = Some(reason);
    stored.call.ended_at_ms = Some(now());
    for p in &mut stored.call.participants {
        if p.state == CallParticipantState::Joined {
            p.state = CallParticipantState::Left;
        }
    }
}
pub async fn expire(
    tx: &mut Transaction<'_, Postgres>,
    stored: &mut StoredCall,
) -> std::result::Result<bool, crate::call_push::MembershipError> {
    if stored.call.state == CallState::Ended {
        return Ok(false);
    }
    let (_, members) = crate::call_push::members(tx, stored.call.channel_id).await?;
    expire_with_members(tx, stored, &members).await
}

async fn expire_with_members(
    tx: &mut Tx<'_>,
    stored: &mut StoredCall,
    members: &std::collections::BTreeMap<u64, (i16, bool)>,
) -> std::result::Result<bool, crate::call_push::MembershipError> {
    if stored.call.state == CallState::Ended {
        return Ok(false);
    }
    let mut changed = false;
    let current = now();
    for p in &mut stored.call.participants {
        let expired = !members.contains_key(&p.user_id)
            || (stored.call.state == CallState::Active
                && p.state == CallParticipantState::Invited
                && current >= stored.call.expires_at_ms)
            || (p.state == CallParticipantState::Joined
                && stored
                    .claims
                    .get(&p.user_id)
                    .is_none_or(|c| c.lease_until <= current));
        if expired
            && matches!(
                p.state,
                CallParticipantState::Invited | CallParticipantState::Joined
            )
        {
            p.state = CallParticipantState::Left;
            changed = true;
        }
    }
    let joined = stored
        .call
        .participants
        .iter()
        .filter(|p| p.state == CallParticipantState::Joined)
        .count();
    if (stored.call.state == CallState::Ringing && current >= stored.call.expires_at_ms)
        || (stored.call.state == CallState::Active
            && (joined == 0 || (stored.channel_type == 0 && joined < 2)))
    {
        finish(stored, CallEndReason::Timeout);
        changed = true;
    }
    if changed {
        stored.call.version += 1;
        for p in &stored.call.participants {
            if p.state == CallParticipantState::Left
                && stored.call.transport == CallTransport::Livekit
            {
                if let Some(c) = stored.claims.get(&p.user_id) {
                    effect(
                        tx,
                        &stored.call,
                        "remove_participant",
                        json!({"identity": identity(stored.call.call_id,p.user_id,&c.device)}),
                    )
                    .await?;
                }
            }
        }
        let state = state_name(&stored.call.state);
        sqlx::query(
            "UPDATE privchat_calls SET document=$2,state=$3,updated_at=$4 WHERE call_id=$1",
        )
        .bind(stored.call.call_id as i64)
        .bind(sqlx::types::Json(&*stored))
        .bind(state)
        .bind(now())
        .execute(&mut **tx)
        .await?;
        save_effects(tx, stored, true).await?;
    }
    Ok(changed)
}

pub mod reads;

pub mod invite;
pub mod config;
pub mod mutation;
