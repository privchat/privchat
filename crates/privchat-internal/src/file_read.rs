//! Short-lived Logic authorization to sign a read on a leased File node.
use crate::file_open::{field, take, text, LIMIT};
use anyhow::{ensure, Result};
use bytes::{BufMut, Bytes, BytesMut};
use uuid::Uuid;

pub const HEADER: &[u8] = b"PC/file/read/1";
pub struct Read {
    pub epoch: Uuid,
    pub generation: i64,
    pub node: String,
    pub issued: u64,
    pub source: u32,
    pub scope: [u8; 32],
    pub key: String,
}
impl Read {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.epoch.is_nil() && self.generation > 0 && !self.node.is_empty() && self.issued > 0,
            "invalid read lease"
        );
        ensure!(
            !self.key.chars().any(char::is_control)
                && !self.key.contains('\\')
                && !self.key.split('/').any(|s| matches!(s, "" | "." | "..")),
            "invalid read key"
        );
        Ok(())
    }
    pub fn encode(&self) -> Result<Bytes> {
        self.validate()?;
        let mut b = BytesMut::new();
        b.extend_from_slice(self.epoch.as_bytes());
        b.put_i64(self.generation);
        b.put_u64(self.issued);
        b.put_u32(self.source);
        b.extend_from_slice(&self.scope);
        field(&mut b, &self.node)?;
        field(&mut b, &self.key)?;
        Ok(b.freeze())
    }
    pub fn decode(mut b: &[u8]) -> Result<Self> {
        ensure!(b.len() <= LIMIT, "oversize read");
        let cmd = Self {
            epoch: Uuid::from_slice(take(&mut b, 16)?)?,
            generation: i64::from_be_bytes(take(&mut b, 8)?.try_into()?),
            issued: u64::from_be_bytes(take(&mut b, 8)?.try_into()?),
            source: u32::from_be_bytes(take(&mut b, 4)?.try_into()?),
            scope: take(&mut b, 32)?.try_into()?,
            node: text(&mut b)?,
            key: text(&mut b)?,
        };
        ensure!(b.is_empty(), "trailing read data");
        cmd.validate()?;
        Ok(cmd)
    }
    pub fn check(&self, node: &str, scope: [u8; 32], now: u64) -> Result<()> {
        ensure!(
            self.node == node && self.scope == scope && self.issued.abs_diff(now) <= 30,
            "stale or misplaced read"
        );
        Ok(())
    }
}

pub fn reply(url: &str, expires: i64) -> Result<Vec<u8>> {
    ensure!(url.len() + 8 <= LIMIT, "oversize File response");
    let mut b = expires.to_be_bytes().to_vec();
    b.extend_from_slice(url.as_bytes());
    Ok(b)
}
/// Private volumes use their own bearer format. Bind the reply to the
/// exact configured origin, object and expiry, independently of S3.
pub fn parse_node_reply(mut b: &[u8], now: i64, base: &str, key: &str) -> Result<(String, i64)> {
    ensure!(b.len() <= LIMIT, "oversize File response");
    let expires = i64::from_be_bytes(take(&mut b, 8)?.try_into()?);
    ensure!(
        expires > now && expires <= now.saturating_add(930),
        "invalid File expiry"
    );
    let raw = std::str::from_utf8(b)?;
    let prefix = format!(
        "{}/{key}?expires={expires}&sig=",
        base.trim_end_matches('/')
    );
    let tag = raw
        .strip_prefix(&prefix)
        .ok_or_else(|| anyhow::anyhow!("wrong File origin"))?;
    ensure!(
        base.starts_with("https://")
            && tag.len() == 64
            && tag.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid File URL"
    );
    Ok((raw.to_owned(), expires))
}

pub fn parse_reply(mut b: &[u8], now: i64) -> Result<(String, i64)> {
    ensure!(b.len() <= LIMIT, "oversize File response");
    let expires = i64::from_be_bytes(take(&mut b, 8)?.try_into()?);
    ensure!(
        expires > now && expires <= now.saturating_add(930),
        "invalid File expiry"
    );
    let raw = std::str::from_utf8(b)?;
    let url = url::Url::parse(raw)?;
    ensure!(
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url
                .query_pairs()
                .any(|(k, v)| k == "X-Amz-Signature" && !v.is_empty())
            && url
                .query_pairs()
                .any(|(k, v)| k == "X-Amz-Expires" && v == "900"),
        "invalid File response"
    );
    Ok((raw.to_owned(), expires))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn command_is_bounded_and_scope_bound() {
        let mut r = Read {
            epoch: Uuid::new_v4(),
            generation: 2,
            node: "file-a".into(),
            issued: 100,
            source: 5,
            scope: [1; 32],
            key: "files/a".into(),
        };
        let b = r.encode().unwrap();
        for n in 0..b.len() {
            assert!(Read::decode(&b[..n]).is_err());
        }
        let q = Read::decode(&b).unwrap();
        assert_eq!(q.encode().unwrap(), b);
        assert!(q.check("file-a", [1; 32], 130).is_ok());
        assert!(q.check("file-b", [1; 32], 100).is_err());
        assert!(q.check("file-a", [2; 32], 100).is_err());
        assert!(q.check("file-a", [1; 32], 131).is_err());
        let mut bad = b.to_vec();
        bad.push(0);
        assert!(Read::decode(&bad).is_err());
        for key in ["", "../a", "a//b", "a/./b", "/a", "a\\b", "a\0"] {
            r.key = key.into();
            assert!(r.encode().is_err());
        }
    }
    #[test]
    fn rejects_failure_plaintext_and_expired_replies() {
        let url = "https://objects.example.org/a?X-Amz-Signature=abc&X-Amz-Expires=900";
        let b = reply(url, 1000).unwrap();
        assert_eq!(parse_reply(&b, 100).unwrap(), (url.to_owned(), 1000));
        assert!(parse_reply(&b, 1000).is_err());
        assert!(parse_reply(&[0], 100).is_err());
        for s in [
            "https://objects.example.org/a",
            &url.replace("https:", "http:"),
            &url.replace("900", "999"),
        ] {
            assert!(parse_reply(&reply(s, 1000).unwrap(), 100).is_err());
        }
    }
}
