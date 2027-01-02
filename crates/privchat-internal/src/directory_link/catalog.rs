//! Negotiated RPC on a dedicated authenticated Gate connection.
use super::{put_token, Client, Reader, Token, TABLE_SHA256};
use crate::gate_routes::{methods, Method};
use crate::{trace_header, Origin};
use anyhow::{ensure, Context, Result};
use bytes::{BufMut, Bytes, BytesMut};
use std::time::Duration;
use uuid::Uuid;
/// Maximum Gate admission policy. Logic publishes only enabled bindings.
pub const STICKERS: &[Method] = &[
    methods::STICKER_PACKAGE_LIST,
    methods::STICKER_PACKAGE_DETAIL,
];
pub const GATE_METHODS: &[Method] = &[
    methods::CALL_CAPABILITIES,
    methods::CONTACT_FRIEND_PENDING,
    methods::CONTACT_BLACKLIST_ADD,
    methods::CONTACT_BLACKLIST_REMOVE,
    methods::CONTACT_BLACKLIST_LIST,
    methods::CONTACT_FRIEND_CHECK,
    methods::CONTACT_BLACKLIST_CHECK,
    methods::DEVICE_PUSH_UPDATE,
    methods::DEVICE_PUSH_STATUS,
    methods::DEVICE_PUSH_PREFERENCE_GET,
    methods::DEVICE_PUSH_PREFERENCE_UPDATE,
    methods::ACCOUNT_PRIVACY_GET,
    methods::ACCOUNT_PRIVACY_UPDATE,
    STICKERS[0],
    STICKERS[1],
    methods::CALL_PUSH_REGISTER,
    methods::CALL_PUSH_UNREGISTER,
];
pub const PUBLIC_READS: &[Method] = &[methods::CALL_CAPABILITIES, STICKERS[0], STICKERS[1]];

pub const HEADER: &[u8] = b"PC/gate/catalog/1";
pub const LIMIT: usize = 4096;
pub const BIZ: u8 = 17;

pub fn block_write(method: u16) -> bool {
    method == methods::CONTACT_BLACKLIST_ADD.id()
        || method == methods::CONTACT_BLACKLIST_REMOVE.id()
}

pub fn requires_writer(method: u16) -> bool {
    method == methods::CALL_PUSH_REGISTER.id()
        || method == methods::CALL_PUSH_UNREGISTER.id()
        || block_write(method)
        || method == methods::DEVICE_PUSH_UPDATE.id()
        || method == methods::DEVICE_PUSH_PREFERENCE_UPDATE.id()
        || method == methods::ACCOUNT_PRIVACY_UPDATE.id()
}

pub struct Writer {
    pub node: String,
    pub generation: i64,
}
pub struct Request {
    pub writer: Option<Writer>,
    pub token: Token,
    pub method: u16,
    pub origin: Origin,
    pub trace: Uuid,
    pub budget: Duration,
}
impl Request {
    pub fn encode(&self) -> Result<Bytes> {
        let context = self
            .origin
            .encode_request(Some(self.trace.into_bytes()), Some(self.budget))?;
        let mut out = BytesMut::with_capacity(HEADER.len() + 90 + context.len());
        out.extend_from_slice(HEADER);
        out.extend_from_slice(&hex::decode(TABLE_SHA256)?);
        out.put_u16(self.method);
        put_token(&mut out, self.token);
        ensure!(
            self.writer.is_some() == requires_writer(self.method),
            "wrong writer scope"
        );
        if let Some(writer) = &self.writer {
            ensure!(
                (1..=128).contains(&writer.node.len()) && writer.generation > 0,
                "invalid writer"
            );
            out.put_u8(writer.node.len() as u8);
            out.extend_from_slice(writer.node.as_bytes());
            out.put_i64(writer.generation);
        }
        out.extend_from_slice(&context);
        ensure!(out.len() <= 1024, "oversized Gate metadata");
        Ok(out.freeze())
    }
    pub fn decode(header: &[u8]) -> Result<Self> {
        ensure!(header.len() <= 1024, "oversized Gate metadata");
        let mut r = Reader(
            header
                .strip_prefix(HEADER)
                .context("missing catalog selector")?,
        );
        ensure!(
            r.take(32)? == hex::decode(TABLE_SHA256)?,
            "wrong catalog table"
        );
        let method = u16::from_be_bytes(r.take(2)?.try_into()?);
        let token = r.token()?;
        let writer = if requires_writer(method) {
            let node = r.text()?.to_owned();
            let generation = i64::from_be_bytes(r.take(8)?.try_into()?);
            ensure!(generation > 0, "invalid writer generation");
            Some(Writer { node, generation })
        } else {
            None
        };
        let (origin, trace, budget) = Origin::decode_request(r.0)?;
        let trace = Uuid::from_bytes(trace.context("missing trace")?);
        let budget = budget.context("missing budget")?.remaining;
        ensure!(
            !budget.is_zero() && origin.session != 0,
            "invalid Gate request"
        );
        Ok(Self {
            writer,
            token,
            method,
            origin,
            trace,
            budget,
        })
    }
}

impl Client {
    /// The caller must negotiate LogicRoutes on this client first.
    pub async fn catalog_rpc(&self, request: &Request, payload: Bytes) -> Result<Bytes> {
        ensure!(
            (1..=LIMIT).contains(&payload.len()),
            "invalid catalog frame"
        );
        let opts = msgtrans::RequestOptions::new()
            .biz_type(BIZ)
            .metadata(request.encode()?)
            .timeout(request.budget);
        let reply = tokio::time::timeout(
            request.budget,
            self.0.request_packet_with_options(payload, opts),
        )
        .await??;
        let body =
            trace_header::checked_payload(reply, &trace_header::encode(HEADER, request.trace)?)?;
        ensure!((1..=65536).contains(&body.len()), "catalog call refused");
        Ok(body)
    }
}

#[test]
fn require_exact_table_and_traced_zero_hop_context() {
    let mut request = Request {
        writer: None,
        token: Token {
            epoch: Uuid::new_v4(),
            lease: Uuid::new_v4(),
            boot: Uuid::new_v4(),
            generation: 1,
        },
        method: 94,
        trace: Uuid::new_v4(),
        budget: Duration::from_secs(1),
        origin: Origin {
            gate: "gate".into(),
            session: 1,
            generation: 2,
            client: "127.0.0.1:42".parse().unwrap(),
            peer: "127.0.0.1:42".parse().unwrap(),
            transport: 1,
            source: 1,
            binding: None,
        },
    };
    let mut bytes = request.encode().unwrap().to_vec();
    let decoded = Request::decode(&bytes).unwrap();
    assert_eq!(decoded.origin, request.origin);
    assert_eq!(decoded.trace, request.trace);
    for i in 0..bytes.len() {
        assert!(Request::decode(&bytes[..i]).is_err());
    }
    for offset in [HEADER.len(), HEADER.len() + 90 + 6] {
        bytes[offset] ^= 1;
        assert!(Request::decode(&bytes).is_err());
        bytes[offset] ^= 1;
    }

    request.method = methods::DEVICE_PUSH_PREFERENCE_UPDATE.id();
    assert!(request.encode().is_err());
    request.writer = Some(Writer {
        node: "msg".into(),
        generation: 3,
    });
    let bytes = request.encode().unwrap();
    let writer = Request::decode(&bytes).unwrap().writer.unwrap();
    assert_eq!((writer.node.as_str(), writer.generation), ("msg", 3));
    for n in 0..bytes.len() {
        assert!(Request::decode(&bytes[..n]).is_err());
    }
    request.method = 94;
    assert!(request.encode().is_err());
}
