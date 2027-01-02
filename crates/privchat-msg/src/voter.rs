//! Single-region voter lifecycle. Only a coordinator with a committed
//! current term can consume the application launch callback.
use super::{
    client::{Client, Hooks},
    kernel,
    runtime::{self, coordinator, drive_groups, Node},
    storage::Inspect,
};
use anyhow::{bail, ensure, Context, Result};
use kernel::{
    batching::Batches, bootstrap::Projector, config::Config, directory, hot_pages::HotPages,
    ingress, net, pressure,
};
use privchat_internal::{directory_agent::View, ingress_peer::PeerKeys};
use raft::{prelude::MessageType, StateRole};
use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
};

#[path = "region/metrics.rs"]
mod metrics;

pub struct Leadership {
    pub term: u64,
    pub projects: Vec<Projector>,
    endpoints: Vec<String>,
    pub client: Arc<Client>,
    ingress_keys: PeerKeys,
    plan: PathBuf,
    retire: fn() -> !,
}

#[path = "voter/application.rs"]
pub mod application;

#[path = "voter/service.rs"]
pub mod service;

pub struct Options<'a> {
    pub tls: ingress::Tls<'a>,
    pub keys: &'a HashMap<String, String>,
    pub routed_registration: Option<&'a View>,
    pub hooks: Hooks,
    pub application_metrics: fn(&mut String, &str),
    pub retire: fn() -> !,
}

#[cfg(test)]
fn hold_snapshot_slots<T>(queue: &mpsc::Sender<T>) -> Vec<mpsc::OwnedPermit<T>> {
    let held = (0..queue.max_capacity())
        .map(|_| {
            queue
                .clone()
                .try_reserve_owned()
                .expect("fixture snapshot lane must be empty")
        })
        .collect();
    assert_eq!(queue.capacity(), 0);
    held
}

/// Production voters use the same domain inspection on live apply and restart.
/// Only the kernel test fixture substitutes a synthetic command format.
pub(crate) struct BusinessImage;

impl Inspect for BusinessImage {
    fn inspect(bytes: &[u8]) -> Result<super::storage::Effects> {
        let (effects, _) = kernel::image::common(bytes)?;
        Ok(super::storage::Effects {
            position: effects.position,
            requires_projection: effects.requires_projection,
        })
    }
}

pub async fn run<F: std::future::Future<Output = Result<()>> + Send + 'static>(
    config: Config,
    bind: &str,
    options: Options<'_>,
    launch: impl FnOnce(Leadership) -> Result<F>,
) -> Result<()> {
    run_with::<BusinessImage, _>(config, bind, options, launch).await
}

pub(crate) async fn run_with<
    C: Inspect + 'static,
    F: std::future::Future<Output = Result<()>> + Send + 'static,
>(
    mut c: Config,
    bind: &str,
    options: Options<'_>,
    launch: impl FnOnce(Leadership) -> Result<F>,
) -> Result<()> {
    c.validate(bind)?;
    let Options {
        tls,
        keys,
        routed_registration,
        hooks,
        application_metrics,
        retire,
    } = options;
    let mut launch = Some(launch);
    let metrics_tx = metrics::start(&c)?;
    let (tx, mut incoming) = net::inbox();
    let (lost, mut failures) = mpsc::channel(32);
    let (calls, mut commands) = mpsc::channel(256);
    let mut nodes = Vec::new();
    let mut positions = Vec::new();
    let mut cursors = Vec::new();
    ensure!(
        std::env::var_os("PRIVCHAT_RAFT_GROUP_COMMIT").is_none(),
        "remove obsolete SQLite journal override"
    );
    let disks = coordinator::open::<C>(
        &c,
        std::env::var("PRIVCHAT_RAFT_BOOTSTRAP").as_deref() == Ok("1"),
    )?;
    let send_budget = net::Limits::new(c.groups, Some(c.peers.iter().map(|p| p.id)));
    let receive_budget = net::Limits::new(c.groups, None::<std::iter::Empty<u64>>);
    #[cfg(test)]
    let mut drop_snapshot = [c.node_id == 4
        && std::env::var("PRIVCHAT_SNAPSHOT_LOSS_FIXTURE").as_deref() == Ok("1");
        16];
    #[cfg(test)]
    let saturate = std::env::var_os("PRIVCHAT_PROJECTOR_FIXTURE").is_none()
        && std::env::var_os("PRIVCHAT_SNAPSHOT_LOSS_FIXTURE").is_none()
        && std::env::var("PRIVCHAT_PARTITION_FIXTURE").as_deref() == Ok("1");
    #[cfg(test)]
    let _snapshot_inbound = saturate.then(|| {
        let permits = [&send_budget, &receive_budget].map(|lanes| {
            let budget = lanes.total[net::SNAPSHOT].clone();
            let count = budget.available_permits();
            budget.try_acquire_many_owned(count as u32).unwrap()
        });
        (permits, hold_snapshot_slots(&tx[net::SNAPSHOT]))
    });
    let leaders = directory::Leaders::default();
    let (outbound, ingress_keys) = net::serve(
        &c,
        tls.certificate,
        tls.key,
        tx,
        receive_budget.clone(),
        lost,
        keys,
    )
    .await?;
    let mut ingress =
        ingress::Ingress::start(&c, tls, keys, leaders.clone(), &ingress_keys).await?;
    #[cfg(test)]
    let _snapshot_outbound = saturate.then(|| {
        outbound
            .values()
            .map(|links| hold_snapshot_slots(&links[net::SNAPSHOT]))
            .collect::<Vec<_>>()
    });
    for (config, disk) in disks {
        let (persisted, pos) = watch::channel(0);
        positions.push(pos);
        cursors.push(persisted);
        nodes.push(Node::<C>::open(
            config,
            disk,
            outbound.clone(),
            send_budget.clone(),
        )?);
    }
    let client = Arc::new(Client {
        permits: Default::default(),
        hooks,
        leaders,
        waits: nodes
            .iter()
            .map(|_| kernel::metrics::Waits::default())
            .collect(),
        paths: nodes.iter().map(|n| n.config.path()).collect(),
        readers: Arc::new(tokio::sync::Semaphore::new(8)),
        hot_pages: (0..nodes.len())
            .map(|_| Arc::new(HotPages::new(nodes.len())))
            .collect(),
        routes: (0..4096).map(|_| tokio::sync::RwLock::new(None)).collect(),
        budget: pressure::Admission::new(positions.len()),
        calls,
        persisted: positions,
    });

    let mut published_follower = false;
    // Dropping a JoinHandle would detach a serving writer on early return.
    let mut service = JoinSet::new();
    let mut scheduling = metrics::Scheduling::default();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut count = 0u64;
    let mut serving = None;
    let mut batches = Batches::new();

    loop {
        drive_groups(&mut nodes, &mut incoming).await?;
        let owner = (nodes[0].raw.raft.term, nodes[0].raw.raft.leader_id);
        client.leaders.update(
            nodes
                .iter()
                .map(|n| (n.raw.raft.term, n.raw.raft.leader_id)),
        );
        ingress.update(owner);
        let decision = coordinator::advance(&mut nodes, serving, &cursors)?;
        if let coordinator::Decision::Retire = decision {
            (retire)()
        }
        if let Some(view) = routed_registration {
            let eligible = coordinator::follower_ingress(&nodes[0]);
            if eligible != published_follower {
                view.set_follower_ingress(eligible);
                published_follower = eligible;
            }
        }
        if let coordinator::Decision::Start {
            term,
            projects,
            endpoints,
        } = decision
        {
            let terms = vec![term; nodes.len()];
            eprintln!("regional leader node={} terms={terms:?}", c.node_id);
            serving = Some(term);
            let start = launch.take().context("coordinator already launched")?;
            service.spawn(start(Leadership {
                term,
                projects,
                endpoints,
                client: client.clone(),
                ingress_keys: ingress_keys.clone(),
                plan: c.dir.join("partition.toml"),
                retire,
            })?);
        }
        // A continuously full proposal queue can bypass select below.
        if let Some(result) = service.try_join_next() {
            return result?;
        }
        let now = tokio::time::Instant::now();
        if runtime::dispatch_due(
            &mut batches,
            &mut commands,
            now,
            &mut nodes,
            &client.persisted,
        )? {
            continue;
        }
        tokio::select! {
            due=tick.tick()=>{
                if metrics_tx.is_some() { scheduling.observe(due, tokio::time::Instant::now()); }
                count+=1;
                let mut sample=metrics_tx.as_ref().filter(|_|count%10==0).map(|_|metrics::Snapshot::new(&c,&send_budget,&receive_budget,&scheduling,application_metrics));
                for (i,node) in nodes.iter_mut().enumerate(){
                    node.raw.tick();
                    node.expire_snapshots(std::time::Instant::now());
                    if i>0 && serving.is_some() && count%2==0{
                        node.send_progress(owner,*client.persisted[i].borrow())?;
                    }
                    if count%10==0{
                        node.reads.retain(|_,v|v.iter().any(|tx|!tx.is_closed()));
                        let position=if serving.is_some(){Some(*client.persisted[i].borrow())}
                            else{node.forward.progress.filter(|(binding,_)|*binding==owner && *binding==node.raw.store().owner).map(|(_,p)|p)};
                        node.index_room();
                        node.disk_guard.check(&c.pressure,&node.config.path());
                        let mut projection=None;
                        if let Some(persisted)=position.filter(|p|*p>0){
                            if node.raw.raft.state==StateRole::Leader{
                            if let Err(e)=node.maintain(&c,persisted).await{eprintln!("raft maintenance: {e:#}");}
                            }
                            let disk=node.raw.store();
                            let (last,bytes)=disk.pending_tail(persisted)?;
                            let pending=last.saturating_sub(persisted);
                            let (stalled,age,pressured)=node.lag.sample(&c.pressure,std::time::Instant::now(),persisted,last,bytes);
                            projection=Some((persisted,pending,bytes,stalled,age));
                            eprintln!("raft pending={pending} bytes={bytes} stalled_s={stalled} oldest_s={age} throttled={} group={i}",pressured);
                            eprintln!("raft node={} group={i} term={} committed={} applied={} persisted={persisted} checkpoint={}",c.node_id,disk.hard.term,disk.hard.commit,disk.applied,disk.floor());
                        }
                        let pages=&client.hot_pages[i];
                        pages.set_pressure(node.index_guard.band.warning || node.lag.band.warning || node.disk_guard.band.warning);
                        if let Some(sample)=sample.as_mut(){sample.record(node,projection,pages,&client.waits[i]);}
                    }
                }
                if let (Some(tx),Some(sample))=(&metrics_tx,sample){metrics::finish(tx,sample);}
            }
            result=service.join_next(), if !service.is_empty()=> {
                return result.context("missing coordinator task")??;
            },
            result=ingress.stopped()=>anyhow::bail!("Msg ingress stopped: {result:?}"),
            Some((group,id))=failures.recv()=>{
                let node=&mut nodes[group];
                node.raw.report_unreachable(id);
            },
            Some(first)=incoming.recv()=>{
                let mut next = Some(first);
                let mut seen = 0u64;
                while let Some((group,m,_permit)) = next.take() {
                    if net::batchable(group,&m) {
                        seen |= 1 << group;
                        next = incoming.next_independent(net::lane(&m), seen);
                    }
                    #[cfg(test)]
                    if m.get_msg_type()==MessageType::MsgSnapshot && std::mem::take(&mut drop_snapshot[group]) {
                        eprintln!("fixture dropped snapshot group={group} from={}",m.from);
                        continue;
                    }
                    #[cfg(test)]
                    if group == 1 && runtime::fixture_partition(c.node_id, m.from) {
                        continue;
                    }
                    if matches!(m.get_msg_type(),MessageType::MsgPropose|MessageType::MsgReadIndex){
                        if let Err(e)=nodes[group].receive_shard(m,owner){eprintln!("shard request declined: {e}");}
                    }else if let Err(e)=nodes[group].raw.step(m){eprintln!("raft step: {e}");}
                }
            },
            _=tokio::time::sleep_until(batches.deadline()), if !batches.is_empty()=>{},
            Some((group,call))=commands.recv()=>{
                runtime::admit_ready(&mut batches, Some((group,call)), &mut commands, tokio::time::Instant::now(), &mut nodes);
            },
            _=tokio::signal::ctrl_c()=>return Ok(()),
            else=>bail!("voter stopped"),
        }
    }
}
