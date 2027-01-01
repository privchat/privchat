//! Trace metadata belongs exclusively to the msgtrans extension header.
//! PCFH uses the same TLV inside its existing ordered field set.
use anyhow::{ensure, Result};
use bytes::{Bytes, BytesMut};
use uuid::Uuid;

pub const FIELD: u8 = 0x0a;
const TAG: [u8; 3] = [FIELD, 0, 16];

/// Attach a single trace TLV to an authenticated control channel selector.
pub fn encode(selector: &[u8], trace: Uuid) -> Result<Bytes> {
    ensure!(
        !trace.is_nil() && selector.len() <= 1024 - 19,
        "invalid trace header"
    );
    let mut out = BytesMut::with_capacity(selector.len() + 19);
    out.extend_from_slice(selector);
    out.extend_from_slice(&TAG);
    out.extend_from_slice(trace.as_bytes());
    Ok(out.freeze())
}

pub fn decode(selector: &[u8], header: &[u8]) -> Result<Uuid> {
    ensure!(header.len() <= 1024, "oversize trace header");
    let raw = header
        .strip_prefix(selector)
        .and_then(|b| b.strip_prefix(&TAG))
        .ok_or_else(|| anyhow::anyhow!("missing trace header"))?;
    let id = Uuid::from_slice(raw)?;
    ensure!(!id.is_nil(), "zero trace id");
    Ok(id)
}

/// The internal trace header has exactly one canonical encoding. Comparing the
/// authenticated selector and TLV together also rejects duplicate/trailing fields.
#[cfg(feature = "directory-link")]
pub(crate) fn checked_payload(reply: msgtrans::Packet, expected: &[u8]) -> Result<Bytes> {
    ensure!(reply.metadata() == expected, "response metadata mismatch");
    Ok(reply.into_payload())
}

#[test]
fn trace_tlv_has_one_canonical_encoding() {
    let trace = Uuid::from_bytes(std::array::from_fn(|i| i as u8));
    let header = encode(b"ctrl", trace).unwrap();
    assert_eq!(&header[4..7], &[10, 0, 16]);
    assert_eq!(&header[7..], trace.as_bytes());
    assert_eq!(decode(b"ctrl", &header).unwrap(), trace);
    for len in 0..header.len() {
        assert!(decode(b"ctrl", &header[..len]).is_err());
    }
    assert!(decode(b"other", &header).is_err());
    assert!(decode(b"ctrl", &[header.as_ref(), &header[4..]].concat()).is_err());
    assert!(encode(b"ctrl", Uuid::nil()).is_err());
    let mut invalid = header.to_vec();
    invalid[7..].fill(0);
    assert!(decode(b"ctrl", &invalid).is_err());
}
