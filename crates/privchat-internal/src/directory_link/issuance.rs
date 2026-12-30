//! Token issuance carries the immutable reservation, never the bearer or site key.
use super::{publish::Reservation, *};
pub const HEADER: &[u8] = b"PC/logic/file-issue/1";
pub const ISSUER: i64 = 8;

#[derive(Clone, Copy)]
pub enum Request<'a> {
    Exists([u8; 32]),
    Allocate,
    Grant {
        node: &'a str,
        generation: i64,
        expiry: i64,
        reservation: &'a Reservation,
    },
}
pub enum Command<'a> {
    Exists([u8; 32]),
    Allocate,
    Grant {
        node: &'a str,
        generation: i64,
        expiry: i64,
        reservation: Reservation,
    },
}
impl Request<'_> {
    fn encode(self, token: Token) -> Result<Bytes> {
        let mut b = BytesMut::new();
        put_token(&mut b, token);
        match self {
            Self::Exists(hash) => {
                b.put_u8(1);
                b.put_slice(&hash);
            }
            Self::Allocate => b.put_u8(2),
            Self::Grant {
                node,
                generation,
                expiry,
                reservation,
            } => {
                ensure!(
                    (1..=128).contains(&node.len()) && generation > 0 && expiry > 0,
                    "invalid File owner"
                );
                b.put_u8(3);
                b.put_u8(node.len() as u8);
                b.put_slice(node.as_bytes());
                b.put_i64(generation);
                b.put_i64(expiry);
                b.put_slice(&reservation.encode()?);
            }
        }
        Ok(b.freeze())
    }
}

pub fn decode(data: &[u8]) -> Result<(Token, Command<'_>)> {
    ensure!(data.len() <= publish::LIMIT, "oversized issuance request");
    let mut r = Reader(data);
    let token = r.token()?;
    let cmd = match r.byte()? {
        1 => Command::Exists(r.take(32)?.try_into()?),
        2 => Command::Allocate,
        3 => {
            let node = r.text()?;
            let generation = r.number()?;
            let expiry = r.number()?;
            ensure!(generation > 0 && expiry > 0, "invalid owner binding");
            let reservation = Reservation::decode(r.0)?;
            return Ok((
                token,
                Command::Grant {
                    node,
                    generation,
                    expiry,
                    reservation,
                },
            ));
        }
        _ => bail!("unknown issuance operation"),
    };
    ensure!(r.0.is_empty(), "trailing issuance data");
    Ok((token, cmd))
}

impl Client {
    pub(crate) async fn issue_file(
        &self,
        q: Request<'_>,
        token: Token,
        trace: Uuid,
    ) -> Result<Option<i64>> {
        let opts = RequestOptions::new()
            .metadata(crate::trace_header::encode(HEADER, trace)?)
            .timeout(DEADLINE / 2);
        let data = self.0.request_with_options(q.encode(token)?, opts).await?;
        if data.as_ref() == [0] {
            return Ok(None);
        }
        let value = i64::from_be_bytes(data.as_ref().try_into()?);
        ensure!(
            match q {
                Request::Exists(_) => matches!(value, 0 | 1),
                Request::Allocate => value > 0,
                Request::Grant { reservation, .. } =>
                    value > 0 && value as u64 == reservation.input.reserved_file_id,
            },
            "invalid issuance reply"
        );
        Ok(Some(value))
    }
}

#[test]
fn issuance_requires_exact_frames_and_live_identity_fields() -> Result<()> {
    use crate::file_open::NewSession;
    let t = Token {
        epoch: Uuid::new_v4(),
        lease: Uuid::new_v4(),
        boot: Uuid::new_v4(),
        generation: 1,
    };
    let reservation = Reservation {
        upload: [3; 16],
        source: 17,
        input: NewSession {
            uploader_id: 2,
            reserved_file_id: 9,
            plaintext_sha256: "12".repeat(32),
            total_size: 80,
            plaintext_size: 10,
            format_version: 1,
            encryption_key_id: 1,
            chunk_plain_size: 65536,
            file_type: "file".into(),
            business_type: "message".into(),
            filename: "test".into(),
            mime_type: "application/octet-stream".into(),
            transport: "proxy_offset_v1".into(),
            s3: None,
        },
    };
    let grant = |generation| Request::Grant {
        node: "file-2",
        generation,
        expiry: 99,
        reservation: &reservation,
    };
    for q in [Request::Allocate, Request::Exists([7; 32]), grant(2)] {
        let frame = q.encode(t)?;
        let (token, cmd) = decode(&frame)?;
        assert!(token == t);
        match (q, cmd) {
            (Request::Allocate, Command::Allocate) => {}
            (Request::Exists(a), Command::Exists(b)) => assert_eq!(a, b),
            (
                Request::Grant { .. },
                Command::Grant {
                    node: "file-2",
                    generation: 2,
                    expiry: 99,
                    reservation: r,
                },
            ) => {
                assert_eq!(r.encode()?, reservation.encode()?);
            }
            _ => panic!("wrong command"),
        }
        for end in 0..frame.len() {
            assert!(decode(&frame[..end]).is_err());
        }
        let mut extra = frame.to_vec();
        extra.push(0);
        assert!(decode(&extra).is_err());
        let mut invalid = frame.to_vec();
        invalid[..16].fill(0);
        assert!(decode(&invalid).is_err());
    }
    assert!(grant(0).encode(t).is_err());
    Ok(())
}
