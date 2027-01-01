//! Validate the complete voter layout and bind all projection cursors atomically.
use crate::{
    archive,
    config::Config,
    projector::{log_term, run_projector, verify_initial_prefix, Decode, Journal, Stats},
};
use anyhow::{ensure, Result};
use privchat_internal::ports::{ProjectionBootstrap, ProjectionTarget};
use prost::Message as _;
use raft::prelude::Entry;
use std::sync::Arc;
use tokio::{sync::watch, task::JoinSet};

pub type Projector = (
    Config,
    u64,
    watch::Receiver<u64>,
    watch::Sender<u64>,
    u64,
    Arc<Stats>,
);

pub struct Bound {
    config: Config,
    term: i64,
    applied: watch::Receiver<u64>,
    persisted: watch::Sender<u64>,
    expected: i64,
    recovery: Option<archive::Recovery>,
    stats: Arc<Stats>,
}
impl Bound {
    pub fn config(&self) -> &Config {
        &self.config
    }
    pub async fn run<D: Decode>(self, db: impl ProjectionTarget<D::Image>) {
        run_projector::<D>(
            db,
            self.config,
            self.term,
            self.applied,
            self.persisted,
            self.expected,
            self.recovery,
            self.stats,
        )
        .await;
    }
}

fn validate(projects: &[Projector]) -> Result<()> {
    let count = projects.len();
    ensure!(
        count.is_power_of_two() && count <= 16,
        "invalid projection group count"
    );
    let (first, coordinator, ..) = &projects[0];
    let voters = first.bootstrap();
    for (id, (config, term, applied, _, _, _)) in projects.iter().enumerate() {
        ensure!(
            config.groups == count && config.group == id,
            "incomplete projection group set"
        );
        ensure!(
            config.cluster == first.cluster
                && config.region == first.region
                && config.node_id == first.node_id
                && config.dir == first.dir
                && config.bootstrap() == voters,
            "mixed projection voter identities"
        );
        ensure!(*term > 0 && term == coordinator, "mixed coordinator terms");
        i64::try_from(*term)?;
        i64::try_from(*applied.borrow())?;
    }
    Ok(())
}

/// Check the exact channels observed by the serving authority, not just
/// equal cursor values. A swapped group could otherwise unlock a stale read.
pub fn validate_serving(
    projects: &[Projector],
    term: u64,
    persisted: &[watch::Receiver<u64>],
) -> Result<()> {
    validate(projects)?;
    ensure!(
        projects[0].1 == term && projects.len() == persisted.len(),
        "projection serving term or group count mismatch"
    );
    for (group, (project, cursor)) in projects.iter().zip(persisted).enumerate() {
        ensure!(
            project.3.subscribe().same_channel(cursor)
                && !persisted[..group]
                    .iter()
                    .any(|other| other.same_channel(cursor)),
            "projection cursor mismatch for group {group}"
        );
    }
    Ok(())
}

pub fn recover<J: Journal>(config: Config, pos: u64, floor: u64) -> Result<archive::Recovery> {
    let anchor = J::open(&config.path())?.anchor()?;
    archive::recover(&config, pos, floor, &anchor)
}

pub async fn prepare<B: ProjectionBootstrap, J: Journal>(
    projects: Vec<Projector>,
    source: &B::Source,
) -> Result<(B::Store, Vec<Bound>)> {
    validate(&projects)?;
    let mut startup = B::open(source, projects.len(), async {
        for (config, _, applied, _, floor, _) in &projects {
            ensure!(
                *floor == 0,
                "missing PostgreSQL baseline for compacted Raft history"
            );
            let end = *applied.borrow();
            if end > 0 {
                let path = config.path();
                let group = config.group;
                tokio::task::spawn_blocking(move || verify_initial_prefix::<J>(path, group, end))
                    .await??;
            }
        }
        Ok(())
    })
    .await?;
    // Pre-upgrade slots used each group's term. Keep that column monotonic
    // and fence all projectors against the group-zero term in slot 1.
    let mut ready = Vec::new();
    for (c, term, rx, persisted, floor, stats) in projects {
        let term = i64::try_from(term)?;
        let applied = i64::try_from(*rx.borrow())?;
        let config = c.clone();
        let (next, slot_term, (pos, expected, recovery)) = startup
            .fence(c.group, c.identity(), term, applied, |pos| async move {
                ensure!(
                    (0..=applied).contains(&pos),
                    "projection cursor outside applied prefix"
                );
                let recovery = if (pos as u64) < floor {
                    ensure!(
                        pos > 0
                            && std::env::var("PRIVCHAT_RAFT_RECOVER_ARCHIVE").as_deref() == Ok("1"),
                        "PostgreSQL is behind compacted prefix"
                    );
                    let cfg = config.clone();
                    Some(
                        tokio::task::spawn_blocking(move || {
                            recover::<J>(cfg, pos as u64 - 1, floor)
                        })
                        .await??,
                    )
                } else {
                    None
                };
                let expected = if pos == 0 {
                    0
                } else {
                    let stage = recovery.clone();
                    let path = config.path();
                    tokio::task::spawn_blocking(move || match stage {
                        None => log_term::<J>(path, pos as u64, floor),
                        Some(stage) => {
                            let entry = Entry::decode(stage.raw(pos as u64)?.as_slice())?;
                            ensure!(
                                entry.index == pos as u64 && entry.term > 0,
                                "invalid archived log ID"
                            );
                            Ok(i64::try_from(entry.term)?)
                        }
                    })
                    .await??
                };
                Ok((expected, (pos, expected, recovery)))
            })
            .await?;
        startup = next;
        ensure!(
            slot_term >= term && (c.group != 0 || slot_term == term),
            "invalid projection fence term"
        );
        ready.push((c, slot_term, rx, persisted, pos, expected, recovery, stats));
    }

    let store = startup.finish().await?;
    let workers = ready
        .into_iter()
        .map(
            |(config, term, applied, persisted, pos, expected, recovery, stats)| {
                persisted.send_replace(pos as u64);
                Bound {
                    config,
                    term,
                    applied,
                    persisted,
                    expected,
                    recovery,
                    stats,
                }
            },
        )
        .collect();
    Ok((store, workers))
}

pub struct Workers(JoinSet<usize>);

impl Workers {
    // Poll worker health again between publishing routes and opening ingress.
    // A projector may have stopped while the last recovery future was polled.
    pub async fn supervise(
        mut self,
        recovery: impl std::future::Future<Output = Result<()>>,
        ingress: impl std::future::Future<Output = Result<()>>,
        retire: fn() -> !,
    ) -> Result<()> {
        eprintln!("coordinator startup projectors_started");
        tokio::select! {
            biased;
            failure = self.stopped() => {
                eprintln!("regional projection unavailable: {failure}");
                retire()
            }
            ready = recovery => ready?,
        }
        eprintln!("coordinator startup routes_ready");
        tokio::select! {
            biased;
            failure = self.stopped() => {
                eprintln!("regional projection unavailable: {failure}");
                retire()
            }
            result = ingress => result,
        }
    }

    // The Raft loop keeps every applied-index sender alive for the
    // coordinator's lifetime. Even a clean worker return is unexpected.
    pub async fn stopped(&mut self) -> anyhow::Error {
        match self.0.join_next().await {
            Some(Ok(group)) => anyhow::anyhow!("projector stopped for group={group}"),
            Some(Err(error)) => anyhow::anyhow!("projector task failed: {error}"),
            None => anyhow::anyhow!("no projection workers"),
        }
    }
}

/// Launch every group only after the entire recovery and fencing transaction
/// succeeds. Dropping the supervisor aborts outstanding group tasks.
pub async fn start<B: ProjectionBootstrap, J: Journal, F>(
    projects: Vec<Projector>,
    source: &B::Source,
    mut run: impl FnMut(Bound, B::Store) -> F,
) -> Result<(B::Store, Workers)>
where
    B::Store: Clone,
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let (store, ready) = prepare::<B, J>(projects, source).await?;
    let mut workers = JoinSet::new();
    for worker in ready {
        let group = worker.config().group;
        let task = run(worker, store.clone());
        workers.spawn(async move {
            task.await;
            group
        });
    }
    Ok((store, Workers(workers)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    #[tokio::test]
    async fn failed_recovery_never_polls_ingress() {
        let mut tasks = JoinSet::new();
        tasks.spawn(std::future::pending::<usize>());
        let result = Workers(tasks)
            .supervise(
                async { anyhow::bail!("recovery refused") },
                async { panic!("opened before recovery") },
                || panic!("unexpected retirement"),
            )
            .await;
        assert_eq!(result.unwrap_err().to_string(), "recovery refused");
    }

    #[tokio::test]
    #[should_panic(expected = "retired before ingress")]
    async fn projector_exit_during_recovery_retires_before_ingress() {
        let mut tasks = JoinSet::new();
        let (release, stopped) = tokio::sync::oneshot::channel();
        tasks.spawn(async move {
            stopped.await.unwrap();
            0usize
        });
        Workers(tasks)
            .supervise(
                async {
                    release.send(()).unwrap();
                    std::future::pending().await
                },
                async { panic!("opened after projector stopped") },
                || panic!("retired before ingress"),
            )
            .await
            .unwrap();
    }

    #[derive(Clone, Copy)]
    enum Fault {
        None,
        Ahead,
        WrongTerm,
        Second,
        Commit,
    }
    struct Session(Fault);
    impl ProjectionBootstrap for Session {
        type Source = Fault;
        type Store = ();
        async fn open(
            fault: &Fault,
            count: usize,
            check: impl Future<Output = Result<()>> + Send,
        ) -> Result<Self> {
            assert_eq!(count, 2);
            check.await?;
            Ok(Self(*fault))
        }
        async fn fence<T: Send, F>(
            self,
            group: usize,
            _: String,
            term: i64,
            _: i64,
            verify: impl FnOnce(i64) -> F + Send,
        ) -> Result<(Self, i64, T)>
        where
            F: Future<Output = Result<(i64, T)>> + Send,
        {
            let pos = i64::from(matches!(self.0, Fault::Ahead));
            let (_, proof) = verify(pos).await?;
            ensure!(
                group != 1 || !matches!(self.0, Fault::Second),
                "second slot failed"
            );
            let term = term + i64::from(matches!(self.0, Fault::WrongTerm));
            Ok((self, term, proof))
        }
        async fn finish(self) -> Result<()> {
            ensure!(!matches!(self.0, Fault::Commit), "lost COMMIT");
            Ok(())
        }
    }

    fn pair() -> Vec<Projector> {
        (0..2).map(|group|{
            let mut config:Config=serde_json::from_str(r#"{"cluster":"test","region":"one","groups":2,"dir":"unused","node_id":1,"peers":[]}"#).unwrap();
            config.group=group;
            (config,7,watch::channel(0).1,watch::channel(0).0,0,Arc::default())
        }).collect()
    }

    #[test]
    fn equal_positions_do_not_authorize_swapped_or_shared_cursors() {
        let mut projects = pair();
        let mut cursors: Vec<_> = projects.iter().map(|p| p.3.subscribe()).collect();
        validate_serving(&projects, 7, &cursors).unwrap();
        assert!(validate_serving(&projects, 8, &cursors).is_err());
        assert!(validate_serving(&projects, 7, &cursors[..1]).is_err());
        cursors.swap(0, 1);
        assert!(validate_serving(&projects, 7, &cursors).is_err());
        projects[1].3 = projects[0].3.clone();
        cursors[0] = cursors[1].clone();
        assert!(validate_serving(&projects, 7, &cursors).is_err());
    }

    #[tokio::test]
    async fn worker_failure_interrupts_supervision_while_other_groups_are_active() {
        let mut workers = Workers(JoinSet::new());
        workers.0.spawn(std::future::pending::<usize>());
        workers.0.spawn(async { panic!("test worker failure") });
        let err = tokio::time::timeout(std::time::Duration::from_secs(2), workers.stopped())
            .await
            .unwrap();
        assert!(err.to_string().contains("projector task failed"));
        assert_eq!(workers.0.len(), 1);
    }

    #[tokio::test]
    async fn failed_bootstrap_starts_nothing_and_clean_exit_identifies_group() {
        let mut groups = vec![];
        for fault in [Fault::Second, Fault::Commit, Fault::None] {
            let result =
                start::<Session, crate::storage::Reader, _>(pair(), &fault, |worker, ()| {
                    let group = worker.config().group;
                    groups.push(group);
                    async move {
                        if group == 0 {
                            std::future::pending::<()>().await;
                        }
                    }
                })
                .await;
            if matches!(fault, Fault::None) {
                let (_, mut workers) = result.unwrap();
                assert_eq!(groups, [0, 1]);
                let error =
                    tokio::time::timeout(std::time::Duration::from_secs(2), workers.stopped())
                        .await
                        .unwrap();
                assert_eq!(error.to_string(), "projector stopped for group=1");
            } else {
                assert!(result.is_err());
                assert!(groups.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn no_group_publishes_until_every_fence_and_commit_succeed() {
        for fault in [
            Fault::Ahead,
            Fault::WrongTerm,
            Fault::Second,
            Fault::Commit,
            Fault::None,
        ] {
            let input = pair();
            let cursors: Vec<_> = input.iter().map(|p| p.3.subscribe()).collect();
            let result = prepare::<Session, crate::storage::Reader>(input, &fault).await;
            let committed = matches!(fault, Fault::None);
            assert_eq!(result.is_ok(), committed);
            for cursor in cursors {
                assert_eq!(cursor.borrow().has_changed(), committed);
            }
        }
    }

    #[test]
    fn reject_incomplete_or_mixed_voter_sets_before_opening_a_transaction() {
        assert!(validate(&[]).is_err());
        assert!(validate(&pair()[..1]).is_err());
        let changes: [fn(&mut Projector); 8] = [
            |p| p.0.group = 0,
            |p| p.0.cluster.push('x'),
            |p| p.0.region.push('x'),
            |p| p.0.dir.push("other"),
            |p| p.0.node_id = 2,
            |p| p.1 = 8,
            |p| p.0.groups = 4,
            |p| p.2 = watch::channel(u64::MAX).1,
        ];
        for change in changes {
            let mut input = pair();
            change(&mut input[1]);
            assert!(validate(&input).is_err());
        }
    }
}

/// Startup only. Complete a full ReadIndex fence, then recover the directory
/// under the writer lease. Never expose a partially populated route table.
pub async fn prepare_routes<R, F>(
    reads: crate::quorum::Reads<'_>,
    routes: &crate::series::Routes,
    reached: fn(),
    recover: impl FnOnce(Vec<u64>) -> F,
) -> Result<()>
where
    R: privchat_internal::ports::RouteDirectory,
    F: std::future::Future<Output = Result<R>>,
{
    let groups = reads.persisted.len();
    ensure!(
        groups.is_power_of_two() && groups <= 16 && groups == reads.waits.len(),
        "invalid startup group set"
    );
    while let Err(e) = reads.barrier(reached).await {
        ensure!(
            !reads.calls.is_closed() && reads.persisted.iter().all(|rx| rx.has_changed().is_ok()),
            "coordinator stopped during startup"
        );
        eprintln!("waiting for durable prefix: {e}");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    eprintln!("coordinator startup prefix_ready");
    let mut positions = Vec::with_capacity(groups);
    for rx in reads.persisted {
        let index = *rx.borrow();
        ensure!(
            index > 0 && rx.has_changed().is_ok(),
            "missing live projection prefix"
        );
        positions.push(index);
    }
    let source = recover(positions).await?;
    if groups > 1 {
        let rows = crate::routing::load(&source, groups).await?;
        ensure!(routes.len() == rows.len(), "incomplete directory");
        let mut slots = routes
            .iter()
            .map(|slot| slot.try_write())
            .collect::<Result<Vec<_>, _>>()?;
        ensure!(
            slots.iter().all(|slot| slot.is_none()),
            "directory already published"
        );
        ensure!(
            reads.persisted.iter().all(|rx| rx.has_changed().is_ok()),
            "projector stopped during recovery"
        );
        for (slot, row) in slots.iter_mut().zip(rows) {
            **slot = Some(row);
        }
    }
    ensure!(
        !reads.calls.is_closed() && reads.persisted.iter().all(|rx| rx.has_changed().is_ok()),
        "coordinator stopped during recovery"
    );
    Ok(())
}

#[tokio::test]
async fn startup_fences_projection_and_publishes_all_partitions_together() -> Result<()> {
    use crate::{batching::Call, metrics::Waits, quorum::Reads, routing::ReadPosition};
    use privchat_internal::ports::{PartitionRoute, RouteDirectory};
    use tokio::sync::{mpsc, RwLock};
    struct Directory;
    impl RouteDirectory for Directory {
        async fn directory(&self) -> Result<Vec<PartitionRoute>> {
            Ok((0..4096)
                .map(|partition| PartitionRoute {
                    partition,
                    owner: partition % 2,
                    epoch: 5,
                })
                .collect())
        }
    }
    for mode in 0..3 {
        let routes = (0..4096)
            .map(|_| RwLock::new(None))
            .collect::<crate::series::Routes>();
        let held = (mode == 1).then(|| routes[4095].try_read().unwrap());
        let (calls, mut queue) = mpsc::channel(2);
        let (a, first) = watch::channel(1);
        let (b, second) = watch::channel(2);
        let waits = [Waits::default(), Waits::default()];
        let positions = [first, second];
        let reads = Reads {
            calls: &calls,
            waits: &waits,
            persisted: &positions,
        };
        let progress = b.clone();
        let mut ready = Box::pin(prepare_routes(
            reads,
            &routes,
            || {},
            |prefix| async move {
                assert_eq!(prefix, [3, 4]);
                if mode == 2 {
                    drop(b);
                }
                Ok(Directory)
            },
        ));
        assert!(futures::poll!(&mut ready).is_pending());
        for _ in 0..2 {
            let (group, Call::Read(reply)) = queue.try_recv()? else {
                panic!("missing quorum read")
            };
            reply
                .send(ReadPosition::new(3 + group as u64, 4, 0))
                .unwrap();
        }
        a.send_replace(3);
        assert!(futures::poll!(&mut ready).is_pending());
        progress.send_replace(4);
        if mode == 2 {
            drop(progress);
        }
        let result = ready.await;
        drop(held);
        assert_eq!(result.is_ok(), mode == 0);
        for (id, slot) in routes.iter().enumerate() {
            assert_eq!(*slot.try_read()?, (mode == 0).then_some((id % 2, 5)));
        }
    }
    Ok(())
}
