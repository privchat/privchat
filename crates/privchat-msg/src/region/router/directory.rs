//! Bounded ingress directory. The only source of election state is this
//! voter's Raft loop. A coordinator can correct partition placement, never
//! grant local write permission or alter this voter's election state.
use super::Route;
use crate::region::channel_partition;
use anyhow::{ensure, Result};
use std::sync::{Arc, RwLock};

type Election = (u64, u64);

#[derive(Clone, Default)]
pub(crate) struct Leaders(Arc<RwLock<[Election; 16]>>);

impl Leaders {
    pub(crate) fn update(&self, entries: impl Iterator<Item = Election>) {
        let mut next = [(0, 0); 16];
        for (slot, election) in next.iter_mut().zip(entries) {
            *slot = election;
        }
        if *self.0.read().unwrap() != next {
            *self.0.write().unwrap() = next;
        }
    }

    pub(crate) fn route(&self, channel: u64, group: usize, epoch: i64) -> Route {
        let (term, leader) = self.0.read().unwrap()[group];
        Route {
            channel,
            group,
            epoch,
            term,
            leader,
        }
    }
}

pub(super) struct Directory {
    leaders: Leaders,
    groups: usize,
    placement: Vec<RwLock<(usize, i64)>>,
}

impl Directory {
    pub(super) fn new(leaders: Leaders, groups: usize) -> Self {
        Self {
            leaders,
            groups,
            placement: (0..4096).map(|p| RwLock::new((p % groups, 0))).collect(),
        }
    }

    pub(super) fn resolve(&self, channel: u64) -> Route {
        let (group, epoch) = *self.placement[channel_partition(channel)].read().unwrap();
        self.leaders.route(channel, group, epoch)
    }

    pub(super) fn refresh(&self, previous: Route, next: Route) -> Result<()> {
        ensure!(
            next.channel == previous.channel
                && next.group < self.groups
                && next.epoch >= previous.epoch
                && next.leader != 0
                && next.term != 0,
            "invalid route correction"
        );
        let mut stored = self.placement[channel_partition(next.channel)]
            .write()
            .unwrap();
        ensure!(
            next.epoch > stored.1 || (next.group, next.epoch) == *stored,
            "stale or conflicting partition epoch"
        );
        if next.epoch > stored.1 {
            eprintln!(
                "Msg ingress refreshed partition={} group={} epoch={}",
                channel_partition(next.channel),
                next.group,
                next.epoch
            );
        }
        *stored = (next.group, next.epoch);
        Ok(())
    }
}

#[test]
fn migration_corrections_cannot_regress_or_change_local_election_state() {
    let leaders = Leaders::default();
    leaders.update([(2, 4), (3, 7)].into_iter());
    let directory = Directory::new(leaders.clone(), 2);
    let first = directory.resolve(42);
    let moved = Route {
        group: 1 - first.group,
        epoch: 1,
        term: 9,
        leader: 12,
        ..first
    };
    directory.refresh(first, moved).unwrap();
    let updated = directory.resolve(42);
    assert_eq!(updated, leaders.route(42, moved.group, 1));
    assert_ne!(updated.leader, 12);
    assert!(directory.refresh(first, first).is_err());
    assert!(directory
        .refresh(
            first,
            Route {
                group: first.group,
                ..moved
            }
        )
        .is_err());
    assert!(directory
        .refresh(
            first,
            Route {
                channel: 43,
                ..moved
            }
        )
        .is_err());
    leaders.update([(10, 5), (10, 6)].into_iter());
    assert_eq!(directory.resolve(42).term, 10);
    assert_eq!(directory.resolve(42).epoch, 1);
}
