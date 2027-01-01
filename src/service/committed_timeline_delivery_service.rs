// Copyright 2024 Shanghai Boyu Information Technology Co., Ltd.
// https://privchat.dev

//! Reliable post-commit timeline dispatch.
//!
//! `DispatchOutboxStore` owns the PostgreSQL lease/fencing state machine.
//! `CommittedTimelineDeliveryService` owns mapping and online/offline handoff.

use crate::error::{Result, ServerError};
use crate::infra::connection_manager::FanoutPush;
use crate::infra::MessageRouter;
use crate::repository::PgMessageRepository;
use crate::service::OfflineQueueService;
use futures::stream::{self, StreamExt};
use privchat_logic::dispatch::{self, ClaimedEvent, Lease, Payload, RecoveryAudit, MAX_ATTEMPTS};
#[cfg(test)]
use privchat_logic::dispatch::{DEAD_RETENTION_MS, DISPATCHED_RETENTION_MS};
use privchat_logic::dispatch::wire::Maintenance;
use privchat_logic::notices::{self, Batch, Notice, Request};
use privchat_protocol::{
    CanonicalTimelineEvent, ContentMessageType, FlatBufferMessage, MessageSetting,
    PushMessageRequest, CANONICAL_TIMELINE_EVENT_SCHEMA_V1, CANONICAL_TIMELINE_PUSH_TOPIC_V1,
};
use sqlx::{FromRow, PgPool};

impl From<dispatch::Error> for ServerError {
    fn from(error: dispatch::Error) -> Self {
        match error {
            dispatch::Error::Database(msg) => Self::Database(msg),
            dispatch::Error::NotFound(msg) => Self::NotFound(msg),
            dispatch::Error::Duplicate(msg) => Self::Duplicate(msg),
        }
    }
}
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tracing::{error, info, warn};

const DEFAULT_CHUNK_SIZE: i64 = 100;
const PER_BATCH_CONCURRENCY: usize = 50;
mod immediate;
const WORKER_IDLE_DELAY: Duration = Duration::from_millis(100);
const PARENT_RECONCILE_INTERVAL: Duration = Duration::from_secs(1);
const RETENTION_SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const RETENTION_BATCH_SIZE: i64 = 1_000;
#[derive(Debug, Clone, FromRow)]
pub struct ClaimedDispatchRecipient {
    pub event_id: i64,
    pub user_id: i64,
    pub attempts: i32,
    pub lease_token: i64,
    pub pts: i64,
    pub server_msg_id: i64,
    pub local_message_id: Option<i64>,
    pub channel_id: i64,
    /// Wire channel type from commit_log (Direct=1, Group=2, Room=3).
    pub channel_type: i16,
    pub message_type: String,
    pub content: serde_json::Value,
    pub server_timestamp: i64,
    pub sender_id: i64,
    pub event_schema_version: Option<i16>,
    pub canonical_event: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchRecipientState {
    OnlineSent = 1,
    OfflineQueued = 2,
    Dead = 3,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecipientDeliveryOutcome {
    OnlineSent,
    OfflineQueued,
    RetryScheduled {
        error: String,
    },
    Dead {
        error: String,
    },
    Fenced,
    /// Dispatch finished, but the fenced database writeback failed. The row is
    /// still owned until its lease expires, so it must not be reported as a
    /// scheduled retry.
    CompletionFailed {
        error: String,
    },
}

#[derive(Debug, Clone)]
pub struct DispatchOutcome {
    pub event_id: u64,
    pub user_id: u64,
    pub outcome: RecipientDeliveryOutcome,
}

#[derive(Debug, Clone)]
struct DispatchCompletion {
    claim: Lease,
    terminal_state: Option<DispatchRecipientState>,
    error_message: Option<String>,
}

impl DispatchCompletion {
    fn new(
        claim: Lease,
        terminal_state: Option<DispatchRecipientState>,
        error_message: Option<String>,
    ) -> Self {
        Self {
            claim,
            terminal_state,
            error_message,
        }
    }
}

enum DispatchResolution {
    Completion(DispatchCompletion),
    OfflineCandidate {
        claim: Lease,
        push: Arc<FanoutPush>,
    },
}

type OfflineDispatchBatches = BTreeMap<i64, (Arc<FanoutPush>, Vec<Lease>)>;

fn partition_dispatch_resolutions(
    resolutions: Vec<DispatchResolution>,
) -> (Vec<DispatchCompletion>, OfflineDispatchBatches) {
    let mut completions = Vec::with_capacity(resolutions.len());
    let mut offline_by_event = BTreeMap::new();
    for resolution in resolutions {
        match resolution {
            DispatchResolution::Completion(completion) => completions.push(completion),
            DispatchResolution::OfflineCandidate { claim, push } => {
                let entry = offline_by_event
                    .entry(claim.event_id)
                    .or_insert_with(|| (push, Vec::new()));
                entry.1.push(claim);
            }
        }
    }
    (completions, offline_by_event)
}

impl ClaimedDispatchRecipient {
    fn lease(&self) -> Lease {
        Lease {
            event_id: self.event_id,
            user_id: self.user_id,
            attempts: self.attempts,
            lease_token: self.lease_token,
            server_msg_id: self.server_msg_id,
            channel_id: self.channel_id,
            channel_type: self.channel_type,
            sender_id: self.sender_id,
        }
    }
}

#[derive(Clone)]
pub struct DispatchOutboxStore {
    repository: Option<Arc<PgMessageRepository>>,
    pool: Arc<PgPool>,
}

impl DispatchOutboxStore {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool, repository: None }
    }

    pub(crate) fn for_repository(repo: Arc<PgMessageRepository>) -> Self {
        Self { pool: Arc::new(repo.pool().clone()), repository: Some(repo) }
    }

    pub(crate) async fn claim_recovery_hint(
        &self,
        request_id: uuid::Uuid,
        event_id: i64,
        user_id: i64,
        key_fingerprint: &str,
    ) -> Result<(RecoveryAudit, bool)> {
        if let Some((remote, regional)) = self.remote_writer() {
            return Ok(dispatch::recovery::claim(&remote, regional, request_id, event_id, user_id, key_fingerprint).await?);
        }
        Ok(dispatch::Store(&self.pool)
            .claim_recovery_hint(request_id, event_id, user_id, key_fingerprint)
            .await?)
    }

    pub(crate) async fn record_recovery_result(
        &self,
        request_id: uuid::Uuid,
        event_id: i64,
        user_id: i64,
        notified_sessions: i32,
    ) -> Result<()> {
        if let Some((remote, regional)) = self.remote_writer() {
            return Ok(dispatch::recovery::finish(&remote, regional, request_id, event_id, user_id, notified_sessions).await?);
        }
        Ok(dispatch::Store(&self.pool)
            .record_recovery_result(request_id, event_id, user_id, notified_sessions)
            .await?)
    }

    pub async fn claim_pending(
        &self,
        owner: &str,
        limit: i64,
    ) -> Result<Vec<ClaimedDispatchRecipient>> {
        self.claim(owner, limit, None).await
    }

    pub async fn claim_event(
        &self,
        owner: &str,
        event_id: u64,
    ) -> Result<Vec<ClaimedDispatchRecipient>> {
        self.claim(owner, DEFAULT_CHUNK_SIZE, Some(event_id as i64))
            .await
    }

    async fn claim(
        &self,
        owner: &str,
        limit: i64,
        event_id: Option<i64>,
    ) -> Result<Vec<ClaimedDispatchRecipient>> {
        // Keep the owned per-recipient interface for existing callers.
        let mut rows = Vec::new();
        for event in self.claim_groups(owner, limit, event_id).await? {
            let (payload, leases) = event.into_parts();
            for lease in leases {
                rows.push(ClaimedDispatchRecipient {
                    event_id: lease.event_id,
                    user_id: lease.user_id,
                    attempts: lease.attempts,
                    lease_token: lease.lease_token,
                    pts: payload.pts,
                    server_msg_id: lease.server_msg_id,
                    local_message_id: payload.local_message_id,
                    channel_id: lease.channel_id,
                    channel_type: lease.channel_type,
                    message_type: payload.message_type.clone(),
                    content: payload.content.clone(),
                    server_timestamp: payload.server_timestamp,
                    sender_id: lease.sender_id,
                    event_schema_version: payload.event_schema_version,
                    canonical_event: payload.canonical_event.clone(),
                });
            }
        }
        Ok(rows)
    }

    async fn claim_groups(
        &self,
        owner: &str,
        limit: i64,
        event_id: Option<i64>,
    ) -> Result<Vec<ClaimedEvent>> {
        if let Some((remote, regional)) = self.remote_writer() {
            return dispatch::claim::remote(&remote, regional, event_id, limit).await
                .map_err(|e| ServerError::Database(format!("dispatch claim failed: {e}")));
        }
        let token = (rand::random::<u64>() & i64::MAX as u64) as i64;
        Ok(dispatch::Store(&self.pool)
            .claim(owner, limit, event_id, token)
            .await?)
    }

    pub async fn complete(
        &self,
        claim: &ClaimedDispatchRecipient,
        terminal_state: Option<DispatchRecipientState>,
        error_message: Option<&str>,
    ) -> Result<RecipientDeliveryOutcome> {
        let completion = DispatchCompletion::new(
            claim.lease(),
            terminal_state,
            error_message.map(str::to_string),
        );
        let mut outcomes = self.complete_many(&[completion]).await?;
        Ok(outcomes.pop().expect("single completion has one outcome"))
    }

    async fn complete_many(
        &self,
        completions: &[DispatchCompletion],
    ) -> Result<Vec<RecipientDeliveryOutcome>> {
        if completions.is_empty() {
            return Ok(Vec::new());
        }
        let now = chrono::Utc::now().timestamp_millis();
        let mut updates = Vec::with_capacity(completions.len());
        let mut planned_outcomes = Vec::with_capacity(completions.len());

        for completion in completions {
            let (state, retry_at, outcome) = completion_values(
                &completion.claim,
                completion.terminal_state,
                completion.error_message.as_deref(),
                now,
            );
            updates.push(dispatch::Completion {
                event_id: completion.claim.event_id,
                user_id: completion.claim.user_id,
                attempts: completion.claim.attempts,
                lease_token: completion.claim.lease_token,
                state,
                retry_at,
                error: completion.error_message.as_deref(),
            });
            planned_outcomes.push(outcome);
        }
        let updated = if let Some((remote, regional)) = self.remote_writer() {
            dispatch::wire::remote(&remote, regional, &mut updates).await
                .map_err(|e| ServerError::Database(format!("dispatch completion failed: {e}")))?
        } else {
            dispatch::Store(&self.pool).complete(&updates).await?
        };
        Ok(updated
            .into_iter()
            .zip(planned_outcomes)
            .map(|(ok, outcome)| {
                if ok {
                    outcome
                } else {
                    RecipientDeliveryOutcome::Fenced
                }
            })
            .collect())
    }

    fn remote_writer(&self) -> Option<(privchat_internal::directory_link::moderation::Remote<'_>, bool)> {
        let repo = self.repository.as_ref()?;
        let regional = crate::regional::enabled();
        let view = if regional { repo.receipt_view.get() } else { repo.commit_view.get() }?;
        let remote = privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        };
        Some((remote, regional))
    }

    async fn maintenance(&self, task: Maintenance, limit: i64, now_ms: i64) -> Result<u64> {
        if let Some((remote, regional)) = self.remote_writer() {
            return dispatch::wire::maintain(&remote, regional, task, limit).await
                .map_err(|e| ServerError::Database(format!("dispatch maintenance failed: {e}")));
        }
        let store = dispatch::Store(&self.pool);
        Ok(match task {
            Maintenance::Expire => store.expire_exhausted_leases(limit).await?,
            Maintenance::Reconcile => store.reconcile_terminal_parents(limit).await?,
            Maintenance::Cleanup => store.cleanup_retained(now_ms, limit).await?,
        })
    }

    async fn expire_exhausted_leases(&self, limit: i64) -> Result<u64> {
        let expired = self.maintenance(Maintenance::Expire, limit, 0).await?;
        if expired != 0 {
            crate::infra::metrics::record_dispatch_dead("lease_expired", expired);
            warn!(expired, "exhausted dispatch leases marked DEAD");
        }
        Ok(expired)
    }

    async fn maintain_outbox(&self, limit: i64) -> Result<()> {
        self.expire_exhausted_leases(limit).await?;
        self.reconcile_terminal_parents(limit).await?;
        Ok(())
    }

    pub async fn reconcile_terminal_parents(&self, limit: i64) -> Result<u64> {
        self.maintenance(Maintenance::Reconcile, limit, 0).await
    }
    pub async fn cleanup_retained(&self, now_ms: i64, limit: i64) -> Result<u64> {
        self.maintenance(Maintenance::Cleanup, limit, now_ms).await
    }
}

#[derive(Clone)]
pub struct CommittedTimelineDeliveryService {
    store: DispatchOutboxStore,
    message_router: Arc<MessageRouter>,
    message_repository: Arc<PgMessageRepository>,
    offline_queue: Arc<OfflineQueueService>,
    global_fanout: Arc<Semaphore>,
    notice_wake: Arc<tokio::sync::Notify>,
    immediate: Arc<immediate::Admission>,
    worker_id: String,
}

impl CommittedTimelineDeliveryService {
    pub fn new(
        pool: Arc<PgPool>,
        message_router: Arc<MessageRouter>,
        message_repository: Arc<PgMessageRepository>,
        offline_queue: Arc<OfflineQueueService>,
        global_fanout: Arc<Semaphore>,
        worker_id: impl Into<String>,
    ) -> Self {
        Self {
            store: DispatchOutboxStore { pool, repository: Some(message_repository.clone()) },
            message_router,
            message_repository,
            offline_queue,
            global_fanout,
            notice_wake: Default::default(),
            immediate: Default::default(),
            worker_id: worker_id.into(),
        }
    }

    pub(crate) fn schedule_event(self: &Arc<Self>, event_id: u64) {
        self.immediate.submit(|| {
            let delivery = self.clone();
            async move {
                if let Err(error) = delivery.dispatch_event(event_id).await {
                    warn!(event_id, %error, "immediate dispatch failed; outbox worker will retry");
                }
            }
        });
    }

    async fn dispatch_event(&self, event_id: u64) -> Result<Vec<DispatchOutcome>> {
        let claims = self
            .store
            .claim_groups(&self.worker_id, DEFAULT_CHUNK_SIZE, Some(event_id as i64))
            .await?;
        self.dispatch_claims(claims).await
    }

    pub async fn process_once(&self) -> Result<Vec<DispatchOutcome>> {
        let claims = self
            .store
            .claim_groups(&self.worker_id, DEFAULT_CHUNK_SIZE, None)
            .await?;
        self.dispatch_claims(claims).await
    }

    pub async fn start(&self) -> Result<()> {
        info!(worker_id = %self.worker_id, "CommittedTimelineDeliveryService started");
        let mut last_retention_sweep = tokio::time::Instant::now() - RETENTION_SWEEP_INTERVAL;
        let mut last_parent_reconcile = tokio::time::Instant::now() - PARENT_RECONCILE_INTERVAL;
        loop {
            if last_parent_reconcile.elapsed() >= PARENT_RECONCILE_INTERVAL {
                if let Err(error) = self.store.maintain_outbox(DEFAULT_CHUNK_SIZE).await {
                    warn!(%error, "dispatch outbox maintenance failed");
                }
                last_parent_reconcile = tokio::time::Instant::now();
            }
            if last_retention_sweep.elapsed() >= RETENTION_SWEEP_INTERVAL {
                match self
                    .store
                    .cleanup_retained(chrono::Utc::now().timestamp_millis(), RETENTION_BATCH_SIZE)
                    .await
                {
                    Ok(removed) if removed > 0 => {
                        info!(removed, "dispatch outbox retention sweep completed")
                    }
                    Ok(_) => {}
                    Err(error) => warn!(%error, "dispatch outbox retention sweep failed"),
                }
                last_retention_sweep = tokio::time::Instant::now();
            }
            match self.process_once().await {
                Ok(outcomes) if outcomes.is_empty() => self.immediate.wait_after_empty().await,
                Ok(_) => {}
                Err(e) => {
                    error!(error = %e, "dispatch outbox worker iteration failed");
                    tokio::time::sleep(WORKER_IDLE_DELAY).await;
                }
            }
        }
    }

    async fn dispatch_claims(&self, claims: Vec<ClaimedEvent>) -> Result<Vec<DispatchOutcome>> {
        let service = self.clone();
        let jobs = claims.into_iter().flat_map(dispatch_jobs);
        let resolutions: Vec<DispatchResolution> = stream::iter(jobs)
            .map(move |(claim, push)| {
                let service = service.clone();
                async move { service.resolve_online_claim(claim, push).await }
            })
            .buffer_unordered(PER_BATCH_CONCURRENCY)
            .collect()
            .await;

        let (mut completions, offline_by_event) = partition_dispatch_resolutions(resolutions);

        // Every recipient of one event receives the same wire payload. Persist
        // all offline copies with one Redis pipeline instead of one round trip
        // per user, while retaining one fenced PostgreSQL state row per user.
        let service = self.clone();
        let offline_completions: Vec<Vec<DispatchCompletion>> =
            stream::iter(offline_by_event.into_values())
                .map(move |(push, claims)| {
                    let service = service.clone();
                    async move { service.resolve_offline_batch(push, claims).await }
                })
                .buffer_unordered(PER_BATCH_CONCURRENCY)
                .collect()
                .await;
        completions.extend(offline_completions.into_iter().flatten());

        let delivery_outcomes = self.store.complete_many(&completions).await?;
        let outcomes = completions
            .into_iter()
            .zip(delivery_outcomes)
            .map(|(completion, outcome)| {
                if matches!(outcome, RecipientDeliveryOutcome::Dead { .. }) {
                    crate::infra::metrics::record_dispatch_dead("delivery_failed", 1);
                    warn!(
                        event_id = completion.claim.event_id,
                        user_id = completion.claim.user_id,
                        error = completion
                            .error_message
                            .as_deref()
                            .unwrap_or("dispatch exhausted"),
                        "dispatch recipient DEAD"
                    );
                }
                DispatchOutcome {
                    event_id: completion.claim.event_id as u64,
                    user_id: completion.claim.user_id as u64,
                    outcome,
                }
            })
            .collect();

        Ok(outcomes)
    }

    async fn resolve_online_claim(&self, claim: Lease, push: SharedPush) -> DispatchResolution {
        let _permit = match self.global_fanout.acquire().await {
            Ok(permit) => permit,
            Err(_) => {
                return DispatchResolution::Completion(DispatchCompletion::new(
                    claim,
                    None,
                    Some("global fanout semaphore closed".to_string()),
                ));
            }
        };

        let push = match push {
            Ok(push) => push,
            Err(e) => {
                return DispatchResolution::Completion(DispatchCompletion::new(
                    claim,
                    None,
                    Some(e.to_string()),
                ));
            }
        };
        match self
            .message_router
            .route_fanout_to_user(&(claim.user_id as u64), &push)
            .await
        {
            Ok(route) if route.success_count > 0 => {
                // 🔴 长连接投递成功 → 告诉 Push Planner 把这条的推送取消掉。
                //
                // DomainEvent::MessageDelivered 以前**从来没有人发布过**：planner 里那个
                // handler 是死代码，"送达即取消推送"的设计存在于代码里但从未生效。
                // 而现在推送改成了延迟发送、靠取消来避免打扰在线用户——这条事件就是唯一的
                // 取消来源，不发布的话在线用户会被自己正在看的消息通知一遍。
                if let Some(event_bus) =
                    crate::handler::send_message_handler::get_global_event_bus()
                {
                    let event = crate::domain::events::DomainEvent::MessageDelivered {
                        message_id: claim.server_msg_id as u64,
                        user_id: claim.user_id as u64,
                        device_id: String::new(),
                        timestamp: chrono::Utc::now().timestamp(),
                    };
                    if let Err(error) = event_bus.publish(event) {
                        tracing::warn!(
                            "发布 MessageDelivered 失败（该消息的推送将照常发出）: {error}"
                        );
                    }
                }
                if let Some(ack_session_id) = route
                    .delivery_report
                    .as_ref()
                    .and_then(|report| report.acknowledged_sessions.first())
                    .copied()
                {
                    if let Err(error) = self.record_delivered_receipt(&claim, ack_session_id).await
                    {
                        return DispatchResolution::Completion(DispatchCompletion::new(
                            claim,
                            None,
                            Some(error.to_string()),
                        ));
                    }
                }
                DispatchResolution::Completion(DispatchCompletion::new(
                    claim,
                    Some(DispatchRecipientState::OnlineSent),
                    None,
                ))
            }
            Ok(route) if route.failed_count > 0 => {
                DispatchResolution::Completion(DispatchCompletion::new(
                    claim,
                    None,
                    Some("one or more local/cross-node routes failed".to_string()),
                ))
            }
            Ok(_) => DispatchResolution::OfflineCandidate { claim, push },
            Err(e) => DispatchResolution::Completion(DispatchCompletion::new(
                claim,
                None,
                Some(e.to_string()),
            )),
        }
    }

    async fn resolve_offline_batch(
        &self,
        push: Arc<FanoutPush>,
        claims: Vec<Lease>,
    ) -> Vec<DispatchCompletion> {
        let _permit = match self.global_fanout.acquire().await {
            Ok(permit) => permit,
            Err(_) => {
                return claims
                    .into_iter()
                    .map(|claim| {
                        DispatchCompletion::new(
                            claim,
                            None,
                            Some("global fanout semaphore closed".to_string()),
                        )
                    })
                    .collect();
            }
        };
        let user_ids: Vec<u64> = claims.iter().map(|claim| claim.user_id as u64).collect();
        let result = self.offline_queue.add_batch_users(&user_ids, push.message()).await;
        claims
            .into_iter()
            .map(|claim| match &result {
                Ok(()) => DispatchCompletion::new(
                    claim,
                    Some(DispatchRecipientState::OfflineQueued),
                    None,
                ),
                Err(error) => DispatchCompletion::new(claim, None, Some(error.to_string())),
            })
            .collect()
    }

    async fn record_delivered_receipt(
        &self,
        claim: &Lease,
        ack_session_id: msgtrans::SessionId,
    ) -> Result<()> {
        if !needs_peer_receipt(claim) {
            return Ok(());
        }
        let delivered_at = chrono::Utc::now().timestamp_millis() as u64;
        let receipt = self
            .message_repository
            .record_dispatch_receipt(
                Some(claim.channel_id as u64),
                claim.server_msg_id as u64,
                claim.user_id as u64,
                ack_session_id.as_u64(),
                delivered_at,
            )
            .await
            .map_err(|error| {
                ServerError::Database(format!(
                    "persist delivered receipt failed for message {}: {error}",
                    claim.server_msg_id
                ))
            })?;
        if receipt.is_some() {
            self.notice_wake.notify_one();
        }
        Ok(())
    }

    // Poll only within the serving coordinator lifetime, after remote planning
    // has been configured. A cancelled batch becomes eligible after its lease.
    pub(crate) async fn run_notices(
        &self,
        directory: Option<&privchat_internal::directory_agent::View>,
    ) -> Result<()> {
        loop {
            if directory.is_none_or(|view| view.locally_ready()) {
                match self.notice_batch().await {
                    Ok(32) => continue,
                    Ok(_) => (),
                    Err(error) => {
                        warn!(%error, "delivery notification batch failed");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                }
            }
            tokio::select! {
                // Coalesce concurrent ACKs into one claim and one completion.
                // Full batches continue immediately above, without this delay.
                _ = self.notice_wake.notified() => tokio::time::sleep(Duration::from_millis(15)).await,
                _ = tokio::time::sleep(Duration::from_secs(1)) => (),
            }
        }
    }

    async fn notice_batch(&self) -> anyhow::Result<usize> {
        let regional = crate::regional::enabled();
        let view = if regional {
            self.message_repository.receipt_view.get()
        } else {
            self.message_repository.commit_view.get()
        };
        let link = view.map(|view| {
            privchat_internal::directory_link::moderation::Remote {
                view,
                trace: uuid::Uuid::new_v4(),
            }
        });
        let queue = async |request| -> anyhow::Result<Batch> {
            match &link {
                Some(remote) if regional => notices::remote(remote, request).await,
                Some(remote) => notices::remote_standalone(remote, request).await,
                None => notices::execute(&self.store.pool, uuid::Uuid::nil(), request).await,
            }
        };
        let batch = queue(Request::Claim).await?;
        let count = batch.rows.len();
        if count > 0 {
            let sent: Vec<i64> = stream::iter(batch.rows)
                .map(|row| async move {
                    let id = row.server_message_id;
                    match tokio::time::timeout(Duration::from_secs(3), self.push_notice(row)).await
                    {
                        Ok(Ok(success)) => success.then_some(id),
                        Ok(Err(error)) => {
                            tracing::debug!(id, %error, "delivery notification route failed");
                            None
                        }
                        Err(_) => {
                            tracing::debug!(id, "delivery notification route timed out");
                            None
                        }
                    }
                })
                .buffer_unordered(16)
                .filter_map(std::future::ready)
                .collect()
                .await;
            tracing::debug!(
                claimed = count,
                handed_off = sent.len(),
                "delivery notification batch"
            );
            queue(Request::Finish(batch.id, sent)).await?;
        }
        Ok(count)
    }

    async fn push_notice(&self, receipt: Notice) -> anyhow::Result<bool> {
        let notification = privchat_protocol::notification::MessageDeliveryReceiptNotification::new(
            receipt.channel_id as u64,
            1,
            receipt.server_message_id as u64,
            receipt.recipient_user_id as u64,
            receipt.delivered_at as u64,
        );
        let payload = serde_json::to_vec(&notification).map_err(|error| {
            ServerError::Protocol(format!(
                "encode delivered receipt for message {} failed: {error}",
                receipt.server_message_id
            ))
        })?;
        let push = PushMessageRequest {
            setting: Default::default(),
            msg_key: String::new(),
            server_message_id: receipt.server_message_id as u64,
            message_seq: receipt.notify_pts as u32,
            local_message_id: 0,
            stream_no: String::new(),
            stream_seq: 0,
            stream_flag: 0,
            timestamp: chrono::Utc::now().timestamp() as u32,
            channel_id: receipt.channel_id as u64,
            channel_type: 1,
            message_type: ContentMessageType::System.as_u32(),
            expire: 0,
            topic: String::new(),
            from_uid: receipt.recipient_user_id as u64,
            payload,
            deleted: false,
        };
        let result = self
            .message_router
            .route_message_to_user(&(receipt.sender_id as u64), push)
            .await?;
        Ok(result.success_count > 0)
    }
}

// Echoes to the sender's own devices complete dispatch but do not
// constitute a peer delivery. Keep the repository's participant checks.
fn needs_peer_receipt(claim: &Lease) -> bool {
    claim.channel_type == 1 && claim.user_id != claim.sender_id
}

fn retry_backoff_ms(attempts: i32) -> i64 {
    let exponent = attempts.saturating_sub(1).clamp(0, 30) as u32;
    let base = (1_000i64.saturating_mul(1i64 << exponent)).min(30_000);
    base + fastrand::i64(0..=250)
}

fn completion_values(
    claim: &Lease,
    terminal_state: Option<DispatchRecipientState>,
    error_message: Option<&str>,
    now: i64,
) -> (i16, i64, RecipientDeliveryOutcome) {
    match terminal_state {
        Some(DispatchRecipientState::OnlineSent) => (
            DispatchRecipientState::OnlineSent as i16,
            now,
            RecipientDeliveryOutcome::OnlineSent,
        ),
        Some(DispatchRecipientState::OfflineQueued) => (
            DispatchRecipientState::OfflineQueued as i16,
            now,
            RecipientDeliveryOutcome::OfflineQueued,
        ),
        Some(DispatchRecipientState::Dead) => (
            DispatchRecipientState::Dead as i16,
            now,
            RecipientDeliveryOutcome::Dead {
                error: error_message.unwrap_or("dispatch exhausted").to_string(),
            },
        ),
        None if claim.attempts >= MAX_ATTEMPTS => (
            DispatchRecipientState::Dead as i16,
            now,
            RecipientDeliveryOutcome::Dead {
                error: error_message.unwrap_or("dispatch exhausted").to_string(),
            },
        ),
        None => (
            0,
            now + retry_backoff_ms(claim.attempts),
            RecipientDeliveryOutcome::RetryScheduled {
                error: error_message.unwrap_or("dispatch failed").to_string(),
            },
        ),
    }
}

type SharedPush = std::result::Result<Arc<FanoutPush>, Arc<str>>;

fn dispatch_jobs(event: ClaimedEvent) -> impl Iterator<Item = (Lease, SharedPush)> {
    let (payload, leases) = event.into_parts();
    let push = push_from_claim(&payload)
        .map(FanoutPush::new)
        .map(Arc::new)
        .map_err(|error| Arc::<str>::from(error.to_string()));
    leases.map(move |lease| (lease, push.clone()))
}

fn push_from_claim(claim: &Payload) -> Result<PushMessageRequest> {
    let event = if claim.event_schema_version == Some(CANONICAL_TIMELINE_EVENT_SCHEMA_V1 as i16) {
        claim
            .canonical_event
            .as_deref()
            .map(CanonicalTimelineEvent::decode_fb)
            .transpose()
            .map_err(|e| ServerError::Protocol(format!("decode canonical event failed: {e}")))?
    } else {
        None
    }
    .or_else(|| {
        CanonicalTimelineEvent::from_legacy(
            &claim.message_type,
            &claim.content,
            claim.server_msg_id as u64,
            claim.sender_id as u64,
            claim.server_timestamp,
        )
        .ok()
        .flatten()
    })
    .ok_or_else(|| ServerError::Protocol("commit has no mappable timeline event".to_string()))?;

    let is_new_message = matches!(event, CanonicalTimelineEvent::NewMessage(_));
    let (server_message_id, local_message_id, message_type, topic, from_uid, payload) = match &event
    {
        CanonicalTimelineEvent::NewMessage(message) => (
            claim.server_msg_id as u64,
            claim.local_message_id.unwrap_or(0) as u64,
            message.message_type.as_u32(),
            String::new(),
            claim.sender_id as u64,
            // 滚动兼容（生产乱码事故根修）：NewMessage 推送 payload 用 **legacy JSON envelope**，
            // 三代客户端都能解——旧 APK（JSON-first，解不了 FB 会 lossy 成「控制符+长度字节+正文」
            // 写本地库）、新 TS（JSON 优先）、新 Rust SDK（FB 失败落 JSON）。FlatBuffers 推送升级
            // 必须等客户端能力协商（CODEX-9 P1/D2 additive migration）就位后再开，禁止再裸切。
            serde_json::to_vec(&message.payload.to_legacy()).map_err(|e| {
                ServerError::Protocol(format!("encode message payload failed: {e}"))
            })?,
        ),
        CanonicalTimelineEvent::Revoke(revoke) => (
            claim.event_id as u64,
            0,
            ContentMessageType::System.as_u32(),
            CANONICAL_TIMELINE_PUSH_TOPIC_V1.to_string(),
            revoke.revoked_by,
            event
                .encode_fb()
                .map_err(|e| ServerError::Protocol(format!("encode revoke event failed: {e}")))?,
        ),
        CanonicalTimelineEvent::ReactionChange(reaction) => (
            claim.event_id as u64,
            0,
            ContentMessageType::System.as_u32(),
            CANONICAL_TIMELINE_PUSH_TOPIC_V1.to_string(),
            reaction.actor_id,
            event
                .encode_fb()
                .map_err(|e| ServerError::Protocol(format!("encode reaction event failed: {e}")))?,
        ),
    };
    Ok(PushMessageRequest {
        setting: MessageSetting {
            need_receipt: claim.channel_type == 1 && is_new_message,
            signal: 0,
        },
        msg_key: if is_new_message {
            format!("msg_{}", claim.server_msg_id)
        } else {
            format!("event_{}", claim.event_id)
        },
        server_message_id,
        message_seq: claim.pts as u32,
        local_message_id,
        stream_no: String::new(),
        stream_seq: 0,
        stream_flag: 0,
        timestamp: (claim.server_timestamp / 1_000).max(0) as u32,
        channel_id: claim.channel_id as u64,
        channel_type: claim.channel_type as u8,
        message_type,
        expire: 0,
        topic,
        from_uid,
        payload,
        deleted: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use privchat_protocol::{
        ContentMessageType, MessagePayloadEnvelope, NewMessageEvent, RevokeEvent,
    };
    use sqlx::postgres::PgPoolOptions;

    const EVENT_ID: i64 = 987_675_001;
    const CHANNEL_ID: i64 = 987_675_002;
    const SENDER_ID: i64 = 987_675_003;
    const RECIPIENT_ID: i64 = 987_675_004;

    fn claim_fixture() -> Payload {
        let event = CanonicalTimelineEvent::NewMessage(NewMessageEvent {
            message_type: ContentMessageType::Text,
            payload: MessagePayloadEnvelope {
                content: "typed dispatch".to_string(),
                ..Default::default()
            },
        });
        Payload {
            event_id: 1,
            pts: 4,
            server_msg_id: 5,
            local_message_id: Some(6),
            channel_id: 7,
            channel_type: 1,
            message_type: "text".to_string(),
            content: serde_json::json!({"content": "typed dispatch"}),
            server_timestamp: 8_000,
            sender_id: 9,
            event_schema_version: Some(CANONICAL_TIMELINE_EVENT_SCHEMA_V1 as i16),
            canonical_event: Some(event.encode_fb().unwrap()),
        }
    }

    fn lease_fixture() -> Lease {
        Lease {
            event_id: 1,
            user_id: 2,
            attempts: 1,
            lease_token: 3,
            server_msg_id: 5,
            channel_id: 7,
            channel_type: 1,
            sender_id: 9,
        }
    }

    #[test]
    fn only_direct_peer_ack_creates_a_delivery_record() {
        let mut claim = lease_fixture();
        assert!(needs_peer_receipt(&claim));
        claim.channel_type = 2;
        assert!(!needs_peer_receipt(&claim));
        claim.channel_type = 1;
        claim.user_id = claim.sender_id;
        assert!(!needs_peer_receipt(&claim));
    }

    #[test]
    fn offline_candidates_for_one_event_share_one_pipeline_batch() {
        let first = lease_fixture();
        let mut second = first.clone();
        second.user_id += 1;
        let push = Arc::new(FanoutPush::new(push_from_claim(&claim_fixture()).unwrap()));
        let (completions, batches) = partition_dispatch_resolutions(vec![
            DispatchResolution::OfflineCandidate {
                claim: first,
                push: push.clone(),
            },
            DispatchResolution::OfflineCandidate {
                claim: second,
                push,
            },
        ]);

        assert!(completions.is_empty());
        assert_eq!(batches.len(), 1);
        let (_push, claims) = batches.into_values().next().expect("one event batch");
        assert_eq!(claims.len(), 2);
        assert_ne!(claims[0].user_id, claims[1].user_id);
    }

    // 契约变更（生产乱码事故根修）：NewMessage 推送 payload = legacy JSON envelope（滚动兼容，
    // 旧 APK/新 TS/新 Rust 三代都能解），不再是 FlatBuffers（原断言随契约更新）。
    #[test]
    fn mapper_preserves_typed_payload_and_id_roles() {
        let push = push_from_claim(&claim_fixture()).unwrap();
        // 1) 必须是 legacy JSON envelope（旧 APK JSON-first 可解）
        let legacy: privchat_protocol::message::LocalMessagePayloadEnvelope =
            serde_json::from_slice(&push.payload).expect("legacy JSON envelope payload");
        assert_eq!(legacy.content, "typed dispatch");
        // 2) 绝不能再是裸 FlatBuffers（那会让旧 APK lossy 成「控制符+长度字节+正文」）
        assert!(
            privchat_protocol::decode_message::<MessagePayloadEnvelope>(&push.payload).is_err(),
            "NewMessage push payload must be legacy JSON until client capability negotiation exists"
        );
        // 3) 无 C0 控制字节（\t\n\r 除外）——三代客户端的纯文本/二进制守卫都不会误判
        assert!(!push
            .payload
            .iter()
            .any(|&b| b < 0x20 && b != b'\t' && b != b'\n' && b != b'\r'));
        assert_eq!(push.server_message_id, 5);
        assert_eq!(push.local_message_id, 6);
        assert_eq!(push.channel_id, 7);
        assert_eq!(push.message_seq, 4);
        assert!(push.setting.need_receipt);
    }

    // 滚动兼容保真：reply/mentions 经 legacy JSON envelope 不丢。
    #[test]
    fn new_message_push_payload_keeps_reply_and_mentions() {
        let event = CanonicalTimelineEvent::NewMessage(NewMessageEvent {
            message_type: ContentMessageType::Text,
            payload: MessagePayloadEnvelope {
                content: "with refs".to_string(),
                reply_to_message_id: Some(4242),
                mentioned_user_ids: vec![11, 22],
                ..Default::default()
            },
        });
        let mut claim = claim_fixture();
        claim.canonical_event = Some(event.encode_fb().unwrap());
        let push = push_from_claim(&claim).unwrap();
        let legacy: privchat_protocol::message::LocalMessagePayloadEnvelope =
            serde_json::from_slice(&push.payload).expect("legacy JSON envelope payload");
        assert_eq!(legacy.content, "with refs");
        assert_eq!(legacy.reply_to_message_id.as_deref(), Some("4242"));
        assert_eq!(legacy.mentioned_user_ids, Some(vec![11, 22]));
    }

    #[test]
    fn mapper_carries_mutations_as_canonical_flatbuffers() {
        let mut claim = claim_fixture();
        let event = CanonicalTimelineEvent::Revoke(RevokeEvent {
            target_server_message_id: 99,
            revoked_by: 88,
            revoked_at: 77,
        });
        claim.canonical_event = Some(event.encode_fb().unwrap());
        claim.message_type = "message.revoke".to_string();
        let push = push_from_claim(&claim).unwrap();
        assert_eq!(push.topic, CANONICAL_TIMELINE_PUSH_TOPIC_V1);
        assert_eq!(push.server_message_id, claim.event_id as u64);
        assert_eq!(push.from_uid, 88);
        assert!(!push.setting.need_receipt);
        assert_eq!(
            CanonicalTimelineEvent::decode_fb(&push.payload).unwrap(),
            event
        );
    }

    #[test]
    fn retry_backoff_is_bounded() {
        for attempts in 1..=MAX_ATTEMPTS {
            let delay = retry_backoff_ms(attempts);
            assert!((1_000..=30_250).contains(&delay));
        }
    }

    async fn open_store() -> Option<DispatchOutboxStore> {
        let url = crate::require_test_database_url()?;
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&url)
            .await
            .expect("connect to dispatch outbox test database");
        Some(DispatchOutboxStore::new(Arc::new(pool)))
    }

    async fn cleanup(store: &DispatchOutboxStore) {
        let _ = sqlx::query("DELETE FROM privchat_message_dispatch_outbox WHERE event_id = $1")
            .bind(EVENT_ID)
            .execute(store.pool.as_ref())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_commit_log WHERE id = $1")
            .bind(EVENT_ID)
            .execute(store.pool.as_ref())
            .await;
        let _ = sqlx::query("DELETE FROM privchat_channels WHERE channel_id = $1")
            .bind(CHANNEL_ID)
            .execute(store.pool.as_ref())
            .await;
    }

    async fn seed_outbox(store: &DispatchOutboxStore) {
        cleanup(store).await;
        for user_id in [SENDER_ID, RECIPIENT_ID] {
            sqlx::query(
                r#"
                INSERT INTO privchat_users (user_id, username, display_name, qr_key)
                VALUES ($1, $2, $2, $3)
                ON CONFLICT (user_id) DO NOTHING
                "#,
            )
            .bind(user_id)
            .bind(format!("p5{}", user_id % 1_000_000))
            .bind(format!("qp5{}", user_id % 1_000_000))
            .execute(store.pool.as_ref())
            .await
            .unwrap();
        }
        sqlx::query(
            r#"
            INSERT INTO privchat_channels
                (channel_id, channel_type, direct_user1_id, direct_user2_id)
            VALUES ($1, 0, $2, $3)
            "#,
        )
        .bind(CHANNEL_ID)
        .bind(SENDER_ID)
        .bind(RECIPIENT_ID)
        .execute(store.pool.as_ref())
        .await
        .unwrap();

        let event = CanonicalTimelineEvent::NewMessage(NewMessageEvent {
            message_type: ContentMessageType::Text,
            payload: MessagePayloadEnvelope {
                content: "outbox-state-machine".to_string(),
                ..Default::default()
            },
        });
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            r#"
            INSERT INTO privchat_commit_log
                (id, pts, server_msg_id, local_message_id, channel_id, channel_type,
                 message_type, content, server_timestamp, sender_id, created_at,
                 event_schema_version, canonical_event)
            VALUES ($1, 1, $1, $1, $2, 1, 'text', $3, $4, $5, $4, $6, $7)
            "#,
        )
        .bind(EVENT_ID)
        .bind(CHANNEL_ID)
        .bind(serde_json::json!({"content": "outbox-state-machine"}))
        .bind(now)
        .bind(SENDER_ID)
        .bind(CANONICAL_TIMELINE_EVENT_SCHEMA_V1 as i16)
        .bind(event.encode_fb().unwrap())
        .execute(store.pool.as_ref())
        .await
        .unwrap();
        sqlx::query(
            r#"
            INSERT INTO privchat_message_dispatch_outbox
                (event_id, channel_id, channel_type, pts, sender_id,
                 event_kind, membership_version, status, created_at)
            VALUES ($1, $2, 0, 1, $3, 1, 0, 0, $4)
            "#,
        )
        .bind(EVENT_ID)
        .bind(CHANNEL_ID)
        .bind(SENDER_ID)
        .bind(now)
        .execute(store.pool.as_ref())
        .await
        .unwrap();
        for user_id in [SENDER_ID, RECIPIENT_ID] {
            sqlx::query(
                r#"
                INSERT INTO privchat_message_dispatch_recipient
                    (event_id, user_id, state, attempts, next_attempt_at)
                VALUES ($1, $2, 0, 0, 0)
                "#,
            )
            .bind(EVENT_ID)
            .bind(user_id)
            .execute(store.pool.as_ref())
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn claim_budget_counts_recipients_before_grouping() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(store) = open_store().await else {
            return;
        };
        seed_outbox(&store).await;
        sqlx::query(
            "INSERT INTO privchat_message_dispatch_recipient
            (event_id,user_id,state,attempts,next_attempt_at)
            SELECT $1, $2::bigint+n,0,0,0 FROM generate_series(1,101) n",
        )
        .bind(EVENT_ID)
        .bind(RECIPIENT_ID)
        .execute(&*store.pool)
        .await
        .unwrap();
        let mut claimed = Vec::new();
        for limit in [100, 3] {
            let mut rows = store
                .claim_groups("group", 100, Some(EVENT_ID))
                .await
                .unwrap();
            assert_eq!(rows.len(), 1);
            let jobs: Vec<_> = dispatch_jobs(rows.pop().unwrap()).collect();
            assert_eq!(jobs.len(), limit);
            for (lease, push) in &jobs {
                assert!(Arc::ptr_eq(
                    push.as_ref().unwrap(),
                    jobs[0].1.as_ref().unwrap()
                ));
                claimed.push(lease.user_id);
            }
        }
        assert_eq!(
            claimed,
            (SENDER_ID..=RECIPIENT_ID + 101).collect::<Vec<_>>()
        );
        cleanup(&store).await;
    }

    #[tokio::test]
    async fn early_dispatch_miss_still_allows_later_projected_claim() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(store) = open_store().await else { return };
        cleanup(&store).await;
        assert!(store.claim_groups("early", 2, Some(EVENT_ID)).await.unwrap().is_empty());
        seed_outbox(&store).await;
        let claimed = store.claim_groups("worker", 2, Some(EVENT_ID)).await.unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(dispatch_jobs(claimed.into_iter().next().unwrap()).count(), 2);
        assert!(store.claim_groups("late", 2, Some(EVENT_ID)).await.unwrap().is_empty());
        cleanup(&store).await;
    }

    #[tokio::test]
    async fn grouped_claim_shares_push_and_fences_each_recipient() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(store) = open_store().await else {
            return;
        };
        seed_outbox(&store).await;
        sqlx::query("UPDATE privchat_message_dispatch_recipient SET attempts=3 WHERE event_id=$1 AND user_id=$2")
            .bind(EVENT_ID).bind(RECIPIENT_ID).execute(&*store.pool).await.unwrap();
        let mut events = store
            .claim_groups("worker", 2, Some(EVENT_ID))
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        let jobs: Vec<_> = dispatch_jobs(events.pop().unwrap()).collect();
        assert_eq!(jobs.len(), 2);
        assert_eq!((jobs[0].0.user_id, jobs[0].0.attempts), (SENDER_ID, 1));
        assert_eq!((jobs[1].0.user_id, jobs[1].0.attempts), (RECIPIENT_ID, 4));
        assert!(Arc::ptr_eq(
            jobs[0].1.as_ref().unwrap(),
            jobs[1].1.as_ref().unwrap()
        ));
        let mut stale = jobs[1].0;
        stale.lease_token ^= 1;
        let sent =
            |lease| DispatchCompletion::new(lease, Some(DispatchRecipientState::OnlineSent), None);
        assert!(store.complete_many(&[sent(jobs[0].0), sent(jobs[0].0)]).await.is_err());
        let mut old_attempt = jobs[0].0;
        old_attempt.attempts += 1;
        assert_eq!(store.complete_many(&[sent(old_attempt)]).await.unwrap(),
            [RecipientDeliveryOutcome::Fenced]);
        let results = store
            .complete_many(&[sent(stale), sent(jobs[0].0)])
            .await
            .unwrap();
        assert_eq!(
            results,
            [
                RecipientDeliveryOutcome::Fenced,
                RecipientDeliveryOutcome::OnlineSent
            ]
        );
        let results = store.complete_many(&[sent(jobs[1].0)]).await.unwrap();
        assert_eq!(results, [RecipientDeliveryOutcome::OnlineSent]);
        cleanup(&store).await;
    }

    #[tokio::test]
    async fn outbox_claim_is_fenced_retriable_and_aggregated() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(store) = open_store().await else {
            eprintln!("skip outbox state test: DATABASE_URL not configured");
            return;
        };
        seed_outbox(&store).await;

        let claims = store
            .claim_event("worker-a", EVENT_ID as u64)
            .await
            .unwrap();
        assert_eq!(claims.len(), 2);
        assert!(store
            .claim_event("worker-b", EVENT_ID as u64)
            .await
            .unwrap()
            .is_empty());

        let mut stale = claims[0].clone();
        stale.lease_token = stale.lease_token.wrapping_add(1);
        assert_eq!(
            store
                .complete(&stale, Some(DispatchRecipientState::OnlineSent), None)
                .await
                .unwrap(),
            RecipientDeliveryOutcome::Fenced
        );

        let retry = store
            .complete(&claims[0], None, Some("redis timeout"))
            .await
            .unwrap();
        assert!(matches!(
            retry,
            RecipientDeliveryOutcome::RetryScheduled { .. }
        ));
        let lease_cleared: bool = sqlx::query_scalar(
            r#"
            SELECT lease_owner IS NULL AND lease_until IS NULL
            FROM privchat_message_dispatch_recipient
            WHERE event_id = $1 AND user_id = $2
            "#,
        )
        .bind(EVENT_ID)
        .bind(claims[0].user_id)
        .fetch_one(store.pool.as_ref())
        .await
        .unwrap();
        assert!(lease_cleared);
        // Late success must not cancel backoff before another worker claims.
        assert_eq!(
            store.complete(&claims[0], Some(DispatchRecipientState::OnlineSent), None).await.unwrap(),
            RecipientDeliveryOutcome::Fenced
        );

        store
            .complete(&claims[1], Some(DispatchRecipientState::OnlineSent), None)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE privchat_message_dispatch_recipient SET next_attempt_at = 0 WHERE event_id = $1 AND state = 0",
        )
        .bind(EVENT_ID)
        .execute(store.pool.as_ref())
        .await
        .unwrap();
        let retried = store
            .claim_event("worker-b", EVENT_ID as u64)
            .await
            .unwrap();
        assert_eq!(retried.len(), 1);
        assert_eq!(retried[0].attempts, 2);
        assert_ne!(retried[0].lease_token, claims[0].lease_token);
        store
            .complete(
                &retried[0],
                Some(DispatchRecipientState::OfflineQueued),
                None,
            )
            .await
            .unwrap();

        let parent: (i16, Option<i64>) = sqlx::query_as(
            "SELECT status, dispatched_at FROM privchat_message_dispatch_outbox WHERE event_id = $1",
        )
        .bind(EVENT_ID)
        .fetch_one(store.pool.as_ref())
        .await
        .unwrap();
        assert_eq!(parent.0, 1);
        assert!(parent.1.is_some());
        cleanup(&store).await;
    }

    #[tokio::test]
    async fn expired_lease_is_reclaimed_after_worker_crash() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(store) = open_store().await else {
            eprintln!("skip outbox crash-recovery test: DATABASE_URL not configured");
            return;
        };
        seed_outbox(&store).await;

        let abandoned = store
            .claim_event("crashed-worker", EVENT_ID as u64)
            .await
            .unwrap();
        assert_eq!(abandoned.len(), 2);
        assert!(store
            .claim_event("replacement-worker", EVENT_ID as u64)
            .await
            .unwrap()
            .is_empty());

        // Simulate the crashed worker's 30-second lease expiring without a
        // completion writeback. The replacement must receive fresh fencing
        // tokens, while the crashed worker can no longer mutate the rows.
        sqlx::query(
            "UPDATE privchat_message_dispatch_recipient SET lease_until = 0 WHERE event_id = $1",
        )
        .bind(EVENT_ID)
        .execute(store.pool.as_ref())
        .await
        .unwrap();
        assert_eq!(
            store.complete(&abandoned[0], Some(DispatchRecipientState::OnlineSent), None).await.unwrap(),
            RecipientDeliveryOutcome::Fenced
        );
        let recovered = store
            .claim_event("replacement-worker", EVENT_ID as u64)
            .await
            .unwrap();
        assert_eq!(recovered.len(), 2);
        assert!(recovered
            .iter()
            .all(|claim| claim.attempts == 2 && claim.lease_token != abandoned[0].lease_token));
        assert_eq!(
            store
                .complete(
                    &abandoned[0],
                    Some(DispatchRecipientState::OnlineSent),
                    None,
                )
                .await
                .unwrap(),
            RecipientDeliveryOutcome::Fenced
        );
        for claim in &recovered {
            store
                .complete(claim, Some(DispatchRecipientState::OfflineQueued), None)
                .await
                .unwrap();
        }
        let status: i16 = sqlx::query_scalar(
            "SELECT status FROM privchat_message_dispatch_outbox WHERE event_id = $1",
        )
        .bind(EVENT_ID)
        .fetch_one(store.pool.as_ref())
        .await
        .unwrap();
        assert_eq!(status, 1);
        cleanup(&store).await;
    }

    #[tokio::test]
    async fn recovery_only_claims_a_dead_current_recipient_once() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(store) = open_store().await else {
            return;
        };
        seed_outbox(&store).await;

        let id = uuid::Uuid::new_v4();
        let claim = || store.claim_recovery_hint(id, EVENT_ID, RECIPIENT_ID, "test-fingerprint");
        assert!(matches!(claim().await, Err(ServerError::NotFound(_))));
        sqlx::query("UPDATE privchat_message_dispatch_recipient SET state = 3 WHERE event_id = $1")
            .bind(EVENT_ID)
            .execute(store.pool.as_ref())
            .await
            .unwrap();

        // Two concurrent callers cannot both publish the same request.
        let (a, b) = tokio::join!(claim(), claim());
        let (row, first_a) = a.unwrap();
        let (_, first_b) = b.unwrap();
        assert_ne!(first_a, first_b);
        assert_eq!((row.channel_id, row.wire_channel_type), (CHANNEL_ID, 1));
        assert_eq!(row.notified_sessions, None);
        store.record_recovery_result(id, EVENT_ID, RECIPIENT_ID, 0).await.unwrap();
        store.record_recovery_result(id, EVENT_ID, RECIPIENT_ID, 0).await.unwrap();
        assert!(matches!(store.record_recovery_result(id, EVENT_ID, RECIPIENT_ID, 1).await, Err(ServerError::Duplicate(_))));
        assert!(matches!(store.record_recovery_result(id, EVENT_ID, SENDER_ID, 0).await, Err(ServerError::Duplicate(_))));
        assert!(matches!(store.record_recovery_result(uuid::Uuid::new_v4(), EVENT_ID, RECIPIENT_ID, 0).await, Err(ServerError::NotFound(_))));
        assert_eq!(claim().await.unwrap().0.notified_sessions, Some(0));
        assert!(matches!(
            store
                .claim_recovery_hint(id, EVENT_ID, SENDER_ID, "test-fingerprint")
                .await,
            Err(ServerError::Duplicate(_))
        ));
        // Keep the old DEAD row but change current channel membership.
        sqlx::query("INSERT INTO privchat_users (user_id, username, display_name, qr_key) VALUES ($1, 'dispatch-other', 'Other', 'dispatch-other') ON CONFLICT (user_id) DO NOTHING")
            .bind(RECIPIENT_ID + 9)
            .execute(store.pool.as_ref())
            .await
            .unwrap();
        sqlx::query("UPDATE privchat_channels SET direct_user2_id = $2 WHERE channel_id = $1")
            .bind(CHANNEL_ID)
            .bind(RECIPIENT_ID + 9)
            .execute(store.pool.as_ref())
            .await
            .unwrap();
        assert!(matches!(
            store
                .claim_recovery_hint(
                    uuid::Uuid::new_v4(),
                    EVENT_ID,
                    RECIPIENT_ID,
                    "test-fingerprint"
                )
                .await,
            Err(ServerError::NotFound(_))
        ));
        let dead: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM privchat_message_dispatch_recipient WHERE event_id = $1 AND state = 3")
            .bind(EVENT_ID)
            .fetch_one(store.pool.as_ref())
            .await
            .unwrap();
        assert_eq!(dead, 2, "hint recovery must not reset outbox state");
        sqlx::query("DELETE FROM privchat_timeline_recovery_audit WHERE request_id = $1")
            .bind(id)
            .execute(store.pool.as_ref())
            .await
            .unwrap();
        cleanup(&store).await;
    }

    #[tokio::test]
    async fn a_crash_on_the_last_attempt_reaches_dead_and_fences_late_completion() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(store) = open_store().await else {
            return;
        };
        seed_outbox(&store).await;
        sqlx::query(
            "UPDATE privchat_message_dispatch_recipient SET attempts = $2 WHERE event_id = $1",
        )
        .bind(EVENT_ID)
        .bind(MAX_ATTEMPTS - 1)
        .execute(store.pool.as_ref())
        .await
        .unwrap();
        let claims = store
            .claim_event("crashing-worker", EVENT_ID as u64)
            .await
            .unwrap();
        assert_eq!(claims.len(), 2);
        assert!(claims.iter().all(|claim| claim.attempts == MAX_ATTEMPTS));
        store.maintain_outbox(100).await.unwrap();
        let states = || {
            sqlx::query_scalar::<_, i16>(
                "SELECT state FROM privchat_message_dispatch_recipient WHERE event_id = $1 ORDER BY user_id",
            )
            .bind(EVENT_ID)
            .fetch_all(store.pool.as_ref())
        };
        assert_eq!(
            states().await.unwrap(),
            [0, 0],
            "live leases must not be expired"
        );

        sqlx::query(
            "UPDATE privchat_message_dispatch_recipient SET lease_until = 0 WHERE event_id = $1",
        )
        .bind(EVENT_ID)
        .execute(store.pool.as_ref())
        .await
        .unwrap();
        store.maintain_outbox(1).await.unwrap();
        assert_eq!(
            states().await.unwrap(),
            [3, 0],
            "maintenance must be bounded"
        );
        assert_eq!(store.expire_exhausted_leases(1).await.unwrap(), 1);
        assert_eq!(states().await.unwrap(), [3, 3]);
        let status: i16 = sqlx::query_scalar(
            "SELECT status FROM privchat_message_dispatch_outbox WHERE event_id = $1",
        ).bind(EVENT_ID).fetch_one(&*store.pool).await.unwrap();
        assert_eq!(status, 2, "expiry must finalize the parent before the repair sweep");
        store.maintain_outbox(100).await.unwrap();
        assert!(store
            .claim_event("replacement", EVENT_ID as u64)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .complete(&claims[0], Some(DispatchRecipientState::OnlineSent), None)
                .await
                .unwrap(),
            RecipientDeliveryOutcome::Fenced
        );
        let status: i16 = sqlx::query_scalar(
            "SELECT status FROM privchat_message_dispatch_outbox WHERE event_id = $1",
        )
        .bind(EVENT_ID)
        .fetch_one(store.pool.as_ref())
        .await
        .unwrap();
        assert_eq!(status, 2);
        cleanup(&store).await;
    }

    #[tokio::test]
    async fn persistent_offline_queue_failure_reaches_dead_after_bounded_attempts() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(store) = open_store().await else {
            eprintln!("skip outbox persistent-failure test: DATABASE_URL not configured");
            return;
        };
        seed_outbox(&store).await;

        for attempt in 1..=MAX_ATTEMPTS {
            let claims = store
                .claim_event("redis-failure-worker", EVENT_ID as u64)
                .await
                .unwrap();
            assert_eq!(
                claims.len(),
                2,
                "attempt {attempt} must claim both recipients"
            );
            for claim in &claims {
                let outcome = store
                    .complete(claim, None, Some("injected Redis timeout"))
                    .await
                    .unwrap();
                if attempt < MAX_ATTEMPTS {
                    assert!(matches!(
                        outcome,
                        RecipientDeliveryOutcome::RetryScheduled { .. }
                    ));
                } else {
                    assert!(matches!(outcome, RecipientDeliveryOutcome::Dead { .. }));
                }
            }
            if attempt < MAX_ATTEMPTS {
                sqlx::query(
                    "UPDATE privchat_message_dispatch_recipient SET next_attempt_at = 0 WHERE event_id = $1 AND state = 0",
                )
                .bind(EVENT_ID)
                .execute(store.pool.as_ref())
                .await
                .unwrap();
            }
        }

        let parent_status: i16 = sqlx::query_scalar(
            "SELECT status FROM privchat_message_dispatch_outbox WHERE event_id = $1",
        )
        .bind(EVENT_ID)
        .fetch_one(store.pool.as_ref())
        .await
        .unwrap();
        let dead_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM privchat_message_dispatch_recipient WHERE event_id = $1 AND state = 3",
        )
        .bind(EVENT_ID)
        .fetch_one(store.pool.as_ref())
        .await
        .unwrap();
        assert_eq!(parent_status, 2);
        assert_eq!(dead_count, 2);
        cleanup(&store).await;
    }

    #[tokio::test]
    async fn concurrent_retries_consume_one_lease_once() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(store) = open_store().await else { return };
        seed_outbox(&store).await;
        let claims = store.claim_event("worker", EVENT_ID as u64).await.unwrap();
        let retry = || store.complete(&claims[0], None, Some("retry"));
        let (a, b) = tokio::join!(retry(), retry());
        let results = [a.unwrap(), b.unwrap()];
        assert_eq!(results.iter().filter(|r| matches!(r, RecipientDeliveryOutcome::Fenced)).count(), 1);
        assert_eq!(results.iter().filter(|r| matches!(r, RecipientDeliveryOutcome::RetryScheduled { .. })).count(), 1);
        cleanup(&store).await;
    }

    #[tokio::test]
    async fn rejected_parent_rolls_back_the_last_recipient_and_its_lease() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(store) = open_store().await else { return };
        seed_outbox(&store).await;
        let claims = store.claim_event("atomic-worker", EVENT_ID as u64).await.unwrap();
        assert_eq!(claims.len(), 2);
        let sent = Some(DispatchRecipientState::OnlineSent);
        store.complete(&claims[0], sent, None).await.unwrap();
        let constraint = format!("test_dispatch_reject_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!(
            "ALTER TABLE privchat_message_dispatch_outbox ADD CONSTRAINT {constraint}
             CHECK (event_id <> {EVENT_ID} OR status = 0) NOT VALID"
        )).execute(&*store.pool).await.unwrap();
        let rejected = store.complete(&claims[1], sent, None).await;
        sqlx::query(&format!(
            "ALTER TABLE privchat_message_dispatch_outbox DROP CONSTRAINT {constraint}"
        )).execute(&*store.pool).await.unwrap();
        assert!(rejected.is_err());
        assert_eq!(
            store.complete(&claims[1], sent, None).await.unwrap(),
            RecipientDeliveryOutcome::OnlineSent,
            "failed parent update must leave the original lease usable"
        );
        cleanup(&store).await;
    }

    #[tokio::test]
    async fn concurrent_recipient_completions_finalize_parent() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(store) = open_store().await else {
            eprintln!("skip concurrent parent aggregation test: DATABASE_URL not configured");
            return;
        };
        seed_outbox(&store).await;
        let claims = store
            .claim_event("parallel-worker", EVENT_ID as u64)
            .await
            .unwrap();
        assert_eq!(claims.len(), 2);

        let left_store = store.clone();
        let left = claims[0].clone();
        let right_store = store.clone();
        let right = claims[1].clone();
        let (left_result, right_result) = tokio::join!(
            async move {
                left_store
                    .complete(&left, Some(DispatchRecipientState::OnlineSent), None)
                    .await
            },
            async move {
                right_store
                    .complete(&right, Some(DispatchRecipientState::OnlineSent), None)
                    .await
            }
        );
        left_result.unwrap();
        right_result.unwrap();

        let status: i16 = sqlx::query_scalar(
            "SELECT status FROM privchat_message_dispatch_outbox WHERE event_id = $1",
        )
        .bind(EVENT_ID)
        .fetch_one(store.pool.as_ref())
        .await
        .unwrap();
        assert_eq!(status, 1);
        cleanup(&store).await;
    }

    #[tokio::test]
    async fn retention_uses_distinct_dispatched_and_dead_windows() {
        let _fixture_guard = crate::database_fixture_lock().lock().await;
        let Some(store) = open_store().await else {
            eprintln!("skip outbox retention test: DATABASE_URL not configured");
            return;
        };
        let now = chrono::Utc::now().timestamp_millis();

        seed_outbox(&store).await;
        sqlx::query(
            "UPDATE privchat_message_dispatch_outbox SET status = 1, created_at = $2 WHERE event_id = $1",
        )
        .bind(EVENT_ID)
        .bind(now - DISPATCHED_RETENTION_MS - 1)
        .execute(store.pool.as_ref())
        .await
        .unwrap();
        assert_eq!(store.cleanup_retained(now, 10).await.unwrap(), 1);
        let recipient_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM privchat_message_dispatch_recipient WHERE event_id = $1",
        )
        .bind(EVENT_ID)
        .fetch_one(store.pool.as_ref())
        .await
        .unwrap();
        assert_eq!(recipient_count, 0, "recipient rows must cascade-delete");

        seed_outbox(&store).await;
        sqlx::query(
            "UPDATE privchat_message_dispatch_outbox SET status = 2, created_at = $2 WHERE event_id = $1",
        )
        .bind(EVENT_ID)
        .bind(now - DISPATCHED_RETENTION_MS - 1)
        .execute(store.pool.as_ref())
        .await
        .unwrap();
        assert_eq!(
            store.cleanup_retained(now, 10).await.unwrap(),
            0,
            "DEAD rows must survive the shorter DISPATCHED window"
        );
        sqlx::query(
            "UPDATE privchat_message_dispatch_outbox SET created_at = $2 WHERE event_id = $1",
        )
        .bind(EVENT_ID)
        .bind(now - DEAD_RETENTION_MS - 1)
        .execute(store.pool.as_ref())
        .await
        .unwrap();
        assert_eq!(store.cleanup_retained(now, 10).await.unwrap(), 1);
        cleanup(&store).await;
    }
}
