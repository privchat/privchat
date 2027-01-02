//! Single-use device authorization on the authenticated projection link.
use super::*;
pub const HEADER: &[u8] = b"PC/logic/permit/1";
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSend {
    pub sender: i64,
    pub message: i64,
    pub kind: i16,
    pub pending_head: bool,
    pub device: Uuid,
    pub version: i64,
    pub files: Vec<i64>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Prepare {
        digest: [u8; 32],
        channel: i64,
        rows: Vec<DeviceSend>,
    },
    Bind(Claim),
    Cancel,
    Applied(Claim),
    NotSubmitted(Claim),
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub term: i64,
    pub id: Uuid,
    pub action: Action,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Accepted {
    pub kind: i16,
    pub version: i64,
    pub recipients: Vec<i64>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    Prepared(Vec<Accepted>),
    Reconcile,
    Unavailable,
    Stale(u8),
    Denied(u8, i64),
    InvalidFile(u8, i64),
    Bound,
    Released,
}
fn short(r: &mut Reader<'_>) -> Result<i16> {
    Ok(i16::from_be_bytes(r.take(2)?.try_into()?))
}
fn size(r: &mut Reader<'_>) -> Result<usize> {
    let n = r.byte()?;
    ensure!((1..=2).contains(&n), "bad permit batch");
    Ok(n as usize)
}
impl Request {
    fn tag(&self) -> u8 {
        match self.action {
            Action::Prepare { .. } => 1,
            Action::Bind(_) => 2,
            Action::Cancel => 3,
            Action::Applied(_) => 4,
            Action::NotSubmitted(_) => 5,
        }
    }
    fn identity(&self, b: &mut impl BufMut) {
        b.put_i64(self.term);
        b.put_slice(self.id.as_bytes());
        b.put_u8(self.tag());
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.term > 0 && !self.id.is_nil(),
            "invalid permit identity"
        );
        match &self.action {
            Action::Prepare { channel, rows, .. } => {
                ensure!(
                    *channel > 0
                        && (1..=2).contains(&rows.len())
                        && (rows.len() == 1 || rows[0].message != rows[1].message),
                    "invalid permit rows"
                );
                for row in rows {
                    ensure!(
                        row.sender > 0
                            && row.message > 0
                            && row.version > 0
                            && !row.device.is_nil()
                            && row.files.len() <= 255
                            && row.files.iter().all(|v| *v > 0),
                        "invalid device send"
                    );
                }
            }
            Action::Bind(q) | Action::Applied(q) | Action::NotSubmitted(q) => ensure!(
                q.request == *self.id.as_bytes()
                    && q.writer_term == self.term as u64
                    && q.channel > 0
                    && (1..=2).contains(&q.messages.len())
                    && q.messages.iter().all(|m| m.0 > 0)
                    && (q.messages.len() == 1 || q.messages[0].0 != q.messages[1].0),
                "invalid permit binding"
            ),
            Action::Cancel => {}
        }
        Ok(())
    }
    fn encode(&self, token: Token) -> Result<Bytes> {
        self.validate()?;
        let mut b = BytesMut::new();
        put_token(&mut b, token);
        self.identity(&mut b);
        match &self.action {
            Action::Prepare {
                digest,
                channel,
                rows,
            } => {
                b.put_slice(digest);
                b.put_i64(*channel);
                b.put_u8(rows.len() as u8);
                for row in rows {
                    b.put_i64(row.sender);
                    b.put_i64(row.message);
                    b.put_i16(row.kind);
                    b.put_u8(row.pending_head as u8);
                    b.put_slice(row.device.as_bytes());
                    b.put_i64(row.version);
                    b.put_u8(row.files.len() as u8);
                    for id in &row.files {
                        b.put_i64(*id);
                    }
                }
            }
            Action::Bind(q) | Action::Applied(q) | Action::NotSubmitted(q) => {
                b.put_i64(q.channel);
                b.put_u8(q.messages.len() as u8);
                for (id, h) in &q.messages {
                    b.put_i64(*id);
                    b.put_slice(h);
                }
            }
            Action::Cancel => {}
        }
        Ok(b.freeze())
    }
    pub fn decode(data: &[u8]) -> Result<(Token, Self)> {
        let mut r = Reader(data);
        let token = r.token()?;
        let term = r.number()?;
        let id = r.id()?;
        let tag = r.byte()?;
        let action = match tag {
            1 => {
                let digest = r.take(32)?.try_into()?;
                let channel = r.number()?;
                let mut rows = Vec::new();
                for _ in 0..size(&mut r)? {
                    let sender = r.number()?;
                    let message = r.number()?;
                    let kind = short(&mut r)?;
                    let pending_head = r.flag()?;
                    let device = r.id()?;
                    let version = r.number()?;
                    let files = (0..r.byte()?).map(|_| r.number()).collect::<Result<_>>()?;
                    rows.push(DeviceSend {
                        sender,
                        message,
                        kind,
                        pending_head,
                        device,
                        version,
                        files,
                    });
                }
                Action::Prepare {
                    digest,
                    channel,
                    rows,
                }
            }
            2 | 4 | 5 => {
                let channel = r.number()?;
                let mut messages = Vec::new();
                for _ in 0..size(&mut r)? {
                    messages.push((r.number()?, r.take(32)?.try_into()?));
                }
                let q = Claim {
                    request: *id.as_bytes(),
                    writer_term: term.try_into()?,
                    channel,
                    messages,
                };
                if tag == 2 {
                    Action::Bind(q)
                } else if tag == 5 {
                    Action::NotSubmitted(q)
                } else {
                    Action::Applied(q)
                }
            }
            3 => Action::Cancel,
            _ => bail!("unknown permit operation"),
        };
        ensure!(r.0.is_empty(), "trailing permit bytes");
        let q = Self { term, id, action };
        q.validate()?;
        Ok((token, q))
    }
    pub fn receipt(&self, reply: Reply) -> Result<Vec<u8>> {
        let mut b = vec![1];
        self.identity(&mut b);
        match reply {
            Reply::Prepared(rows) => {
                b.put_u8(1);
                b.put_u8(rows.len().try_into()?);
                for row in rows {
                    b.put_i16(row.kind);
                    b.put_i64(row.version);
                    b.put_u32(row.recipients.len().try_into()?);
                    for id in row.recipients {
                        b.put_i64(id);
                    }
                }
            }
            Reply::Unavailable => b.put_u8(6),
            Reply::Reconcile => b.put_u8(2),
            Reply::Stale(i) => b.extend([3, i]),
            Reply::Denied(i, v) => {
                b.extend([4, i]);
                b.put_i64(v);
            }
            Reply::InvalidFile(i, v) => {
                b.extend([5, i]);
                b.put_i64(v);
            }
            Reply::Bound | Reply::Released => b.put_u8(1),
        }
        ensure!(b.len() <= MAX_RESPONSE, "oversize permit receipt");
        Ok(b)
    }
    fn answer(&self, data: &[u8]) -> Result<Reply> {
        if data == [2] {
            return Err(FenceLost("permit refused").into());
        }
        ensure!(data.len() <= MAX_RESPONSE, "oversize permit receipt");
        let mut r = Reader(data);
        ensure!(
            r.byte()? == 1
                && r.number()? == self.term
                && r.id()? == self.id
                && r.byte()? == self.tag(),
            "wrong permit receipt"
        );
        let code = r.byte()?;
        let reply = match (&self.action, code) {
            (Action::Prepare { rows, .. }, 1) => {
                ensure!(size(&mut r)? == rows.len(), "partial permit");
                let mut accepted = Vec::new();
                for row in rows {
                    let kind = short(&mut r)?;
                    let version = r.number()?;
                    let n = u32::from_be_bytes(r.take(4)?.try_into()?) as usize;
                    ensure!(kind == row.kind && n <= r.0.len() / 8, "bad recipient list");
                    let recipients = (0..n).map(|_| r.number()).collect::<Result<Vec<_>>>()?;
                    ensure!(recipients.contains(&row.sender), "missing sender");
                    accepted.push(Accepted {
                        kind,
                        version,
                        recipients,
                    });
                }
                Reply::Prepared(accepted)
            }
            (Action::Prepare { .. }, 6) => Reply::Unavailable,
            (Action::Prepare { .. } | Action::Bind(_), 2) => Reply::Reconcile,
            (Action::Prepare { rows, .. }, 3..=5) => {
                let i = r.byte()?;
                ensure!((i as usize) < rows.len(), "invalid refusal index");
                match code {
                    3 => Reply::Stale(i),
                    4 => Reply::Denied(i, r.number()?),
                    _ => Reply::InvalidFile(i, r.number()?),
                }
            }
            (Action::Bind(_), 1) => Reply::Bound,
            (Action::Cancel | Action::Applied(_) | Action::NotSubmitted(_), 1) => Reply::Released,
            _ => bail!("invalid permit result"),
        };
        ensure!(r.0.is_empty(), "trailing permit receipt");
        Ok(reply)
    }
}
impl Client {
    pub async fn permit(&self, q: &Request, token: Token, trace: Uuid) -> Result<Reply> {
        let data = self
            .traced_request(HEADER, trace, q.encode(token)?, DEADLINE)
            .await?;
        q.answer(&data)
    }
}

#[test]
fn permit_binds_reply_to_operation_request_and_complete_batch() -> Result<()> {
    let token = Token {
        epoch: Uuid::new_v4(),
        generation: 1,
        lease: Uuid::new_v4(),
        boot: Uuid::new_v4(),
    };
    let id = Uuid::new_v4();
    let row = |message| DeviceSend {
        message,
        device: Uuid::new_v4(),
        sender: 2,
        version: 1,
        kind: 0,
        pending_head: false,
        files: vec![12, 13],
    };
    let mut q = Request {
        term: 3,
        id,
        action: Action::Prepare {
            channel: 4,
            digest: [4; 32],
            rows: vec![row(9), row(10)],
        },
    };
    let accepted = || Accepted {
        kind: 0,
        version: 7,
        recipients: vec![2, 8],
    };
    let receipt = q.receipt(Reply::Prepared(vec![accepted(), accepted()]))?;
    assert_eq!(
        q.answer(&receipt)?,
        Reply::Prepared(vec![accepted(), accepted()])
    );
    assert!(q
        .answer(&q.receipt(Reply::Prepared(vec![accepted()]))?)
        .is_err());
    assert!(q.answer(&q.receipt(Reply::Stale(2))?).is_err());
    for n in 0..receipt.len() {
        assert!(q.answer(&receipt[..n]).is_err());
    }
    let claim = Claim {
        request: *id.as_bytes(),
        writer_term: 3,
        channel: 4,
        messages: vec![(9, [1; 32]), (10, [2; 32])],
    };
    for action in [
        q.action.clone(),
        Action::Bind(claim.clone()),
        Action::Cancel,
        Action::NotSubmitted(claim.clone()),
        Action::Applied(claim),
    ] {
        q.action = action;
        let data = q.encode(token)?;
        assert_eq!(Request::decode(&data)?.1, q);
        for n in 0..data.len() {
            assert!(Request::decode(&data[..n]).is_err());
        }
        let mut extra = data.to_vec();
        extra.push(1);
        assert!(Request::decode(&extra).is_err());
    }
    assert!(q.answer(&receipt).is_err());
    let released = q.receipt(Reply::Released)?;
    q.id = Uuid::new_v4();
    assert!(q.answer(&released).is_err());
    assert!(q.encode(token).is_err());
    Ok(())
}
