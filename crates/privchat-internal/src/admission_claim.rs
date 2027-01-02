//! Final message bytes identified independently of transport and trace metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub request: [u8; 16],
    pub writer_term: u64,
    pub channel: i64,
    /// Server message ID and digest of the exact encoded V1 entry data.
    pub messages: Vec<(i64, [u8; 32])>,
}
