//! The internal link is authenticated separately from end-user login.
#[cfg(feature = "client-rpc")]
pub mod client_rpc;
pub mod gate_routes;
#[cfg(feature = "msg-ingress")]
pub mod authority;
pub mod directory;
pub mod trace_header;
#[cfg(feature = "directory-link")]
pub mod directory_link;
#[cfg(feature = "directory-link")]
pub mod directory_agent;
#[cfg(feature = "directory-link")]
pub mod remote_projection;
#[cfg(feature = "msg-ingress")]
pub mod ingress;
#[cfg(feature = "msg-ingress")]
pub mod ingress_peer;
#[cfg(all(feature = "link", feature = "msg-ingress", feature = "directory-link"))]
pub mod gate_sessions;
#[cfg(all(feature = "link", feature = "msg-ingress", feature = "directory-link"))]
pub mod msg_application;

use anyhow::{ensure, Result};
use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

pub const ROUTE_CHALLENGE: &[u8] = b"PC/route-challenge/1";
pub const REGISTER: &[u8] = b"PC/register/1";
pub const HEARTBEAT: &[u8] = b"PC/heartbeat/1";
pub const OPEN: &[u8] = b"PC/open/1";
pub const CLOSE: &[u8] = b"PC/close/1";
pub const WRITE: u8 = 1;
pub const REQUEST: u8 = 2;
pub const DROP_SESSION: u8 = 3;
pub const LEASE_SECS: u64 = 30;
pub const HEARTBEAT_SECS: u64 = LEASE_SECS / 3;
pub const LINK_VERSION: u16 = 1;
pub const ROUTE_FORMAT: &str = "PMR1";

fn legacy_versions() -> Vec<u16> {
    vec![LINK_VERSION]
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkContract {
    pub version: u16,
    pub lease_secs: u64,
    pub heartbeat_secs: u64,
    pub route_format: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutedHop {
    pub node: u64,
    pub proof: [u8; 32],
    pub term: u64,
    pub format: String,
}

impl RoutedHop {
    pub fn validate(&self, term: u64) -> Result<()> {
        ensure!(self.term > 0 && self.term == term, "stale ingress hop");
        ensure!(
            self.format == ROUTE_FORMAT,
            "unsupported ingress route format"
        );
        Ok(())
    }
}

impl LinkContract {
    pub fn v1(routed: bool) -> Self {
        Self {
            version: LINK_VERSION,
            lease_secs: LEASE_SECS,
            heartbeat_secs: HEARTBEAT_SECS,
            route_format: routed.then(|| ROUTE_FORMAT.to_owned()),
        }
    }
}

// Missing fields mean a legacy PC/register/1 peer. An explicit null or
// an incomplete response must never select the legacy fallback.
fn explicit_contract<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<LinkContract>, D::Error> {
    LinkContract::deserialize(d).map(Some)
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Advertisement {
    pub revision: u64,
    pub endpoints: Vec<String>,
}

impl Advertisement {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.revision > 0 && (1..=32).contains(&self.endpoints.len()),
            "invalid topology"
        );
        let mut seen = std::collections::HashSet::new();
        for endpoint in &self.endpoints {
            let addr = endpoint.parse::<SocketAddr>()?;
            ensure!(
                addr.port() != 0
                    && !addr.ip().is_unspecified()
                    && !addr.ip().is_multicast()
                    && seen.insert(addr),
                "invalid or duplicate Msg endpoint"
            );
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub struct Registration {
    #[serde(default = "legacy_versions")]
    pub versions: Vec<u16>,
    pub gate: String,
    pub secret: String,
    #[serde(default)]
    pub min_topology_term: u64,
    #[serde(default)]
    pub min_revision: u64,
    #[serde(default)]
    pub instance: Option<[u8; 16]>,
    #[serde(default)]
    pub slot: u8,
}
#[derive(Serialize, Deserialize)]
pub struct Lease {
    #[serde(
        default,
        deserialize_with = "explicit_contract",
        skip_serializing_if = "Option::is_none"
    )]
    pub contract: Option<LinkContract>,
    #[serde(default)]
    pub slot: u8,
    pub generation: u64,
    pub endpoints: Vec<String>,
    /// Group zero coordinator term. Zero denotes standalone or legacy.
    #[serde(default)]
    pub topology_term: u64,
    #[serde(default)]
    pub revision: u64,
}
impl Registration {
    pub fn negotiate(&self, routed: bool) -> Result<LinkContract> {
        ensure!(
            self.versions.len() <= 16 && self.versions.contains(&LINK_VERSION),
            "no compatible Gate link version"
        );
        Ok(LinkContract::v1(routed))
    }
}

impl Lease {
    pub fn validate_contract(&self, require_routed: bool) -> Result<()> {
        if let Some(contract) = &self.contract {
            ensure!(
                *contract == LinkContract::v1(false) || *contract == LinkContract::v1(true),
                "incompatible Msg link contract"
            );
        }
        ensure!(
            !require_routed || self.contract == Some(LinkContract::v1(true)),
            "coordinator did not accept routed ingress"
        );
        Ok(())
    }
}

#[cfg(feature = "link")]
pub mod link;
pub mod ports;
pub mod moderation;
pub use privchat_core::{file_upload, Binding};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    pub gate: String,
    pub generation: u64,
    pub session: u64,
    pub client: SocketAddr,
    pub peer: SocketAddr,
    pub transport: u8,
    pub source: u8,
    pub binding: Option<Binding>,
}

fn addr(ip: IpAddr) -> Vec<u8> {
    match ip {
        IpAddr::V4(x) => x.octets().to_vec(),
        IpAddr::V6(x) => x.octets().to_vec(),
    }
}
fn ip(b: &[u8]) -> Result<IpAddr> {
    let ip = match b.len() {
        4 => IpAddr::from(<[u8; 4]>::try_from(b)?),
        16 => IpAddr::from(<[u8; 16]>::try_from(b)?),
        _ => anyhow::bail!("IP length"),
    };
    ensure!(!ip.is_multicast() && !ip.is_unspecified(), "invalid IP");
    Ok(ip)
}
fn tlv(b: &mut BytesMut, t: u8, v: &[u8]) {
    b.put_u8(t);
    b.put_u16(v.len() as u16);
    b.extend_from_slice(v);
}
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Remaining time at this hop. Keep the value offset so unknown noncritical
/// fields survive forwarding byte-for-byte, even after the budget TLV.
#[derive(Clone, Copy, Debug)]
pub struct HopBudget {
    offset: usize,
    pub remaining: Duration,
}

impl HopBudget {
    fn reduce(&self, next: &mut [u8], remaining: Duration) {
        let ms = remaining.min(self.remaining).as_millis() as u16;
        next[self.offset..self.offset + 2].copy_from_slice(&ms.to_be_bytes());
    }
}

/// Validated Gate input only. A route correction starts from the same
/// original header, so it never increments the hop counter twice.
pub struct ForwardHeader<'a> {
    trace: Option<[u8; 16]>,
    bytes: &'a [u8],
    budget: Option<HopBudget>,
}

impl<'a> ForwardHeader<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<(Origin, Self)> {
        let (origin, trace, budget) = Origin::decode_request(bytes)?;
        Ok((
            origin,
            Self {
                bytes,
                budget,
                trace,
            },
        ))
    }

    pub fn trace(&self) -> Option<[u8; 16]> {
        self.trace
    }
    pub fn remaining(&self) -> Option<Duration> {
        self.budget.map(|b| b.remaining)
    }

    pub fn forward(&self, remaining: Duration) -> Bytes {
        let mut next = BytesMut::from(self.bytes);
        next[6] = 1;
        if let Some(budget) = self.budget {
            budget.reduce(&mut next, remaining);
        }
        next.freeze()
    }
}

impl Origin {
    pub fn encode(&self) -> Result<Bytes> {
        self.encode_traced(None)
    }
    pub fn encode_traced(&self, trace: Option<[u8; 16]>) -> Result<Bytes> {
        self.encode_request(trace, None)
    }
    pub fn encode_request(
        &self,
        trace: Option<[u8; 16]>,
        remaining: Option<Duration>,
    ) -> Result<Bytes> {
        let mut b = BytesMut::with_capacity(128);
        b.extend_from_slice(b"PCFH");
        b.put_u8(1);
        b.put_u8(self.binding.is_some() as u8);
        b.put_u16(0);
        b.put_u64(self.generation);
        b.put_u64(self.session);
        b.put_u64(self.binding.as_ref().map_or(0, |x| x.generation));
        ensure!((1..=128).contains(&self.gate.len()), "gate id");
        tlv(&mut b, 129, self.gate.as_bytes());
        tlv(&mut b, 130, &addr(self.client.ip()));
        if self.client.port() != 0 {
            tlv(&mut b, 3, &self.client.port().to_be_bytes())
        }
        let mut peer = addr(self.peer.ip());
        peer.extend(self.peer.port().to_be_bytes());
        tlv(&mut b, 132, &peer);
        tlv(&mut b, 133, &[self.transport]);
        tlv(&mut b, 134, &[self.source]);
        if let Some(x) = &self.binding {
            ensure!((1..=256).contains(&x.device.len()), "device id");
            tlv(&mut b, 135, &x.user.to_be_bytes());
            tlv(&mut b, 136, x.device.as_bytes());
            tlv(&mut b, 137, &x.epoch.to_be_bytes());
        }
        if let Some(id) = trace {
            ensure!(id != [0; 16], "zero trace id");
            tlv(&mut b, trace_header::FIELD, &id);
        }
        if let Some(budget) = remaining {
            ensure!(budget <= REQUEST_TIMEOUT, "excessive request budget");
            tlv(&mut b, 12, &(budget.as_millis() as u16).to_be_bytes());
        }
        ensure!(b.len() <= 1024, "PCFH length");
        Ok(b.freeze())
    }
    // Gate ingress only. A later Msg-to-Msg hop must use a different role.
    pub fn decode(b: &[u8]) -> Result<Self> {
        Ok(Self::decode_traced(b)?.0)
    }
    // Trace metadata is per request and is never part of the session binding.
    pub fn decode_traced(b: &[u8]) -> Result<(Self, Option<[u8; 16]>)> {
        let (origin, trace, _) = Self::decode_request(b)?;
        Ok((origin, trace))
    }
    pub fn decode_request(b: &[u8]) -> Result<(Self, Option<[u8; 16]>, Option<HopBudget>)> {
        Self::decode_link(b, false)
    }

    /// The negotiated link role, never the incoming frame, selects the
    /// expected hop. Regional routing has exactly one Msg-to-Msg hop.
    pub fn decode_link(
        b: &[u8],
        routed: bool,
    ) -> Result<(Self, Option<[u8; 16]>, Option<HopBudget>)> {
        ensure!(
            (32..=1024).contains(&b.len())
                && &b[..5] == b"PCFH\x01"
                && b[5] <= 1
                && b[6..8] == [u8::from(routed), 0],
            "PCFH prefix"
        );
        let generation = u64::from_be_bytes(b[8..16].try_into()?);
        let session = u64::from_be_bytes(b[16..24].try_into()?);
        let binding_gen = u64::from_be_bytes(b[24..32].try_into()?);
        ensure!(
            generation > 0 && (binding_gen != 0) == (b[5] == 1),
            "generation"
        );
        let mut f = [None; 13];
        let mut budget = None;
        let mut last = 0;
        let mut rest = &b[32..];
        while !rest.is_empty() {
            ensure!(rest.len() >= 3, "short TLV");
            let t = rest[0];
            let i = (t & 127) as usize;
            let n = u16::from_be_bytes([rest[1], rest[2]]) as usize;
            ensure!(i > last && rest.len() >= 3 + n, "TLV bounds/order");
            last = i;
            if i < f.len() {
                ensure!((t >= 128) == matches!(i, 1 | 2 | 4..=9), "critical bit");
                f[i] = Some(&rest[3..3 + n]);
                if i == 12 {
                    ensure!(n == 2, "invalid request budget length");
                    let remaining =
                        Duration::from_millis(u16::from_be_bytes([rest[3], rest[4]]) as u64);
                    ensure!(remaining <= REQUEST_TIMEOUT, "excessive request budget");
                    budget = Some(HopBudget {
                        offset: b.len() - rest.len() + 3,
                        remaining,
                    });
                }
            } else {
                ensure!(t < 128, "unknown critical field");
            }
            rest = &rest[3 + n..];
        }
        let get = |i: usize| f[i].ok_or_else(|| anyhow::anyhow!("missing field {i}"));
        let gate = std::str::from_utf8(get(1)?)?.to_owned();
        ensure!((1..=128).contains(&gate.len()), "gate id");
        let port = if let Some(v) = f[3] {
            let p = u16::from_be_bytes(v.try_into()?);
            ensure!(p != 0, "port");
            p
        } else {
            0
        };
        let client = SocketAddr::new(ip(get(2)?)?, port);
        let p = get(4)?;
        ensure!(matches!(p.len(), 6 | 18), "peer length");
        let peer = SocketAddr::new(
            ip(&p[..p.len() - 2])?,
            u16::from_be_bytes(p[p.len() - 2..].try_into()?),
        );
        let [transport] = <[u8; 1]>::try_from(get(5)?)?;
        let [source] = <[u8; 1]>::try_from(get(6)?)?;
        ensure!(
            peer.port() != 0
                && matches!(transport, 1..=3)
                && match source {
                    1 => client == peer,
                    2 | 3 => transport != 2 && port != 0,
                    4..=6 => transport == 3,
                    _ => false,
                },
            "invalid address source"
        );
        let binding = if binding_gen > 0 {
            let device = std::str::from_utf8(get(8)?)?.to_owned();
            ensure!((1..=256).contains(&device.len()), "device");
            Some(Binding {
                generation: binding_gen,
                user: u64::from_be_bytes(get(7)?.try_into()?),
                device,
                epoch: u64::from_be_bytes(get(9)?.try_into()?),
            })
        } else {
            ensure!(f[7..10].iter().all(Option::is_none), "unexpected auth");
            None
        };
        ensure!(
            f[10].is_none_or(|v| v.len() == 16 && v != [0; 16])
                && f[11].is_none_or(|v| (1..=256).contains(&v.len())),
            "invalid trace or client extension"
        );
        Ok((
            Self {
                gate,
                generation,
                session,
                client,
                peer,
                transport,
                source,
                binding,
            },
            f[10].map(<[u8; 16]>::try_from).transpose()?,
            budget,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn register_v1_preserves_direct_legacy_and_rejects_incompatible_peers() {
        let mut reg: Registration = serde_json::from_str(r#"{"gate":"g","secret":"s"}"#).unwrap();
        assert_eq!(reg.negotiate(false).unwrap(), LinkContract::v1(false));
        for invalid in [vec![], vec![0, 2], vec![LINK_VERSION; 17]] {
            reg.versions = invalid;
            assert!(reg.negotiate(true).is_err());
        }
        reg.versions = vec![2, LINK_VERSION];
        let mut lease: Lease = serde_json::from_str(r#"{"generation":2,"endpoints":[]}"#).unwrap();
        assert!(lease.validate_contract(false).is_ok());
        assert!(lease.validate_contract(true).is_err());
        lease.contract = Some(reg.negotiate(false).unwrap());
        assert!(lease.validate_contract(true).is_err());
        lease.contract = Some(reg.negotiate(true).unwrap());
        assert!(lease.validate_contract(true).is_ok());
        let valid = serde_json::to_value(&lease).unwrap();
        for (key, value) in [
            ("version", serde_json::json!(2)),
            ("lease_secs", serde_json::json!(0)),
            ("heartbeat_secs", serde_json::json!(31)),
            ("route_format", serde_json::json!("PMR2")),
        ] {
            let mut wire = valid.clone();
            wire["contract"][key] = value;
            let bad: Lease = serde_json::from_value(wire).unwrap();
            assert!(bad.validate_contract(false).is_err());
            assert!(bad.validate_contract(true).is_err());
        }
        for bad in ["null", "{}", r#"{"version":1}"#] {
            let mut wire = valid.clone();
            wire["contract"] = serde_json::from_str(bad).unwrap();
            assert!(serde_json::from_value::<Lease>(wire).is_err());
        }
        let mut hop = RoutedHop {
            node: 2,
            proof: [0; 32],
            term: 3,
            format: ROUTE_FORMAT.into(),
        };
        assert!(hop.validate(3).is_ok());
        assert!(hop.validate(4).is_err());
        hop.format = "PMR0".into();
        assert!(hop.validate(3).is_err());
    }

    #[test]
    fn vectors() {
        let vectors = ["50434648010000000000000000000001000000000000000200000000000000008100026731820004cb00710a0300023039840006cb00710a30398500010186000101","5043464801010000000000000000000100000000000000020000000000000003810002673182001020010db80000000000000000000000018400060a00000a01bb8500010386000104870008000000000000002a88000264318900080000000000000007"];
        for (i, hex) in vectors.iter().enumerate() {
            let b: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|j| u8::from_str_radix(&hex[j..j + 2], 16).unwrap())
                .collect();
            let x = Origin::decode(&b).unwrap();
            assert_eq!(x.encode().unwrap(), b);
            assert_eq!(Origin::decode_traced(&b).unwrap().1, None);
            let golden = std::array::from_fn(|n| n as u8);
            let wire = x.encode_traced(Some(golden)).unwrap();
            assert_eq!(&wire[b.len()..b.len() + 3], &[10, 0, 16]);
            assert_eq!(&wire[b.len() + 3..], &golden);
            assert!(x.encode_traced(Some([0; 16])).is_err());
            let mut zero = wire.to_vec();
            zero[b.len() + 3..].fill(0);
            assert!(Origin::decode_request(&zero).is_err());
            zero[6] = 1;
            assert!(Origin::decode_link(&zero, true).is_err());
            let traced = x.encode_traced(Some([21; 16])).unwrap();
            assert_eq!(Origin::decode(&traced).unwrap(), x);
            assert_eq!(
                Origin::decode_traced(&traced).unwrap(),
                (x.clone(), Some([21; 16]))
            );
            assert!(Origin::decode_request(&traced).unwrap().2.is_none());
            let mut timed = x
                .encode_request(Some([21; 16]), Some(REQUEST_TIMEOUT))
                .unwrap()
                .to_vec();
            timed.extend([13, 0, 1, 42]);
            let (_, header) = ForwardHeader::parse(&timed).unwrap();
            let mut expected = timed.clone();
            expected[6] = 1;
            assert_eq!(header.forward(Duration::from_secs(20)), expected);
            let reduced = header.forward(Duration::from_micros(4999));
            assert!(Origin::decode_request(&reduced).is_err());
            assert!(ForwardHeader::parse(&reduced).is_err());
            assert!(Origin::decode_link(&timed, true).is_err());
            for hop in [2, 8, 9, 255] {
                expected[6] = hop;
                assert!(Origin::decode_link(&expected, true).is_err());
            }
            assert!(reduced.ends_with(&[12, 0, 2, 0, 4, 13, 0, 1, 42]));
            let (_, trace, next) = Origin::decode_link(&reduced, true).unwrap();
            assert_eq!(trace, Some([21; 16]));
            assert_eq!(next.unwrap().remaining, Duration::from_millis(4));
            for invalid in [
                &[12, 0, 1, 1][..],
                &[12, 0, 2, 255, 255],
                &[12, 0, 2, 0, 1, 12, 0, 2, 0, 1],
            ] {
                assert!(Origin::decode_request(&[traced.as_ref(), invalid].concat()).is_err());
            }
            let mut duplicate = traced.to_vec();
            duplicate.extend_from_slice(&traced[b.len()..]);
            assert!(Origin::decode_traced(&duplicate).is_err());
            let mut short = b.clone();
            short.extend([10, 0, 1, 0]);
            assert!(Origin::decode_traced(&short).is_err());
            assert_eq!(x.client.port(), if i == 0 { 12345 } else { 0 });
            for j in 0..b.len() {
                assert!(Origin::decode(&b[..j]).is_err());
            }
            let mut bad = b.clone();
            bad.extend([140, 0, 1, 1]);
            assert!(Origin::decode(&bad).is_err());
            let mut bad = b;
            bad[6] = 9;
            assert!(Origin::decode(&bad).is_err());
        }
    }
}

/// The binding travels back inside an internal response, never to an SDK.
pub fn response(binding: &Option<Binding>, payload: Bytes) -> Result<Bytes> {
    let meta = serde_json::to_vec(binding)?;
    let mut out = BytesMut::with_capacity(meta.len() + payload.len() + 2);
    out.put_u16(meta.len().try_into()?);
    out.extend_from_slice(&meta);
    out.extend_from_slice(&payload);
    Ok(out.freeze())
}
pub fn split_response(b: Bytes) -> Result<(Option<Binding>, Bytes)> {
    ensure!(b.len() >= 2, "missing reply");
    let n = 2 + u16::from_be_bytes([b[0], b[1]]) as usize;
    ensure!(n <= b.len(), "truncated reply");
    Ok((serde_json::from_slice(&b[2..n])?, b.slice(n..)))
}

pub mod channel_record;
#[cfg(feature = "group-records")]
pub mod group_record;
pub mod identity_record;
pub mod relationship_record;
#[cfg(feature = "identity-records")]
pub mod session_record;
pub mod admission_claim;
pub mod timeline;
/// Opt-in diagnostics shared by the Gate and Msg binaries.
pub mod timing;
#[cfg(feature = "directory-link")]
pub mod file_open;
#[cfg(feature = "directory-link")]
pub mod file_read;

pub mod file_access;
