//! Applied WAL suffix reads shared by the timeline and write barriers.
use super::super::FRAME_LIMIT;
use super::{shard, view, wal, View};
use anyhow::{ensure, Context, Result};
use std::path::Path;

pub fn covered_position(tx: &View, from: u64) -> Result<u64> {
    ensure!(
        tx.log.state.read_floor <= from,
        "authorization barrier not ready"
    );
    ensure!(from >= tx.log.floor(), "read prefix compacted");
    Ok(tx.log.state.applied)
}
pub fn check_read_prefix(tx: &View, from: u64, end: u64) -> Result<()> {
    ensure!(
        from < end && end <= covered_position(tx, from)?,
        "application barrier not ready"
    );
    Ok(())
}
pub fn pending_range(
    tx: &View,
    channel: u64,
    epoch: i64,
    from: u64,
    end: u64,
) -> Result<Option<(u64, u64)>> {
    let Some(ch) = tx.timeline.get(&channel) else {
        return Ok(None);
    };
    let (&last, &idx) = ch
        .positions
        .last_key_value()
        .context("missing channel head")?;
    ensure!(idx <= end, "unapplied timeline entry");
    if idx <= from {
        return Ok(None);
    }
    ensure!(ch.epoch == epoch, "journal route changed");
    let mut lo = *ch.positions.first_key_value().unwrap().0;
    let mut hi = last;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if *ch.positions.get(&mid).context("incomplete timeline")? > from {
            hi = mid
        } else {
            lo = mid + 1
        }
    }
    Ok(Some((lo, last)))
}

/// Pin a bounded page under the index lock. Only the caller knows how to
/// validate a business image against its channel and expected position.
pub fn page<T>(
    path: &Path,
    channel: u64,
    epoch: i64,
    from: u64,
    end: u64,
    after: u64,
    mut decode: impl FnMut(u64, &[u8]) -> Result<T>,
) -> Result<Option<(u64, Vec<T>)>> {
    ensure!(from < end, "invalid journal window");
    let handle = view(path)?;
    let tx = handle.read().unwrap();
    check_read_prefix(&tx, from, end)?;
    let Some((first, target)) = pending_range(&tx, channel, epoch, from, end)? else {
        return Ok(None);
    };
    if after >= target {
        return Ok(Some((target, vec![])));
    }
    let start = first.max(after + 1);
    let mut remaining = FRAME_LIMIT;
    let mut records = Vec::with_capacity(32);
    let mut previous = from;
    for (&pts, &idx) in tx.timeline[&channel]
        .positions
        .range(start..=target)
        .take(32)
    {
        let record = tx.log.pin(idx)?;
        let Some(left) = remaining.checked_sub(record.len()) else {
            break;
        };
        ensure!(
            start.checked_add(records.len() as u64) == Some(pts) && idx > previous && idx <= end,
            "invalid timeline order"
        );
        records.push((idx, record));
        previous = idx;
        remaining = left;
    }
    drop(tx);
    ensure!(!records.is_empty(), "missing journal page");
    let mut result = Vec::with_capacity(records.len());
    wal::visit_page(&records, FRAME_LIMIT, |entry| {
        let (_, ctx) = shard::Ticket::unpack(&entry.context)?;
        ensure!(shard::epoch(ctx)? == epoch, "journal route changed");
        result.push(decode(start + result.len() as u64, &entry.data)?);
        Ok(())
    })?;
    Ok(Some((target, result)))
}
