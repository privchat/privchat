//! Route by the assigned channel ID. The regional coordinator serializes
//! pair lookup through projection so reverse-direction retries reuse the ID.
use super::*;
use sqlx::PgPool;

use privchat_logic::channel::{DirectPlan, DirectRow};

pub(crate) async fn get_or_create(
    pool: &PgPool,
    view: Option<&privchat_internal::directory_agent::View>,
    left: u64,
    right: u64,
    source: Option<&str>,
    source_id: Option<&str>,
) -> Result<(DirectRow, bool)> {
    let left = i64::try_from(left)?;
    let right = i64::try_from(right)?;
    ensure!(left > 0 && left < right, "invalid direct pair");
    let remote = view.map(
        |view| privchat_internal::directory_link::moderation::Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        },
    );
    {
        let _view = projected_view().await?;
        let row = match &remote {
            Some(link) => DirectRow::ready_remote(link, left, right, source, source_id).await?,
            None => DirectRow::ready(pool, left, right).await?,
        };
        if let Some(row) = row {
            return Ok((row, false));
        }
    }
    // Never upgrade a read lock. A competing opener may already have
    // repaired or created the pair, so re-plan after the exclusive barrier.
    let _guard = order().await?;
    let plan = if let Some(remote) = &remote {
        DirectPlan::remote(remote, left, right, source, source_id).await?
    } else {
        DirectPlan::preview(pool, left, right, source, source_id).await?
    };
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
    let row = if let Some(remote) = &remote {
        DirectRow::remote(remote, left, right, id).await?
    } else {
        DirectRow::read(pool, left, right, id).await?
    };
    Ok((row, created))
}
