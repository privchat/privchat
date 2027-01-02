use super::*;
use crate::{admission_claim::Claim, ports::FenceLost};
pub const HEADER: &[u8] = b"PC/logic/admissions/2";

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Inventory {
    pub unbound: u16,
    pub closed: u16,
    pub bound: Vec<Claim>,
}
pub fn request(data: &[u8]) -> Result<(Token, i64)> {
    let mut r = Reader(data);
    let token = r.token()?;
    let term = r.number()?;
    ensure!(term > 0 && r.0.is_empty(), "invalid admission probe");
    Ok((token, term))
}
impl Inventory {
    pub fn count(&self) -> usize {
        usize::from(self.unbound) + usize::from(self.closed) + self.bound.len()
    }
    fn validate(&self, term: i64) -> Result<()> {
        ensure!(term > 0 && self.count() <= 4096, "invalid inventory");
        let mut seen = std::collections::HashSet::new();
        for q in &self.bound {
            ensure!(
                q.request != [0; 16]
                    && seen.insert(q.request)
                    && (1..term as u64).contains(&q.writer_term)
                    && (1..=2).contains(&q.messages.len())
                    && q.messages.iter().all(|m| m.0 > 0),
                "invalid admission claim"
            );
        }
        Ok(())
    }
    pub fn encode(&self, term: i64) -> Result<Vec<u8>> {
        self.validate(term)?;
        let mut b = vec![1];
        b.put_i64(term);
        for n in [self.unbound, self.closed, self.bound.len() as u16] {
            b.put_u16(n);
        }
        for q in &self.bound {
            b.extend_from_slice(&q.request);
            b.put_u64(q.writer_term);
            b.put_i64(q.channel);
            b.put_u8(q.messages.len() as u8);
            for (id, digest) in &q.messages {
                b.put_i64(*id);
                b.extend_from_slice(digest);
            }
        }
        Ok(b)
    }
    fn decode(data: &[u8], term: i64) -> Result<Self> {
        if data == [2] {
            return Err(FenceLost("inventory refused").into());
        }
        let mut r = Reader(data);
        ensure!(
            r.byte()? == 1 && r.number()? == term,
            "wrong inventory receipt"
        );
        let mut count = || -> Result<u16> { Ok(u16::from_be_bytes(r.take(2)?.try_into()?)) };
        let (unbound, closed, n) = (count()?, count()?, count()?);
        ensure!(
            u32::from(unbound) + u32::from(closed) + u32::from(n) <= 4096,
            "oversize inventory"
        );
        let mut bound = Vec::new();
        for _ in 0..n {
            let request = r.take(16)?.try_into()?;
            let writer_term = r.number()?.try_into()?;
            let channel = r.number()?;
            let size = r.byte()?;
            ensure!((1..=2).contains(&size), "invalid batch");
            let mut messages = Vec::new();
            for _ in 0..size {
                messages.push((r.number()?, r.take(32)?.try_into()?));
            }
            bound.push(Claim {
                request,
                writer_term,
                channel,
                messages,
            });
        }
        ensure!(r.0.is_empty(), "trailing inventory");
        let out = Self {
            unbound,
            closed,
            bound,
        };
        out.validate(term)?;
        Ok(out)
    }
}
impl Client {
    pub async fn recover_admissions(&self, term: i64, token: Token, trace: Uuid) -> Result<Inventory> {
        let mut b = BytesMut::new();
        put_token(&mut b, token);
        b.put_i64(term);
        let data = self
            .traced_request(HEADER, trace, b.freeze(), Duration::from_secs(60))
            .await?;
        Inventory::decode(&data, term)
    }
}
#[test]
fn inventory_requires_complete_older_generation() -> Result<()> {
    let mut q = Inventory {
        unbound: 1,
        closed: 2,
        bound: vec![Claim {
            request: [1; 16],
            channel: 3,
            writer_term: 6,
            messages: vec![(4, [7; 32]), (5, [8; 32])],
        }],
    };
    let mut b = q.encode(7)?;
    assert_eq!(Inventory::decode(&b, 7)?, q);
    for i in 0..b.len() {
        assert!(Inventory::decode(&b[..i], 7).is_err());
    }
    assert!(Inventory::decode(&b, 8).is_err());
    b.push(0);
    assert!(Inventory::decode(&b, 7).is_err());
    assert!(q.encode(6).is_err());
    q.bound.push(q.bound[0].clone());
    assert!(q.encode(7).is_err());
    Ok(())
}
pub mod settlement;
pub mod permit;
