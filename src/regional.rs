//! Optional native regional consensus. Only the standalone Msg binary installs
//! an authority. The ordinary server and Gate do not link a Raft implementation.
pub(crate) mod account;
pub(crate) mod application;
pub(crate) mod channel_batch;
pub mod create_group;
pub(crate) mod device;
mod device_permit;
use device_permit::{Authorization, Payload as ProposalPayload};
pub(crate) mod delivery;
pub mod direct;
pub use privchat_internal::ingress;
pub mod order_wait;
pub use privchat_internal::ingress_peer;
pub(crate) mod login;
pub(crate) mod membership;
pub mod read_cursor;
pub(crate) mod refresh;
pub mod relationship;
mod send_policy;
pub(crate) mod pending_mute;
pub(crate) mod submit_timing;
pub(crate) mod submit_view;
use submit_timing::{mark, Stage};
use anyhow::{ensure, Context, Result};
pub(crate) use send_policy::DeviceFence;
use sqlx::{Postgres, Transaction};
use std::sync::{Arc, OnceLock};
use tokio::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard};

pub use privchat_logic::batch::ProjectionStore;
#[cfg(feature = "projection-link")]
pub use privchat_internal::remote_projection::{Remote as RemoteProjection, RemoteStartup};

pub use privchat_logic::image::{Event, Image};

pub use privchat_internal::authority::*;

static ACTIVE: OnceLock<Arc<dyn Authority>> = OnceLock::new();
static ORDER: RwLock<()> = RwLock::const_new(());
// A Snowflake's low 12 bits are only the sequence within one millisecond.
// Hash the entire ID for local mutex striping. This does not select a Raft
// partition, and both successful and refused sends must use this same lock.
fn id_lock(table: &'static [Mutex<()>], id: u64) -> &'static Mutex<()> {
    use std::hash::{DefaultHasher, Hasher};
    let mut hash = DefaultHasher::new();
    hash.write_u64(id);
    &table[hash.finish() as usize % table.len()]
}

static CHANNELS: [Mutex<()>; 1024] = [const { Mutex::const_new(()) }; 1024];
static CLAIMS: [Mutex<()>; 1024] = [const { Mutex::const_new(()) }; 1024];
pub fn install(a: Arc<dyn Authority>) -> Result<()> {
    ACTIVE
        .set(a)
        .map_err(|_| anyhow::anyhow!("authority already installed"))
}
pub fn enabled() -> bool {
    ACTIVE.get().is_some()
}
fn message_proposal_failure(e: anyhow::Error, keyed: bool) -> crate::error::ServerError {
    if keyed && e.is::<ProposalUnconfirmed>() {
        return crate::error::ServerError::ServiceUnavailable(
            "message outcome unknown; retry with the original idempotency key".into(),
        );
    }
    proposal_failure(e)
}

#[test]
fn retry_unconfirmed_message_only_with_durable_claim() {
    use crate::error::ServerError;
    assert!(matches!(
        message_proposal_failure(
            anyhow::Error::new(ProposalUnconfirmed).context("send"),
            true
        ),
        ServerError::ServiceUnavailable(_)
    ));
    assert!(matches!(
        message_proposal_failure(ProposalUnconfirmed.into(), false),
        ServerError::Database(_)
    ));
    assert!(matches!(
        message_proposal_failure(AdmissionRejected("pressure").into(), false),
        ServerError::ServiceUnavailable(_)
    ));
    assert!(matches!(
        message_proposal_failure(anyhow::anyhow!("other failure"), true),
        ServerError::Database(_)
    ));
}

pub(crate) fn proposal_failure(e: anyhow::Error) -> crate::error::ServerError {
    if e.is::<AdmissionRejected>() {
        crate::error::ServerError::ServiceUnavailable(e.to_string())
    } else {
        failure(e)
    }
}

pub fn failure(e: impl std::fmt::Display) -> crate::error::ServerError {
    crate::error::ServerError::Database(format!("regional commit unavailable: {e}"))
}
/// Diagnostic boundary for the native authority. No-op outside a timed
/// submit between claim-lock acquisition and the write barrier.
pub fn submit_read_index_reached() {
    submit_view::read_reached();
    mark(Stage::Quorum);
}

// A device session read must include every projected policy change. An
// ordinary timeline suffix alone must not hold up reconnecting clients.
pub(crate) async fn device_session_view(
) -> Result<Option<tokio::sync::RwLockReadGuard<'static, ()>>> {
    let Some(authority) = ACTIVE.get() else {
        return Ok(None);
    };
    let guard = tokio::time::timeout(std::time::Duration::from_secs(6), ORDER.read()).await?;
    authority.receipt_policy().await?;
    Ok(Some(guard))
}

pub async fn barrier() -> Result<()> {
    if let Some(a) = ACTIVE.get() {
        a.barrier().await?
    }
    Ok(())
}
/// Hold structural mutations out of a read while ordinary timeline sends proceed.
pub(crate) async fn projected_view() -> Result<RwLockReadGuard<'static, ()>> {
    let guard = tokio::time::timeout(std::time::Duration::from_secs(6), ORDER.read()).await?;
    barrier().await?;
    Ok(guard)
}

/// Batch heads require one quorum vector and one SQL snapshot across groups.
pub(crate) async fn batch_view(
    ids: &[u64],
) -> Result<(Option<RwLockReadGuard<'static, ()>>, std::collections::HashMap<u64, u64>)> {
    // Standalone committed heads are already visible in the authorization snapshot.
    let Some(authority) = ACTIVE.get() else {
        return Ok((None, Default::default()));
    };
    let guard = tokio::time::timeout(std::time::Duration::from_secs(6), ORDER.read()).await?;
    let pending = authority.pending_heads(ids).await?;
    Ok((Some(guard), pending))
}
// Keep membership and complex operations stable through authorization and page construction.
pub(crate) async fn difference_view(
    channel: u64,
    after: u64,
) -> Result<(Option<RwLockReadGuard<'static, ()>>, Option<DifferenceTail>)> {
    let Some(authority) = ACTIVE.get() else {
        return Ok((None, None));
    };
    let guard = tokio::time::timeout(std::time::Duration::from_secs(6), ORDER.read()).await?;
    let tail = authority.difference_tail(channel, after).await?;
    Ok((Some(guard), tail))
}
pub(crate) struct OrderGuard {
    lock: Option<tokio::sync::RwLockWriteGuard<'static, ()>>,
    timing: Option<(&'static std::panic::Location<'static>, std::time::Instant, u128)>,
}

impl Drop for OrderGuard {
    fn drop(&mut self) {
        drop(self.lock.take());
        if let Some((site, acquired, wait)) = self.timing {
            let held = acquired.elapsed().as_micros();
            if wait + held >= 100_000 {
                privchat_internal::timing::write(format!("regional_order_us {}:{} {wait} {held}", site.file(), site.line()));
            }
        }
    }
}

#[track_caller]
pub(crate) fn order() -> impl std::future::Future<Output = Result<Option<OrderGuard>>> {
    let site = std::panic::Location::caller();
    async move {
        if !enabled() {
            return Ok(None);
        }
        let start = submit_timing::enabled().then(std::time::Instant::now);
        let lock = tokio::time::timeout(std::time::Duration::from_secs(6), ORDER.write())
            .await
            .context("regional write lock timed out")?;
        let guard = OrderGuard {
            lock: Some(lock),
            timing: start.map(|start| {
                let acquired = std::time::Instant::now();
                (site, acquired, acquired.duration_since(start).as_micros())
            }),
        };
        barrier().await?;
        Ok(Some(guard))
    }
}

// Complex multi-row commands take the exclusive gate above. Independent
// messages share it, then lock a channel and a client namespace in that order.
// Hash collisions only reduce concurrency. Neither lock table grows with traffic.
type MessageGuards = (
    RwLockReadGuard<'static, ()>,
    MutexGuard<'static, ()>,
    [Option<MutexGuard<'static, ()>>; 2],
);
fn claim_slot(r: &AtomicMessageCommitRequest) -> Option<usize> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    // Process-local stripes only. The two durable claim namespaces are
    // independent; client retries must meet even across different channels.
    let mut h = DefaultHasher::new();
    if let Some(key) = r.dedup_key.as_deref() {
        key.hash(&mut h);
    } else {
        let claim = r.client_registry_claim.as_ref()?;
        (
            r.message.sender_id,
            claim.device_id.as_str(),
            r.message.local_message_id.unwrap_or(0),
        ).hash(&mut h);
    }
    Some(h.finish() as usize % CLAIMS.len())
}

// Bound the lock set at the call site. Acquire each stripe exactly once,
// in ascending order, even when two different keys hash to the same stripe.
fn ordered_slots(a: Option<usize>, b: Option<usize>) -> [Option<usize>; 2] {
    match (a, b) {
        (Some(x), Some(y)) if x != y => [Some(x.min(y)), Some(x.max(y))],
        _ => [a.or(b), None],
    }
}

#[test]
fn claim_stripes_are_unique_and_ordered() {
    for a in [None, Some(0), Some(5), Some(7)] {
        for b in [None, Some(0), Some(5), Some(7)] {
            let mut expected: Vec<_> = [a, b].into_iter().flatten().collect();
            expected.sort_unstable();
            expected.dedup();
            assert_eq!(ordered_slots(a, b).into_iter().flatten().collect::<Vec<_>>(), expected);
        }
    }
}

async fn message_order(
    r: &AtomicMessageCommitRequest,
    second: Option<&AtomicMessageCommitRequest>,
) -> Result<(MessageGuards, submit_view::Checked)> {
    let channel_id = r.message.channel_id;
    let keys = ordered_slots(claim_slot(r), second.and_then(claim_slot));
    let scope = match (&r.client_registry_claim, r.message.local_message_id) {
        (Some(claim), Some(local)) if second.is_none() && local != 0
            && r.dedup_key.is_none() && r.attachment_refs.is_empty() =>
                Some((channel_id, r.message.sender_id, claim.device_id.as_str(), local)),
        _ => None,
    };
    let mut waiting = "shared";
    let guards = tokio::time::timeout(std::time::Duration::from_secs(6), async {
        let shared = order_wait::SHARED.measure(ORDER.read()).await;
        mark(Stage::SharedLock);
        waiting = "channel";
        let channel = order_wait::CHANNEL.measure(id_lock(&CHANNELS, channel_id).lock()).await;
        mark(Stage::ChannelLock);
        waiting = "claims";
        let namespaces = order_wait::CLAIM.measure(async {
            let mut guards = [None, None];
            for (guard, slot) in guards.iter_mut().zip(keys.into_iter().flatten()) {
                *guard = Some(CLAIMS[slot].lock().await);
            }
            guards
        }).await;
        (shared, channel, namespaces)
    })
    .await.inspect_err(|_| order_wait::report(waiting))?;
    mark(Stage::ClaimLocks);
    let prefix = order_wait::BARRIER.check(submit_view::check(scope)).await
        .inspect_err(|_| order_wait::report("barrier"))?;
    mark(Stage::Barrier);
    Ok((guards, prefix))
}

pub(crate) trait SubmitImage {
    async fn submit_projected(&self) -> Result<()>;
    async fn submit(&self) -> Result<()>;
}

impl SubmitImage for Image {
    async fn submit_projected(&self) -> Result<()> {
        self.validate()?;
        ACTIVE
            .get()
            .context("no authority")?
            .replicate_projected(serde_json::to_vec(self)?)
            .await
    }
    async fn submit(&self) -> Result<()> {
        if let Image::V1(event) = self {
            let proposal = MessageProposal::from_event(event)?;
            return ACTIVE.get().context("no authority")?.replicate_message(proposal).await;
        }
        self.validate()?;
        ACTIVE
            .get()
            .context("no authority")?
            .replicate(serde_json::to_vec(self)?)
            .await
    }
}

#[test]
fn system_notice_type_matches_logic_storage() {
    assert_eq!(
        privchat_protocol::ContentMessageType::System.as_u32(),
        privchat_logic::image::SYSTEM_MESSAGE_TYPE
    );
}

use crate::repository::message_repo::{
    AtomicMessageCommitRequest, AtomicMessageCommitResult, DeviceCommit, PgMessageRepository,
};
use privchat_protocol::{
    CanonicalTimelineEvent, FlatBufferMessage, CANONICAL_TIMELINE_EVENT_SCHEMA_V1,
};
use serde_json::json;

use privchat_logic::proposal;
#[cfg(test)]
use privchat_logic::proposal::group_post_allowed;

/// Order permission refusals with grants and revocations. Only authenticated
/// group members reach this path. A stale cache refusal is retriable.
pub(crate) async fn confirm_group_refusal(
    view: Option<&privchat_internal::directory_agent::View>,
    pool: &sqlx::PgPool,
    channel: u64,
    sender: u64,
) -> Result<()> {
    let _guards = tokio::time::timeout(std::time::Duration::from_secs(6), async {
        let shared = ORDER.read().await;
        let channel_lock = id_lock(&CHANNELS, channel).lock().await;
        (shared, channel_lock)
    })
    .await?;
    barrier().await?;
    let (channel, sender) = (i64::try_from(channel)?, i64::try_from(sender)?);
    let membership_version = match view {
        Some(view) => privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        }.confirmed_refusal(channel, sender).await?,
        None => proposal::confirmed_refusal(pool, channel, sender).await?,
    };
    Image::SendDenied {
        channel,
        sender,
        membership_version,
    }
    .submit()
    .await
}

// SQL may have advanced into the validated suffix since the quorum read.
fn proposal_pts(base: i64, offset: i64, prefix: Option<(i64,i64)>) -> Result<i64> {
    ensure!(base > 0 && offset >= 0, "invalid channel position");
    if let Some((first,last)) = prefix {
        let next = last.checked_add(1).context("channel position exhausted")?;
        ensure!(offset == 0 && first > 0 && first <= last && (first..=next).contains(&base),
            "journal and projected channel positions disagree");
        return Ok(next);
    }
    base.checked_add(offset).context("channel position exhausted")
}

#[test]
fn submit_prefix_must_join_sql_without_gaps_or_regression() {
    let tail = Some((11,14));
    for base in 11..=15 { assert_eq!(proposal_pts(base,0,tail).unwrap(),15); }
    for base in [0,10,16] { assert!(proposal_pts(base,0,tail).is_err()); }
    assert!(proposal_pts(11,1,tail).is_err());
    assert!(proposal_pts(11,0,Some((11,i64::MAX))).is_err());
    assert_eq!(proposal_pts(11,1,None).unwrap(),12);
}

use privchat_logic::proposal::admission::Admission;
pub(crate) use privchat_logic::message_commit::SenderGuard;

impl PgMessageRepository {
    // Caller holds ORDER through the apply receipt. No business INSERT/UPDATE
    // on the proposal path. Sequence allocation may leave unused event IDs.
    async fn propose_one(
        &self,
        r: AtomicMessageCommitRequest,
        fence: Option<DeviceFence<'_>>,
    ) -> crate::error::Result<DeviceCommit> {
        self.propose_one_while(r, fence, || true).await
    }

    async fn propose_one_while(
        &self,
        r: AtomicMessageCommitRequest,
        fence: Option<DeviceFence<'_>>,
        still_waiting: impl Fn() -> bool + Send,
    ) -> crate::error::Result<DeviceCommit> {
        self.propose_checked(r, fence, still_waiting, None).await
    }

    pub(crate) async fn commit_admin_message(
        &self,
        r: AtomicMessageCommitRequest,
        guard: SenderGuard,
    ) -> crate::error::Result<AtomicMessageCommitResult> {
        if enabled() {
            return match self.propose_checked(r, None, || true, Some(guard)).await? {
                DeviceCommit::Full(result) => Ok(result),
                DeviceCommit::Replay(_) => Err(failure("unexpected admin device receipt")),
            };
        }
        self.standalone_commit(r, Some(guard)).await
    }

    async fn propose_checked(
        &self,
        r: AtomicMessageCommitRequest,
        fence: Option<DeviceFence<'_>>,
        still_waiting: impl Fn() -> bool + Send,
        sender_guard: Option<SenderGuard>,
    ) -> crate::error::Result<DeviceCommit> {
        mark(Stage::Registry);
        // A handle is shared across channels and Raft groups. Keep the
        // exclusive order and full projection barrier of the capture path.
        let (_exclusive, _shared, checked) = if r.attachment_refs.is_empty() {
            let (guards, prefix) = message_order(&r, None)
                .await
                .map_err(|_| crate::error::ServerError::ServiceUnavailable(
                    "message order unavailable before proposal".into(),
                ))?;
            (None, Some(guards), prefix)
        } else {
            (order().await.map_err(failure)?, None, submit_view::Checked::default())
        };
        if !still_waiting() {
            return Err(channel_batch::busy());
        }
        let m = &r.message;
        let local = m.local_message_id.unwrap_or_default();
        let duplicate = match (&r.dedup_key, &r.client_registry_claim, fence.as_ref()) {
            (Some(_), Some(_), _) => return Err(failure("conflicting claims")),
            (Some(key), None, _) => self.find_message_by_dedup_key(key).await?,
            (None, Some(claim), Some(session)) if local != 0 => {
                if session.device != claim.device_id {
                    return Err(crate::ServerError::Unauthorized("Device claim mismatch".into()));
                }
                let receipt = if checked.absent {
                    None
                } else {
                    self.projected_claim(m.sender_id, session.device, local).await?
                };
                if let Some(row) = receipt {
                    mark(Stage::Duplicate);
                    session.check_receipt(self, m.sender_id).await?;
                    if row.channel as u64 != m.channel_id || i16::from(row.kind) != r.channel_type {
                        return Err(crate::ServerError::Validation(
                            "client claim belongs to another timeline".into(),
                        ));
                    }
                    return Ok(DeviceCommit::Replay(row));
                }
                None
            }
            // Internal writers without a device session still require the full row.
            (None, Some(claim), None) if local != 0 => {
                self.find_message_by_client_registry(m.sender_id, &claim.device_id, local)
                    .await?
            }
            _ => None,
        };
        mark(Stage::Duplicate);
        if let Some(message) = duplicate {
            if let Some(fence) = fence {
                fence.check_receipt(self, m.sender_id).await?;
            }
            if message.channel_id != m.channel_id || message.sender_id != m.sender_id {
                return Err(crate::error::ServerError::Validation(
                    "client claim belongs to another timeline".into(),
                ));
            }
            return Ok(DeviceCommit::Full(AtomicMessageCommitResult {
                head: None,
                message,
                inserted: false,
                event_id: None,
                event_schema_version: None,
                canonical_event: None,
            }));
        }
        let keyed = r.dedup_key.is_some() || (r.client_registry_claim.is_some() && local!=0);
        let recovery_fence = fence.as_ref().filter(|f| {
            local != 0 && r.attachment_refs.is_empty() && r.dedup_key.is_none()
                && r.client_registry_claim.as_ref().is_some_and(|c| {
                    c.device_id == f.device && c.decision == "accepted"
                })
        }).map(|f| DeviceFence { device: f.device, version: f.version });
        let tx = if let Some(session) = fence.as_ref() {
            let auth = DeviceFence { device: session.device, version: session.version };
            Authorization::begin(self, &[(&r, auth)], checked.prefix.is_some()).await
                .map_err(proposal_failure)?.ok_or_else(channel_batch::busy)?
        } else {
            let mut tx = Admission::begin(self.pool()).await.map_err(failure)?;
            if let Some(guard) = sender_guard {
                tx.lock_sender(guard, r.message.sender_id, r.message.channel_id).await?;
            }
            Authorization::Local(tx)
        };
        let (tx,image,result) = self.prepare_authorized(tx,r,fence,0,checked.prefix).await?;
        let Image::V1(event) = image else { return Err(failure("expected device message")); };
        let proposal = MessageProposal::from_event(&event).map_err(failure)?;
        // The channel worker outlives its callers. Only cancel before
        // handing off to Raft. An admitted write must resolve normally.
        if !still_waiting() {
            return Err(channel_batch::busy());
        }
        let (_order, outcome) = tx.submit((_exclusive, _shared), ProposalPayload::One(proposal)).await;
        if let Err(error) = outcome {
            // Retain the channel and claim guards, but release the transaction
            // before waiting for the projector or checking the session again.
            if error.is::<ProposalUnconfirmed>() && still_waiting() {
                if let Some(fence) = recovery_fence {
                    let read = async {
                        ACTIVE.get().context("missing recovery authority")?.barrier().await
                    };
                    if self.confirm_applied(&result, fence, read).await {
                        mark(Stage::Proposal);
                        return Ok(DeviceCommit::Full(result));
                    }
                }
            }
            return Err(message_proposal_failure(error, keyed));
        }
        mark(Stage::Proposal);
        Ok(DeviceCommit::Full(result))
    }

    pub(crate) async fn wire_claim(
        &self,
        sender: u64,
        device: &str,
        local: u64,
    ) -> crate::error::Result<Option<privchat_internal::timeline::WireReceipt>> {
        use privchat_internal::timeline::WireReceipt;
        use privchat_logic::projected_receipt;
        let regional = enabled();
        let view = if regional { self.receipt_view.get() } else { self.commit_view.get() };
        let result = if let Some(view) = view {
            let reader = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            if regional {
                reader.wire_receipt(sender as i64, device, local).await
            } else {
                reader.legacy_receipt(sender as i64, device, local).await
                    .map(|row| row.map(WireReceipt::Legacy))
            }
        } else if regional {
            projected_receipt::wire(self.pool(), sender as i64, device, local).await
        } else {
            projected_receipt::legacy(self.pool(), sender as i64, device, local).await
                .map(|row| row.map(WireReceipt::Legacy))
        };
        result.map_err(|_| crate::ServerError::ServiceUnavailable(
            "wire receipt unavailable".into(),
        ))
    }

    pub(crate) async fn projected_claim(
        &self,
        sender: u64,
        device: &str,
        local: u64,
    ) -> crate::error::Result<Option<privchat_internal::timeline::ProjectedReceipt>> {
        let result = if let Some(view) = self.receipt_view.get() {
            let reader = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            reader.projected_receipt(sender as i64, device, local).await
        } else {
            privchat_logic::projected_receipt::lookup(self.pool(), sender as i64, device, local).await
        };
        result.map_err(|_| crate::ServerError::ServiceUnavailable(
            "projected receipt unavailable".into(),
        ))
    }

    // A missing receipt can never justify proposing again. Only confirm
    // this exact write after a fresh quorum read and complete projection.
    async fn confirm_applied(
        &self,
        proposed: &AtomicMessageCommitResult,
        fence: DeviceFence<'_>,
        read: impl std::future::Future<Output = Result<()>> + Send,
    ) -> bool {
        let m = &proposed.message;
        let (Some(local), Some(pts)) = (m.local_message_id, m.pts) else {
            return false;
        };
        if local == 0 || pts <= 0 || m.message_id == 0 {
            return false;
        }
        let check = async {
            read.await.ok()?;
            let proof = privchat_internal::moderation::SendProof {
                sender: m.sender_id.try_into().ok()?,
                device: crate::auth::parse_device_id(fence.device).ok()?,
                version: fence.version,
                local,
                channel: m.channel_id.try_into().ok()?,
                message: m.message_id.try_into().ok()?,
                pts,
                event: proposed.event_id?.try_into().ok()?,
                timestamp: m.created_at.timestamp_millis(),
            };
            let confirmed = if let Some(view) = self.receipt_view.get() {
                let reader = privchat_internal::directory_link::moderation::Remote {
                    view,
                    trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
                };
                reader.confirm_send(proof).await
            } else {
                privchat_logic::projected_receipt::confirm_send(self.pool(), proof).await
            };
            confirmed.ok()?.then_some(())
        };
        matches!(tokio::time::timeout(std::time::Duration::from_millis(500), check).await,
            Ok(Some(())))
    }

    #[cfg(test)]
    pub(crate) async fn prepare_message(
        &self,
        tx: Admission,
        r: AtomicMessageCommitRequest,
        fence: Option<DeviceFence<'_>>,
        offset: i64,
        prefix: Option<(i64,i64)>,
    ) -> crate::error::Result<(Admission, Image, AtomicMessageCommitResult)> {
        let (tx, image, result) = self.prepare_authorized(
            Authorization::Local(tx), r, fence, offset, prefix,
        ).await?;
        let Authorization::Local(tx) = tx else { unreachable!() };
        Ok((tx, image, result))
    }

    async fn prepare_authorized(
        &self,
        tx: Authorization,
        r: AtomicMessageCommitRequest,
        fence: Option<DeviceFence<'_>>,
        offset: i64,
        prefix: Option<(i64,i64)>,
    ) -> crate::error::Result<(Authorization, Image, AtomicMessageCommitResult)> {
        let mut m = r.message;
        let local = m.local_message_id.unwrap_or_default();
        if !matches!(&r.event,CanonicalTimelineEvent::NewMessage(e) if e.message_type==m.message_type)
        {
            return Err(failure("canonical type mismatch"));
        }
        let (kind, payload) = r
            .event
            .to_legacy_commit(m.channel_id, r.channel_type as u8)
            .map_err(failure)?;
        let canonical = r.event.encode_fb().map_err(failure)?;
        mark(Stage::Pool);
        let ch = m.channel_id as i64;
        use proposal::admission::{Decision, Send};
        let stale = || crate::ServerError::Unauthorized("Device session changed".into());
        let device = match fence {
            Some(f) => Some((crate::auth::parse_device_id(f.device).map_err(|_| stale())?, f.version)),
            None => None,
        };
        let request = Send {
            channel: ch,
            sender: m.sender_id,
            message: m.message_id,
            expected_type: crate::model::channel::ChannelType::from_wire_u8(r.channel_type as u8)
                .map(|t| t.to_i16()),
            pending_head: prefix.is_some(),
            device,
            attachments: &r.attachment_refs,
        };
        let mut tx = tx;
        let (ty, version, recipients) = match tx.authorize(request)
            .await.map_err(failure)?
        {
            Decision::Accepted { channel_type, membership_version, recipients } =>
                (channel_type, membership_version, recipients),
            Decision::StaleDevice => return Err(stale()),
            Decision::Denied { membership_version } => {
                tx.release().await.map_err(failure)?;
                Image::SendDenied { channel: ch, sender: m.sender_id as i64, membership_version }
                    .submit().await.map_err(failure)?;
                return Err(crate::ServerError::Validation("sender not allowed".into()));
            }
            Decision::InvalidAttachment(file) => {
                return Err(crate::ServerError::Validation(format!(
                    "ATTACHMENT_BINDING_REJECTED attachment file_id={file} rejected while binding message_id={}",
                    m.message_id,
                )));
            }
        };
        mark(Stage::Authorize);
        let now = chrono::Utc::now().timestamp_millis();
        let (base, id) = if let Some(view) = self.receipt_view.get() {
            let planner = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            planner.position(ch, version).await.map_err(|_| {
                crate::ServerError::ServiceUnavailable("Logic position unavailable".into())
            })?
        } else {
            tx.position(ch).await.map_err(failure)?
        };
        let pts = proposal_pts(base, offset, prefix).map_err(failure)?;
        m.pts = Some(pts);
        let (
            mid,
            _,
            sender,
            _,
            local_id,
            content,
            message_type,
            metadata,
            reply,
            created,
            updated,
            deleted,
            deleted_at,
            revoked,
            revoked_at,
            revoked_by,
        ) = m.to_db_values();
        let schema = CANONICAL_TIMELINE_EVENT_SCHEMA_V1;
        let message = json!({"message_id":mid,"channel_id":ch,"sender_id":sender,"pts":pts,"local_message_id":local_id,
            "message_type":message_type,"content":content,"metadata":metadata,"reply_to_message_id":reply,
            "created_at":created,"updated_at":updated,"deleted":deleted,"deleted_at":deleted_at,"revoked":revoked,
            "revoked_at":revoked_at,"revoked_by":revoked_by,"read_detail_expires_at":m.read_detail_expires_at_for_insert()});
        let commit = json!({"id":id,"pts":pts,"server_msg_id":mid,"local_message_id":local_id,"channel_id":ch,
            "channel_type":r.channel_type,"message_type":kind,"content":payload,"server_timestamp":created,
            "sender_id":sender,"sender_username":r.sender_username,"created_at":now,"event_schema_version":schema,
            "canonical_event":format!("\\x{}",hex::encode(&canonical))});
        let registry=r.client_registry_claim.filter(|_|local!=0).map(|claim|json!({"local_message_id":local_id,
            "server_msg_id":mid,"pts":pts,"channel_id":ch,"channel_type":r.channel_type,"sender_id":sender,
            "device_id":claim.device_id,"decision":claim.decision,"created_at":now}));
        let dedup = r
            .dedup_key
            .map(|key| json!({"dedup_key":key,"message_id":mid,"created_at":now}));
        let outbox = json!({"event_id":id,"channel_id":ch,"channel_type":ty,"pts":pts,"sender_id":sender,
            "event_kind":1,"membership_version":version,"status":0,"created_at":now});
        mark(Stage::Prepare);
        let image = Image::V1(Box::new(Event {
            commit,
            message: Some(message),
            registry,
            dedup,
            outbox,
            recipients,
            files: r.attachment_refs.iter().map(|f| json!({
                "message_id": mid, "message_created_at": created,
                "file_id": f.file_id, "role": f.role.as_i16(), "ordinal": f.ordinal,
                "created_at": created,
            })).collect(),
            revoke: None,
            rename: None,
        }));
        Ok((tx,image,AtomicMessageCommitResult {
            head: None,
            message: m,
            inserted: true,
            event_id: Some(id as u64),
            event_schema_version: Some(schema),
            canonical_event: Some(canonical),
        }))
    }
}
pub use privchat_logic::projection::{FenceLost, ProjectionCursor};
pub use privchat_logic::route_projection;
pub use privchat_logic::startup::ProjectionStartup;
