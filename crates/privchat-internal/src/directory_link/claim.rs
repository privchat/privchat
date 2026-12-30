//! The authenticated issuer sends a token digest, never a bearer.
use super::*;
use crate::file_open::{field, text};
use crate::file_upload::{AttachmentObject, FileMetadata, FileType};

pub const HEADER: &[u8] = b"PC/logic/file-claim/1";
const LIMIT: usize = 16 * 1024;

pub struct Claim {
    pub user: u64,
    pub key: [u8; 32],
    pub create: Option<Reference>,
}
pub struct Reference {
    pub digest: [u8; 32],
    pub filename: String,
    pub kind: FileType,
    pub mime: String,
    pub business: String,
}

fn kind(r: &mut Reader<'_>) -> Result<FileType> {
    FileType::from_str(&text(&mut r.0)?).ok_or_else(|| anyhow::anyhow!("bad attachment type"))
}
fn positive(r: &mut Reader<'_>) -> Result<u64> {
    let value = r.number()?;
    ensure!(value > 0, "invalid attachment identifier");
    Ok(value as u64)
}
impl Claim {
    fn encode(&self, t: Token) -> Result<Bytes> {
        let mut b = BytesMut::new();
        put_token(&mut b, t);
        ensure!(self.user > 0, "invalid user");
        b.put_i64(self.user.try_into()?);
        b.put_slice(&self.key);
        b.put_u8(self.create.is_some() as u8);
        if let Some(c) = &self.create {
            b.put_slice(&c.digest);
            for v in [c.kind.as_str(), &c.filename, &c.mime, &c.business] {
                field(&mut b, v)?;
            }
        }
        Ok(b.freeze())
    }
    pub fn decode(bytes: &[u8]) -> Result<(Token, Self)> {
        ensure!(bytes.len() <= publish::LIMIT, "oversized claim");
        let mut r = Reader(bytes);
        let token = r.token()?;
        let user = positive(&mut r)?;
        let key = r.take(32)?.try_into()?;
        let create = if r.flag()? {
            Some(Reference {
                digest: r.take(32)?.try_into()?,
                kind: kind(&mut r)?,
                filename: text(&mut r.0)?,
                mime: text(&mut r.0)?,
                business: text(&mut r.0)?,
            })
        } else {
            None
        };
        ensure!(r.0.is_empty(), "trailing claim bytes");
        Ok((token, Self { user, key, create }))
    }
}

pub fn reply(m: Option<&FileMetadata>) -> Result<Vec<u8>> {
    let Some(m) = m else { return Ok(vec![2]) };
    let o = &m.object;
    let mut b = BytesMut::new();
    b.put_u8(1);
    for n in [
        m.uploader_id,
        m.file_id,
        o.object_id,
        m.uploaded_at,
        o.plaintext_size,
        o.sealed_size,
    ] {
        b.put_i64(n.try_into()?);
    }
    b.put_u32(o.storage_source_id);
    b.put_u8(o.format_version);
    b.put_u8(o.encryption_key_id);
    for hash in [&o.plaintext_sha256, &o.sealed_sha256] {
        let mut bytes = [0; 32];
        hex::decode_to_slice(hash, &mut bytes)?;
        b.put_slice(&bytes);
    }
    for v in [
        m.file_type.as_str(),
        &m.original_filename,
        &m.mime_type,
        &o.file_path,
    ] {
        field(&mut b, v)?;
    }
    for v in [&m.business_type, &m.business_id, &m.uploader_ip] {
        b.put_u8(v.is_some() as u8);
        if let Some(s) = v {
            field(&mut b, s)?;
        }
    }
    for n in [
        m.original_size,
        m.width.map(u64::from),
        m.height.map(u64::from),
    ] {
        b.put_u8(n.is_some() as u8);
        if let Some(n) = n {
            b.put_i64(n.try_into()?);
        }
    }
    ensure!(b.len() <= LIMIT, "oversized claim reply");
    Ok(b.to_vec())
}

fn optional_text(r: &mut Reader<'_>) -> Result<Option<String>> {
    r.flag()?.then(|| text(&mut r.0)).transpose()
}
fn optional_number(r: &mut Reader<'_>) -> Result<Option<u64>> {
    if r.flag()? {
        Ok(Some(r.number()?.try_into()?))
    } else {
        Ok(None)
    }
}
fn read_reply(q: &Claim, data: &[u8]) -> Result<Option<FileMetadata>> {
    if data == [2] {
        return Ok(None);
    }
    let m = metadata(data)?;
    ensure!(m.uploader_id == q.user, "wrong claim owner");
    if let Some(c) = &q.create {
        ensure!(
            hex::encode(c.digest) == m.object.plaintext_sha256,
            "wrong claim object"
        );
    }
    Ok(Some(m))
}

pub(super) fn metadata(data: &[u8]) -> Result<FileMetadata> {
    ensure!(data.len() <= LIMIT, "oversized metadata response");
    let mut r = Reader(data);
    ensure!(r.byte()? == 1, "claim unavailable");
    let uploader_id = positive(&mut r)?;

    let file_id = positive(&mut r)?;
    let object_id = positive(&mut r)?;
    let uploaded_at = r.number()?.try_into()?;
    let plaintext_size = r.number()?.try_into()?;
    let sealed_size = r.number()?.try_into()?;
    let storage_source_id = u32::from_be_bytes(r.take(4)?.try_into()?);
    let format_version = r.byte()?;
    let encryption_key_id = r.byte()?;
    let digest = r.take(32)?;

    let plaintext_sha256 = hex::encode(digest);
    let sealed_sha256 = hex::encode(r.take(32)?);
    let file_type = kind(&mut r)?;
    let original_filename = text(&mut r.0)?;
    let mime_type = text(&mut r.0)?;
    let file_path = text(&mut r.0)?;
    let business_type = optional_text(&mut r)?;
    let business_id = optional_text(&mut r)?;
    let uploader_ip = optional_text(&mut r)?;
    let original_size = optional_number(&mut r)?;
    let width = optional_number(&mut r)?.map(u32::try_from).transpose()?;
    let height = optional_number(&mut r)?.map(u32::try_from).transpose()?;
    ensure!(r.0.is_empty(), "trailing claim response");
    Ok(FileMetadata {
        file_id,
        original_filename,
        original_size,
        file_type,
        mime_type,
        uploader_id,
        uploader_ip,
        uploaded_at,
        width,
        height,
        business_type,
        business_id,
        object: AttachmentObject {
            object_id,
            plaintext_sha256,
            plaintext_size,
            sealed_sha256,
            sealed_size,
            file_path,
            storage_source_id,
            format_version,
            encryption_key_id,
        },
    })
}

impl Client {
    pub(crate) async fn claim_file(
        &self,
        q: &Claim,
        t: Token,
        trace: Uuid,
    ) -> Result<Option<FileMetadata>> {
        let opts = RequestOptions::new()
            .metadata(crate::trace_header::encode(HEADER, trace)?)
            .timeout(DEADLINE / 2);
        let bytes = self.0.request_with_options(q.encode(t)?, opts).await?;
        read_reply(q, &bytes)
    }
}

#[test]
fn claim_wire_checks_boundaries_identity_and_roundtrip() -> Result<()> {
    let token = Token {
        epoch: Uuid::new_v4(),
        boot: Uuid::new_v4(),
        lease: Uuid::new_v4(),
        generation: 2,
    };
    let mut q = Claim {
        user: 7,
        key: [3; 32],
        create: None,
    };
    let lookup = q.encode(token)?;
    assert!(Claim::decode(&lookup)?.1.create.is_none());
    q.create = Some(Reference {
        digest: [1; 32],
        filename: "新文件".into(),
        kind: FileType::File,
        mime: "text/plain".into(),
        business: "message".into(),
    });
    let req = q.encode(token)?;
    let (t, decoded) = Claim::decode(&req)?;
    assert_eq!(decoded.encode(t)?, req);
    for end in 0..req.len() {
        assert!(Claim::decode(&req[..end]).is_err());
    }
    let mut bad = req.to_vec();
    bad.push(1);
    assert!(Claim::decode(&bad).is_err());
    let row = FileMetadata {
        file_id: 19,
        original_filename: "新文件".into(),
        original_size: None,
        file_type: FileType::File,
        mime_type: "text/plain".into(),
        uploader_id: 7,
        uploader_ip: None,
        uploaded_at: 5678,
        width: Some(10),
        height: None,
        business_type: Some("message".into()),
        business_id: None,
        object: AttachmentObject {
            object_id: 13,
            plaintext_sha256: "01".repeat(32),
            plaintext_size: 45,
            sealed_sha256: "ab".repeat(32),
            sealed_size: 113,
            file_path: "files/test".into(),
            storage_source_id: 17,
            format_version: 1,
            encryption_key_id: 1,
        },
    };
    use super::download::{reply as download_reply, Lookup};
    use crate::file_access::{Access, CandidateSource};
    let lookup = Lookup { user: 8, file: 19 };
    let allowed = |source| download_reply(8, Access::Allowed(source, Box::new(row.clone())));
    let access = allowed(CandidateSource::ReferenceTable)?;
    assert!(matches!(lookup.read(&access)?, Access::Allowed(..)));
    for end in 0..access.len() {
        assert!(lookup.read(&access[..end]).is_err());
    }
    assert!(Lookup { user: 9, ..lookup }.read(&access).is_err());
    assert!(Lookup { file: 20, ..lookup }.read(&access).is_err());
    assert!(lookup
        .read(&allowed(CandidateSource::PendingUpload)?)
        .is_err());
    let bytes = reply(Some(&row))?;
    assert_eq!(reply(read_reply(&q, &bytes)?.as_ref())?, bytes);
    assert!(read_reply(&q, &[2])?.is_none());
    for end in 0..bytes.len() {
        assert!(read_reply(&q, &bytes[..end]).is_err());
    }
    let mut bad = bytes.clone();
    bad.push(0);
    assert!(read_reply(&q, &bad).is_err());
    q.user = 8;
    assert!(read_reply(&q, &bytes).is_err());
    q.user = 7;
    q.create.as_mut().unwrap().digest = [0; 32];
    assert!(read_reply(&q, &bytes).is_err());
    Ok(())
}
