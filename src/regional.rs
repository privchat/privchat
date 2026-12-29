//! Optional native regional consensus. Only the standalone Msg binary installs
//! an authority. The ordinary server and Gate do not link a Raft implementation.
pub(crate) mod account;
pub(crate) mod application;
pub(crate) mod channel_batch;
pub mod create_group;
pub(crate) mod device;
pub(crate) mod delivery;
pub mod direct;
pub mod ingress;
pub mod ingress_peer;
pub(crate) mod login;
pub(crate) mod membership;
pub(crate) mod profile;
pub(crate) mod push;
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
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{Postgres, Transaction};
use std::sync::{Arc, OnceLock};
use tokio::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard};

pub use privchat_logic::batch::ProjectionStore;

impl privchat_logic::batch::PersistImage for Image {
    async fn persist_image(self, tx: &mut Transaction<'_, Postgres>, slot: i16) -> Result<()> {
        self.record_retired_ids(tx, slot).await?;
        self.persist(tx).await
    }
}

// A page may contain only a prefix of the journal. The high watermark
// belongs to the quorum view, never to the last row returned to this caller.
pub struct DifferenceTail {
    pub target: u64,
    pub commits: Vec<Value>,
    pub reservation: tokio::sync::OwnedSemaphorePermit,
}

/// Only validated applied entries, scoped to one authenticated sender.
pub struct PendingReceipt {
    pub sender: u64,
    pub device: String,
    pub local: u64,
    pub channel: u64,
    pub kind: u8,
    pub id: u64,
    pub pts: u64,
    pub timestamp: i64,
}

pub enum SubmitRead {
    Projected,
    Tail(Vec<PendingReceipt>),
    /// Validated ingress suffix for this sender. Reuse still requires
    /// every original ReadIndex to be projected under the write locks.
    CatchingUp {
        sender: u64,
        indexes: Vec<u64>,
        receipts: Vec<PendingReceipt>,
    },
}

#[async_trait::async_trait]
pub trait Authority: Send + Sync {
    fn ingress_route(&self, _channel: u64) -> Option<ingress::Route> { None }
    async fn wait_ingress_route(&self, channel: u64) -> Option<ingress::Route> {
        self.ingress_route(channel)
    }
    async fn replicate(&self, data: Vec<u8>) -> Result<()>;
    // Optional all-or-none admission of consecutive ordinary messages.
    // Never emulate it by sending individual requests after a partial error.
    async fn replicate_series(&self, _entries: Vec<Vec<u8>>) -> Result<()> {
        Err(AdmissionRejected("channel batching unavailable").into())
    }
    async fn barrier(&self) -> Result<()>;
    /// A policy-only ingress read must never authorize generation reuse.
    async fn submit_ingress(&self, _sender: Option<u64>) -> Result<SubmitRead> {
        self.barrier().await?;
        Ok(SubmitRead::Projected)
    }
    async fn receipt_policy(&self) -> Result<()> {
        self.barrier().await
    }
    async fn message_barrier(&self, _channel: u64, _sender: u64, _device: &str, _local: u64) -> Result<Option<(i64, i64)>> {
        self.barrier().await?;
        Ok(None)
    }
    // Opt-in only for an authority tracking every handoff that can affect a submit.
    fn quiet_generation(&self) -> Option<u64> { None }
    fn submit_generation(&self) -> Option<u64> { self.quiet_generation() }
    fn reuse_message_generation(&self, generation: u64, _channel: u64, _sender: u64) -> bool {
        self.reuse_generation(generation)
    }
    fn reuse_caught_up(&self, _generation: u64, _channel: u64, _sender: u64, _indexes: &[u64]) -> bool {
        false
    }
    fn reuse_generation(&self, _generation: u64) -> bool { false }
    /// Only for first-ACK records tied to an already projected dispatch.
    async fn delivery_barrier(&self, _channel: u64) -> Result<()> {
        self.barrier().await
    }
    /// Only a locally applied, majority-committed command may trigger the notice.
    async fn replicate_moderation(
        &self,
        data: Vec<u8>,
        _applied: Box<dyn FnOnce(tokio::sync::watch::Receiver<u64>, u64) + Send>,
    ) -> Result<()> {
        // Authorities without an exact group cursor retain the full barrier.
        self.replicate_projected(data).await
    }
    // Implementations with a durable proposal index can wait directly on that
    // group. Test and alternate authorities can use the full barrier.
    async fn replicate_projected(&self, data: Vec<u8>) -> Result<()> {
        self.replicate(data).await?;
        self.barrier().await
    }
    /// Pending channel heads may supplement only PG-authorized rows.
    async fn pending_heads(&self, _ids: &[u64]) -> Result<std::collections::HashMap<u64, u64>> {
        self.barrier().await?;
        Ok(Default::default())
    }
    async fn difference_tail(&self, channel: u64, after: u64) -> Result<Option<DifferenceTail>> {
        let _ = (channel, after);
        self.barrier().await?;
        Ok(None)
    }
}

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
pub(crate) fn ingress_route(channel: u64) -> Option<ingress::Route> {
    ACTIVE.get()?.ingress_route(channel)
}

pub(crate) async fn wait_ingress_route(channel: u64) -> Option<ingress::Route> {
    ACTIVE.get()?.wait_ingress_route(channel).await
}

pub fn enabled() -> bool {
    ACTIVE.get().is_some()
}
/// Only a definitive refusal before Raft may carry this error. A lost
/// receipt cannot be interpreted as proof that the command was rejected.
#[derive(Debug, thiserror::Error)]
#[error("proposal rejected before Raft: {0}")]
pub struct AdmissionRejected(pub &'static str);

/// The proposal crossed the admission boundary. A timeout or missing reply
/// says nothing about commitment. Only a durable claim permits safe retry.
#[derive(Debug, thiserror::Error)]
#[error("unconfirmed proposal: outcome unknown")]
pub struct ProposalUnconfirmed;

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

pub async fn barrier() -> Result<()> {
    if let Some(a) = ACTIVE.get() {
        a.barrier().await?
    }
    Ok(())
}
/// Batch heads require one quorum vector and one SQL snapshot across groups.
pub(crate) async fn batch_view(
    ids: &[u64],
) -> Result<(RwLockReadGuard<'static, ()>, std::collections::HashMap<u64, u64>)> {
    let guard = tokio::time::timeout(std::time::Duration::from_secs(6), ORDER.read()).await?;
    let authority = ACTIVE.get().context("missing regional authority")?;
    let pending = authority.pending_heads(ids).await?;
    Ok((guard, pending))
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
    Vec<MutexGuard<'static, ()>>,
);
fn claim_slot(r: &AtomicMessageCommitRequest) -> Option<usize> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let claim = r.dedup_key.clone().or_else(|| {
        r.client_registry_claim.as_ref().map(|c| {
            format!(
                "client:{}:{}:{}",
                r.message.sender_id,
                c.device_id,
                r.message.local_message_id.unwrap_or(0)
            )
        })
    });
    claim.map(|key| {
        let mut h = DefaultHasher::new();
        key.hash(&mut h);
        h.finish() as usize % CLAIMS.len()
    })
}

async fn message_order<'a>(
    channel_id: u64,
    requests: impl Iterator<Item = &'a AtomicMessageCommitRequest> + Send,
) -> Result<(MessageGuards, Option<(i64,i64)>)> {
    let mut keys = Vec::new();
    let mut scope = None;
    for (index, r) in requests.enumerate() {
        keys.extend(claim_slot(r));
        scope = (index == 0 && r.message.channel_id == channel_id
            && r.client_registry_claim.is_some() && r.message.local_message_id.unwrap_or(0) != 0
            && r.dedup_key.is_none() && r.attachment_refs.is_empty())
            .then(|| (channel_id, r.message.sender_id, r.client_registry_claim.as_ref().unwrap().device_id.as_str(), r.message.local_message_id.unwrap()));
    }
    // Different channels may acquire overlapping client namespaces.
    keys.sort_unstable();
    keys.dedup();
    let guards = tokio::time::timeout(std::time::Duration::from_secs(6), async {
        let shared = ORDER.read().await;
        mark(Stage::SharedLock);
        let channel = id_lock(&CHANNELS, channel_id).lock().await;
        mark(Stage::ChannelLock);
        let mut namespaces = Vec::with_capacity(keys.len());
        for slot in keys {
            namespaces.push(CLAIMS[slot].lock().await);
        }
        (shared, channel, namespaces)
    })
    .await?;
    mark(Stage::ClaimLocks);
    let prefix = submit_view::check(scope).await?;
    mark(Stage::Barrier);
    Ok((guards, prefix))
}

#[derive(Serialize, Deserialize)]
pub enum Image {
    V1(Box<Event>),
    ReadCursor(read_cursor::ReadCursor),
    Delivered(crate::repository::MessageDeliveryReceiptRecord),
    CreateGroup(Box<create_group::CreateGroup>),
    GroupProfile(Box<profile::GroupProfile>),
    Push(Box<push::Push>),
    Account(Box<account::Account>),
    Refresh(Box<refresh::Refresh>),
    LoginAudit(login::LoginAudit),
    Device(Box<device::DeviceChange>),
    Relationship(Box<relationship::Relationship>),
    CreateDirect(direct::CreateDirect),
    Membership(membership::Membership),
    Mute {
        channel: i64,
        user: i64,
        until: Option<i64>,
        ts: i64,
    },
    // A business refusal belongs to the same partition as the send, even
    // though it has no timeline position. Rejected remains the legacy no-op.
    SendDenied {
        channel: i64,
        sender: i64,
        membership_version: i64,
    },
    Rejected,
}
#[derive(Serialize, Deserialize)]
pub struct Event {
    pub commit: Value,
    pub message: Option<Value>,
    pub registry: Option<Value>,
    pub dedup: Option<Value>,
    pub outbox: Value,
    pub recipients: Vec<i64>,
    pub files: Vec<Value>,
    pub revoke: Option<(i64, i64, i64)>,
    pub rename: Option<(String, Option<String>, i64)>,
}
impl Image {
    /// Called only by the regional projector, before cascading deletes.
    /// The slot cursor and its retired IDs must commit atomically.
    pub async fn record_retired_ids(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        slot: i16,
    ) -> Result<()> {
        let (channel, group, member, entity, device) = match self {
            Self::Membership(m) => {
                let Some(v) = m.retired_versions(tx).await? else {
                    return Ok(());
                };
                (m.channel, v.group, v.member, v.entity, 0)
            }
            Self::Push(command) => match command.as_ref() {
                push::Push::Device {
                    previous: Some((id, _)),
                    next: None,
                    ..
                } => (0, 0, 0, 0, *id),
                _ => return Ok(()),
            },
            _ => return Ok(()),
        };
        let updated = sqlx::query(
            "UPDATE public.privchat_raft_retired SET
                channel_id=GREATEST(channel_id,$2),
                group_version=GREATEST(group_version,$3),
                member_version=GREATEST(member_version,$4),
                entity_version=GREATEST(entity_version,$5),
                device_id=GREATEST(device_id,$6)
             WHERE slot=$1",
        )
        .bind(slot)
        .bind(channel)
        .bind(group)
        .bind(member)
        .bind(entity)
        .bind(device)
        .execute(&mut **tx)
        .await?;
        ensure!(
            updated.rows_affected() == 1,
            "missing retired sequence floors"
        );
        Ok(())
    }

    pub fn position(&self) -> Option<(i64, i64)> {
        match self {
            Self::GroupProfile(p) => p.position(),
            Self::V1(e) => Some((e.commit["channel_id"].as_i64()?, e.commit["pts"].as_i64()?)),
            _ => None,
        }
    }
    pub fn validate(&self) -> Result<()> {
        if let Self::GroupProfile(p) = self {
            return p.validate();
        }
        if let Self::Push(p) = self {
            return p.validate();
        }
        if let Self::Refresh(r) = self {
            return r.validate();
        }
        if let Self::LoginAudit(log) = self {
            return log.validate();
        }
        if let Self::Device(d) = self {
            return d.validate();
        }
        if let Self::Account(a) = self {
            return a.validate();
        }
        if let Self::Relationship(r) = self {
            return r.validate();
        }
        if let Self::CreateDirect(direct) = self {
            return direct.validate();
        }
        if let Self::CreateGroup(group) = self {
            return group.validate();
        }
        if let Self::Delivered(receipt) = self {
            return delivery::validate(receipt);
        }
        if let Self::ReadCursor(change) = self {
            return change.validate();
        }
        if let Self::SendDenied {
            channel,
            sender,
            membership_version,
        } = self
        {
            ensure!(
                *channel > 0 && *sender > 0 && *membership_version >= 0,
                "invalid send refusal"
            );
        }
        if let Self::Membership(change) = self {
            return change.validate();
        }
        if let Self::V1(e) = self {
            let (ch, pts) = self.position().context("missing timeline identity")?;
            ensure!(
                ch > 0
                    && pts > 0
                    && e.commit["id"].as_i64().is_some_and(|n| n > 0)
                    && e.outbox["event_id"] == e.commit["id"]
                    && e.outbox["channel_id"] == ch
                    && e.outbox["pts"] == pts
                    && e.commit["sender_id"].as_i64().is_some()
                    && e.commit["sender_id"] == e.outbox["sender_id"]
                    && e.commit["created_at"].as_i64().is_some()
                    && e.commit["server_msg_id"].as_i64().is_some()
                    && e.commit["canonical_event"].is_string()
                    && (e.outbox["event_kind"] == 1) == e.message.is_some()
                    && (e.outbox["event_kind"] == 2) == e.revoke.is_some()
                    && !e.recipients.is_empty(),
                "invalid dispatch identity"
            );
            if let Some(m) = &e.message {
                ensure!(
                    m["channel_id"] == ch
                        && m["sender_id"] == e.commit["sender_id"]
                        && m["pts"] == pts
                        && m["message_id"] == e.commit["server_msg_id"],
                    "invalid message identity"
                );
            }
            if let Some(r) = &e.registry {
                ensure!(
                    r["device_id"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty() && s.chars().count() <= 128)
                        && r["decision"]
                            .as_str()
                            .is_some_and(|s| s.chars().count() <= 20)
                        && r["sender_id"] == e.commit["sender_id"]
                        && r["local_message_id"] == e.commit["local_message_id"]
                        && r["server_msg_id"] == e.commit["server_msg_id"]
                        && r["pts"] == pts
                        && r["channel_id"] == ch,
                    "invalid client claim"
                );
            }
        }
        Ok(())
    }
    pub(crate) async fn submit_projected(&self) -> Result<()> {
        self.validate()?;
        ACTIVE
            .get()
            .context("no authority")?
            .replicate_projected(serde_json::to_vec(self)?)
            .await
    }
    pub(crate) async fn submit(&self) -> Result<()> {
        self.validate()?;
        ACTIVE
            .get()
            .context("no authority")?
            .replicate(serde_json::to_vec(self)?)
            .await
    }
    pub async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        self.validate()?;
        match self {
            Self::SendDenied { .. } | Self::Rejected => Ok(()),
            Self::Membership(change) => change.persist(tx).await,
            Self::GroupProfile(p) => p.persist(tx).await,
            Self::Push(p) => p.persist(tx).await,
            Self::Account(a) => a.persist(tx).await,
            Self::Refresh(r) => r.persist(tx).await,
            Self::LoginAudit(log) => log.persist(tx).await,
            Self::Device(d) => d.persist(tx).await,
            Self::Relationship(r) => r.persist(tx).await,
            Self::CreateDirect(direct) => direct.persist(tx).await,
            Self::CreateGroup(group) => group.persist(tx).await,
            Self::ReadCursor(change) => change.persist(tx).await,
            Self::Delivered(receipt) => delivery::persist(tx, receipt).await,
            Self::Mute {
                channel,
                user,
                until,
                ts,
            } => {
                let n=sqlx::query("UPDATE privchat_group_members SET mute_until=$3,updated_at=$4 WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL")
                    .bind(channel).bind(user).bind(until).bind(ts).execute(&mut **tx).await?;
                ensure!(n.rows_affected() == 1, "mute target changed");
                Ok(())
            }
            Self::V1(e) => e.persist(tx).await,
        }
    }
}
impl Event {
    // The less common attachment, revoke and group-rename paths use the
    // original SQL validation in an uncommitted transaction. Freeze its rows
    // before releasing locks, including recipients, file references and IDs.
    pub(crate) async fn capture(
        tx: &mut Transaction<'_, Postgres>,
        id: i64,
        revoke: Option<(i64, i64, i64)>,
        rename: Option<(String, Option<String>, i64)>,
    ) -> Result<Image> {
        let (commit,message,registry,dedup,outbox,recipients,files):(Value,Option<Value>,Option<Value>,Option<Value>,Value,Vec<i64>,Value)=
            sqlx::query_as("SELECT to_jsonb(c),
            (SELECT to_jsonb(m) FROM privchat_messages m WHERE m.message_id=c.server_msg_id AND m.pts=c.pts),
            (SELECT to_jsonb(r) FROM privchat_client_msg_registry r WHERE r.server_msg_id=c.server_msg_id),
            (SELECT to_jsonb(d) FROM privchat_message_dedup d WHERE d.message_id=c.server_msg_id),
            to_jsonb(o), ARRAY(SELECT user_id FROM privchat_message_dispatch_recipient WHERE event_id=c.id ORDER BY user_id),
            COALESCE((SELECT jsonb_agg(to_jsonb(f)) FROM privchat_message_file_refs f WHERE f.message_id=c.server_msg_id),'[]')
            FROM privchat_commit_log c JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id WHERE c.id=$1")
            .bind(id).fetch_one(&mut **tx).await?;
        Ok(Image::V1(Box::new(Self {
            commit,
            message,
            registry,
            dedup,
            outbox,
            recipients,
            files: serde_json::from_value(files)?,
            revoke,
            rename,
        })))
    }
    async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        let c = &self.commit;
        let ch = c["channel_id"].as_i64().unwrap();
        let pts = c["pts"].as_i64().unwrap();
        let id = c["id"].as_i64().unwrap();
        let ts = c["created_at"].as_i64().context("missing commit time")?;
        let n=sqlx::query("INSERT INTO privchat_channel_pts(channel_id,current_pts,created_at,updated_at)
            SELECT $1::bigint,$2::bigint,$3::bigint,$3 WHERE $2=1 OR EXISTS(SELECT FROM privchat_channel_pts WHERE channel_id=$1)
            ON CONFLICT(channel_id) DO UPDATE SET current_pts=excluded.current_pts,updated_at=excluded.updated_at
            WHERE privchat_channel_pts.current_pts=excluded.current_pts-1")
           .bind(ch).bind(pts).bind(ts).execute(&mut **tx).await?;
        ensure!(n.rows_affected() == 1, "unexpected previous channel PTS");
        if let Some((name, description, at)) = &self.rename {
            let changed = sqlx::query(
                "UPDATE privchat_groups SET name=$2,description=$3,updated_at=$4 WHERE group_id=$1",
            )
            .bind(ch)
            .bind(name)
            .bind(description)
            .bind(at)
            .execute(&mut **tx)
            .await?;
            ensure!(changed.rows_affected() == 1, "missing group profile");
        }
        macro_rules! insert {
            ($table:literal,$value:expr) => {
                sqlx::query(concat!(
                    "INSERT INTO ",
                    $table,
                    " SELECT * FROM jsonb_populate_record(NULL::",
                    $table,
                    ",$1)"
                ))
                .bind($value)
                .execute(&mut **tx)
                .await?
            };
        }
        if let Some(m) = &self.message {
            insert!("privchat_messages", m);
            if m["message_type"] != privchat_protocol::ContentMessageType::System.as_u32() {
                sqlx::query("INSERT INTO privchat_user_channels(user_id,channel_id,unread_count,is_pinned,is_muted,updated_at)
                    SELECT u,$2,1,false,false,$3 FROM unnest($1::bigint[]) u WHERE u<>$4 ORDER BY u
                    ON CONFLICT(user_id,channel_id) DO UPDATE SET unread_count=COALESCE(privchat_user_channels.unread_count,0)+1,
                    updated_at=excluded.updated_at")
                    .bind(&self.recipients).bind(ch).bind(ts).bind(m["sender_id"].as_i64().context("sender")?)
                    .execute(&mut **tx).await?;
            }
            let mid = m["message_id"].as_i64().context("missing message id")?;
            for f in &self.files {
                let changed=sqlx::query("UPDATE privchat_file_uploads SET business_type='message',business_id=$1
                    WHERE file_id=$2 AND uploader_id=$3 AND (business_type IS NULL OR business_type=''
                    OR business_id IS NULL OR business_id='' OR (business_type='message' AND business_id=$1))")
                    .bind(mid.to_string()).bind(f["file_id"].as_i64().context("missing file")?)
                    .bind(m["sender_id"].as_i64().context("sender")?).execute(&mut **tx).await?;
                ensure!(changed.rows_affected() == 1, "attachment ownership changed");
                insert!("privchat_message_file_refs", f);
            }
            sqlx::query(crate::repository::message_repo::PROJECT_CHANNEL_MESSAGE_HEAD_SQL)
                .bind(ch)
                .bind(pts)
                .bind(mid)
                .bind(m["created_at"].as_i64().context("missing message time")?)
                .execute(&mut **tx)
                .await?;
        }
        if let Some((target, at, by)) = self.revoke {
            let n=sqlx::query("UPDATE privchat_messages SET revoked=true,revoked_at=$1,revoked_by=$2,updated_at=$1 WHERE message_id=$3 AND channel_id=$4")
                .bind(at).bind(by).bind(target).bind(ch).execute(&mut **tx).await?;
            ensure!(n.rows_affected() == 1, "revoke target missing");
            sqlx::query("UPDATE privchat_user_channels uc SET unread_count=GREATEST(0,uc.unread_count-1),updated_at=$3
                FROM privchat_messages m WHERE m.message_id=$1 AND m.channel_id=$2 AND uc.channel_id=m.channel_id
                AND uc.user_id<>m.sender_id AND uc.unread_count>0 AND m.message_type<>$4
                AND COALESCE((SELECT last_read_pts FROM privchat_channel_read_cursor rc
                WHERE rc.user_id=uc.user_id AND rc.channel_id=uc.channel_id),0)<m.pts")
                .bind(target).bind(ch).bind(at).bind(privchat_protocol::ContentMessageType::System.as_u32() as i16)
                .execute(&mut **tx).await?;
        }
        insert!("privchat_commit_log", c);
        if let Some(r) = &self.registry {
            insert!("privchat_client_msg_registry", r);
        }
        if let Some(d) = &self.dedup {
            insert!("privchat_message_dedup", d);
        }
        insert!("privchat_message_dispatch_outbox", &self.outbox);
        sqlx::query("INSERT INTO privchat_message_dispatch_recipient(event_id,user_id,next_attempt_at) SELECT $1,u,$3 FROM unnest($2::bigint[]) u")
            .bind(id).bind(&self.recipients).bind(ts).execute(&mut **tx).await?;
        Ok(())
    }
}

use crate::repository::message_repo::{
    AtomicMessageCommitRequest, AtomicMessageCommitResult, PgMessageRepository,
};
use privchat_protocol::{
    CanonicalTimelineEvent, FlatBufferMessage, CANONICAL_TIMELINE_EVENT_SCHEMA_V1,
};
use serde_json::json;

// Recheck after acquiring the ordering guards. The RPC may have passed
// authorization just before a policy change or member demotion.
async fn group_post_allowed(
    tx: &mut Transaction<'_, Postgres>,
    channel: i64,
    sender: i64,
    now: i64,
) -> Result<bool> {
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT g.status=0 AND COALESCE(m.mute_until,0)<=$3
            AND (m.role IN (0,1) OR (m.role=2 AND NOT g.all_muted AND g.allow_member_post))
            AND COALESCE(m.permissions->>'can_send_message','true')='true'
         FROM privchat_groups g JOIN privchat_group_members m ON m.group_id=g.group_id
         WHERE g.group_id=$1 AND m.user_id=$2 AND m.left_at IS NULL FOR SHARE OF g,m",
    )
    .bind(channel)
    .bind(sender)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?
    .unwrap_or(false))
}

/// Order permission refusals with grants and revocations. Only authenticated
/// group members reach this path. A stale cache refusal is retriable.
pub(crate) async fn confirm_group_refusal(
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
    let mut tx = pool.begin().await?;
    let membership_version = sqlx::query_scalar::<_, i64>(
        "SELECT c.membership_version FROM privchat_channels c JOIN privchat_group_members m
         ON m.group_id=c.channel_id WHERE c.channel_id=$1 AND c.channel_type=1
         AND m.user_id=$2 AND m.left_at IS NULL FOR SHARE OF c,m",
    )
    .bind(channel)
    .bind(sender)
    .fetch_one(&mut *tx)
    .await?;
    ensure!(
        !group_post_allowed(
            &mut tx,
            channel,
            sender,
            chrono::Utc::now().timestamp_millis()
        )
        .await?,
        "stale group refusal"
    );
    tx.rollback().await?;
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

/// Both proposal paths hold ORDER until the apply receipt.
pub(crate) async fn authorize_proposal<'db>(
    mut tx: Transaction<'db, Postgres>,
    ch: i64,
    sender_id: u64,
    wire_type: u8,
    fence: Option<DeviceFence<'_>>,
    pending_head: bool,
) -> crate::error::Result<(Transaction<'db, Postgres>, i16, i64, Vec<i64>)> {
    if let Some(fence) = fence {
        fence.check(&mut tx, sender_id).await?;
    }
    // The projection may already be updating non-key channel head columns.
    // ORDER excludes policy changes and the channel guard serializes sends.
    let channel_sql = if pending_head {
        "SELECT channel_type,membership_version,direct_user1_id,direct_user2_id FROM privchat_channels WHERE channel_id=$1 FOR KEY SHARE"
    } else {
        "SELECT channel_type,membership_version,direct_user1_id,direct_user2_id FROM privchat_channels WHERE channel_id=$1 FOR UPDATE"
    };
    let (ty,version,a,b):(i16,i64,Option<i64>,Option<i64>)=sqlx::query_as(channel_sql)
            .bind(ch).fetch_one(&mut *tx).await.map_err(failure)?;
    if crate::model::channel::ChannelType::from_wire_u8(wire_type).map(|t| t.to_i16()) != Some(ty) {
        return Err(failure("channel type mismatch"));
    }
    let mut recipients:Vec<i64>=match ty {
            0=>[a,b].into_iter().flatten().collect(),
            1=>sqlx::query_scalar("SELECT user_id FROM privchat_group_members WHERE group_id=$1 AND left_at IS NULL ORDER BY user_id FOR SHARE")
                .bind(ch).fetch_all(&mut *tx).await.map_err(failure)?,
            _=>sqlx::query_scalar("SELECT user_id FROM privchat_channel_participants WHERE channel_id=$1 AND left_at IS NULL ORDER BY user_id FOR SHARE")
                .bind(ch).fetch_all(&mut *tx).await.map_err(failure)?,
        };
    recipients.dedup();
    if !crate::config::is_system_user(sender_id) {
        let sender = sender_id as i64;
        if !send_policy::allowed(&mut tx, ch, sender, ty, &recipients)
            .await
            .map_err(failure)?
        {
            drop(tx);
            Image::SendDenied {
                channel: ch,
                sender,
                membership_version: version,
            }
            .submit()
            .await
            .map_err(failure)?;
            return Err(crate::error::ServerError::Validation(
                "sender not allowed".into(),
            ));
        }
    }
    Ok((tx, ty, version, recipients))
}

impl PgMessageRepository {
    // Caller holds ORDER through the apply receipt. No business INSERT/UPDATE
    // on the proposal path. Sequence allocation may leave unused event IDs.
    async fn propose_one(
        &self,
        r: AtomicMessageCommitRequest,
        fence: Option<DeviceFence<'_>>,
    ) -> crate::error::Result<AtomicMessageCommitResult> {
        self.propose_one_while(r, fence, || true).await
    }

    async fn propose_one_while(
        &self,
        r: AtomicMessageCommitRequest,
        fence: Option<DeviceFence<'_>>,
        still_waiting: impl Fn() -> bool + Send,
    ) -> crate::error::Result<AtomicMessageCommitResult> {
        mark(Stage::Registry);
        let (_guards, prefix) = message_order(r.message.channel_id, std::iter::once(&r)).await.map_err(|_| {
            crate::error::ServerError::ServiceUnavailable("message order unavailable before proposal".into())
        })?;
        if !still_waiting() {
            return Err(channel_batch::busy());
        }
        let m = &r.message;
        let local = m.local_message_id.unwrap_or_default();
        let duplicate = match (&r.dedup_key, &r.client_registry_claim) {
            (Some(_), Some(_)) => return Err(failure("conflicting claims")),
            (Some(key), None) => self.find_message_by_dedup_key(key).await?,
            (None, Some(claim)) if local != 0 => {
                self.find_message_by_client_registry(m.sender_id, &claim.device_id, local)
                    .await?
            }
            _ => None,
        };
        mark(Stage::Duplicate);
        if let Some(message) = duplicate {
            if let Some(fence) = fence {
                fence.check_receipt(self.pool(), m.sender_id).await?;
            }
            if message.channel_id != m.channel_id || message.sender_id != m.sender_id {
                return Err(crate::error::ServerError::Validation(
                    "client claim belongs to another timeline".into(),
                ));
            }
            return Ok(AtomicMessageCommitResult {
                message,
                inserted: false,
                event_id: None,
                event_schema_version: None,
                canonical_event: None,
            });
        }
        let keyed = r.dedup_key.is_some() || (r.client_registry_claim.is_some() && local!=0);
        let tx = self.pool().begin().await.map_err(failure)?;
        let (tx,image,result) = Self::prepare_message(tx,r,fence,0,prefix).await?;
        // The channel worker outlives its callers. Only cancel before
        // handing off to Raft. An admitted write must resolve normally.
        if !still_waiting() {
            return Err(channel_batch::busy());
        }
        image.submit().await.map_err(|e| message_proposal_failure(e, keyed))?;
        mark(Stage::Proposal);
        drop(tx);
        Ok(result)
    }

    async fn prepare_message<'db>(
        tx: Transaction<'db, Postgres>,
        r: AtomicMessageCommitRequest,
        fence: Option<DeviceFence<'_>>,
        offset: i64,
        prefix: Option<(i64,i64)>,
    ) -> crate::error::Result<(Transaction<'db,Postgres>, Image, AtomicMessageCommitResult)> {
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
        let (mut tx, ty, version, recipients) =
            authorize_proposal(tx, ch, m.sender_id, r.channel_type as u8, fence, prefix.is_some()).await?;
        mark(Stage::Authorize);
        let now = chrono::Utc::now().timestamp_millis();
        let (base,id):(i64,i64)=sqlx::query_as("SELECT COALESCE((SELECT current_pts FROM privchat_channel_pts WHERE channel_id=$1),0)+1,nextval('privchat_commit_log_id_seq')")
            .bind(ch).fetch_one(&mut *tx).await.map_err(failure)?;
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
            files: vec![],
            revoke: None,
            rename: None,
        }));
        Ok((tx,image,AtomicMessageCommitResult {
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
