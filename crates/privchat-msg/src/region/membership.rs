//! The peer directory describes transport routes. Only applied Raft entries
//! determine voting authority. A stale plan cannot reverse a completed swap.
use super::*;
use std::collections::BTreeSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    from: Vec<u64>,
    to: Vec<u64>,
}

impl Plan {
    fn check(&self, c: &Config) -> Result<()> {
        for ids in [&self.from, &self.to] {
            ensure!(
                matches!(ids.len(), 3 | 5 | 7)
                    && ids.windows(2).all(|w| w[0] < w[1])
                    && ids.iter().all(|id| c.peers.iter().any(|p| p.id == *id)),
                "invalid voter plan"
            );
        }
        let changed = self.from.iter().filter(|i| !self.to.contains(i)).count()
            + self.to.iter().filter(|i| !self.from.contains(i)).count();
        ensure!(changed == 2, "replace one voter or resize by two at a time");
        Ok(())
    }
}

fn change(node_id: u64, ty: ConfChangeType) -> ConfChangeSingle {
    ConfChangeSingle {
        node_id,
        change_type: ty as i32,
    }
}

impl Node {
    fn checkpoint(&mut self, end: u64) -> Result<()> {
        let disk = self.raw.store();
        ensure!(
            self.config.archive_dir.is_some(),
            "archive_dir required to compact"
        );
        let (floor, c) = (disk.floor(), self.config.clone());
        self.archive = Some(tokio::task::spawn_blocking(move || {
            archive::publish(c, floor, end)
        }));
        Ok(())
    }

    pub(super) async fn maintain(&mut self, c: &Config, persisted: u64) -> Result<()> {
        let disk = self.raw.store();
        if let Some(job) = &self.archive {
            if !job.is_finished() {
                return Ok(());
            }
            let (floor, ctx) = self.archive.take().unwrap().await??;
            ensure!(
                disk.floor() == floor && !self.raw.raft.has_pending_conf(),
                "stale archive"
            );
            let last = self.raw.raft.raft_log.last_index();
            self.raw.propose(ctx, vec![])?;
            ensure!(
                self.raw.raft.raft_log.last_index() == last + 1,
                "checkpoint declined"
            );
            self.marker = last + 1;
            return Ok(());
        }
        if self.marker > disk.applied {
            return Ok(());
        }
        if !self.raw.raft.has_pending_conf()
            && disk.members.voters_outgoing.is_empty()
            && c.archive_dir.is_some()
            && persisted.saturating_sub(disk.floor()) >= c.checkpoint_entries
            && disk.can_archive(persisted)?
        {
            return self.checkpoint(persisted);
        }
        if self.raw.raft.has_pending_conf()
            || self.raw.raft.raft_log.last_index() != disk.applied
            || persisted != disk.applied
            || disk.applied == 0
        {
            return Ok(());
        }
        let cs = &disk.members;
        if !cs.voters_outgoing.is_empty() {
            self.raw
                .propose_conf_change(vec![], ConfChangeV2::default())?;
            return Ok(());
        }
        let file = c.dir.join("membership.toml");
        if !file.try_exists()? {
            return Ok(());
        }
        ensure!(
            std::fs::metadata(&file)?.len() <= 4096,
            "oversized membership plan"
        );
        let plan: Plan = toml::from_str(&std::fs::read_to_string(file)?)?;
        plan.check(c)?;
        let voters: BTreeSet<_> = cs.voters.iter().copied().collect();
        if voters.iter().copied().eq(plan.to.iter().copied()) {
            return Ok(());
        }
        ensure!(
            voters.iter().copied().eq(plan.from.iter().copied()),
            "stale membership plan"
        );
        let mut changes = vec![];
        for &id in &plan.to {
            if voters.contains(&id) {
                continue;
            }
            if !cs.learners.contains(&id) {
                let cc = ConfChangeV2 {
                    changes: vec![change(id, ConfChangeType::AddLearnerNode)],
                    ..Default::default()
                };
                self.raw.propose_conf_change(vec![], cc)?;
                return Ok(());
            }
            let matched = self
                .raw
                .raft
                .prs()
                .get(id)
                .context("missing learner")?
                .matched;
            if matched < disk.applied {
                // A checkpoint taken before the learner joined cannot be
                // installed by it. Publish one with its actual membership.
                if disk.floor() > 0
                    && !disk
                        .anchor
                        .get_metadata()
                        .get_conf_state()
                        .learners
                        .contains(&id)
                {
                    return self.checkpoint(persisted);
                }
                return Ok(());
            }
            changes.push(change(id, ConfChangeType::AddNode));
        }
        if !plan.to.contains(&c.node_id) {
            if let Some(&target) = plan.to.iter().find(|id| {
                voters.contains(id)
                    && self
                        .raw
                        .raft
                        .prs()
                        .get(**id)
                        .is_some_and(|p| p.matched == disk.applied)
            }) {
                self.raw.transfer_leader(target);
            }
            return Ok(());
        }
        for id in voters {
            if !plan.to.contains(&id) {
                changes.push(change(id, ConfChangeType::RemoveNode));
            }
        }
        self.raw.propose_conf_change(
            vec![],
            ConfChangeV2 {
                changes,
                transition: ConfChangeTransition::Explicit as i32,
                ..Default::default()
            },
        )?;
        Ok(())
    }
}
