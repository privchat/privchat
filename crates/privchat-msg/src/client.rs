//! Single-region coordinator request path. Only domain classification and
//! the request-scoped read observation hook come from the application.
use super::{kernel, window};
use anyhow::{ensure, Context, Result};
use kernel::{
    admission::{Admission, Budget},
    batching::Call,
    directory,
    hot_pages::HotPages,
    log_context::MOVE,
    metrics,
    quorum::{wait_committed_projection, Reads},
    routing::Plan,
    series::Routes,
    FRAME_LIMIT,
};
use privchat_internal::authority::{self, Authority};
use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};

pub struct Placement {
    pub partition: usize,
    pub delivery: bool,
    pub scope: Option<(u64, u64)>,
}

pub struct Hooks {
    pub classify: fn(&[u8]) -> Result<Placement>,
    pub reached: fn(),
}

pub struct Client {
    pub hooks: Hooks,
    pub leaders: directory::Leaders,
    pub waits: Vec<metrics::Waits>,
    pub paths: Vec<PathBuf>,
    pub readers: Budget,
    pub hot_pages: Vec<Arc<HotPages>>,
    pub routes: Routes,
    pub budget: Admission,
    pub calls: mpsc::Sender<(usize, Call)>,
    pub persisted: Vec<watch::Receiver<u64>>,
}
#[async_trait::async_trait]
impl Authority for Client {
    fn ingress_route(&self, channel: u64) -> Option<privchat_internal::ingress::Route> {
        self.leaders
            .ingress(channel, self.persisted.len(), &self.routes)
    }

    async fn wait_ingress_route(&self, channel: u64) -> Option<privchat_internal::ingress::Route> {
        self.leaders
            .wait_ingress(channel, self.persisted.len(), &self.routes)
            .await
    }

    fn quiet_generation(&self) -> Option<u64> {
        self.budget.generation.quiet()
    }
    fn submit_generation(&self) -> Option<u64> {
        self.budget.generation.snapshot()
    }
    fn reuse_message_generation(&self, n: u64, channel: u64, sender: u64) -> bool {
        if !self.budget.generation.valid(n, (channel, sender)) {
            return false;
        }
        self.waits[0]
            .reused
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }
    fn reuse_caught_up(&self, n: u64, channel: u64, sender: u64, indexes: &[u64]) -> bool {
        // Projection advances monotonically for this authority's lifetime.
        // Recheck generation last, after observing all durable prefixes.
        if channel == 0
            || sender == 0
            || indexes.is_empty()
            || indexes.len() != self.persisted.len()
            || self
                .persisted
                .iter()
                .zip(indexes)
                .any(|(pos, index)| pos.has_changed().is_err() || *pos.borrow() < *index)
            || !self.reuse_message_generation(n, channel, sender)
        {
            return false;
        }
        self.waits[0]
            .caught_up
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }
    fn reuse_generation(&self, n: u64) -> bool {
        if self.quiet_generation() != Some(n) {
            return false;
        }
        self.waits[0]
            .reused
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }
    async fn replicate(&self, bytes: Vec<u8>) -> Result<()> {
        self.route(bytes).await.map(|_| ())
    }
    async fn replicate_message(&self, proposal: authority::MessageProposal) -> Result<()> {
        self.route_message(proposal).await.map(|_| ())
    }
    async fn replicate_series(&self, entries: Vec<Vec<u8>>) -> Result<()> {
        self.route_series(entries).await
    }
    async fn replicate_moderation(
        &self,
        bytes: Vec<u8>,
        applied: Box<dyn FnOnce(watch::Receiver<u64>, u64) + Send>,
    ) -> Result<()> {
        let (group, index) = self.route(bytes).await?;
        applied(self.persisted[group].clone(), index);
        self.await_projection((group, index)).await
    }
    async fn replicate_timeline(&self, proposal: authority::ProjectedTimeline) -> Result<()> {
        let (channel, delivery, bytes) = proposal.into_parts();
        let owner = self
            .route_with(bytes, |_| {
                Ok(Placement {
                    partition: kernel::config::channel_partition(channel),
                    delivery,
                    scope: None,
                })
            })
            .await?;
        self.await_projection(owner).await
    }
    async fn replicate_projected(&self, bytes: Vec<u8>) -> Result<()> {
        // Keep the original owner even when the route changes after apply.
        let (group, index) = self.route(bytes).await?;
        self.await_projection((group, index)).await
    }
    async fn barrier(&self) -> Result<()> {
        self.reads().barrier(self.hooks.reached).await
    }
    async fn submit_ingress(&self, sender: Option<u64>) -> Result<authority::SubmitRead> {
        let Some(sender) = sender.filter(|s| *s > 0) else {
            self.barrier().await?;
            return Ok(authority::SubmitRead::Projected);
        };
        // No channel has been authenticated yet. Only a fully projected
        // result can be reused. Otherwise recheck both keys under locks.
        timeout(Duration::from_secs(6), self.wait_message(0, sender))
            .await
            .context("submit policy barrier timed out")?
            .map(|(view, _)| view)
    }
    async fn receipt_policy(&self) -> Result<()> {
        self.reads().receipt_policy().await
    }
    async fn message_barrier(
        &self,
        channel: u64,
        sender: u64,
        device: &str,
        local: u64,
    ) -> Result<Option<(i64, i64)>> {
        ensure!(
            channel > 0 && sender > 0 && local != 0 && !device.is_empty(),
            "invalid write key"
        );
        let (view, prefix) = timeout(Duration::from_secs(6), self.wait_message(channel, sender))
            .await
            .context("message read barrier timed out")??;
        if let authority::SubmitRead::Tail(receipts) = view {
            // Another request could have claimed this key between ingress
            // and lock acquisition. Never turn a lost race into a new PTS.
            ensure!(
                !receipts
                    .iter()
                    .any(|r| r.device == device && r.local == local),
                "pending registry claim"
            );
        }
        Ok(prefix)
    }
    async fn delivery_barrier(&self, channel: u64) -> Result<()> {
        self.reads()
            .delivery_barrier(channel, &self.routes, self.hooks.reached)
            .await
    }
    async fn pending_heads(&self, ids: &[u64]) -> Result<HashMap<u64, u64>> {
        self.batch_heads(ids).await
    }
    async fn difference_tail(
        &self,
        channel: u64,
        after: u64,
    ) -> Result<Option<authority::DifferenceTail>> {
        self.tail(channel, after).await
    }
}
impl Client {
    pub fn reads(&self) -> Reads<'_> {
        Reads {
            calls: &self.calls,
            waits: &self.waits,
            persisted: &self.persisted,
        }
    }
    pub(super) fn window(&self) -> window::Window<'_> {
        window::Window {
            reads: self.reads(),
            readers: &self.readers,
            paths: &self.paths,
            hot_pages: &self.hot_pages,
            routes: &self.routes,
            reached: self.hooks.reached,
        }
    }

    pub async fn batch_heads(&self, ids: &[u64]) -> Result<HashMap<u64, u64>> {
        self.window().batch_heads(ids).await
    }

    pub async fn tail(
        &self,
        channel: u64,
        after: u64,
    ) -> Result<Option<authority::DifferenceTail>> {
        self.window().tail(channel, after).await
    }

    pub async fn wait_message(
        &self,
        channel: u64,
        sender: u64,
    ) -> Result<(authority::SubmitRead, Option<(i64, i64)>)> {
        self.window().wait_message(channel, sender).await
    }
    pub async fn submit(&self, group: usize, data: Vec<u8>, context: Vec<u8>) -> Result<u64> {
        self.enqueue(group, data, context, false).await
    }

    fn proposals(&self) -> kernel::proposals::Proposals<'_> {
        kernel::proposals::Proposals {
            budget: &self.budget,
            waits: &self.waits,
            calls: &self.calls,
            routes: &self.routes,
        }
    }

    pub async fn enqueue(
        &self,
        group: usize,
        data: Vec<u8>,
        context: Vec<u8>,
        delivery: bool,
    ) -> Result<u64> {
        self.proposals()
            .enqueue(group, data, context, delivery)
            .await
    }

    pub async fn route_series(&self, entries: Vec<Vec<u8>>) -> Result<()> {
        self.proposals().route_series(entries).await
    }

    pub async fn route_message(
        &self,
        proposal: authority::MessageProposal,
    ) -> Result<(usize, u64)> {
        self.proposals().route_message(proposal).await
    }

    async fn await_projection(&self, (group, index): (usize, u64)) -> Result<()> {
        self.waits[group]
            .projection
            .measure(wait_committed_projection(&self.persisted, group, index))
            .await
    }

    pub async fn route(&self, bytes: Vec<u8>) -> Result<(usize, u64)> {
        self.route_with(bytes, self.hooks.classify).await
    }

    async fn route_with(
        &self,
        bytes: Vec<u8>,
        classify: impl FnOnce(&[u8]) -> Result<Placement>,
    ) -> Result<(usize, u64)> {
        ensure!(
            bytes.len() <= FRAME_LIMIT / 2,
            "event exceeds regional entry budget"
        );
        if self.persisted.len() == 1 {
            return Ok((0, self.submit(0, bytes, vec![]).await?));
        }
        let placement = classify(&bytes)?;
        self.proposals()
            .route_partition(
                placement.partition,
                bytes,
                placement.delivery,
                placement.scope,
            )
            .await
    }

    pub async fn monitor(&self, path: PathBuf) -> Result<()> {
        if self.persisted.len() == 1 {
            return std::future::pending().await;
        }
        let mut previous = String::new();
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let file = path.clone();
            let input =
                match tokio::task::spawn_blocking(move || kernel::plan_file::read(&file)).await? {
                    Ok(Some(input)) => input,
                    Ok(None) => continue,
                    Err(e) => {
                        eprintln!("partition plan read failed: {e}");
                        continue;
                    }
                };
            if previous == input {
                continue;
            }
            let parsed: Result<Plan> = (|| {
                let p: Plan = toml::from_str(&input)?;
                p.validate(self.persisted.len())?;
                Ok(p)
            })();
            let plan = match parsed {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("partition plan rejected: {e}");
                    previous = input;
                    continue;
                }
            };
            let start = std::time::Instant::now();
            let mut guard = self.routes[plan.partition].write().await;
            let locked = start.elapsed();
            if *guard != Some((plan.from, plan.epoch)) {
                eprintln!("partition plan stale or already applied: {plan:?}");
                previous = input;
                continue;
            }
            if self.barrier().await.is_err() {
                continue;
            }
            let drained = start.elapsed();
            // Never unlock on ambiguous submission. Terminate the serving
            // process and rebuild the directory after replay instead.
            let ctx = [MOVE, &serde_json::to_vec(&plan)?].concat();
            *guard = None;
            let index = match self.submit(plan.from, vec![], ctx).await {
                Ok(index) => index,
                Err(e) if e.is::<authority::AdmissionRejected>() => {
                    *guard = Some((plan.from, plan.epoch));
                    eprintln!("partition handoff deferred: {e}");
                    continue;
                }
                Err(e) => return Err(e),
            };
            let applied = start.elapsed();
            let mut pos = self.persisted[plan.from].clone();
            pos.wait_for(|n| *n >= index).await?;
            *guard = Some((plan.to, plan.epoch + 1));
            drop(guard);
            let visible = start.elapsed();
            eprintln!("partition migrated {plan:?} source_index={index} lock_us={} drain_us={} apply_us={} projection_us={} frozen_us={}",
                locked.as_micros(), (drained-locked).as_micros(), (applied-drained).as_micros(),
                (visible-applied).as_micros(), (visible-locked).as_micros());
            previous = input;
        }
    }
}

#[tokio::test]
async fn projected_write_keeps_original_group_across_handoff() -> Result<()> {
    check_projected_write(None, false, 0).await
}

#[tokio::test]
async fn typed_receipts_and_cursors_bypass_application_classification() -> Result<()> {
    use privchat_internal::timeline::{MessageDeliveryReceiptRecord, ReadCursor};
    let partition = kernel::config::channel_partition(7);
    let mut receipt = MessageDeliveryReceiptRecord {
        server_message_id: 5,
        channel_id: 7,
        sender_id: 1,
        recipient_user_id: 2,
        ack_session_id: u64::MAX,
        delivered_at: 6,
    };
    let mut cursor = ReadCursor {
        channel: 7,
        reader: 2,
        previous: 1,
        pts: 2,
        head: 3,
        unread: 1,
        version: 2,
        ts: 4,
    };
    let delivery = authority::ProjectedTimeline::receipt(&receipt)?;
    let read = authority::ProjectedTimeline::cursor(&cursor)?;
    receipt.sender_id = 2;
    cursor.channel = -1;
    assert!(authority::ProjectedTimeline::receipt(&receipt).is_err());
    assert!(authority::ProjectedTimeline::cursor(&cursor).is_err());
    check_projected_write(Some(delivery), true, partition).await?;
    check_projected_write(Some(read), false, partition).await
}

#[cfg(test)]
async fn check_projected_write(
    proposal: Option<authority::ProjectedTimeline>,
    delivery: bool,
    partition: usize,
) -> Result<()> {
    let (calls, mut queue) = mpsc::channel(1);
    let (_ahead, other) = watch::channel(999);
    let (projector, original) = watch::channel(40);
    let client = Client {
        hooks: Hooks {
            classify: |data| {
                ensure!(data == b"opaque", "invalid fixture");
                Ok(Placement {
                    partition: 0,
                    delivery: false,
                    scope: None,
                })
            },
            reached: || panic!("unexpected read barrier"),
        },
        leaders: Default::default(),
        waits: vec![metrics::Waits::default(), metrics::Waits::default()],
        paths: vec![],
        readers: Arc::new(tokio::sync::Semaphore::new(1)),
        hot_pages: vec![],
        routes: (0..=partition)
            .map(|p| tokio::sync::RwLock::new((p == partition).then_some((1, 7))))
            .collect(),
        budget: Admission::new(2),
        calls,
        persisted: vec![other, original],
    };
    let typed = proposal.is_some();
    let mut write = match proposal {
        Some(proposal) => client.replicate_timeline(proposal),
        None => client.replicate_projected(b"opaque".to_vec()),
    };
    assert!(futures::poll!(&mut write).is_pending());
    let (data, context, answer) = match queue.try_recv()? {
        (1, Call::Write(data, ctx, tx, _)) if !delivery => (data, ctx, tx),
        (1, Call::Delivery(data, ctx, tx, _)) if delivery => (data, ctx, tx),
        _ => panic!("wrong proposal group or lane"),
    };
    if typed {
        assert_eq!(
            kernel::image::common(&data)?.unwrap().1.partition,
            Some(partition)
        );
    } else {
        assert_eq!(data, b"opaque");
    }
    assert_eq!(
        context,
        [kernel::log_context::DATA, &7i64.to_be_bytes()].concat()
    );
    assert_eq!(client.quiet_generation().is_some(), delivery);
    assert!(client.routes[partition].try_write().is_err());
    answer.send(Ok(42)).unwrap();
    assert!(futures::poll!(&mut write).is_pending());
    *client.routes[partition].try_write().unwrap() = Some((0, 8));
    projector.send(41)?;
    assert!(futures::poll!(&mut write).is_pending());
    projector.send(42)?;
    write.await
}
