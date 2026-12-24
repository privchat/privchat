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
        for (key, value) in [
            ("active", &self.active),
            ("completed_total", &self.finished),
            ("microseconds_total", &self.micros),
            ("slow_total", &self.slow),
            ("incomplete_total", &self.incomplete),
            ("max_microseconds", &self.longest),
        ] {
            gauge(&format!("{name}_{key}"), value.load(Relaxed));
        }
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

#[derive(Default)]
pub(super) struct Waits {
    pub(super) read: Wait,
    pub(super) projection: Wait,
    pub(super) proposal: Wait,
    pub(super) retries: AtomicU64,
}

pub(super) struct Snapshot {
    labels: String,
    body: String,
}

impl Snapshot {
    pub(super) fn new(c: &Config, send: &net::Limits, receive: &net::Limits) -> Self {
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
        waits.proposal.publish("proposal", &mut gauge);
        gauge("read_index_retries_total", waits.retries.load(Relaxed));
        let (slots, bytes) = pages.usage();
        gauge("journal_read_slots_used", slots as u64);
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
