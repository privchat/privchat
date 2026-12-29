use uuid::{Uuid, Variant};

/// Length of the canonical hyphenated form.
const CANONICAL_LEN: usize = 36;

/// Returns the parsed UUID when `input` is a canonical device id, `None` otherwise.
pub fn parse_canonical(input: &str) -> Option<Uuid> {
    // Cheap reject first: only the hyphenated form has exactly 36 chars, which
    // also rules out simple (32), braced (38) and urn (45) forms.
    if input.len() != CANONICAL_LEN {
        return None;
    }
    let uuid = Uuid::try_parse(input).ok()?;
    if uuid.get_version_num() != 4 || uuid.get_variant() != Variant::RFC4122 {
        return None;
    }
    // `hyphenated()` always renders lowercase; equality rejects any uppercase digit.
    let mut buf = Uuid::encode_buffer();
    if uuid.hyphenated().encode_lower(&mut buf) != input {
        return None;
    }
    Some(uuid)
}
