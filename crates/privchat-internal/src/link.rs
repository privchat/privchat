use msgtrans::IngressSource;

// Only the Gate / Msg protocol assigns numeric codes to address sources.
const PCFH_SOURCES: [(u8, IngressSource); 6] = [
    (1, IngressSource::Direct),
    (2, IngressSource::ProxyV1),
    (3, IngressSource::ProxyV2),
    (4, IngressSource::XForwardedFor),
    (5, IngressSource::XRealIp),
    (6, IngressSource::Forwarded),
];

pub fn source_code(source: IngressSource) -> Option<u8> {
    PCFH_SOURCES.iter().find(|(_, s)| *s == source).map(|v| v.0)
}

pub fn decode_source(code: u8) -> Option<IngressSource> {
    PCFH_SOURCES.iter().find(|(n, _)| *n == code).map(|v| v.1)
}

#[test]
fn pcfh_source_codes() {
    for code in 1..=6 {
        assert_eq!(decode_source(code).and_then(source_code), Some(code));
    }
    assert_eq!(decode_source(0), None);
    assert_eq!(source_code(IngressSource::Custom("unknown")), None);
}
