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
/// Read only the channel head. No page pin, payload I/O or search for
/// the first unprojected PTS is needed for a watermark query.
pub fn pending_head(
    tx: &View,
    channel: u64,
    epoch: i64,
    from: u64,
    end: u64,
) -> Result<Option<u64>> {
    Ok(pending_channel(tx, channel, epoch, from, end)?.map(|(_, last)| last))
}

fn pending_channel(
    tx: &View,
    channel: u64,
    epoch: i64,
    from: u64,
    end: u64,
) -> Result<Option<(&super::Channel, u64)>> {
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
    let first = *ch.positions.first_key_value().unwrap().0;
    ensure!(
        last - first == (ch.positions.len() - 1) as u64,
        "incomplete timeline"
    );
    Ok(Some((ch, last)))
}

/// A busy index is distinct from a channel with no pending work. Neither
/// registry contention nor a WAL rebuild may block an async executor.
pub enum HeadProbe<T = Option<u64>> {
    Busy,
    Ready(T),
}

pub const INLINE_HEAD_LIMIT: usize = 16;

pub fn try_head(path: &Path, channel: u64, epoch: i64, from: u64, end: u64) -> Result<HeadProbe> {
    try_index(path, from, end, |tx| pending_head(tx, channel, epoch, from, end))
}

pub fn try_heads(
    path: &Path,
    channels: &std::collections::BTreeMap<u64, i64>,
    from: u64,
    end: u64,
) -> Result<HeadProbe<std::collections::HashMap<u64, u64>>> {
    ensure!(channels.len() <= INLINE_HEAD_LIMIT, "oversize inline head probe");
    // Do not allocate or rehash under the journal lock. Only publish
    // the captured positions once the entire prefix has been validated.
    let mut rows = [(0, 0); INLINE_HEAD_LIMIT];
    let probe = try_index(path, from, end, |tx| {
        let mut count = 0;
        for (&channel, &epoch) in channels {
            if let Some(pts) = pending_head(tx, channel, epoch, from, end)? {
                rows[count] = (channel, pts);
                count += 1;
            }
        }
        Ok(count)
    })?;
    Ok(match probe {
        HeadProbe::Busy => HeadProbe::Busy,
        HeadProbe::Ready(n) => HeadProbe::Ready(rows[..n].iter().copied().collect()),
    })
}

fn try_index<T>(
    path: &Path,
    from: u64,
    end: u64,
    read: impl FnOnce(&View) -> Result<T>,
) -> Result<HeadProbe<T>> {
    let handle = {
        let Ok(open) = super::OPEN.try_lock() else {
            return Ok(HeadProbe::Busy);
        };
        open.get(path)
            .and_then(std::sync::Weak::upgrade)
            .context("Raft journal not open")?
    };
    let Ok(tx) = handle.try_read() else {
        return Ok(HeadProbe::Busy);
    };
    check_read_prefix(&tx, from, end)?;
    Ok(HeadProbe::Ready(read(&tx)?))
}

pub fn pending_range(
    tx: &View,
    channel: u64,
    epoch: i64,
    from: u64,
    end: u64,
) -> Result<Option<(u64, u64)>> {
    let Some((ch, last)) = pending_channel(tx, channel, epoch, from, end)? else {
        return Ok(None);
    };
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
