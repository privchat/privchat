//! In-process proposal and quorum read contracts. No storage or voter implementation.
use crate::ingress;
use anyhow::Result;
use serde_json::Value;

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

/// In-process only. The channel, optional claim scope and encoded bytes
/// cannot be supplied separately or changed between validation and routing.
pub struct MessageProposal {
    channel: u64,
    sender: Option<u64>,
    bytes: Vec<u8>,
}

impl MessageProposal {
    pub fn from_event(event: &crate::timeline::Event) -> Result<Self> {
        #[derive(serde::Serialize)]
        enum Record<'a> {
            V1(&'a crate::timeline::Event),
        }
        let sender = event.message_scope().map(|(_, sender)| sender);
        if sender.is_none() {
            event.validate()?;
        }
        let channel = event.commit["channel_id"]
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("missing proposal channel"))?;
        Ok(Self {
            channel,
            sender,
            bytes: serde_json::to_vec(&Record::V1(event))?,
        })
    }

    pub fn encoded(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_parts(self) -> (u64, Option<u64>, Vec<u8>) {
        (self.channel, self.sender, self.bytes)
    }
}

/// Validated in-process command. The WAL payload and its routing identity
/// are derived from the same borrowed record. Neither can be overridden.
pub struct ProjectedTimeline {
    channel: u64,
    delivery: bool,
    bytes: Vec<u8>,
}

#[derive(serde::Serialize)]
enum ProjectedRecord<'a> {
    Delivered(&'a crate::timeline::MessageDeliveryReceiptRecord),
    ReadCursor(&'a crate::timeline::ReadCursor),
}

impl ProjectedTimeline {
    pub fn receipt(record: &crate::timeline::MessageDeliveryReceiptRecord) -> Result<Self> {
        record.validate()?;
        Ok(Self {
            channel: record.channel_id,
            delivery: true,
            bytes: serde_json::to_vec(&ProjectedRecord::Delivered(record))?,
        })
    }

    pub fn cursor(record: &crate::timeline::ReadCursor) -> Result<Self> {
        record.validate()?;
        Ok(Self {
            channel: record.channel as u64,
            delivery: false,
            bytes: serde_json::to_vec(&ProjectedRecord::ReadCursor(record))?,
        })
    }

    pub fn into_parts(self) -> (u64, bool, Vec<u8>) {
        (self.channel, self.delivery, self.bytes)
    }
}

#[async_trait::async_trait]
pub trait Authority: Send + Sync {
    #[cfg(feature = "directory-link")]
    fn device_permits(&self) -> Option<&crate::remote_projection::DevicePermits> {
        None
    }

    fn ingress_route(&self, _channel: u64) -> Option<ingress::Route> {
        None
    }
    async fn wait_ingress_route(&self, channel: u64) -> Option<ingress::Route> {
        self.ingress_route(channel)
    }
    async fn replicate(&self, data: Vec<u8>) -> Result<()>;
    async fn replicate_message(&self, proposal: MessageProposal) -> Result<()> {
        self.replicate(proposal.bytes).await
    }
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
    async fn message_barrier(
        &self,
        _channel: u64,
        _sender: u64,
        _device: &str,
        _local: u64,
    ) -> Result<Option<(i64, i64)>> {
        self.barrier().await?;
        Ok(None)
    }
    // Opt-in only for an authority tracking every handoff that can affect a submit.
    fn quiet_generation(&self) -> Option<u64> {
        None
    }
    fn submit_generation(&self) -> Option<u64> {
        self.quiet_generation()
    }
    fn reuse_message_generation(&self, generation: u64, _channel: u64, _sender: u64) -> bool {
        self.reuse_generation(generation)
    }
    fn reuse_caught_up(
        &self,
        _generation: u64,
        _channel: u64,
        _sender: u64,
        _indexes: &[u64],
    ) -> bool {
        false
    }
    fn reuse_generation(&self, _generation: u64) -> bool {
        false
    }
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
    async fn replicate_timeline(&self, proposal: ProjectedTimeline) -> Result<()> {
        self.replicate_projected(proposal.bytes).await
    }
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
