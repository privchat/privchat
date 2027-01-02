//! Fixed identity for a node-owned upload. No bearer or site key crosses this link.
use super::*;
use crate::file_open::{field, take, text, NewSession};

pub const HEADER: &[u8] = b"PC/logic/file-publish/1";
pub const RETIRE: &[u8] = b"PC/logic/file-retire/1";
pub const LIMIT: usize = 12 * 1024;
pub struct Reservation {
    pub upload: [u8; 16],
    pub source: u32,
    pub input: NewSession,
}
impl Reservation {
    pub fn encode(&self) -> Result<Bytes> {
        let i = &self.input;
        ensure!(
            i.s3.is_none()
                && i.total_size > i.plaintext_size
                && self.source <= i32::MAX as u32
                && i.reserved_file_id > 0
                && i.uploader_id > 0,
            "invalid upload reservation"
        );
        let mut b = BytesMut::with_capacity(256);
        b.put_slice(&self.upload);
        b.put_u32(self.source);
        for n in [
            i.reserved_file_id,
            i.uploader_id,
            i.total_size,
            i.plaintext_size,
        ] {
            b.put_i64(i64::try_from(n)?);
        }
        b.put_u8(i.format_version);
        b.put_u8(i.encryption_key_id);
        b.put_u32(i.chunk_plain_size);
        let mut digest = [0; 32];
        hex::decode_to_slice(&i.plaintext_sha256, &mut digest)?;
        b.put_slice(&digest);
        for v in [&i.file_type, &i.business_type, &i.filename, &i.mime_type] {
            field(&mut b, v)?;
        }
        crate::file_open::put_mode(&mut b, &i.transport)?;
        ensure!(b.len() <= 8192, "oversized grant");
        Ok(b.freeze())
    }
    pub(super) fn decode(data: &[u8]) -> Result<Self> {
        let mut r = Reader(data);
        let upload = r.take(16)?.try_into()?;
        let source = u32::from_be_bytes(r.take(4)?.try_into()?);
        let input = NewSession {
            reserved_file_id: r.number()?.try_into()?,
            uploader_id: r.number()?.try_into()?,
            total_size: r.number()?.try_into()?,
            plaintext_size: r.number()?.try_into()?,
            format_version: r.byte()?,
            encryption_key_id: r.byte()?,
            chunk_plain_size: u32::from_be_bytes(r.take(4)?.try_into()?),
            plaintext_sha256: hex::encode(r.take(32)?),
            file_type: text(&mut r.0)?,
            business_type: text(&mut r.0)?,
            filename: text(&mut r.0)?,
            mime_type: text(&mut r.0)?,
            transport: crate::file_open::mode_tail(&mut r.0)?,
            s3: None,
        };
        let value = Self {
            upload,
            source,
            input,
        };
        ensure!(
            r.0.is_empty() && value.encode()?.as_ref() == data,
            "bad reservation"
        );
        Ok(value)
    }
    pub fn path(&self, seal: Option<&[u8; 32]>) -> Result<String> {
        let dir = match self.input.file_type.as_str() {
            "image" => "images",
            "voice" => "voices",
            "video" => "videos",
            "other" => "others",
            _ => "files",
        };
        let hash = if self.input.transport == crate::file_open::S3 {
            let mut digest = [0; 32];
            hex::decode_to_slice(&self.input.plaintext_sha256, &mut digest)?;
            hex::encode(digest)
        } else {
            ensure!(crate::file_open::proxy_mode(&self.input.transport), "unknown transport");
            hex::encode(seal.ok_or_else(|| anyhow::anyhow!("missing proxy seal"))?)
        };
        Ok(format!(
            "{dir}/{}/{}/{}-{}.bin",
            &hash[..2],
            &hash[2..4],
            hash,
            self.input.reserved_file_id
        ))
    }
}

pub struct Commit {
    pub sealed: [u8; 32],
    pub business_id: Option<String>,
}
pub struct Outcome {
    pub sealed: [u8; 32],
    pub source: u32,
    pub path: String,
    pub uploaded_at: u64,
}
impl Outcome {
    pub fn encode(&self) -> Result<Bytes> {
        let mut b = BytesMut::new();
        b.put_u8(1);
        b.put_slice(&self.sealed);
        b.put_u32(self.source);
        b.put_u64(self.uploaded_at);
        field(&mut b, &self.path)?;
        Ok(b.freeze())
    }
    fn decode(mut data: &[u8]) -> Result<Option<Self>> {
        if data == [2] {
            return Ok(None);
        }
        ensure!(take(&mut data, 1)? == [1], "publication rejected");
        let sealed = take(&mut data, 32)?.try_into()?;
        let source = u32::from_be_bytes(take(&mut data, 4)?.try_into()?);
        let uploaded_at = u64::from_be_bytes(take(&mut data, 8)?.try_into()?);
        let path = text(&mut data)?;
        ensure!(
            data.is_empty() && !path.is_empty() && uploaded_at > 0,
            "bad publication result"
        );
        Ok(Some(Self {
            sealed,
            source,
            path,
            uploaded_at,
        }))
    }
}
fn encode(token: Token, q: &Reservation, commit: Option<&Commit>) -> Result<Bytes> {
    let identity = q.encode()?;
    let mut b = BytesMut::new();
    put_token(&mut b, token);
    b.put_u16(identity.len() as u16);
    b.put_slice(&identity);
    match commit {
        None => b.put_u8(0),
        Some(c) => {
            b.put_u8(1);
            b.put_slice(&c.sealed);
            b.put_u8(c.business_id.is_some() as u8);
            if let Some(id) = &c.business_id {
                field(&mut b, id)?;
            }
        }
    }
    Ok(b.freeze())
}
pub fn decode(data: &[u8]) -> Result<(Token, Reservation, Option<Commit>)> {
    ensure!(data.len() <= LIMIT, "oversized publication");
    let mut r = Reader(data);
    let token = r.token()?;
    let n = u16::from_be_bytes(r.take(2)?.try_into()?) as usize;
    let q = Reservation::decode(r.take(n)?)?;
    let commit = if r.flag()? {
        Some(Commit {
            sealed: r.take(32)?.try_into()?,
            business_id: if r.flag()? {
                Some(text(&mut r.0)?)
            } else {
                None
            },
        })
    } else {
        None
    };
    ensure!(r.0.is_empty(), "trailing publication data");
    Ok((token, q, commit))
}
pub fn decode_retirement(data: &[u8]) -> Result<(Token, Reservation, i64)> {
    ensure!((8..=LIMIT).contains(&data.len()), "invalid retirement length");
    let (frame, expiry) = data.split_at(data.len() - 8);
    let (token, query, commit) = decode(frame)?;
    let expires = i64::from_be_bytes(expiry.try_into()?);
    ensure!(commit.is_none() && expires > 0 && query.input.transport == crate::file_open::S3,
        "invalid retirement query");
    Ok((token, query, expires))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Retirement {
    Referenced,
    Unreferenced,
}

impl Client {
    pub(crate) async fn retire_s3(&self, q: &Reservation, expires: i64, token: Token, trace: Uuid) -> Result<Retirement> {
        let mut request = encode(token, q, None)?.to_vec();
        request.extend_from_slice(&expires.to_be_bytes());
        let reply = self.traced_request(RETIRE, trace, request.into(), DEADLINE / 2).await?;
        match &reply[..] {
            [1] => Ok(Retirement::Referenced),
            [2] => Ok(Retirement::Unreferenced),
            _ => anyhow::bail!("retirement not confirmed"),
        }
    }

    pub(crate) async fn publish(
        &self,
        q: &Reservation,
        commit: Option<&Commit>,
        token: Token,
        trace: Uuid,
    ) -> Result<Option<Outcome>> {
        let data = self.traced_request(HEADER, trace, encode(token, q, commit)?, DEADLINE / 2).await?;
        let result = Outcome::decode(&data)?;
        ensure!(
            result.is_some() || commit.is_none(),
            "missing commit receipt"
        );
        Ok(result)
    }
}

#[test]
fn publish_wire_requires_exact_frames() {
    let t = Token {
        epoch: Uuid::new_v4(),
        lease: Uuid::new_v4(),
        boot: Uuid::new_v4(),
        generation: 1,
    };
    let q = Reservation {
        upload: [1; 16],
        source: 0,
        input: NewSession {
            reserved_file_id: 42,
            uploader_id: 7,
            total_size: 95,
            plaintext_size: 12,
            format_version: 1,
            encryption_key_id: 2,
            chunk_plain_size: 65536,
            plaintext_sha256: "aa".repeat(32),
            file_type: "file".into(),
            business_type: "message".into(),
            filename: "a".into(),
            mime_type: "application/octet-stream".into(),
            transport: "proxy_offset_v1".into(),
            s3: None,
        },
    };
    let c = Commit {
        sealed: [9; 32],
        business_id: Some("order".into()),
    };
    for action in [None, Some(&c)] {
        let frame = encode(t, &q, action).unwrap();
        let (token, reservation, commit) = decode(&frame).unwrap();
        assert_eq!(encode(token, &reservation, commit.as_ref()).unwrap(), frame);
        for end in 0..frame.len() {
            assert!(decode(&frame[..end]).is_err());
        }
        let mut bad = frame.to_vec();
        bad.push(0);
        assert!(decode(&bad).is_err());
    }
    let mut bad = encode(t, &q, None).unwrap().to_vec();
    *bad.last_mut().unwrap() = 2;
    assert!(decode(&bad).is_err());
    assert!(Outcome::decode(&[2, 0]).is_err());
    assert!(q.path(None).is_err());
    let proxy = q.encode().unwrap();
    let mut direct = q;
    direct.input.transport = crate::file_open::S3.into();
    let wire = direct.encode().unwrap();
    assert_eq!(&wire[..wire.len()-1], proxy.as_ref());
    assert_eq!(wire.last(), Some(&b'S'));
    let decoded = Reservation::decode(&wire).unwrap();
    assert_eq!(decoded.input.transport, crate::file_open::S3);
    assert_eq!(decoded.path(None).unwrap(), decoded.path(Some(&c.sealed)).unwrap());
    for (commit, expiry) in [(None, 1i64), (Some(&c), 1), (None, 0)] {
        let mut request = encode(t, &direct, commit).unwrap().to_vec();
        request.extend_from_slice(&expiry.to_be_bytes());
        assert_eq!(decode_retirement(&request).is_ok(), commit.is_none() && expiry > 0);
        request.pop();
        assert!(decode_retirement(&request).is_err());
    }
    let mut extra = wire.to_vec();
    extra.push(b'W');
    assert!(Reservation::decode(&extra).is_err());
}
