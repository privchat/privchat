//! Dedicated Msg → Logic projection channel. The body contains the original
//! WAL image bytes, never SQL, transport metadata or a caller-selected table.
use super::*;
use crate::ports::{FenceLost, RouteWrite};
pub const HEADER: &[u8] = b"PC/logic/projection/1";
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
            (1..=16384).contains(&self.identity.len()) && self.group < 16 && self.term > 0,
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
            group < 16 && term > 0 && count <= 32,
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
