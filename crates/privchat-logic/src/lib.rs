//! Embedded PostgreSQL owner for the compatibility server.
pub mod moderation;
pub mod application;
pub mod approval;
pub mod batch;
pub mod call_push;
pub mod call_store;
pub mod channel;
pub mod database;
pub mod directory;
#[cfg(feature = "directory-link")]
pub mod directory_link;
pub mod identity;
pub mod image;
pub mod membership;
pub mod message;
pub mod message_commit;
pub mod message_read;
pub mod message_search;
pub mod history_page;
pub mod message_retention;
pub mod migrate;
pub mod prefix;
pub mod profile;
pub mod projection;
pub mod file_upload;
pub mod placement;
pub mod delivery;
#[cfg(feature = "directory-link")]
pub mod notices;
pub mod privacy;
pub mod proposal;
pub mod read_cursor;
pub mod relationship;
pub mod route_projection;
pub mod single_instance_guard;
pub mod startup;
pub mod projected_receipt;
pub mod message_stats;
pub mod timeline;

#[cfg(feature = "directory-link")]
pub mod remote_projection;

#[cfg(feature = "directory-link")]
pub mod file_grant;

pub mod file_access;
