//! Durable call state. Row locks serialize devices; commands and effects commit with state.
use super::call_config::CallConfig;
use crate::rpc::error::{RpcError, RpcResult};
use privchat_protocol::rpc::call::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use privchat_logic::call_store::{self as store, reads::Lookup};
use std::collections::BTreeMap;
pub mod components;
mod peer;
mod push;
pub use push::{
    CallHttpPushProvider, CallPushNotification, CallPushProvider, CallPushResult, CallPushWorker,
};

fn db(_: sqlx::Error) -> RpcError {
    RpcError::from_code(
        privchat_protocol::ErrorCode::ServiceUnavailable,
        "Call storage unavailable".into(),
    )
}
fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
fn encode<T: Serialize>(value: T) -> RpcResult<Value> {
    serde_json::to_value(value).map_err(|_| RpcError::internal("Call encoding failed"))
}
use privchat_logic::call_push::StoredCall;

#[derive(Clone)]
pub struct CallService {
    pub pool: PgPool,
    pub(crate) push_directory: Option<std::sync::Arc<crate::auth::DeviceManagerDb>>,
    pub config: CallConfig,
    credentials: Option<(String, String)>,
    turn_secret: Option<String>,
}
impl CallService {
    // Keep local policy available for a later managed enable, while failing closed at startup.
    pub fn configured(pool: PgPool, config: CallConfig) -> Self {
        Self::from_environment(pool.clone(), config.clone()).unwrap_or_else(|_| {
            tracing::error!("Local call configuration unavailable; calls disabled until a valid managed apply");
            let mut config = config;
            config.enabled = false;
            Self { pool, config, push_directory: None, credentials: None, turn_secret: None }
        })
    }
    pub fn new(
        pool: PgPool,
        config: CallConfig,
        credentials: Option<(String, String)>,
    ) -> anyhow::Result<Self> {
        let secret = if config.enabled && config.peer.enabled && config.peer.allow_turn {
            std::env::var(&config.peer.turn_secret_env).ok()
        } else {
            None
        };
        Self::with_peer_secret(pool, config, credentials, secret)
    }
    pub fn with_peer_secret(
        pool: PgPool,
        config: CallConfig,
        credentials: Option<(String, String)>,
        turn_secret: Option<String>,
    ) -> anyhow::Result<Self> {
        config.validate()?;
        if config.enabled && !config.livekit_url.is_empty() {
            anyhow::ensure!(
                credentials
                    .as_ref()
                    .is_some_and(|(k, s)| !k.is_empty() && !s.is_empty()),
                "LiveKit credentials unavailable"
            );
        }
        let turn_secret =
            turn_secret.filter(|_| config.enabled && config.peer.enabled && config.peer.allow_turn);
        if config.enabled && config.peer.enabled && config.peer.allow_turn {
            anyhow::ensure!(
                turn_secret.as_ref().is_some_and(|s| s.len() >= 16),
                "TURN secret unavailable or too short"
            );
        }
        Ok(Self {
            push_directory: None,
            pool,
            config,
            credentials,
            turn_secret,
        })
    }
    pub fn from_environment(pool: PgPool, config: CallConfig) -> anyhow::Result<Self> {
        let credentials = if config.enabled {
            Some((
                std::env::var(&config.api_key_env).unwrap_or_default(),
                std::env::var(&config.api_secret_env).unwrap_or_default(),
            ))
        } else {
            None
        };
        Self::new(pool, config, credentials)
    }
    pub fn capabilities(&self) -> CallCapabilitiesResponse {
        CallCapabilitiesResponse {
            enabled: self.config.enabled,
            peer_enabled: self.config.enabled && self.config.peer.enabled,
            livekit_enabled: self.config.enabled
                && !self.config.livekit_url.is_empty()
                && self.credentials.is_some(),
            audio_participant_limit: self.config.audio_participant_limit,
            video_participant_limit: self.config.video_participant_limit,
            ringing_timeout_seconds: self.config.ringing_timeout_seconds,
            heartbeat_lease_seconds: self.config.heartbeat_lease_seconds,
        }
    }
    fn enabled(&self) -> RpcResult<()> {
        if !self.config.enabled {
            return Err(RpcError::from_code(
                privchat_protocol::ErrorCode::ServiceUnavailable,
                "Calls disabled".into(),
            ));
        }
        Ok(())
    }
    fn limit(&self, kind: CallMediaKind) -> usize {
        (match kind {
            CallMediaKind::Audio => self.config.audio_participant_limit,
            CallMediaKind::Video => self.config.video_participant_limit,
        }) as usize
    }
    // Read authoritative membership, not the in-memory channel cache. DB channel types are 0/1.
    async fn members(tx:&mut Transaction<'_,Postgres>,channel:u64)->RpcResult<(i16,BTreeMap<u64,(i16,bool)>)>{
        privchat_logic::call_push::members(tx,channel).await.map_err(Self::membership_error)
    }
    fn membership_error(e: privchat_logic::call_push::MembershipError) -> RpcError {
        use privchat_logic::call_push::MembershipError;
        match e {
            MembershipError::Database(e)=>db(e),
            MembershipError::Missing=>RpcError::not_found("Channel unavailable"),
            MembershipError::Unsupported=>RpcError::validation("Calls require a direct or group channel"),
        }
    }
    async fn not_blocked(tx:&mut Transaction<'_,Postgres>,a:u64,b:u64)->RpcResult<()>{
        if privchat_logic::call_push::blocked(tx,a,b).await.map_err(db)? {
            return Err(RpcError::forbidden("Call blocked by contact policy"));
        }
        Ok(())
    }
    async fn load(tx: &mut Transaction<'_, Postgres>, id: u64) -> RpcResult<StoredCall> {
        let value = store::load(tx, id).await.map_err(db)?
                .ok_or_else(|| RpcError::not_found("Call unavailable"))?;
        serde_json::from_value(value).map_err(|_| RpcError::internal("Invalid stored call"))
    }
    async fn save(
        tx: &mut Transaction<'_, Postgres>,
        stored: &StoredCall,
        notify: bool,
    ) -> RpcResult<()> {
        store::save(tx, stored, notify).await.map_err(db)
    }
    async fn expire(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        stored: &mut StoredCall,
    ) -> RpcResult<bool> {
        store::expire(tx, stored).await.map_err(Self::membership_error)
    }
    pub async fn invite(
        &self,
        actor: u64,
        device: &str,
        req: CallInviteRequest,
    ) -> RpcResult<Value> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        use store::invite::{self, Invite, Outcome};
        let (runtime, revision) = self.runtime_revision_in(&mut tx).await?;
        runtime.enabled()?;
        let input = Invite {
            actor, device: device.into(), id: crate::infra::next_message_id(),
            revision,
            peer: runtime.config.peer.enabled, livekit: !runtime.config.livekit_url.is_empty(),
            limit: runtime.limit(req.media_kind) as u32,
            ringing: runtime.config.ringing_timeout_seconds,
            lease: runtime.config.heartbeat_lease_seconds,
            req,
        };
        let unavailable = || RpcError::from_code(
            privchat_protocol::ErrorCode::ServiceUnavailable,
            "Call invitation unavailable".into(),
        );
        let answer = match std::env::var("PRIVCHAT_REMOTE_CALL_INVITES") {
            Ok(v) if v == "1" => {
                tx.commit().await.map_err(db)?;
                let view = self.push_directory.as_ref()
                    .and_then(|manager| manager.session_reader.get())
                    .ok_or_else(unavailable)?;
                let _guard = crate::regional::device_session_view().await.map_err(|_| unavailable())?;
                let link = privchat_internal::directory_link::moderation::Remote {
                    view,
                    trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
                };
                invite::remote(&link, crate::regional::enabled(), &input).await.map_err(|_| unavailable())?
            }
            Ok(v) if v != "0" => return Err(unavailable()),
            Err(std::env::VarError::NotUnicode(_)) => return Err(unavailable()),
            _ => {
                let answer = invite::execute(&mut tx,&input).await.map_err(|_| unavailable())?;
                tx.commit().await.map_err(db)?;
                answer
            }
        };
        match answer {
            Outcome::Accepted(value) => encode(value),
            Outcome::Invalid(msg) => Err(RpcError::validation(msg)),
            Outcome::Denied(msg) => Err(RpcError::forbidden(msg)),
            Outcome::Missing => Err(RpcError::not_found("Channel unavailable")),
            Outcome::PeerDisabled => Err(RpcError::from_code(
                privchat_protocol::ErrorCode::ServiceUnavailable,
                "Direct peer calls unavailable; peer transport must be enabled".into(),
            )),
        }
    }
    pub async fn mutate(
        &self,
        route: &str,
        actor: u64,
        device: &str,
        req: CallMutationRequest,
    ) -> RpcResult<Value> {
        use store::mutation::{self, Mutation, Outcome};
        let input = Mutation { actor, device: device.into(), route: route.into(), req };
        let unavailable = || RpcError::from_code(
            privchat_protocol::ErrorCode::ServiceUnavailable,
            "Call command unavailable".into(),
        );
        let answer = match std::env::var("PRIVCHAT_REMOTE_CALL_MUTATIONS") {
            Ok(v) if v == "1" => {
                let view = self.push_directory.as_ref()
                    .and_then(|manager| manager.session_reader.get())
                    .ok_or_else(unavailable)?;
                let _guard = crate::regional::device_session_view().await.map_err(|_| unavailable())?;
                let link = privchat_internal::directory_link::moderation::Remote {
                    view,
                    trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
                };
                mutation::remote(&link, crate::regional::enabled(), &input).await.map_err(|_| unavailable())?
            }
            Ok(v) if v != "0" => return Err(unavailable()),
            Err(std::env::VarError::NotUnicode(_)) => return Err(unavailable()),
            _ => {
                let mut tx = self.pool.begin().await.map_err(db)?;
                let runtime = self.runtime_in(&mut tx).await?;
                runtime.enabled()?;
                let answer = mutation::execute(&mut tx, &runtime.media(), &input)
                    .await.map_err(|_| unavailable())?;
                tx.commit().await.map_err(db)?;
                answer
            }
        };
        match answer {
            Outcome::Changed(value) => encode(value),
            Outcome::Joined(value) => encode(value),
            Outcome::Invalid(msg) => Err(RpcError::validation(msg)),
            Outcome::Denied(msg) => Err(RpcError::forbidden(msg)),
            Outcome::Missing(msg) => Err(RpcError::not_found(msg)),
        }
    }
    async fn remote_read(&self, actor: u64, call: Option<u64>) -> RpcResult<Option<Lookup>> {
        let unavailable = || RpcError::from_code(
            privchat_protocol::ErrorCode::ServiceUnavailable,
            "Call lookup unavailable".into(),
        );
        match std::env::var("PRIVCHAT_REMOTE_CALL_READS") {
            Err(std::env::VarError::NotPresent) => return Ok(None),
            Ok(v) if v == "0" => return Ok(None),
            Ok(v) if v == "1" => (),
            _ => return Err(unavailable()),
        }
        self.runtime().await?.enabled()?;
        let view = self.push_directory.as_ref()
            .and_then(|manager| manager.session_reader.get())
            .ok_or_else(unavailable)?;
        let _guard = crate::regional::device_session_view().await.map_err(|_| unavailable())?;
        let link = privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        };
        store::reads::remote(&link, crate::regional::enabled(), actor, call)
            .await.map(Some).map_err(|_| unavailable())
    }

    pub async fn get(&self, actor: u64, id: u64) -> RpcResult<CallSnapshot> {
        let result = if let Some(answer) = self.remote_read(actor, Some(id)).await? {
            answer
        } else {
            let mut tx = self.pool.begin().await.map_err(db)?;
            self.runtime_in(&mut tx).await?.enabled()?;
            let answer = store::reads::one(&mut tx, actor, id).await.map_err(Self::membership_error)?;
            tx.commit().await.map_err(db)?;
            answer
        };
        match result {
            Lookup::Found(call) => Ok(call),
            Lookup::Missing => Err(RpcError::not_found("Call unavailable")),
            Lookup::Denied => Err(RpcError::forbidden("Call unavailable to this user")),
            Lookup::Active(_) => Err(RpcError::internal("Unexpected call list")),
        }
    }

    pub async fn active(&self, actor: u64) -> RpcResult<CallActiveResponse> {
        self.enabled()?;
        if let Some(answer) = self.remote_read(actor, None).await? {
            let Lookup::Active(calls) = answer else {
                return Err(RpcError::internal("Unexpected call snapshot"));
            };
            return Ok(CallActiveResponse { calls });
        }
        let ids = store::active(&self.pool, actor).await.map_err(db)?;
        let mut calls = Vec::new();
        for id in ids {
            match self.get(actor, id as u64).await {
                Ok(call) if store::reads::active_for(&call, actor) => calls.push(call),
                Ok(_) => (),
                Err(e) if e.code == privchat_protocol::ErrorCode::PermissionDenied => (),
                Err(e) => return Err(e),
            }
        }
        Ok(CallActiveResponse { calls })
    }
    pub async fn sweep(&self) -> RpcResult<()> {
        if let Some(mode) = std::env::var_os("PRIVCHAT_REMOTE_CALL_SWEEP")
            .filter(|value| value != "0")
        {
            let unavailable = || RpcError::from_code(
                privchat_protocol::ErrorCode::ServiceUnavailable,
                "Call sweep unavailable".into(),
            );
            if mode != "1" {
                return Err(unavailable());
            }
            // Membership and device changes must be visible before expiry
            // decides who left and reconciles the notification outbox.
            let _view = crate::regional::device_session_view().await.map_err(|_| unavailable())?;
            let view = self.push_directory.as_ref()
                .and_then(|manager| manager.session_reader.get())
                .ok_or_else(unavailable)?;
            let link = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            link.call_sweep(crate::regional::enabled()).await.map_err(|_| unavailable())?;
            return Ok(());
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        store::sweep_peer(&mut tx).await.map_err(db)?;
        tx.commit().await.map_err(db)?;
        for id in store::sweep_candidates(&self.pool).await.map_err(db)? {
            let mut tx = self.pool.begin().await.map_err(db)?;
            store::sweep_one(&mut tx, id).await.map_err(Self::membership_error)?;
            tx.commit().await.map_err(db)?;
        }
        Ok(())
    }
    fn media(&self) -> store::mutation::Media<'_> {
        store::mutation::Media {
            config: &self.config,
            credentials: &self.credentials,
            turn_secret: &self.turn_secret,
        }
    }
    pub fn room(call: &CallSnapshot) -> String {
        store::mutation::Media::room(call)
    }
    fn token(&self, claims: Value) -> RpcResult<String> {
        self.media().token(claims).map_err(|_| RpcError::internal("Call credential generation failed"))
    }
    pub fn join_token(&self, call: &CallSnapshot, actor: u64, device: &str, expires: i64) -> RpcResult<String> {
        if call.transport != CallTransport::Livekit {
            return Err(RpcError::forbidden("Peer calls do not receive SFU credentials"));
        }
        self.media().join_token(call, actor, device, expires)
            .map_err(|_| RpcError::internal("Call credential generation failed"))
    }
    pub async fn media_cleanup(
        &self,
        call: &CallSnapshot,
        identity: Option<&str>,
    ) -> RpcResult<()> {
        if call.transport == CallTransport::Webrtc {
            return Ok(());
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        let runtime = self.runtime_in(&mut tx).await?;
        let service = &runtime;
        let (key, _) = service
            .credentials
            .as_ref()
            .ok_or_else(|| RpcError::internal("LiveKit unavailable"))?;
        let grant = if identity.is_some() {
            json!({"roomAdmin":true,"room":Self::room(call)})
        } else {
            json!({"roomCreate":true})
        };
        let token =
            service.token(json!({"iss":key,"nbf":now()/1000-5,"exp":now()/1000+60,"video":grant}))?;
        let method = if identity.is_some() {
            "RemoveParticipant"
        } else {
            "DeleteRoom"
        };
        let mut base = url::Url::parse(&service.config.livekit_url)
            .map_err(|_| RpcError::internal("Invalid LiveKit URL"))?;
        let scheme = if base.scheme() == "wss" {
            "https"
        } else {
            "http"
        };
        base.set_scheme(scheme)
            .map_err(|_| RpcError::internal("Invalid LiveKit URL"))?;
        base.set_path(&format!("/twirp/livekit.RoomService/{method}"));
        let body = match identity {
            Some(id) => json!({"room":Self::room(call),"identity":id}),
            None => json!({"room":Self::room(call)}),
        };
        let response = reqwest::Client::new()
            .post(base)
            .timeout(std::time::Duration::from_secs(5))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .map_err(|_| RpcError::internal("LiveKit cleanup unavailable"))?;
        if response.status().is_success() {
            tx.commit().await.map_err(db)?;
            return Ok(());
        }
        // Only Twirp not_found is an idempotent success, not every HTTP 404.
        let body: Value = response.json().await.unwrap_or(Value::Null);
        tx.commit().await.map_err(db)?;
        if body.get("code").and_then(Value::as_str) == Some("not_found") {
            Ok(())
        } else {
            Err(RpcError::internal("LiveKit cleanup rejected"))
        }
    }
}
