//! Route by the assigned channel ID. The regional coordinator serializes
//! pair lookup through projection so reverse-direction retries reuse the ID.
use super::*;
use privchat_logic::channel::{direct_access::Direct, DirectPlan, DirectRow};

pub(crate) async fn get_or_create(pair: &Direct<'_>) -> Result<(DirectRow, bool)> {
    {
        let _view = projected_view().await?;
        if let Some(row) = pair.ready().await? {
            return Ok((row, false));
        }
    }
    // Never upgrade a read lock. A competing opener may already have
    // repaired or created the pair, so re-plan after the exclusive barrier.
    let _guard = order().await?;
    let plan = pair.plan().await?;
    let (id, created) = match plan {
        DirectPlan::Existing(id) => (i64::try_from(id)?, false),
        DirectPlan::Repair(command) => {
            let channel = command.channel;
            Image::RepairDirect(command).submit_projected().await?;
            (channel, false)
        }
        DirectPlan::New(command) => {
            let channel = command.channel;
            Image::CreateDirect(command).submit_projected().await?;
            (channel, true)
        }
    };
    let row = pair.projected(id).await?;
    Ok((row, created))
}
