//! Token issuance carries the immutable reservation, never the bearer or site key.
use super::{publish::Reservation, *};
pub const HEADER: &[u8] = b"PC/logic/file-issue/1";
pub const ISSUER: i64 = 8;

#[derive(Clone, Copy)]
pub enum Request<'a> {
    Exists([u8; 32]),
    Reserve { digest: [u8; 32], force: bool },
    Callback {
        user: i64,
        file: i64,
        digest: [u8; 32],
    },
    Grant {
        node: &'a str,
        generation: i64,
        expiry: i64,
        callback: [u8; 32],
        reservation: &'a Reservation,
    },
}
pub enum Command<'a> {
    Exists([u8; 32]),
    Reserve { digest: [u8; 32], force: bool },
    Callback {
        user: i64,
        file: i64,
        digest: [u8; 32],
    },
    Grant {
        node: &'a str,
        generation: i64,
        expiry: i64,
        callback: [u8; 32],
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
            Self::Reserve { digest, force } => {
                b.put_u8(6);
                b.put_u8(u8::from(force));
                b.put_slice(&digest);
            }
            Self::Callback { user, file, digest } => {
                ensure!(user > 0 && file > 0, "invalid callback identity");
                b.put_u8(5);
                b.put_i64(user);
                b.put_i64(file);
                b.put_slice(&digest);
            }
            Self::Grant {
                callback,
                node,
                generation,
                expiry,
                reservation,
            } => {
                ensure!(
                    (1..=128).contains(&node.len()) && generation > 0 && expiry > 0,
                    "invalid File owner"
                );
                b.put_u8(4);
                b.put_slice(&callback);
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
        6 => {
            let force = r.byte()?;
            ensure!(force <= 1, "invalid upload force flag");
            Command::Reserve { digest: r.take(32)?.try_into()?, force: force == 1 }
        }
        5 => {
            let user = r.number()?;
            let file = r.number()?;
            ensure!(user > 0 && file > 0, "invalid callback identity");
            Command::Callback {
                user,
                file,
                digest: r.take(32)?.try_into()?,
            }
        }
        4 => {
            let callback = r.take(32)?.try_into()?;
            let node = r.text()?;
            let generation = r.number()?;
            let expiry = r.number()?;
            ensure!(generation > 0 && expiry > 0, "invalid owner binding");
            let reservation = Reservation::decode(r.0)?;
            return Ok((
                token,
                Command::Grant {
                    callback,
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
        let data = self.traced_request(HEADER, trace, q.encode(token)?, DEADLINE / 2).await?;
        if data.as_ref() == [0] {
            return Ok(None);
        }
        let value = i64::from_be_bytes(data.as_ref().try_into()?);
        ensure!(
            match q {
                Request::Exists(_) | Request::Callback { .. } => matches!(value, 0 | 1),
                Request::Reserve { force, .. } => value > 0 || (!force && value == 0),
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
        callback: [9; 32],
        node: "file-2",
        generation,
        expiry: 99,
        reservation: &reservation,
    };
    for q in [
        Request::Reserve { digest: [2; 32], force: false },
        Request::Reserve { digest: [3; 32], force: true },
        Request::Exists([7; 32]),
        grant(2),
        Request::Callback {
            user: 5,
            file: 7,
            digest: [8; 32],
        },
    ] {
        let frame = q.encode(t)?;
        let (token, cmd) = decode(&frame)?;
        assert!(token == t);
        match (q, cmd) {
            (
                Request::Callback { .. },
                Command::Callback {
                    user: 5,
                    file: 7,
                    digest,
                },
            ) => assert_eq!(digest, [8; 32]),
            (Request::Reserve { digest, force }, Command::Reserve { digest: actual, force: flag }) => {
                assert_eq!((digest, force), (actual, flag));
                let mut bad = frame.to_vec();
                let flag_offset = bad.len() - 33;
                bad[flag_offset] = 2;
                assert!(decode(&bad).is_err());
                bad.truncate(flag_offset);
                *bad.last_mut().unwrap() = 2;
                assert!(decode(&bad).is_err());
            }
            (Request::Exists(a), Command::Exists(b)) => assert_eq!(a, b),
            (
                Request::Grant { .. },
                Command::Grant {
                    node: "file-2",
                    generation: 2,
                    expiry: 99,
                    callback,
                    reservation: r,
                },
            ) => {
                assert_eq!(callback, [9; 32]);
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
    // A pre-migration issuer sent tag 3 without a callback digest.
    let mut prefix = BytesMut::new();
    put_token(&mut prefix, t);
    let modern = grant(2).encode(t)?;
    let body = prefix.len() + 1 + 32;
    prefix.put_u8(3);
    prefix.put_slice(&modern[body..]);
    assert!(decode(&prefix).is_err(), "digest-free grants must be refused");
    assert!(Request::Callback { user: 0, file: 1, digest: [8; 32] }.encode(t).is_err());
    assert!(grant(0).encode(t).is_err());
    Ok(())
}
