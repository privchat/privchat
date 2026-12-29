//! Bridge the process-local timeline index to the Msg archive codec.
use super::{disk, Config};
use anyhow::Result;
pub(super) use privchat_msg::archive::Recovery;

pub(super) type Job = tokio::task::JoinHandle<Result<(u64, Vec<u8>)>>;

pub(super) fn publish(c: Config, floor: u64, end: u64) -> Result<(u64, Vec<u8>)> {
    let view = disk::view(&c.path())?;
    privchat_msg::archive::publish(&c, floor, end, |index| {
        let pinned = view.read().unwrap().log.pin(index)?;
        pinned.read()
    })
}

pub(super) fn recover(c: Config, pos: u64, floor: u64) -> Result<Recovery> {
    let view = disk::view(&c.path())?;
    let anchor = view.read().unwrap().log.state.anchor.clone();
    privchat_msg::archive::recover(&c, pos, floor, &anchor)
}
