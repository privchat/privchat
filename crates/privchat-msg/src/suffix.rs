//! Bounded speculative reads. Only timeline messages and delivery receipts
//! are understood here. Other business images require durable projection.
use super::{
    journal::{covered_position, pending_range},
    shard, view, wal, CHECKPOINT,
};
use anyhow::{bail, ensure, Context, Result};
use privchat_internal::{
    authority::PendingReceipt,
    timeline::{Event, MessageDeliveryReceiptRecord},
};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(serde::Deserialize)]
pub(crate) enum Timeline {
    V1(Box<Event>),
    Delivered(MessageDeliveryReceiptRecord),
}

pub const MAX_WRITE_CHECK: u64 = 64;
pub const WRITE_CHECK_BYTES: usize = 1 << 20;
// A moving applied tip invalidates a speculative suffix read. Never
// retry an application error or reuse receipts from a discarded read.
#[derive(Debug)]
pub struct MovingTip;

impl std::fmt::Display for MovingTip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("write prefix changed")
    }
}

impl std::error::Error for MovingTip {}

/// Each input is a lagging group's path, projected index, applied index
/// and ownership flag. All positions come from the same read barrier.
pub fn check_writes(
    ranges: &[(&Path, u64, u64, bool)],
    channel: u64,
    epoch: i64,
    sender: u64,
    limit: usize,
) -> Result<(Vec<PendingReceipt>, Option<(i64, i64)>)> {
    ensure!(
        !ranges.is_empty() && ranges.len() <= 16 && limit <= WRITE_CHECK_BYTES,
        "invalid write window"
    );
    let mut remaining = MAX_WRITE_CHECK;
    let mut spare = limit;
    let mut groups = Vec::with_capacity(ranges.len());
    for &(path, from, end, owner) in ranges {
        ensure!(
            end > from && end - from <= remaining,
            "invalid write check range"
        );
        remaining -= end - from;
        let handle = view(path)?;
        let tx = handle.read().unwrap();
        ensure!(covered_position(&tx, from)? == end, MovingTip);
        let mut records = Vec::with_capacity((end - from) as usize);
        for index in from + 1..=end {
            let record = tx.log.pin(index)?;
            spare = spare
                .checked_sub(record.len())
                .context("write check exceeds byte budget")?;
            records.push((index, record));
        }
        drop(tx);
        groups.push((handle, from, end, owner, records));
    }
    let mut prefix: Option<(i64, i64)> = None;
    let mut receipts: Vec<PendingReceipt> = Vec::new();
    for &(_, _, _, owner, ref records) in &groups {
        for page in records.chunks(32) {
            let payload = page.iter().map(|(_, r)| r.len()).sum::<usize>();
            let (_, left) = wal::visit_page(page, payload + spare, |entry| {
                if entry.data.is_empty() {
                    ensure!(
                        entry.context.is_empty() || entry.context.starts_with(CHECKPOINT),
                        "unknown empty command"
                    );
                    return Ok(());
                }
                let event = match serde_json::from_slice(&entry.data)? {
                    Timeline::Delivered(r) => return r.validate(),
                    Timeline::V1(event) => event,
                };
                let (other, author) = event.message_scope().context("global write dependency")?;
                if other == channel {
                    let (_, ctx) = shard::Ticket::unpack(&entry.context)?;
                    ensure!(
                        owner && shard::epoch(ctx)? == epoch,
                        "wrong owner or epoch for write suffix"
                    );
                    let (_, pts) = event.position().context("missing write position")?;
                    ensure!(pts > 0, "invalid channel PTS");
                    match &mut prefix {
                        Some((_, last)) => {
                            ensure!(
                                last.checked_add(1) == Some(pts),
                                "non-contiguous channel suffix"
                            );
                            *last = pts;
                        }
                        None => prefix = Some((pts, pts)),
                    }
                }
                if author == sender {
                    let r = event.registry.context("missing registry")?;
                    let m = event.message.context("missing message")?;
                    ensure!(
                        r["decision"] == "accepted"
                            && r["channel_type"] == event.commit["channel_type"]
                            && r["local_message_id"] == m["local_message_id"]
                            && event.commit["server_timestamp"] == m["created_at"],
                        "inconsistent pending receipt"
                    );
                    let receipt = PendingReceipt {
                        sender,
                        channel: other,
                        device: r["device_id"]
                            .as_str()
                            .context("missing device")?
                            .to_owned(),
                        local: r["local_message_id"].as_i64().context("missing local ID")? as u64,
                        id: r["server_msg_id"].as_i64().context("missing server ID")? as u64,
                        pts: r["pts"].as_u64().context("missing PTS")?,
                        kind: r["channel_type"]
                            .as_u64()
                            .context("missing channel type")?
                            .try_into()?,
                        timestamp: event.commit["server_timestamp"]
                            .as_i64()
                            .context("missing timestamp")?,
                    };
                    ensure!(
                        receipt.id != 0
                            && receipt.pts > 0
                            && !receipts
                                .iter()
                                .any(|v| v.device == receipt.device && v.local == receipt.local),
                        "invalid or duplicate pending claim"
                    );
                    receipts.push(receipt);
                }

                Ok(())
            })?;
            spare = left;
        }
    }
    // No speculative receipt escapes if any earlier group moved while
    // reading another group. No index lock spans I/O or another group.
    for (handle, from, end, owner, _) in groups {
        let tx = handle.read().unwrap();
        ensure!(covered_position(&tx, from)? == end, MovingTip);
        if channel != 0 && owner {
            let indexed = pending_range(&tx, channel, epoch, from, end)?;
            ensure!(
                indexed == prefix.map(|(a, b)| (a as u64, b as u64)),
                "write prefix index disagreement"
            );
        }
    }
    Ok((receipts, prefix))
}
pub fn journal(
    path: PathBuf,
    channel: u64,
    epoch: i64,
    from: u64,
    end: u64,
    after: u64,
) -> Result<Option<(u64, Vec<Value>)>> {
    super::journal::page(&path, channel, epoch, from, end, after, |pts, data| {
        let Timeline::V1(event) = serde_json::from_slice(data)? else {
            bail!("unknown event")
        };
        event.validate()?;
        ensure!(
            event.position() == Some((channel.try_into()?, pts.try_into()?)),
            "timeline index mismatch"
        );
        ensure!(
            event.message.is_some() && event.revoke.is_none() && event.rename.is_none(),
            "non-message change pending"
        );
        Ok(event.commit)
    })
}
