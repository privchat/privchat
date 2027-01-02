//! Embedded message operations. The network backend never constructs this handle.
use crate::{
    delivery, dispatch, membership::join_notice, message_commit as commit, notices,
    projected_receipt as receipt, proposal,
};
use anyhow::Result;
use privchat_internal::timeline::{
    DeliveryCheck, LegacyReceipt, MessageDeliveryReceiptRecord, ProjectedReceipt, WireReceipt,
};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Clone)]
pub struct Embedded(PgPool);

impl Embedded {
    pub fn new(pool: PgPool) -> Self {
        Self(pool)
    }

    pub fn retention(&self) -> crate::message_retention::Worker {
        crate::message_retention::Worker::Embedded(self.clone())
    }

    pub(crate) async fn expire_batch(&self) -> Result<u32> {
        let mut tx = self.0.begin().await?;
        let count = crate::message_retention::batch(&mut tx).await?;
        tx.commit().await?;
        Ok(count)
    }

    pub fn reads(&self) -> Projected<'_> {
        Projected(crate::channel::entities::Reads::Embedded(&self.0))
    }

    pub fn moderation(&self) -> crate::moderation::Reads<'_> {
        crate::moderation::Reads(&self.0)
    }

    pub async fn admission(&self) -> sqlx::Result<proposal::admission::Admission> {
        proposal::admission::Admission::begin(&self.0).await
    }

    pub async fn commit(
        &self,
        request: commit::AtomicMessageCommitRequest,
        guard: Option<commit::SenderGuard>,
    ) -> Result<commit::AtomicMessageCommitResult, commit::CommitError> {
        commit::standalone(&self.0, request, guard).await
    }

    pub async fn receipt_session(&self, sender: i64, device: Uuid, version: i64) -> Result<bool> {
        proposal::receipt_session(&self.0, sender, device, version).await
    }

    pub async fn submit_receipt(
        &self,
        sender: i64,
        device: &str,
        local: u64,
    ) -> Result<Option<ProjectedReceipt>> {
        receipt::standalone(&self.0, sender, device, local).await
    }

    pub async fn projected_receipt(
        &self,
        sender: i64,
        device: &str,
        local: u64,
    ) -> Result<Option<ProjectedReceipt>> {
        receipt::lookup(&self.0, sender, device, local).await
    }

    pub async fn wire_receipt(
        &self,
        sender: i64,
        device: &str,
        local: u64,
    ) -> Result<Option<WireReceipt>> {
        receipt::wire(&self.0, sender, device, local).await
    }

    pub async fn legacy_receipt(
        &self,
        sender: i64,
        device: &str,
        local: u64,
    ) -> Result<Option<LegacyReceipt>> {
        receipt::legacy(&self.0, sender, device, local).await
    }

    pub async fn confirm_send(
        &self,
        proof: privchat_internal::moderation::SendProof,
    ) -> Result<bool> {
        receipt::confirm_send(&self.0, proof).await
    }

    pub async fn record_delivery(
        &self,
        q: DeliveryCheck,
        channel: Option<u64>,
    ) -> Result<Option<MessageDeliveryReceiptRecord>> {
        delivery::standalone(&self.0, q, channel).await
    }

    pub async fn lookup_delivery(
        &self,
        q: DeliveryCheck,
    ) -> Result<Option<MessageDeliveryReceiptRecord>> {
        delivery::lookup(&self.0, q).await
    }

    pub async fn plan_join(&self, ids: [i64; 3]) -> Result<Option<crate::image::Image>> {
        join_notice::plan(&self.0, ids).await
    }

    pub async fn commit_join(&self, ids: [i64; 3]) -> Result<bool> {
        join_notice::standalone(&self.0, ids).await
    }

    pub fn dispatch(&self) -> dispatch::Store<'_> {
        dispatch::Store(&self.0)
    }

    pub async fn backlog(&self) -> Result<(u16, u64)> {
        dispatch::backlog::sample(&self.0).await
    }

    pub async fn notices(&self, request: notices::Request) -> Result<notices::Batch> {
        notices::execute(&self.0, Uuid::nil(), request).await
    }
}

/// A message reader cannot be unpacked into an unrestricted channel database.
pub struct Projected<'a>(crate::channel::entities::Reads<'a>);

impl<'a> Projected<'a> {
    pub fn linked(remote: privchat_internal::directory_link::moderation::Remote<'a>) -> Self {
        Self(crate::channel::entities::Reads::Linked(remote))
    }

    pub async fn projected_one(
        &self,
        q: commit::wire::lookup::Lookup,
    ) -> Result<Option<crate::message::Message>> {
        self.0.projected_one(q).await
    }

    pub async fn projected_page(
        &self,
        channel: u64,
        limit: i64,
        before: Option<i64>,
    ) -> Result<Vec<crate::message::Message>> {
        self.0.projected_page(channel, limit, before).await
    }

    pub async fn projected_channel(&self, id: u64) -> Result<Option<u64>> {
        self.0.projected_channel(id).await
    }

    pub async fn projected_index(&self, key: &str) -> Result<Option<(u64, i64)>> {
        self.0.projected_index(key).await
    }

    pub async fn revoke(
        &self,
        q: commit::revoke::Request,
        plan: bool,
    ) -> Result<commit::revoke::Outcome> {
        self.0.revoke(q, plan).await
    }

    pub async fn reaction(
        &self,
        q: commit::reaction::Request,
        plan: bool,
    ) -> Result<commit::reaction::Outcome> {
        self.0.reaction(q, plan).await
    }
}
