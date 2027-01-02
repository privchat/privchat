//! Authenticated, complete takeover proof. No client-supplied group mapping.
use super::*;
use std::collections::HashSet;
pub const HEADER: &[u8] = b"PC/logic/settle/1";
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Group {
    pub identity: String,
    pub term: i64,
    pub applied: i64,
}
#[derive(Debug, PartialEq, Eq, Clone, Copy, Default)]
pub struct Prefix {
    pub count: u8,
    pub group: u8,
    pub index: i64,
    pub term: i64,
    pub pts: i64,
}
pub struct Proof {
    pub term: i64,
    pub groups: Vec<Group>,
    pub inventory: Inventory,
    pub prefixes: Vec<Prefix>,
}
impl Proof {
    pub fn validate(&self) -> Result<()> {
        self.inventory.validate(self.term)?;
        let mut identities = HashSet::new();
        ensure!(
            self.groups.len().is_power_of_two()
                && self.groups.len() <= 16
                && self.groups[0].term == self.term
                && self
                    .groups
                    .iter()
                    .all(|g| (1..=16384).contains(&g.identity.len())
                        && identities.insert(&g.identity)
                        && g.term > 0
                        && g.applied > 0),
            "invalid settlement layout"
        );
        ensure!(
            !self.prefixes.is_empty()
                && self.inventory.bound.len() == self.prefixes.len()
                && self.inventory.count() == self.prefixes.len(),
            "incomplete settlement"
        );
        let mut ids = HashSet::new();
        let mut slots = HashSet::new();
        let mut positions = HashSet::new();
        for (q, p) in self.inventory.bound.iter().zip(&self.prefixes) {
            ensure!(
                q.channel > 0
                    && q.messages.iter().all(|m| ids.insert(m.0))
                    && usize::from(p.count) <= q.messages.len(),
                "ambiguous settlement"
            );
            if p.count == 0 {
                ensure!(*p == Prefix::default(), "nonempty isolated prefix");
                continue;
            }
            let g = self
                .groups
                .get(usize::from(p.group))
                .ok_or_else(|| anyhow::anyhow!("missing settlement group"))?;
            ensure!(
                p.index > 0
                    && p.pts > 0
                    && p.term > 0
                    && p.term <= g.term
                    && (p.group != 0 || p.term as u64 == q.writer_term),
                "invalid settlement term"
            );
            for n in 0..i64::from(p.count) {
                ensure!(
                    p.index <= g.applied - n
                        && p.pts <= i64::MAX - n
                        && slots.insert((p.group, p.index + n))
                        && positions.insert((q.channel, p.pts + n)),
                    "invalid or overlapping applied range"
                );
            }
        }
        Ok(())
    }
    fn encode(&self, token: Token) -> Result<Bytes> {
        self.validate()?;
        let mut b = BytesMut::new();
        put_token(&mut b, token);
        b.put_i64(self.term);
        b.put_u8(self.groups.len() as u8);
        for g in &self.groups {
            b.put_u16(g.identity.len() as u16);
            b.extend_from_slice(g.identity.as_bytes());
            b.put_i64(g.term);
            b.put_i64(g.applied);
        }
        let inv = self.inventory.encode(self.term)?;
        b.put_u32(inv.len() as u32);
        b.extend_from_slice(&inv);
        for p in &self.prefixes {
            b.put_u8(p.count);
            if p.count != 0 {
                b.put_u8(p.group);
                b.put_i64(p.index);
                b.put_i64(p.term);
                b.put_i64(p.pts);
            }
        }
        Ok(b.freeze())
    }
    pub fn decode(data: &[u8]) -> Result<(Token, Self)> {
        let mut r = Reader(data);
        let token = r.token()?;
        let term = r.number()?;
        let n = r.byte()?;
        ensure!(n.is_power_of_two() && n <= 16, "invalid group count");
        let mut groups = Vec::new();
        for _ in 0..n {
            let len = u16::from_be_bytes(r.take(2)?.try_into()?) as usize;
            ensure!(len <= 16384, "oversize identity");
            groups.push(Group {
                identity: std::str::from_utf8(r.take(len)?)?.to_owned(),
                term: r.number()?,
                applied: r.number()?,
            });
        }
        let len = u32::from_be_bytes(r.take(4)?.try_into()?) as usize;
        ensure!(len <= MAX_RESPONSE, "oversize settlement");
        let inventory = Inventory::decode(r.take(len)?, term)?;
        let mut prefixes = Vec::new();
        for _ in &inventory.bound {
            let count = r.byte()?;
            prefixes.push(if count == 0 {
                Prefix::default()
            } else {
                Prefix {
                    count,
                    group: r.byte()?,
                    index: r.number()?,
                    term: r.number()?,
                    pts: r.number()?,
                }
            });
        }
        ensure!(r.0.is_empty(), "trailing settlement bytes");
        let proof = Self {
            term,
            groups,
            inventory,
            prefixes,
        };
        proof.validate()?;
        Ok((token, proof))
    }
    pub fn receipt(&self) -> Vec<u8> {
        let mut b = vec![1];
        b.put_i64(self.term);
        b
    }
}
impl Client {
    pub async fn settle(&self, q: &Proof, token: Token, trace: Uuid) -> Result<()> {
        let data = self
            .traced_request(HEADER, trace, q.encode(token)?, Duration::from_secs(60))
            .await?;
        if data.as_ref() == [2] {
            return Err(FenceLost("settlement refused").into());
        }
        ensure!(data.as_ref() == q.receipt(), "invalid settlement receipt");
        Ok(())
    }
}

#[test]
fn settlement_requires_exact_bounded_prefixes() -> Result<()> {
    let token = Token {
        epoch: Uuid::new_v4(),
        generation: 1,
        lease: Uuid::new_v4(),
        boot: Uuid::new_v4(),
    };
    let claim = |n: u8| Claim {
        request: [n; 16],
        writer_term: 6,
        channel: 9,
        messages: vec![(n as i64, [n; 32]), (10 + n as i64, [n; 32])],
    };
    let mut proof = Proof {
        term: 7,
        groups: vec![Group {
            identity: "a".into(),
            term: 7,
            applied: 9,
        }],
        inventory: Inventory {
            unbound: 0,
            closed: 0,
            bound: vec![claim(1), claim(2)],
        },
        prefixes: vec![
            Prefix {
                count: 2,
                group: 0,
                index: 6,
                term: 6,
                pts: 11,
            },
            Prefix::default(),
        ],
    };
    let bytes = proof.encode(token)?;
    let (received, roundtrip) = Proof::decode(&bytes)?;
    assert!(received == token);
    assert_eq!(roundtrip.encode(token)?, bytes);
    for i in 0..bytes.len() {
        assert!(Proof::decode(&bytes[..i]).is_err());
    }
    let mut extra = bytes.to_vec();
    extra.push(0);
    assert!(Proof::decode(&extra).is_err());
    proof.prefixes[1] = Prefix {
        count: 1,
        group: 0,
        index: 7,
        term: 6,
        pts: 13,
    };
    assert!(proof.validate().is_err());
    proof.prefixes[1].index = 8;
    proof.prefixes[1].pts = 12;
    assert!(proof.validate().is_err());
    proof.prefixes[1].pts = 13;
    proof.validate()?;
    proof.prefixes[1].index = 10;
    assert!(proof.validate().is_err());
    proof.prefixes[1].index = 8;
    proof.prefixes[1].term = 5;
    assert!(proof.validate().is_err());
    proof.prefixes.pop();
    assert!(proof.validate().is_err());
    Ok(())
}
