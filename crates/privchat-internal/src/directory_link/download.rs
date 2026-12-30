//! Authenticated issuer lookup. Object metadata is returned only after authorization.
use super::*;
use crate::file_access::{Access, CandidateSource};

pub const HEADER: &[u8] = b"PC/logic/file-download/1";

#[derive(Clone, Copy)]
pub struct Lookup {
    pub user: u64,
    pub file: u64,
}

impl Lookup {
    fn encode(self, token: Token) -> Result<Bytes> {
        ensure!(self.user > 0 && self.file > 0, "invalid download identity");
        let mut b = BytesMut::new();
        put_token(&mut b, token);
        b.put_i64(self.user.try_into()?);
        b.put_i64(self.file.try_into()?);
        Ok(b.freeze())
    }

    pub fn decode(data: &[u8]) -> Result<(Token, Self)> {
        let mut r = Reader(data);
        let token = r.token()?;
        let user = r.number()?;
        let file = r.number()?;
        ensure!(
            user > 0 && file > 0 && r.0.is_empty(),
            "invalid download lookup"
        );
        Ok((
            token,
            Self {
                user: user as u64,
                file: file as u64,
            },
        ))
    }

    pub(super) fn read(self, data: &[u8]) -> Result<Access> {
        let mut r = Reader(data);
        let source = match r.byte()? {
            2 if r.0.is_empty() => return Ok(Access::Missing),
            3 if r.0.is_empty() => return Ok(Access::Denied),
            4 => CandidateSource::ReferenceTable,
            5 => CandidateSource::LegacyBusinessId,
            6 => CandidateSource::PendingUpload,
            _ => bail!("invalid download response"),
        };
        ensure!(r.number()? == i64::try_from(self.user)?, "wrong requester");
        let meta = claim::metadata(r.0)?;
        ensure!(meta.file_id == self.file, "wrong download file");
        ensure!(
            source != CandidateSource::PendingUpload || meta.uploader_id == self.user,
            "wrong pending owner"
        );
        Ok(Access::Allowed(source, Box::new(meta)))
    }
}

pub fn reply(user: u64, result: Access) -> Result<Vec<u8>> {
    match result {
        Access::Missing => Ok(vec![2]),
        Access::Denied => Ok(vec![3]),
        Access::Allowed(source, meta) => {
            let mut b = vec![match source {
                CandidateSource::ReferenceTable => 4,
                CandidateSource::LegacyBusinessId => 5,
                CandidateSource::PendingUpload => 6,
            }];
            b.put_i64(user.try_into()?);
            b.extend_from_slice(&claim::reply(Some(&meta))?);
            Ok(b)
        }
    }
}

impl Client {
    pub(crate) async fn download_access(&self, q: Lookup, t: Token, trace: Uuid) -> Result<Access> {
        let opts = RequestOptions::new()
            .metadata(crate::trace_header::encode(HEADER, trace)?)
            .timeout(DEADLINE / 2);
        let bytes = self.0.request_with_options(q.encode(t)?, opts).await?;
        q.read(&bytes)
    }
}

#[test]
fn download_wire_exact_frame() -> Result<()> {
    let token = Token {
        epoch: Uuid::new_v4(),
        lease: Uuid::new_v4(),
        boot: Uuid::new_v4(),
        generation: 3,
    };
    let q = Lookup { user: 7, file: 19 };
    let frame = q.encode(token)?;
    let (decoded, req) = Lookup::decode(&frame)?;
    assert_eq!(req.encode(decoded)?, frame);
    for end in 0..frame.len() {
        assert!(Lookup::decode(&frame[..end]).is_err());
    }
    let mut bad = frame.to_vec();
    bad.push(1);
    assert!(Lookup::decode(&bad).is_err());
    assert!(matches!(q.read(&[2])?, Access::Missing));
    assert!(matches!(q.read(&[3])?, Access::Denied));
    for bad in [&[0][..], &[2, 1], &[3, 1], &[4], &[7]] {
        assert!(q.read(bad).is_err());
    }
    Ok(())
}
