//! A route proposed by a Msg ingress. It is never evidence of write authority.
use anyhow::{ensure, Result};
use bytes::{Buf, BufMut, Bytes, BytesMut};

pub(crate) fn wire_refusal(
    binding: &Option<privchat_internal::Binding>,
    client_seq: u32,
    code: privchat_protocol::ErrorCode,
) -> Result<Bytes> {
    let body =
        privchat_protocol::encode_message(&privchat_protocol::protocol::SendMessageResponse {
            client_seq,
            reason_code: code.code(),
            server_message_id: 0,
            message_seq: 0,
        })?;
    privchat_internal::response(binding, body.into())
}

/// Only before dispatch. Invalid bodies cannot supply a trusted correlation
/// sequence, so fail the individual session without fabricating a receipt.
pub fn refuse_unavailable_send(
    binding: &Option<privchat_internal::Binding>,
    payload: &[u8],
) -> Result<Bytes> {
    let Ok(send) = flatbuffers::root::<privchat_protocol::fb::SendMessageRequest>(payload) else {
        return Ok(Bytes::new());
    };
    wire_refusal(
        binding,
        send.client_seq(),
        privchat_protocol::ErrorCode::ServiceUnavailable,
    )
}

const MAGIC: &[u8; 4] = b"PMR1";
// A normal Gate response begins with the nonzero length of a JSON binding.
// Zero is reserved for a definitive refusal before business dispatch.
const REFRESH: &[u8] = b"\0\0PMR1";
pub const FROZEN: &[u8] = b"\0\0freeze";
pub const SIZE: usize = 37;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    pub channel: u64,
    pub group: usize,
    pub epoch: i64,
    pub term: u64,
    pub leader: u64,
}

impl Route {
    pub fn header(self, origin: &[u8]) -> Bytes {
        let mut out = BytesMut::with_capacity(SIZE + origin.len());
        out.extend_from_slice(MAGIC);
        out.put_u64(self.channel);
        out.put_u8(self.group as u8);
        out.put_i64(self.epoch);
        out.put_u64(self.term);
        out.put_u64(self.leader);
        out.extend_from_slice(origin);
        out.freeze()
    }

    pub fn parse(bytes: &[u8]) -> Result<Option<(Self, &[u8])>> {
        let Some(mut input) = bytes.strip_prefix(MAGIC) else {
            return Ok(None);
        };
        ensure!(bytes.len() >= SIZE, "short Msg route");
        let route = Self {
            channel: input.get_u64(),
            group: input.get_u8().into(),
            epoch: input.get_i64(),
            term: input.get_u64(),
            leader: input.get_u64(),
        };
        ensure!(route.group < 16 && route.epoch >= 0, "invalid Msg route");
        Ok(Some((route, input)))
    }

    pub(crate) fn refresh(self) -> Bytes {
        let mut out = BytesMut::with_capacity(SIZE + 2);
        out.put_u16(0);
        out.extend_from_slice(&self.header(&[]));
        out.freeze()
    }

    pub fn correction(bytes: &[u8]) -> Result<Option<Self>> {
        if !bytes.starts_with(REFRESH) {
            return Ok(None);
        }
        ensure!(bytes.len() == SIZE + 2, "bad route correction");
        let (route, _) = Self::parse(&bytes[2..])?.unwrap();
        ensure!(route.term > 0 && route.leader > 0, "no elected writer");
        Ok(Some(route))
    }
}

/// Read verified FlatBuffer views without cloning the message body.
/// This admission hint never bypasses coordinator authorization or routing.
pub fn ingress_channel(biz: u8, payload: &[u8]) -> Option<u64> {
    use privchat_protocol::{fb, protocol::MessageType, rpc::routes::sync};
    #[derive(serde::Deserialize)]
    struct Key {
        channel_id: u64,
    }
    match MessageType::from(biz) {
        MessageType::SendMessageRequest => Some(
            flatbuffers::root::<fb::SendMessageRequest>(payload)
                .ok()?
                .channel_id(),
        ),
        MessageType::RpcRequest => {
            let rpc = flatbuffers::root::<fb::RpcRequest>(payload).ok()?;
            if rpc.route()? != sync::SUBMIT {
                return None;
            }
            Some(
                serde_json::from_slice::<Key>(rpc.body()?.bytes())
                    .ok()?
                    .channel_id,
            )
        }
        _ => None,
    }
}

#[test]
fn route_frames_are_bounded_and_unambiguous() {
    let route = Route {
        channel: u64::MAX,
        group: 15,
        epoch: 7,
        term: 8,
        leader: 3,
    };
    let header = route.header(b"PCFH");
    assert_eq!(
        Route::parse(&header).unwrap(),
        Some((route, b"PCFH".as_slice()))
    );
    assert!(Route::parse(b"PCFH").unwrap().is_none());
    for len in MAGIC.len()..SIZE {
        assert!(Route::parse(&header[..len]).is_err());
    }
    assert!(Route::parse(&Route { group: 16, ..route }.header(&[])).is_err());
    assert!(Route::parse(&Route { epoch: -1, ..route }.header(&[])).is_err());
    assert_eq!(Route::correction(&route.refresh()).unwrap(), Some(route));
    assert!(Route::correction(&Route { leader: 0, ..route }.refresh()).is_err());
    assert!(Route::correction(&route.refresh()[..SIZE]).is_err());
    assert!(Route::correction(FROZEN).unwrap().is_none());
}

// Node-wide, never labelled by session, channel or partition. A dropped
// waiter (including task cancellation) must release capacity and account
// for the unfinished lookup.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use tokio::sync::{Semaphore, SemaphorePermit};

const LIMIT: usize = 256;
static WAITERS: Semaphore = Semaphore::const_new(LIMIT);
static STARTED: AtomicU64 = AtomicU64::new(0);
static SATURATED: AtomicU64 = AtomicU64::new(0);
static CORRECTED: AtomicU64 = AtomicU64::new(0);
static UNAVAILABLE: AtomicU64 = AtomicU64::new(0);
static ABORTED: AtomicU64 = AtomicU64::new(0);

pub(crate) struct RouteWait {
    _permit: SemaphorePermit<'static>,
    outcome: &'static AtomicU64,
}

impl RouteWait {
    pub(crate) fn acquire() -> Option<Self> {
        match WAITERS.try_acquire() {
            Ok(permit) => {
                STARTED.fetch_add(1, Relaxed);
                Some(Self {
                    _permit: permit,
                    outcome: &ABORTED,
                })
            }
            Err(_) => {
                SATURATED.fetch_add(1, Relaxed);
                None
            }
        }
    }

    pub(crate) fn written(mut self, corrected: bool) {
        self.outcome = if corrected { &CORRECTED } else { &UNAVAILABLE };
    }
}

impl Drop for RouteWait {
    fn drop(&mut self) {
        self.outcome.fetch_add(1, Relaxed);
    }
}

pub fn route_wait_metrics() -> [(&'static str, u64); 6] {
    [
        ("active", (LIMIT - WAITERS.available_permits()) as u64),
        ("started_total", STARTED.load(Relaxed)),
        ("saturated_total", SATURATED.load(Relaxed)),
        ("corrected_total", CORRECTED.load(Relaxed)),
        ("unavailable_total", UNAVAILABLE.load(Relaxed)),
        ("aborted_total", ABORTED.load(Relaxed)),
    ]
}

#[test]
fn route_wait_releases_capacity_and_counts_only_confirmed_replies() {
    let before = route_wait_metrics();
    let mut waits: Vec<_> = (0..LIMIT).map(|_| RouteWait::acquire().unwrap()).collect();
    assert!(RouteWait::acquire().is_none());
    assert_eq!(route_wait_metrics()[0].1, LIMIT as u64);
    waits.pop().unwrap().written(true);
    waits.pop().unwrap().written(false);
    drop(waits);
    let after = route_wait_metrics();
    let diff: Vec<_> = after.iter().zip(before).map(|(a, b)| a.1 - b.1).collect();
    assert_eq!(diff, [0, LIMIT as u64, 1, 1, 1, LIMIT as u64 - 2]);
}
