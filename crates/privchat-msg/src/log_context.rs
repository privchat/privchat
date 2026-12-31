//! Stable log context used by the coordinator, shard followers and WAL replay.
use anyhow::{ensure, Context, Result};
use prost::Message as _;
use raft::prelude::{Entry, EntryType};
pub fn ordinary_entry(e: &Entry) -> bool {
    e.get_entry_type() == EntryType::EntryNormal
        && !e.data.is_empty()
        && Ticket::unpack(&e.context).is_ok_and(|(_, ctx)| epoch(ctx).is_ok())
}

pub const MOVE: &[u8] = b"partition-move-v1:";
pub const DATA: &[u8] = b"partition-data-v1:";
pub const BIND: &[u8] = b"owner-v1";
const REQUEST: &[u8] = b"routed-v1";

pub const TICKET_SIZE: usize = REQUEST.len() + 32;
pub type Binding = (u64, u64); // group 0 term, voter

pub fn encode((term, id): Binding) -> [u8; 16] {
    let mut b = [0; 16];
    b[..8].copy_from_slice(&term.to_be_bytes());
    b[8..].copy_from_slice(&id.to_be_bytes());
    b
}
pub fn decode(b: &[u8]) -> Result<Binding> {
    ensure!(b.len() == 16, "bad coordinator binding");
    Ok((
        u64::from_be_bytes(b[..8].try_into()?),
        u64::from_be_bytes(b[8..].try_into()?),
    ))
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, PartialOrd, Ord)]
pub struct Ticket {
    pub owner: Binding,
    pub term: u64,
    pub nonce: u64,
}
impl Ticket {
    pub fn pack(self, inner: &[u8]) -> Vec<u8> {
        [
            REQUEST,
            &encode(self.owner),
            &encode((self.term, self.nonce)),
            inner,
        ]
        .concat()
    }
    pub fn unpack(ctx: &[u8]) -> Result<(Option<Self>, &[u8])> {
        let Some(b) = ctx.strip_prefix(REQUEST) else {
            return Ok((None, ctx));
        };
        ensure!(b.len() >= 32, "truncated proposal ticket");
        let owner = decode(&b[..16])?;
        let (term, nonce) = decode(&b[16..32])?;
        Ok((Some(Self { owner, term, nonce }), &b[32..]))
    }
}
// Raft fills term and index after admission. Bound both protobuf varints.
// A routed context adds the fixed ticket plus at most a key and a u32
// length prefix, including the case where context was previously empty.
pub fn proposal_bytes(entry: &Entry, routed: bool) -> u64 {
    let fields = Entry {
        term: u64::MAX,
        index: u64::MAX,
        ..Default::default()
    };
    let ticket = if routed { REQUEST.len() + 32 + 6 } else { 0 };
    (entry.encoded_len() + fields.encoded_len() + ticket) as u64
}

pub fn epoch(ctx: &[u8]) -> Result<i64> {
    if ctx.is_empty() {
        return Ok(0);
    }
    let n = i64::from_be_bytes(
        ctx.strip_prefix(DATA)
            .context("unknown route context")?
            .try_into()?,
    );
    ensure!(n >= 0, "invalid epoch");
    Ok(n)
}

/// Check the entire forwarding envelope before decoding any business image.
/// The caller consumes the returned ticket only on admission or explicit refusal.
pub fn forwarded_batch(
    config: &crate::config::Config,
    owner: Binding,
    term: u64,
    mut latest: Option<Ticket>,
    entries: &[Entry],
    mut validate: impl FnMut(&[u8]) -> Result<()>,
) -> Result<Option<Ticket>> {
    if entries.is_empty() || entries.len() > 32 {
        return Ok(None);
    }
    for e in entries {
        let (Some(t), inner) = Ticket::unpack(&e.context)? else {
            return Ok(None);
        };
        if t.owner != owner
            || t.term != term
            || latest.is_some_and(|v| t <= v)
            || e.get_entry_type() != raft::prelude::EntryType::EntryNormal
            || e.index != 0
            || e.term != 0
        {
            return Ok(None);
        }
        if e.data.is_empty() {
            let plan: crate::routing::Plan =
                serde_json::from_slice(inner.strip_prefix(MOVE).context("invalid handoff")?)?;
            plan.validate_source(config)?;
        } else {
            epoch(inner)?;
        }
        latest = Some(t);
    }
    for e in entries {
        if !e.data.is_empty() {
            validate(&e.data)?;
        }
    }
    Ok(latest)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn proposal(nonce: u64) -> Entry {
        Entry {
            context: Ticket {
                owner: (4, 1),
                term: 6,
                nonce,
            }
            .pack(&[]),
            data: vec![7],
            ..Default::default()
        }
    }

    #[test]
    fn reject_stale_tail_before_business_decode() -> Result<()> {
        let mut config: crate::config::Config = serde_json::from_value(serde_json::json!({
            "cluster":"test", "node_id":2, "region":"local", "dir":".", "peers":[], "groups":2
        }))?;
        config.group = 1;
        let mut entries: Vec<_> = (1..=32).map(proposal).collect();
        let check = |rows: &[Entry]| {
            forwarded_batch(&config, (4, 1), 6, None, rows, |_| {
                panic!("premature decode")
            })
        };
        entries.push(proposal(33));
        assert_eq!(check(&entries)?, None);
        entries.pop();
        entries[31] = proposal(31);
        assert_eq!(check(&entries)?, None);
        entries[31] = proposal(32);
        entries[31].context.truncate(TICKET_SIZE - 1);
        assert!(check(&entries).is_err());
        entries[31] = proposal(32);
        let mut count = 0;
        let last = forwarded_batch(&config, (4, 1), 6, None, &entries, |_| {
            count += 1;
            Ok(())
        })?;
        assert_eq!(count, 32);
        assert_eq!(last.unwrap().nonce, 32);
        assert!(forwarded_batch(&config, (4, 1), 6, last, &entries, |_| panic!())?.is_none());
        assert!(
            forwarded_batch(&config, (4, 1), 6, None, &entries, |_| anyhow::bail!(
                "invalid image"
            ))
            .is_err()
        );
        Ok(())
    }
}
