//! Stable log context used by the coordinator, shard followers and WAL replay.
use anyhow::{ensure, Context, Result};
use prost::Message as _;
use raft::prelude::Entry;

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
