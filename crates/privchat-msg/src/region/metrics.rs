//! Optional node_exporter textfile output. Never let a slow collector block
//! consensus or accumulate a queue of stale observations.
use super::*;
use std::{fmt::Write as _, io::Write as _, path::Path, time::SystemTime};

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Fixed per group, independent of the number of channels and sessions.
/// Dropping a future must release the gauge, even on a parent deadline.
#[derive(Default)]
pub(super) struct Wait {
    active: AtomicU64,
    finished: AtomicU64,
    micros: AtomicU64,
    slow: AtomicU64,
    incomplete: AtomicU64,
    longest: AtomicU64,
}

impl Wait {
    pub(super) async fn measure<T>(
        &self,
        work: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        self.active.fetch_add(1, Relaxed);
        let mut guard = Observation {
            wait: self,
            start: std::time::Instant::now(),
            success: false,
        };
        let result = work.await;
        guard.success = result.is_ok();
        result
    }

    fn publish(&self, name: &str, gauge: &mut impl FnMut(&str, u64)) {
        for (key, value) in self.values() {
            gauge(&format!("{name}_{key}"), value);
        }
    }

    fn values(&self) -> [(&'static str, u64); 6] {
        [
            ("active", &self.active),
            ("completed_total", &self.finished),
            ("microseconds_total", &self.micros),
            ("slow_total", &self.slow),
            ("incomplete_total", &self.incomplete),
            ("max_microseconds", &self.longest),
        ]
        .map(|(key, value)| (key, value.load(Relaxed)))
    }
}
struct Observation<'a> {
    wait: &'a Wait,
    start: std::time::Instant,
    success: bool,
}
impl Drop for Observation<'_> {
    fn drop(&mut self) {
        let us = self.start.elapsed().as_micros() as u64;
        self.wait.active.fetch_sub(1, Relaxed);
        self.wait.finished.fetch_add(1, Relaxed);
        self.wait.micros.fetch_add(us, Relaxed);
        self.wait.longest.fetch_max(us, Relaxed);
        if us >= 100_000 {
            self.wait.slow.fetch_add(1, Relaxed);
        }
        if !self.success {
            self.wait.incomplete.fetch_add(1, Relaxed);
        }
    }
}

pub(super) use privchat_msg::metrics::Flush;

// Break down successful FULL saves by the entries actually appended on
// this voter. This is independent of coordinator admission batches. Read
// only the native external JSON tag, never deserialize message bodies here.
// New encodings, control records and metadata-only saves fall into "other".
#[derive(Default)]
pub(super) struct AppendMix {
    timeline: Flush,
    receipt: Flush,
    mixed: Flush,
    other: Flush,
}
impl AppendMix {
    pub(super) fn record(&mut self, entries: &[Entry], us: u64) {
        let mut tags = 0;
        for e in entries {
            if e.get_entry_type() != EntryType::EntryNormal {
                return self.other.record(us);
            }
            if e.data.starts_with(br#"{"V1":"#) {
                tags |= 1;
            } else if e.data.starts_with(br#"{"Delivered":"#) {
                tags |= 2;
            } else {
                return self.other.record(us);
            }
        }
        match tags {
            1 => self.timeline.record(us),
            2 => self.receipt.record(us),
            3 => self.mixed.record(us),
            _ => self.other.record(us),
        }
    }
    fn publish(&self, gauge: &mut impl FnMut(&str, u64)) {
        self.timeline.publish("append_v1", gauge);
        self.receipt.publish("append_receipt", gauge);
        self.mixed.publish("append_mixed", gauge);
        self.other.publish("append_other", gauge);
    }
}

#[test]
fn full_save_mix_counts_each_local_append_once() -> Result<()> {
    let event = difference::tests::entry(1, 1);
    let ack = Entry {
        data: serde_json::to_vec(&regional::Image::Delivered(
            privchat_internal::timeline::MessageDeliveryReceiptRecord {
                server_message_id: 1,
                channel_id: 7,
                sender_id: 1,
                recipient_user_id: 2,
                ack_session_id: 10,
                delivered_at: 11,
            },
        ))?,
        ..Default::default()
    };
    let mut mix = AppendMix::default();
    mix.record(&[event.clone(), event.clone()], 1);
    mix.record(std::slice::from_ref(&ack), 2);
    mix.record(&[ack.clone(), event], 100000);
    mix.record(&[], 4);
    mix.record(&[ack, Entry::default()], 5);
    let mut report = std::collections::HashMap::new();
    mix.publish(&mut |name, value| {
        report.insert(name.to_owned(), value);
    });
    for (class, count, us) in [
        ("v1", 1, 1),
        ("receipt", 1, 2),
        ("mixed", 1, 100000),
        ("other", 2, 9),
    ] {
        assert_eq!(
            report[&format!("journal_append_{class}_completed_total")],
            count
        );
        assert_eq!(
            report[&format!("journal_append_{class}_microseconds_total")],
            us
        );
    }
    assert_eq!(report["journal_append_mixed_slow_total"], 1);
    Ok(())
}

#[test]
fn journal_flush_threshold_and_max_are_per_class() {
    let mut sync = Flush::default();
    let mut replay = Flush::default();
    for us in [99_999, 100_000, 1_005_000, 10] {
        sync.record(us);
    }
    replay.record(5);
    let mut values = std::collections::HashMap::new();
    let mut emit = |name: &str, value| {
        values.insert(name.to_owned(), value);
    };
    sync.publish("full", &mut emit);
    replay.publish("apply", &mut emit);
    assert_eq!(values["journal_full_completed_total"], 4);
    assert_eq!(values["journal_full_slow_total"], 2);
    assert_eq!(values["journal_full_max_microseconds"], 1_005_000);
    assert_eq!(values["journal_full_microseconds_total"], 1_205_009);
    assert_eq!(values["journal_apply_slow_total"], 0);
    assert_eq!(values["journal_apply_max_microseconds"], 5);
}

#[derive(Default)]
pub(super) struct Waits {
    pub(super) read: Wait,
    pub(super) projection: Wait,
    pub(super) proposal: Wait,
    pub(super) delivery: Wait,
    pub(super) receipt_admission: Wait,
    pub(super) retries: AtomicU64,
    pub(super) late_reads: AtomicU64,
    pub(super) reused: AtomicU64,
    pub(super) caught_up: AtomicU64,
}

impl Waits {
    // Split by admission lane, not payload. Single-group receipts use
    // the regular lane. Preserve the old total without a second timer.
    fn publish_proposals(&self, gauge: &mut impl FnMut(&str, u64)) {
        for ((key, regular), (_, delivery)) in self
            .proposal
            .values()
            .into_iter()
            .zip(self.delivery.values())
        {
            let total = if key == "max_microseconds" {
                regular.max(delivery)
            } else {
                regular.saturating_add(delivery)
            };
            gauge(&format!("proposal_{key}"), total);
            gauge(&format!("proposal_regular_{key}"), regular);
            gauge(&format!("proposal_delivery_{key}"), delivery);
        }
    }
}

#[test]
fn proposal_lanes_preserve_totals_and_peak() {
    let waits = Waits::default();
    waits.proposal.finished.store(100, Relaxed);
    waits.delivery.finished.store(95, Relaxed);
    waits.proposal.longest.store(70, Relaxed);
    waits.delivery.longest.store(90, Relaxed);
    waits.delivery.incomplete.store(3, Relaxed);
    let mut values = BTreeMap::new();
    waits.publish_proposals(&mut |key, n| {
        assert!(values.insert(key.to_owned(), n).is_none());
    });
    assert_eq!(values.len(), 18);
    assert_eq!(values["proposal_completed_total"], 195);
    assert_eq!(values["proposal_regular_completed_total"], 100);
    assert_eq!(values["proposal_delivery_completed_total"], 95);
    assert_eq!(values["proposal_max_microseconds"], 90);
    assert_eq!(values["proposal_incomplete_total"], 3);
}

// One observation per delivered tick, including a late tick only once
// under MissedTickBehavior::Skip. Never infer skipped elections from lag.
#[derive(Default)]
pub(super) struct Scheduling {
    tick_lag: Flush,
}

impl Scheduling {
    pub(super) fn observe(&mut self, due: tokio::time::Instant, now: tokio::time::Instant) {
        self.tick_lag.record(
            now.saturating_duration_since(due)
                .as_micros()
                .try_into()
                .unwrap_or(u64::MAX),
        );
    }

    fn publish(&self, labels: &str, body: &mut String) {
        let runtime = tokio::runtime::Handle::current().metrics();
        let mut gauge = |key: &str, value: u64| {
            writeln!(body, "privchat_raft_{key}{{{labels}}} {value}").unwrap();
        };
        gauge("runtime_workers", runtime.num_workers() as u64);
        gauge("runtime_alive_tasks", runtime.num_alive_tasks() as u64);
        gauge(
            "runtime_global_queue_depth",
            runtime.global_queue_depth() as u64,
        );
        self.tick_lag.emit("tick_lag", &mut gauge);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduling_is_node_scoped_and_counts_each_delivered_tick_once() {
    let mut data = Scheduling::default();
    let due = tokio::time::Instant::now();
    for late in [0, 99999, 100000, 350000] {
        data.observe(due, due + Duration::from_micros(late));
    }
    let mut body = String::new();
    data.publish("node=\"2\"", &mut body);
    for (name, value) in [
        ("runtime_workers", 2),
        ("tick_lag_completed_total", 4),
        ("tick_lag_slow_total", 2),
        ("tick_lag_microseconds_total", 549999),
        ("tick_lag_max_microseconds", 350000),
    ] {
        let line = format!("privchat_raft_{name}{{node=\"2\"}} {value}");
        assert_eq!(body.lines().filter(|s| *s == line).count(), 1, "{body}");
    }
    assert_eq!(body.lines().count(), 7);
    assert!(!body.contains("group="));
}

pub(super) struct Snapshot {
    labels: String,
    body: String,
}

impl Snapshot {
    pub(super) fn new(
        c: &Config,
        send: &net::Limits,
        receive: &net::Limits,
        scheduling: &Scheduling,
    ) -> Self {
        // Config validation restricts both names to ASCII identifiers.
        let labels = format!(
            "cluster=\"{}\",region=\"{}\",node=\"{}\"",
            c.cluster, c.region, c.node_id
        );
        let timestamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut body = format!("privchat_raft_sample_timestamp_seconds{{{labels}}} {timestamp}\n");
        scheduling.publish(&labels, &mut body);
        regional::order_wait::publish(|stage, key, value| {
            writeln!(body, "privchat_raft_order_wait_{stage}_{key}{{{labels}}} {value}").unwrap();
        });
        for (key, value) in regional::ingress::route_wait_metrics() {
            writeln!(body, "privchat_raft_route_wait_{key}{{{labels}}} {value}").unwrap();
        }
        for (direction, lanes) in [("send", send), ("receive", receive)] {
            for group in 0..c.groups {
                writeln!(body,r#"privchat_raft_transport_refusals_total{{{labels},group="{group}",direction="{direction}"}} {}"#,lanes.refused(group)).unwrap();
            }
            for (lane, budget) in ["control", "log", "snapshot"].into_iter().zip(&lanes.total) {
                writeln!(body, r#"privchat_raft_transport_available_bytes{{{labels},direction="{direction}",lane="{lane}"}} {}"#,budget.available_permits()).unwrap();
            }
        }
        Self { labels, body }
    }
    pub(super) fn record(
        &mut self,
        node: &Node,
        projection: Option<(u64, u64, u64, u64, u64)>,
        pages: &difference::HotPages,
        waits: &Waits,
    ) {
        let raft = &node.raw.raft;
        let disk = node.raw.store();
        let mut gauge = |key: &str, value: u64| {
            writeln!(
                self.body,
                "privchat_raft_{key}{{{},group=\"{}\"}} {value}",
                self.labels, node.config.group
            )
            .unwrap();
        };
        waits.read.publish("read_index", &mut gauge);
        waits.projection.publish("projection_wait", &mut gauge);
        waits.receipt_admission.publish("receipt_admission", &mut gauge);
        waits.publish_proposals(&mut gauge);
        gauge("journal_reused_views_total", waits.reused.load(Relaxed));
        gauge(
            "journal_caught_up_views_total",
            waits.caught_up.load(Relaxed),
        );
        gauge("read_index_retries_total", waits.retries.load(Relaxed));
        gauge("read_index_late_confirmations_total", waits.late_reads.load(Relaxed));
        let (slots, bytes) = pages.usage();
        gauge("journal_read_slots_used", slots as u64);
        let (retained, limit, bypasses) = pages.retention();
        gauge("hot_page_retained_bytes", retained as u64);
        gauge("hot_page_limit_bytes", limit as u64);
        gauge("hot_page_pinned_bypasses_total", bypasses);
        disk.publish_wal(&mut gauge);
        node.journal.queue.publish("foreground_queue", &mut gauge);
        node.journal
            .dispatch
            .publish("foreground_dispatch", &mut gauge);
        node.journal.full.publish("full", &mut gauge);
        node.journal.append.publish(&mut gauge);
        node.journal.apply.publish("replay", &mut gauge);
        gauge("journal_paired_dispatches_total", node.journal.paired_dispatches);
        gauge("journal_mixed_receipts_total", node.journal.mixed_receipts);
        gauge(
            "journal_queued_receipt_merges_total",
            node.journal.queued_receipt_merges,
        );
        gauge(
            "journal_standalone_receipt_batches_total",
            node.journal.standalone_receipt_batches,
        );
        gauge(
            "journal_overlapping_commits_total",
            node.journal.overlapping_commits,
        );
        gauge(
            "journal_previous_tail_completions_total",
            node.journal.previous_tail_completions,
        );
        gauge("channel_batches_total", node.journal.channel_batches);
        gauge(
            "channel_batch_entries_total",
            node.journal.channel_batch_entries,
        );
        gauge("journal_flushes_total", node.journal.flushes);
        gauge("journal_replayable_total", node.journal.replayable);
        gauge(
            "journal_flush_microseconds_total",
            node.journal.flush_micros,
        );
        gauge(
            "journal_parallel_rounds_total",
            node.journal.parallel_rounds,
        );
        gauge(
            "journal_overlapping_responses_total",
            node.journal.overlapping_responses,
        );
        gauge(
            "journal_overlapping_reads_total",
            node.journal.overlapping_reads,
        );
        gauge(
            "journal_draining_read_replies_total",
            node.journal.draining_read_replies,
        );
        gauge(
            "journal_draining_read_probes_total",
            node.journal.draining_read_probes,
        );
        if let Some(n) = bytes {
            gauge("hot_page_bytes", n as u64);
        }
        let (failures, deadlines, streak) = node.projection_stats.snapshot();
        gauge("projection_failures_total", failures);
        gauge("projection_deadlines_total", deadlines);
        gauge("projection_consecutive_failures", streak);
        gauge("snapshot_timeouts_total", node.snapshot_timeouts);
        gauge("snapshots_inflight", node.snapshots.len() as u64);
        gauge("leader_id", raft.leader_id);
        gauge("shard_refusals_total", node.forward.refusals);
        gauge("shard_queue_refusals_total", node.forward.queue_refusals);
        gauge("headroom_rejections_total", node.lag.rejected);
        gauge("term", disk.hard.term);
        gauge("committed_index", disk.hard.commit);
        gauge("applied_index", disk.applied);
        gauge("checkpoint_index", disk.floor());
        gauge(
            "inflight_writes",
            (node.writes.len() + node.forward.pending.len()) as u64,
        );
        gauge(
            "inflight_reads",
            node.reads.values().map(|v| v.len() as u64).sum(),
        );
        gauge(
            "wal_index_charged_bytes",
            node.index_guard
                .retained
                .saturating_mul(pressure::INDEX_CHARGE),
        );
        gauge(
            "wal_index_admission_bytes",
            node.index_guard
                .capacity
                .saturating_mul(pressure::INDEX_CHARGE),
        );
        gauge(
            "wal_index_warning",
            u64::from(node.index_guard.band.warning),
        );
        gauge(
            "wal_index_throttled",
            u64::from(node.index_guard.band.paused),
        );
        gauge("disk_free_bytes", node.disk_guard.free.unwrap_or(0));
        gauge("disk_probe_ok", u64::from(node.disk_guard.free.is_some()));
        gauge("disk_warning", u64::from(node.disk_guard.band.warning));
        gauge("disk_throttled", u64::from(node.disk_guard.band.paused));
        if let Some((pos, pending, bytes, stall, age)) = projection {
            gauge("projection_warning", u64::from(node.lag.band.warning));
            gauge("persisted_index", pos);
            gauge("pending_entries", pending);
            gauge("pending_bytes", bytes);
            gauge("stall_seconds", stall);
            gauge("oldest_seconds", age);
            gauge("throttled", u64::from(node.lag.band.paused));
        }
    }
}

fn publish(dir: &Path, name: &str, body: &str) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(body.as_bytes())?;
    file.persist(dir.join(name))?;
    Ok(())
}

pub(super) fn start(c: &Config) -> Result<Option<watch::Sender<String>>> {
    let Some(dir) = std::env::var_os("PRIVCHAT_RAFT_METRICS_DIR") else {
        return Ok(None);
    };
    let dir = PathBuf::from(dir);
    ensure!(
        dir.is_dir(),
        "PRIVCHAT_RAFT_METRICS_DIR must be an existing directory"
    );
    let name = format!(
        "privchat_raft.{}.{}.{}.prom",
        c.cluster, c.region, c.node_id
    );
    let (tx, mut rx) = watch::channel(String::new());
    tokio::spawn(async move {
        while rx.changed().await.is_ok() {
            let body = rx.borrow_and_update().clone();
            let (dir, name) = (dir.clone(), name.clone());
            match tokio::task::spawn_blocking(move || publish(&dir, &name, &body)).await {
                Ok(Ok(())) => (),
                result => eprintln!("raft metrics publication failed: {result:?}"),
            }
        }
    });
    Ok(Some(tx))
}

pub(super) fn finish(tx: &watch::Sender<String>, sample: Snapshot) {
    tx.send_replace(sample.body);
}

#[test]
fn textfile_replacement_drops_previous_groups() -> Result<()> {
    let dir = tempfile::tempdir()?;
    publish(dir.path(), "node.prom", "first\nstale\n")?;
    publish(dir.path(), "node.prom", "next\n")?;
    assert_eq!(
        std::fs::read_to_string(dir.path().join("node.prom"))?,
        "next\n"
    );
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn canceled_and_failed_waits_release_the_gauge() {
    let wait = Wait::default();
    assert!(timeout(
        Duration::from_millis(5),
        wait.measure(std::future::pending::<Result<()>>())
    )
    .await
    .is_err());
    assert!(wait
        .measure(async { Err::<(), _>(anyhow::anyhow!("unavailable")) })
        .await
        .is_err());
    wait.measure(async { Ok(()) }).await.unwrap();
    assert_eq!(wait.active.load(Relaxed), 0);
    assert_eq!(wait.finished.load(Relaxed), 3);
    assert_eq!(wait.incomplete.load(Relaxed), 2);
    assert!(wait.micros.load(Relaxed) >= wait.longest.load(Relaxed));
}
