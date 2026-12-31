//! Dedicated Msg → Logic projection channel. The body contains the original
//! WAL image bytes, never SQL, transport metadata or a caller-selected table.
use super::*;
use crate::ports::{FenceLost, RouteWrite};
pub const HEADER: &[u8] = b"PC/logic/projection/1";
pub const MAX_GROUPS: usize = 16;
pub const MAX: usize = 5 * 1024 * 1024;

pub struct Write {
    pub previous: (u64, i64),
    pub last_term: i64,
    pub entries: Vec<(RouteWrite, Vec<u8>)>,
}
pub struct Query {
    pub identity: String,
    pub group: usize,
    pub term: i64,
    pub write: Option<Write>,
}
impl Query {
    pub fn encode(&self, token: Token) -> Result<Bytes> {
        ensure!(
            (1..=16384).contains(&self.identity.len()) && self.group < MAX_GROUPS && self.term > 0,
            "invalid writer"
        );
        let mut b = BytesMut::new();
        put_token(&mut b, token);
        b.put_u16(self.identity.len() as u16);
        b.extend_from_slice(self.identity.as_bytes());
        b.put_u8(self.group as u8);
        b.put_i64(self.term);
        if let Some(w) = &self.write {
            ensure!((1..=32).contains(&w.entries.len()), "bad prefix length");
            b.put_u8(w.entries.len() as u8);
            b.put_u64(w.previous.0);
            b.put_i64(w.previous.1);
            b.put_i64(w.last_term);
            for (route, raw) in &w.entries {
                match *route {
                    RouteWrite::None => b.put_u8(0),
                    RouteWrite::Check { partition, epoch } => {
                        b.put_u8(1);
                        b.put_u16(partition.try_into()?);
                        b.put_i64(epoch);
                    }
                    RouteWrite::Move {
                        partition,
                        epoch,
                        to,
                    } => {
                        b.put_u8(2);
                        b.put_u16(partition.try_into()?);
                        b.put_i64(epoch);
                        b.put_u8(to.try_into()?);
                    }
                }
                ensure!(
                    !raw.is_empty()
                        && raw.len() <= MAX - b.len().min(MAX)
                        && b.len() + 4 + raw.len() <= MAX,
                    "projection frame too large"
                );
                b.put_u32(raw.len() as u32);
                b.extend_from_slice(raw);
            }
        } else {
            b.put_u8(0);
        }
        Ok(b.freeze())
    }
    pub fn decode(data: &[u8]) -> Result<(Token, Self)> {
        ensure!(data.len() <= MAX, "projection frame too large");
        let mut r = Reader(data);
        let token = r.token()?;
        let len = u16::from_be_bytes(r.take(2)?.try_into()?) as usize;
        ensure!((1..=16384).contains(&len), "invalid identity");
        let identity = std::str::from_utf8(r.take(len)?)?.to_owned();
        let group = r.byte()? as usize;
        let term = r.number()?;
        let count = r.byte()? as usize;
        ensure!(
            group < MAX_GROUPS && term > 0 && count <= 32,
            "invalid projection header"
        );
        let write = if count == 0 {
            None
        } else {
            let previous = (r.number()?.try_into()?, r.number()?);
            let last_term = r.number()?;
            let mut entries = Vec::with_capacity(count);
            for _ in 0..count {
                let route = match r.byte()? {
                    0 => RouteWrite::None,
                    tag @ (1 | 2) => {
                        let partition = u16::from_be_bytes(r.take(2)?.try_into()?) as usize;
                        let epoch = r.number()?;
                        if tag == 1 {
                            RouteWrite::Check { partition, epoch }
                        } else {
                            RouteWrite::Move {
                                partition,
                                epoch,
                                to: r.byte()? as usize,
                            }
                        }
                    }
                    _ => bail!("invalid projection route"),
                };
                let n = u32::from_be_bytes(r.take(4)?.try_into()?) as usize;
                ensure!(n > 0, "empty projection entry");
                entries.push((route, r.take(n)?.to_vec()));
            }
            Some(Write {
                previous,
                last_term,
                entries,
            })
        };
        ensure!(r.0.is_empty(), "trailing projection bytes");
        Ok((
            token,
            Self {
                identity,
                group,
                term,
                write,
            },
        ))
    }
}
impl Client {
    pub async fn projection(
        &self,
        query: &Query,
        token: Token,
        trace: Uuid,
        deadline: Duration,
    ) -> Result<(u64, i64)> {
        let opts = RequestOptions::new()
            .metadata(crate::trace_header::encode(HEADER, trace)?)
            .timeout(deadline);
        let data = self
            .0
            .request_with_options(query.encode(token)?, opts)
            .await?;
        match data.as_ref() {
            [2] => Err(FenceLost("remote projection fence lost").into()),
            [1, rest @ ..] if rest.len() == 16 => {
                let mut r = Reader(rest);
                let index = u64::try_from(r.number()?)?;
                let term = r.number()?;
                ensure!(
                    term >= 0 && (index == 0) == (term == 0),
                    "invalid remote cursor"
                );
                Ok((index, term))
            }
            _ => bail!("projection unavailable"),
        }
    }
}

#[test]
fn projection_frame_rejects_truncation_and_suffix() -> Result<()> {
    let t = Token {
        epoch: Uuid::new_v4(),
        boot: Uuid::new_v4(),
        lease: Uuid::new_v4(),
        generation: 1,
    };
    let query = Query {
        identity: "regional".into(),
        group: 1,
        term: 7,
        write: Some(Write {
            previous: (4, 3),
            last_term: 6,
            entries: vec![
                (
                    RouteWrite::Check {
                        partition: 5,
                        epoch: 2,
                    },
                    vec![42],
                ),
                (
                    RouteWrite::Move {
                        partition: 5,
                        epoch: 2,
                        to: 0,
                    },
                    vec![7],
                ),
            ],
        }),
    };
    let b = query.encode(t)?;
    for i in 0..b.len() {
        assert!(Query::decode(&b[..i]).is_err());
    }
    let (token, decoded) = Query::decode(&b)?;
    assert!(t == token);
    assert_eq!(decoded.encode(t)?, b);
    let mut extra = b.to_vec();
    extra.push(0);
    assert!(Query::decode(&extra).is_err());
    Ok(())
}

use crate::ports::{PartitionRoute, RouteDirectory};

pub const RECOVER: &[u8] = b"PC/logic/recover/1";

/// Called after Msg has verified all committed WAL prefixes. The receiver
/// checks every slot in the same transaction before touching any sequence.
pub struct Recovery {
    pub term: i64,
    pub positions: Vec<u64>,
}

impl Recovery {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.term > 0
                && self.positions.len().is_power_of_two()
                && self.positions.len() <= MAX_GROUPS
                && self.positions.iter().all(|n| *n <= i64::MAX as u64),
            "invalid recovery prefix"
        );
        Ok(())
    }
    fn encode(&self, token: Token) -> Result<Bytes> {
        self.validate()?;
        let mut b = BytesMut::new();
        put_token(&mut b, token);
        b.put_i64(self.term);
        b.put_u8(self.positions.len() as u8);
        for &n in &self.positions {
            b.put_u64(n);
        }
        Ok(b.freeze())
    }
    pub fn decode(data: &[u8]) -> Result<(Token, Self)> {
        let mut r = Reader(data);
        let t = r.token()?;
        let term = r.number()?;
        let count = r.byte()? as usize;
        ensure!(
            count <= MAX_GROUPS && r.0.len() == count * 8,
            "invalid recovery length"
        );
        let mut positions = Vec::with_capacity(count);
        for _ in 0..count {
            positions.push(r.number()?.try_into()?);
        }
        let q = Self { term, positions };
        q.validate()?;
        Ok((t, q))
    }
    fn rows(&self) -> usize {
        if self.positions.len() == 1 {
            0
        } else {
            4096
        }
    }
    pub fn reply(&self, rows: &[PartitionRoute]) -> Result<Vec<u8>> {
        ensure!(rows.len() == self.rows(), "incomplete recovery directory");
        let mut b = BytesMut::with_capacity(10 + rows.len() * 9);
        b.put_u8(1);
        b.put_i64(self.term);
        b.put_u8(self.positions.len() as u8);
        for (id, row) in rows.iter().enumerate() {
            ensure!(
                row.partition == id && row.owner < self.positions.len() && row.epoch >= 0,
                "invalid recovery route"
            );
            b.put_u8(row.owner as u8);
            b.put_i64(row.epoch);
        }
        Ok(b.to_vec())
    }
    fn answer(&self, data: &[u8]) -> Result<RecoveredRoutes> {
        if data == [2] {
            return Err(FenceLost("remote recovery fence lost").into());
        }
        let mut r = Reader(data);
        ensure!(
            r.byte()? == 1
                && r.number()? == self.term
                && r.byte()? as usize == self.positions.len()
                && r.0.len() == self.rows() * 9,
            "invalid recovery receipt"
        );
        let mut rows = Vec::with_capacity(self.rows());
        for partition in 0..self.rows() {
            let owner = r.byte()? as usize;
            let epoch = r.number()?;
            ensure!(
                owner < self.positions.len() && epoch >= 0,
                "invalid recovered route"
            );
            rows.push(PartitionRoute {
                partition,
                owner,
                epoch,
            });
        }
        Ok(RecoveredRoutes(rows))
    }
}

pub struct RecoveredRoutes(Vec<PartitionRoute>);
impl RouteDirectory for RecoveredRoutes {
    async fn directory(&self) -> Result<Vec<PartitionRoute>> {
        Ok(self.0.clone())
    }
}
impl Client {
    pub async fn recover_projection(
        &self,
        q: &Recovery,
        token: Token,
        trace: Uuid,
        budget: Duration,
    ) -> Result<RecoveredRoutes> {
        let opts = RequestOptions::new()
            .metadata(crate::trace_header::encode(RECOVER, trace)?)
            .timeout(budget);
        let data = self.0.request_with_options(q.encode(token)?, opts).await?;
        q.answer(&data)
    }
}
#[test]
fn projection_recovery_requires_a_complete_directory() -> Result<()> {
    let t = Token {
        epoch: Uuid::new_v4(),
        boot: Uuid::new_v4(),
        lease: Uuid::new_v4(),
        generation: 1,
    };
    let q = Recovery {
        term: 7,
        positions: vec![3, 6],
    };
    let wire = q.encode(t)?;
    for n in 0..wire.len() {
        assert!(Recovery::decode(&wire[..n]).is_err());
    }
    assert_eq!(Recovery::decode(&wire)?.1.positions, q.positions);
    let rows: Vec<_> = (0..4096)
        .map(|partition| PartitionRoute {
            partition,
            owner: partition % 2,
            epoch: 4,
        })
        .collect();
    let mut b = q.reply(&rows)?;
    assert_eq!(q.answer(&b)?.0[4095].owner, 1);
    assert!(q.answer(&b[..b.len() - 1]).is_err());
    b[10] = 2;
    assert!(q.answer(&b).is_err());
    b[10] = 0;
    b[8] = 6;
    assert!(q.answer(&b).is_err());
    assert!(q.reply(&rows[..4095]).is_err());
    let one = Recovery {
        term: 7,
        positions: vec![3],
    };
    assert!(one.answer(&one.reply(&[])?)?.0.is_empty());
    Ok(())
}
