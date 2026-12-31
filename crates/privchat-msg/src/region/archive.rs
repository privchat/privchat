//! Bridge the process-local timeline index to the Msg archive codec.
use super::{kernel, storage, Config};
use anyhow::Result;
#[cfg(test)]
pub fn recover(c: Config, pos: u64, floor: u64) -> Result<kernel::archive::Recovery> {
    kernel::bootstrap::recover::<super::storage::Reader>(c, pos, floor)
}

pub type Job = tokio::task::JoinHandle<Result<(u64, Vec<u8>)>>;

pub fn publish(c: Config, floor: u64, end: u64) -> Result<(u64, Vec<u8>)> {
    let view = storage::view(&c.path())?;
    kernel::archive::publish(&c, floor, end, |index| {
        let pinned = view.read().unwrap().log.pin(index)?;
        pinned.read()
    })
}
