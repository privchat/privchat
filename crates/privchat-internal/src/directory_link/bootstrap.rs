//! Optimistic handshake. No database transaction survives an RPC boundary.
use super::*;
use crate::ports::FenceLost;
pub const HEADER: &[u8] = b"PC/logic/bootstrap/1";
pub struct Proof {
    pub identity: String,
    pub applied: i64,
    pub position: i64,
    pub log_term: i64,
    pub writer_term: i64,
}
pub struct Request {
    pub term: i64,
    pub groups: usize,
    pub fresh: bool,
    pub proofs: Vec<Proof>,
}
impl Request {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.term > 0 && self.groups.is_power_of_two() && self.groups <= super::projection::MAX_GROUPS,
            "invalid bootstrap layout"
        );
        ensure!(
            if self.proofs.is_empty() {
                !self.fresh
            } else {
                self.proofs.len() == self.groups
            },
            "incomplete bootstrap proof"
        );
        for (i, p) in self.proofs.iter().enumerate() {
            ensure!(
                (1..=16384).contains(&p.identity.len())
                    && (0..=p.applied).contains(&p.position)
                    && p.log_term >= 0
                    && (p.position == 0) == (p.log_term == 0)
                    && (!self.fresh || p.position == 0)
                    && p.writer_term >= self.term
                    && (i != 0 || p.writer_term == self.term),
                "invalid slot proof"
            );
        }
        Ok(())
    }
    fn encode(&self, token: Token) -> Result<Bytes> {
        self.validate()?;
        let mut b = BytesMut::new();
        put_token(&mut b, token);
        b.put_i64(self.term);
        b.put_u8(self.groups as u8);
        b.put_u8(self.fresh as u8);
        b.put_u8(self.proofs.len() as u8);
        for p in &self.proofs {
            b.put_u16(p.identity.len() as u16);
            b.extend_from_slice(p.identity.as_bytes());
            for v in [p.applied, p.position, p.log_term, p.writer_term] {
                b.put_i64(v);
            }
        }
        Ok(b.freeze())
    }
    pub fn decode(data: &[u8]) -> Result<(Token, Self)> {
        let mut r = Reader(data);
        let token = r.token()?;
        let term = r.number()?;
        let groups = r.byte()? as usize;
        let fresh = r.flag()?;
        let count = r.byte()? as usize;
        ensure!(count <= 16, "oversized proof");
        let mut proofs = Vec::with_capacity(count);
        for _ in 0..count {
            let len = u16::from_be_bytes(r.take(2)?.try_into()?) as usize;
            ensure!(len <= 16384, "oversized identity");
            proofs.push(Proof {
                identity: std::str::from_utf8(r.take(len)?)?.to_owned(),
                applied: r.number()?,
                position: r.number()?,
                log_term: r.number()?,
                writer_term: r.number()?,
            });
        }
        ensure!(r.0.is_empty(), "trailing bootstrap bytes");
        let q = Self {
            term,
            groups,
            fresh,
            proofs,
        };
        q.validate()?;
        Ok((token, q))
    }
    pub fn receipt(&self, fresh: bool, slots: &[(i64, i64)]) -> Result<Vec<u8>> {
        ensure!(slots.len() == self.groups, "incomplete bootstrap receipt");
        let mut b = BytesMut::new();
        b.put_u8(1);
        b.put_i64(self.term);
        b.put_u8(fresh as u8);
        for &(index, term) in slots {
            b.put_i64(index);
            b.put_i64(term);
        }
        Ok(b.to_vec())
    }
    fn answer(&self, data: &[u8]) -> Result<(bool, Vec<(i64, i64)>)> {
        if data == [2] {
            return Err(FenceLost("bootstrap refused").into());
        }
        let mut r = Reader(data);
        ensure!(
            r.byte()? == 1 && r.number()? == self.term,
            "invalid bootstrap reply"
        );
        let fresh = r.flag()?;
        let mut slots = Vec::with_capacity(self.groups);
        for i in 0..self.groups {
            let index = r.number()?;
            let term = r.number()?;
            ensure!(
                index >= 0
                    && (!fresh || index == 0)
                    && term >= self.term
                    && (i != 0 || term == self.term),
                "invalid bootstrap cursor"
            );
            if let Some(p) = self.proofs.get(i) {
                ensure!(
                    fresh == self.fresh && (index, term) == (p.position, p.writer_term),
                    FenceLost("bootstrap receipt mismatch")
                );
            }
            slots.push((index, term));
        }
        ensure!(r.0.is_empty(), "trailing bootstrap receipt");
        Ok((fresh, slots))
    }
}
impl Client {
    pub async fn bootstrap(
        &self,
        q: &Request,
        token: Token,
        trace: Uuid,
    ) -> Result<(bool, Vec<(i64, i64)>)> {
        let opts = RequestOptions::new()
            .metadata(crate::trace_header::encode(HEADER, trace)?)
            .timeout(Duration::from_secs(60));
        let data = self.0.request_with_options(q.encode(token)?, opts).await?;
        q.answer(&data)
    }
}

#[test]
fn projection_bootstrap_checks_the_whole_receipt() -> Result<()> {
    let t = Token {
        epoch: Uuid::new_v4(),
        boot: Uuid::new_v4(),
        lease: Uuid::new_v4(),
        generation: 1,
    };
    let q = Request {
        term: 5,
        groups: 2,
        fresh: false,
        proofs: (0..2)
            .map(|i| Proof {
                identity: i.to_string(),
                applied: 9,
                position: 7,
                log_term: 2,
                writer_term: 5 + i,
            })
            .collect(),
    };
    let bytes = q.encode(t)?;
    for end in 0..bytes.len() {
        assert!(Request::decode(&bytes[..end]).is_err());
    }
    let (token, decoded) = Request::decode(&bytes)?;
    assert!(t == token);
    assert_eq!(decoded.encode(t)?, bytes);
    let reply = q.receipt(false, &[(7, 5), (7, 6)])?;
    assert_eq!(q.answer(&reply)?.1.len(), 2);
    for end in 0..reply.len() {
        assert!(q.answer(&reply[..end]).is_err());
    }
    assert!(q.answer(&q.receipt(false, &[(7, 5), (6, 6)])?).is_err());
    assert!(q.answer(&q.receipt(false, &[(7, 5), (7, 7)])?).is_err());
    Ok(())
}
