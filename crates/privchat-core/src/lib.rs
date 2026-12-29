//! Shared session identity. No transport or storage runtime.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub generation: u64,
    pub user: u64,
    pub device: String,
    pub epoch: u64,
}
