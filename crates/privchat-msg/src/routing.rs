//! Directory and handoff validation for one Msg region.
use crate::{
    config::Config,
    log_context::{epoch, MOVE},
};
use anyhow::{ensure, Result};
use privchat_internal::ports::{RouteDirectory, RouteWrite};
use serde::Deserialize;

pub async fn load(source: &impl RouteDirectory, groups: usize) -> Result<Vec<(usize, i64)>> {
    ensure!(
        groups.is_power_of_two() && groups <= 16,
        "invalid directory group count"
    );
    let rows = source.directory().await?;
    ensure!(rows.len() == 4096, "incomplete directory");
    rows.into_iter()
        .enumerate()
        .map(|(id, row)| {
            ensure!(
                row.partition == id && row.owner < groups && row.epoch >= 0,
                "invalid partition directory"
            );
            Ok((row.owner, row.epoch))
        })
        .collect()
}

#[derive(serde::Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub partition: usize,
    pub from: usize,
    pub to: usize,
    pub epoch: i64,
}
impl Plan {
    pub fn validate_source(&self, c: &Config) -> Result<()> {
        self.validate(c.groups)?;
        ensure!(self.from == c.group, "misrouted partition handoff");
        Ok(())
    }
    pub fn validate(&self, groups: usize) -> Result<()> {
        ensure!(
            self.partition < 4096
                && self.from < groups
                && self.to < groups
                && self.from != self.to
                && (0..i64::MAX).contains(&self.epoch),
            "invalid partition handoff"
        );
        Ok(())
    }
}

/// Only control records have no partition. A handoff must be one of them.
pub fn projection_write(c: &Config, ctx: &[u8], partition: Option<usize>) -> Result<RouteWrite> {
    if let Some(data) = ctx.strip_prefix(MOVE) {
        let plan: Plan = serde_json::from_slice(data)?;
        plan.validate_source(c)?;
        ensure!(partition.is_none(), "misplaced handoff");
        Ok(RouteWrite::Move {
            partition: plan.partition,
            to: plan.to,
            epoch: plan.epoch,
        })
    } else if let Some(partition) = partition.filter(|_| c.groups > 1) {
        ensure!(partition < 4096, "invalid projection partition");
        Ok(RouteWrite::Check {
            partition,
            epoch: epoch(ctx)?,
        })
    } else {
        Ok(RouteWrite::None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use privchat_internal::ports::PartitionRoute;

    struct Directory(Vec<PartitionRoute>);
    impl RouteDirectory for Directory {
        async fn directory(&self) -> Result<Vec<PartitionRoute>> {
            Ok(self.0.clone())
        }
    }

    #[tokio::test]
    async fn validate_whole_directory_before_publishing_any_partition() -> Result<()> {
        let valid: Vec<_> = (0..4096)
            .map(|partition| PartitionRoute {
                partition,
                owner: partition % 2,
                epoch: 8,
            })
            .collect();
        let mut source = Directory(valid.clone());
        assert_eq!(load(&source, 2).await?[4095], (1, 8));
        assert!(load(&source, 3).await.is_err());
        for corrupt in 0..6 {
            source.0.clone_from(&valid);
            match corrupt {
                0 => {
                    source.0.pop();
                }
                1 => source.0.push(valid[0]),
                2 => source.0.swap(4094, 4095),
                3 => source.0[4095] = valid[4094],
                4 => source.0[4095].owner = 2,
                _ => source.0[4095].epoch = -1,
            }
            assert!(load(&source, 2).await.is_err());
        }
        Ok(())
    }

    #[test]
    fn only_source_control_entries_can_move_a_partition() -> Result<()> {
        let mut c: Config = serde_json::from_str(
            r#"{"node_id":1,"cluster":"test","region":"east","dir":"","peers":[],"groups":2}"#,
        )?;
        let plan = Plan {
            partition: 55,
            from: 0,
            to: 1,
            epoch: 3,
        };
        let mut ctx = MOVE.to_vec();
        ctx.extend(serde_json::to_vec(&plan)?);
        assert!(matches!(
            projection_write(&c, &ctx, None)?,
            RouteWrite::Move {
                partition: 55,
                epoch: 3,
                to: 1
            }
        ));
        assert!(projection_write(&c, &ctx, Some(55)).is_err());
        c.group = 1;
        assert!(projection_write(&c, &ctx, None).is_err());
        assert!(projection_write(&c, &[], Some(4096)).is_err());
        assert!(matches!(
            projection_write(&c, &[], Some(55))?,
            RouteWrite::Check {
                partition: 55,
                epoch: 0
            }
        ));
        Ok(())
    }
}
