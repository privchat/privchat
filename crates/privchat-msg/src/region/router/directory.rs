//! Bounded ingress directory. The only source of election state is this
//! voter's Raft loop. A coordinator can correct partition placement, never
//! grant local write permission or alter this voter's election state.
use crate::{
    config::channel_partition,
    series::{route_guard, Routes, ROUTE_WAIT},
};
use anyhow::{ensure, Result};
use privchat_internal::ingress::Route;
use std::sync::{Arc, RwLock};

type Election = (u64, u64);

#[derive(Clone, Default)]
pub struct Leaders(Arc<RwLock<[Election; 16]>>);

impl Leaders {
    pub fn update(&self, entries: impl Iterator<Item = Election>) {
        let mut next = [(0, 0); 16];
        for (slot, election) in next.iter_mut().zip(entries) {
            *slot = election;
        }
        if *self.0.read().unwrap() != next {
            *self.0.write().unwrap() = next;
        }
    }

    fn active(&self, channel: u64, groups: usize, (group, epoch): (usize, i64)) -> Option<Route> {
        if group >= groups || groups > 16 {
            return None;
        }
        let current = self.route(channel, group, epoch);
        (current.leader != 0 && current.term != 0).then_some(current)
    }

    pub fn ingress(&self, channel: u64, groups: usize, routes: &Routes) -> Option<Route> {
        if groups == 1 {
            return self.active(channel, groups, (0, 0));
        }
        let guard = routes.get(channel_partition(channel))?.try_read().ok()?;
        self.active(channel, groups, (*guard)?)
    }

    pub async fn wait_ingress(
        &self,
        channel: u64,
        groups: usize,
        routes: &Routes,
    ) -> Option<Route> {
        if groups == 1 {
            return self.active(channel, groups, (0, 0));
        }
        let guard = route_guard(routes.get(channel_partition(channel))?, ROUTE_WAIT)
            .await
            .ok()?;
        // Resample the election after obtaining the published placement.
        self.active(channel, groups, (*guard)?)
    }

    pub fn route(&self, channel: u64, group: usize, epoch: i64) -> Route {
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

pub struct Directory {
    leaders: Leaders,
    groups: usize,
    placement: Vec<RwLock<(usize, i64)>>,
}

impl Directory {
    pub fn new(leaders: Leaders, groups: usize) -> Self {
        Self {
            leaders,
            groups,
            placement: (0..4096).map(|p| RwLock::new((p % groups, 0))).collect(),
        }
    }

    pub fn resolve(&self, channel: u64) -> Route {
        let (group, epoch) = *self.placement[channel_partition(channel)].read().unwrap();
        self.leaders.route(channel, group, epoch)
    }

    pub fn refresh(&self, previous: Route, next: Route) -> Result<()> {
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
