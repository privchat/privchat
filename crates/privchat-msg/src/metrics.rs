/// Sampled on the same worker as the journal. No allocations on flush.
#[derive(Default)]
pub struct Flush {
    count: u64,
    micros: u64,
    slow: u64,
    longest: u64,
}

impl Flush {
    pub fn record(&mut self, us: u64) {
        self.count = self.count.saturating_add(1);
        self.micros = self.micros.saturating_add(us);
        self.slow = self.slow.saturating_add(u64::from(us >= 100_000));
        self.longest = self.longest.max(us);
    }

    pub fn publish(&self, name: &str, gauge: &mut impl FnMut(&str, u64)) {
        self.emit(&format!("journal_{name}"), gauge)
    }

    pub fn emit(&self, name: &str, gauge: &mut impl FnMut(&str, u64)) {
        for (key, value) in [
            ("completed_total", self.count),
            ("microseconds_total", self.micros),
            ("slow_total", self.slow),
            ("max_microseconds", self.longest),
        ] {
            gauge(&format!("{name}_{key}"), value);
        }
    }
}

use anyhow::Result;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
#[cfg(test)]
use std::{collections::BTreeMap, time::Duration};
#[cfg(test)]
use tokio::time::timeout;

/// Fixed per group, independent of the number of channels and sessions.
/// Dropping a future must release the gauge, even on a parent deadline.
#[derive(Default)]
pub struct Wait {
    active: AtomicU64,
    finished: AtomicU64,
    micros: AtomicU64,
    slow: AtomicU64,
    incomplete: AtomicU64,
    longest: AtomicU64,
}

impl Wait {
    pub async fn measure<T>(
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

    pub fn publish(&self, name: &str, gauge: &mut impl FnMut(&str, u64)) {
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

#[derive(Default)]
pub struct Waits {
    pub read: Wait,
    pub projection: Wait,
    pub proposal: Wait,
    pub delivery: Wait,
    pub receipt_admission: Wait,
    pub retries: AtomicU64,
    pub late_reads: AtomicU64,
    pub reused: AtomicU64,
    pub caught_up: AtomicU64,
}

impl Waits {
    // Split by admission lane, not payload. Single-group receipts use
    // the regular lane. Preserve the old total without a second timer.
    pub fn publish_proposals(&self, gauge: &mut impl FnMut(&str, u64)) {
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

use raft::prelude::{Entry, EntryType};
// Break down successful FULL saves by the entries actually appended on
// this voter. This is independent of coordinator admission batches. Read
// only the native external JSON tag, never deserialize message bodies here.
// New encodings, control records and metadata-only saves fall into "other".
#[derive(Default)]
pub struct AppendMix {
    timeline: Flush,
    receipt: Flush,
    mixed: Flush,
    other: Flush,
}
impl AppendMix {
    pub fn record(&mut self, entries: &[Entry], us: u64) {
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
    pub fn publish(&self, gauge: &mut impl FnMut(&str, u64)) {
        self.timeline.publish("append_v1", gauge);
        self.receipt.publish("append_receipt", gauge);
        self.mixed.publish("append_mixed", gauge);
        self.other.publish("append_other", gauge);
    }
}
