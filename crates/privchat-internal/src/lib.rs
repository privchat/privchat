//! The internal link is authenticated separately from end-user login.
use anyhow::{ensure, Result};
use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};

pub const REGISTER: &[u8] = b"PC/register/1";
pub const HEARTBEAT: &[u8] = b"PC/heartbeat/1";
pub const OPEN: &[u8] = b"PC/open/1";
pub const CLOSE: &[u8] = b"PC/close/1";
pub const WRITE: u8 = 1;
pub const REQUEST: u8 = 2;
pub const DROP_SESSION: u8 = 3;
pub const LEASE_SECS: u64 = 30;

#[derive(Serialize, Deserialize)]
pub struct Registration {
    pub gate: String,
    pub secret: String,
}
#[derive(Serialize, Deserialize)]
pub struct Lease {
    pub generation: u64,
    pub endpoints: Vec<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub generation: u64,
    pub user: u64,
    pub device: String,
    pub epoch: u64,
}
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
impl Origin {
    pub fn encode(&self) -> Result<Bytes> {
        self.encode_traced(None)
    }
    pub fn encode_traced(&self, trace: Option<[u8; 16]>) -> Result<Bytes> {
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
            tlv(&mut b, 10, &id);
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
        ensure!(
            (32..=1024).contains(&b.len())
                && &b[..5] == b"PCFH\x01"
                && b[5] <= 1
                && b[6..8] == [0, 0],
            "PCFH prefix"
        );
        let generation = u64::from_be_bytes(b[8..16].try_into()?);
        let session = u64::from_be_bytes(b[16..24].try_into()?);
        let binding_gen = u64::from_be_bytes(b[24..32].try_into()?);
        ensure!(
            generation > 0 && (binding_gen != 0) == (b[5] == 1),
            "generation"
        );
        let mut f = [None; 12];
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
            f[10].is_none_or(|v| v.len() == 16)
                && f[11].is_none_or(|v| (1..=256).contains(&v.len())),
            "extension length"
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
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
            let traced = x.encode_traced(Some([21; 16])).unwrap();
            assert_eq!(Origin::decode(&traced).unwrap(), x);
            assert_eq!(
                Origin::decode_traced(&traced).unwrap(),
                (x.clone(), Some([21; 16]))
            );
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

/// Opt-in diagnostics shared by the Gate and Msg binaries.
pub mod timing;
