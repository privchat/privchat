//! Account and session projections. Ordering and Raft submission stay with Msg.
pub mod account;
pub mod create;
pub mod device;
pub mod device_id;
pub mod login;
pub mod push;
pub mod refresh;
pub mod session_state;
pub mod system_sender;

/// 私人助理（ACCOUNT_IDENTITY_SPEC §6.5）。
pub const USER_TYPE_PERSONAL_ASSISTANT: i16 = 3;

/// System User（CHANNEL_SPEC §10.1）。
pub const USER_TYPE_SYSTEM: i16 = 1;

/// Sender of server-generated group timeline notices.
pub const SYSTEM_USER_ID: u64 = 1;

#[cfg(feature = "directory-link")]
pub mod sessions;
