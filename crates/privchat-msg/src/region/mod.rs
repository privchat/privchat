//! Regional Raft groups share one serving coordinator and independent durable logs.
//! Only a leader that has committed its own term may start the Msg runtime.
mod archive;
mod disk;
mod membership;
const CHECKPOINT: &[u8] = b"pg-checkpoint-v1";
fn checkpoint_default() -> u64 {
    8192
}
mod net;
mod projection;

use anyhow::{bail, ensure, Context, Result};
use bytes::Bytes;
use disk::Disk;
use privchat::{
    config::ServerConfig,
    regional::{self, Authority},
    ChatServer,
};
use prost::Message as _;
use raft::{prelude::*, RawNode, StateRole, Storage};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::timeout,
};

const FRAME_LIMIT: usize = 2 * 1024 * 1024;
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Peer {
    id: u64,
    region: String,
    addr: String,
    pin: String,
    msg: String,
    #[serde(default)]
    spare: bool,
}
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Config {
    cluster: String,
    region: String,
    node_id: u64,
    dir: PathBuf,
    peers: Vec<Peer>,
    #[serde(default = "checkpoint_default")]
    checkpoint_entries: u64,
    archive_dir: Option<PathBuf>,
    #[serde(default = "one")]
    groups: usize,
    #[serde(skip)]
    group: usize,
}
fn one() -> usize {
    1
}
impl Config {
    fn path(&self) -> PathBuf {
        if self.group == 0 {
            self.dir.join("raft.sqlite")
        } else {
            self.dir
                .join(format!("group-{}", self.group))
                .join("raft.sqlite")
        }
    }
    fn bootstrap(&self) -> Vec<u64> {
        self.peers
            .iter()
            .filter(|p| !p.spare)
            .map(|p| p.id)
            .collect()
    }
    fn identity(&self) -> String {
        let id =
            serde_json::to_string(&("regional-v1", &self.cluster, &self.region, self.bootstrap()))
                .unwrap();
        if self.groups == 1 {
            id
        } else {
            format!("{id}/groups-{}/{}", self.groups, self.group)
        }
    }
    fn validate(&mut self, bind: &str) -> Result<()> {
        ensure!(
            self.groups.is_power_of_two() && self.groups <= 16,
            "groups must be 1,2,4,8 or 16"
        );
        for s in [&self.cluster, &self.region] {
            ensure!(
                !s.is_empty()
                    && s.len() <= 64
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)),
                "invalid cluster or region"
            );
        }
        ensure!(
            self.peers.len() <= 16
                && self.checkpoint_entries >= 4
                && matches!(self.bootstrap().len(), 3 | 5 | 7),
            "require 3, 5 or 7 initial voters, <=16 endpoints and checkpoint_entries >=4"
        );
        let mut ids = HashSet::new();
        let mut endpoints = HashSet::new();
        for p in &self.peers {
            ensure!(
                p.region == self.region && p.id > 0 && ids.insert(p.id),
                "invalid, duplicate or cross-region voter"
            );
            ensure!(!p.pin.is_empty(), "missing voter pin");
            for s in [&p.addr, &p.msg] {
                let a = s.parse::<std::net::SocketAddr>()?;
                ensure!(
                    a.port() != 0 && !a.ip().is_unspecified() && endpoints.insert(a),
                    "invalid or shared endpoint"
                );
            }
        }
        ensure!(
            self.peers
                .iter()
                .any(|p| p.id == self.node_id && p.msg == bind),
            "missing local endpoint"
        );
        self.peers.sort_by_key(|p| p.id);
        Ok(())
    }
}
// Logical partition v1 is immutable across member and group count changes.
fn channel_partition(channel: u64) -> usize {
    let mut x = channel;
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    ((x ^ (x >> 31)) & 4095) as usize
}
type Permit = tokio::sync::OwnedSemaphorePermit;
type Budget = Arc<tokio::sync::Semaphore>;
fn byte_budget() -> Budget {
    Arc::new(tokio::sync::Semaphore::new(64 * 1024 * 1024))
}
type Answer = oneshot::Sender<u64>;
enum Call {
    Read(Answer),
    Write(Vec<u8>, Answer, Permit),
}
struct Client {
    budget: Budget,
    calls: mpsc::Sender<(usize, Call)>,
    persisted: Vec<watch::Receiver<u64>>,
}
#[async_trait::async_trait]
impl Authority for Client {
    async fn replicate(&self, bytes: Vec<u8>) -> Result<()> {
        ensure!(
            bytes.len() <= FRAME_LIMIT / 2,
            "event exceeds regional entry budget"
        );
        let (tx, rx) = oneshot::channel();
        let shard = if self.persisted.len() == 1 {
            0
        } else {
            let ch = match serde_json::from_slice::<regional::Image>(&bytes)? {
                regional::Image::V1(e) => e.commit["channel_id"]
                    .as_u64()
                    .context("missing partition key")?,
                regional::Image::Mute { channel, .. } => channel as u64,
                regional::Image::Rejected => 0,
            };
            channel_partition(ch) % self.persisted.len()
        };
        let permit = self
            .budget
            .clone()
            .try_acquire_many_owned(bytes.len() as u32)
            .context("proposal byte budget exhausted")?;
        self.calls
            .try_send((shard, Call::Write(bytes, tx, permit)))
            .map_err(|_| anyhow::anyhow!("proposal queue unavailable"))?;
        timeout(Duration::from_secs(6), rx)
            .await
            .context("outcome unknown")??;
        Ok(())
    }
    async fn barrier(&self) -> Result<()> {
        // Capture a read-index vector before accessing shared SQL state.
        let mut pending = Vec::new();
        for (group, pos) in self.persisted.iter().enumerate() {
            let (tx, rx) = oneshot::channel();
            self.calls
                .try_send((group, Call::Read(tx)))
                .map_err(|_| anyhow::anyhow!("read queue unavailable"))?;
            pending.push((rx, pos.clone()));
        }
        timeout(Duration::from_secs(6), async move {
            for (rx, mut pos) in pending {
                let idx = rx.await?;
                pos.wait_for(|n| *n >= idx).await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("read barrier timed out")?
    }
}

struct Node {
    config: Config,
    marker: u64,
    lag: Option<(u64, std::time::Instant)>,
    pressured: bool,
    archive: Option<archive::Job>,
    raw: RawNode<Disk>,
    outbound: BTreeMap<u64, mpsc::Sender<(Bytes, Permit)>>,
    send_budget: Budget,
    reads: HashMap<Vec<u8>, Vec<Answer>>,
    writes: BTreeMap<u64, Answer>,
    nonce: u64,
    applied: watch::Sender<u64>,
}
impl Node {
    fn send(&mut self, msgs: Vec<Message>) -> Result<()> {
        for m in msgs {
            let to = m.to;
            let mut data = Vec::with_capacity(m.encoded_len() + 1);
            if self.config.groups > 1 {
                data.push(self.config.group as u8);
            }
            m.encode(&mut data)?;
            let p = Bytes::from(data);
            ensure!(p.len() <= FRAME_LIMIT, "oversized raft transfer");
            let queue = self.outbound.get(&to).context("invalid voter route")?;
            if !self
                .send_budget
                .clone()
                .try_acquire_many_owned(p.len() as u32)
                .is_ok_and(|permit| queue.try_send((p, permit)).is_ok())
            {
                if m.get_msg_type() == MessageType::MsgSnapshot {
                    self.raw.report_snapshot(to, raft::SnapshotStatus::Failure);
                }
                self.raw.report_unreachable(to);
            }
        }
        Ok(())
    }
    fn save(
        &mut self,
        entries: &[Entry],
        hs: Option<HardState>,
        committed: &[Entry],
    ) -> Result<()> {
        let mut configs = BTreeMap::new();
        for e in committed {
            if e.get_entry_type() == EntryType::EntryConfChangeV2 {
                let cc = ConfChangeV2::decode(e.data.as_slice())?;
                let cs = self.raw.apply_conf_change(&cc)?;
                eprintln!(
                    "membership index={} group={} voters={:?} learners={:?} outgoing={:?}",
                    e.index, self.config.group, cs.voters, cs.learners, cs.voters_outgoing
                );
                configs.insert(e.index, cs);
            }
        }
        self.raw.mut_store().save(entries, hs, committed, &configs)
    }
    fn drive(&mut self) -> Result<()> {
        while self.raw.has_ready() {
            let mut r = self.raw.ready();
            let before = self.raw.store().applied;
            if !r.snapshot().is_empty() {
                let hs = r
                    .hs()
                    .cloned()
                    .unwrap_or_else(|| self.raw.store().hard.clone());
                self.raw.mut_store().install(r.snapshot().clone(), hs)?;
                eprintln!("installed checkpoint {}", self.raw.store().floor());
            }
            let committed = r.take_committed_entries();
            let reads = r.take_read_states();
            // raft-rs separates leader replication traffic from messages
            // requiring stable storage. Let remote fsync overlap local fsync.
            // No vote receipt or client ACK can cross the flush below.
            self.send(r.take_messages())?;
            self.save(r.entries(), r.hs().cloned(), &committed)?;
            self.send(r.take_persisted_messages())?;
            let mut light = self.raw.advance_append(r);
            let hs = light.commit_index().map(|commit| {
                let mut hs = self.raw.store().hard.clone();
                hs.commit = commit;
                hs
            });
            self.save(&[], hs, &light.take_committed_entries())?;
            self.send(light.take_messages())?;
            if self.raw.store().applied > before {
                let index = self.raw.store().applied;
                self.raw.advance_apply_to(index);
                self.applied.send_replace(index);
                if self.raw.raft.state == StateRole::Leader {
                    while self
                        .writes
                        .first_key_value()
                        .is_some_and(|(&n, _)| n <= index)
                    {
                        let (n, tx) = self.writes.pop_first().unwrap();
                        let _ = tx.send(n);
                    }
                }
            }
            for state in reads {
                if let Some(waiters) = self.reads.remove(&state.request_ctx) {
                    for tx in waiters {
                        let _ = tx.send(state.index);
                    }
                }
            }
        }
        Ok(())
    }
    // One local MsgPropose produces distinct ordered entries, with one
    // AppendEntries round and one durable journal flush per voter.
    fn calls(&mut self, calls: Vec<Call>, path: &std::path::Path) -> Result<()> {
        if self.raw.raft.state != StateRole::Leader {
            return Ok(());
        }
        let mut readers = Vec::new();
        let mut entries = Vec::new();
        let mut replies: Vec<Answer> = Vec::new();
        let mut size = 0;
        for c in calls {
            match c {
                Call::Read(tx) => {
                    if self.writes.values().any(|p| p.is_closed())
                        || replies.iter().any(|p| p.is_closed())
                        || tx.is_closed()
                        || self.reads.len() >= 2048
                    {
                        continue;
                    }
                    readers.push(tx);
                }
                Call::Write(data, tx, _permit) => {
                    if tx.is_closed()
                        || self.writes.len() + entries.len() >= 32
                        || size + data.len() > FRAME_LIMIT / 2
                    {
                        continue;
                    }
                    size += data.len();
                    entries.push(Entry {
                        data,
                        ..Default::default()
                    });
                    replies.push(tx);
                }
            }
        }
        // All waiters arrived before this quorum round began.
        if !readers.is_empty() {
            self.nonce += 1;
            let key = self.nonce.to_be_bytes().to_vec();
            self.reads.insert(key.clone(), readers);
            self.raw.read_index(key);
        }
        if entries.is_empty() || self.pressured || fs2::available_space(path)? < 512 * 1024 * 1024 {
            return Ok(());
        }
        let mut msg = Message::default();
        msg.set_msg_type(MessageType::MsgPropose);
        msg.from = self.raw.raft.id;
        msg.set_entries(entries);
        let last = self.raw.raft.raft_log.last_index();
        if self.raw.raft.step(msg).is_ok()
            && self.raw.raft.raft_log.last_index() == last + replies.len() as u64
        {
            for (i, tx) in replies.into_iter().enumerate() {
                self.writes.insert(last + i as u64 + 1, tx);
            }
        }
        Ok(())
    }
}

// Drop all serving sockets, pooled connections and background jobs on a lost
// term. A fresh process reopens the same durable journal as a follower.
fn retire() -> ! {
    eprintln!("retiring regional writer");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = std::process::Command::new(std::env::current_exe().unwrap())
            .args(std::env::args_os().skip(1))
            .exec();
        eprintln!("cannot restart voter: {error}");
    }
    std::process::exit(75)
}

pub async fn run(
    file: String,
    cfg: ServerConfig,
    bind: String,
    keys: HashMap<String, String>,
) -> Result<()> {
    let mut c: Config = toml::from_str(&std::fs::read_to_string(file)?)?;
    c.validate(&bind)?;
    let (tx, mut incoming) = mpsc::channel(128);
    let (lost, mut failures) = mpsc::channel(32);
    let (calls, mut commands) = mpsc::channel(256);
    let mut nodes = Vec::new();
    let mut positions = Vec::new();
    let mut cursors = Vec::new();
    let mut disks = Vec::new();
    for group in 0..c.groups {
        let config = Config { group, ..c.clone() };
        let path = config.path();
        ensure!(
            path.is_file()
                || (std::env::var("PRIVCHAT_RAFT_BOOTSTRAP").as_deref() == Ok("1")
                    && !path.parent().unwrap().join("owner").exists()),
            "missing voter journal, bootstrap only on a new machine"
        );
        let disk = Disk::open(
            &path,
            &format!("{}/{}", config.identity(), c.node_id),
            c.bootstrap(),
        )?;
        ensure!(
            disk.members
                .voters
                .iter()
                .chain(&disk.members.learners)
                .chain(&disk.members.voters_outgoing)
                .all(|id| c.peers.iter().any(|p| p.id == *id)),
            "missing active member route"
        );
        disks.push((config, disk));
    }
    let outbound = net::serve(&c, &cfg, tx, lost).await?;
    let send_budget = byte_budget();
    for (config, disk) in disks {
        let rc = raft::Config {
            id: c.node_id,
            applied: disk.applied,
            pre_vote: true,
            check_quorum: true,
            election_tick: 15,
            heartbeat_tick: 2,
            max_size_per_msg: FRAME_LIMIT as u64 / 2,
            max_inflight_msgs: 8,
            max_uncommitted_size: 8 * 1024 * 1024,
            max_committed_size_per_ready: 4 * 1024 * 1024,
            ..Default::default()
        };
        let (applied, _) = watch::channel(disk.applied);
        let (persisted, pos) = watch::channel(0);
        positions.push(pos);
        cursors.push(persisted);
        nodes.push(Node {
            marker: 0,
            lag: None,
            pressured: false,
            archive: None,
            config,
            applied,
            raw: RawNode::new(&rc, disk, &slog::Logger::root(slog::Discard, slog::o!()))?,
            outbound: outbound.clone(),
            send_budget: send_budget.clone(),
            reads: HashMap::new(),
            writes: BTreeMap::new(),
            nonce: 0,
        });
    }
    let client = Arc::new(Client {
        budget: byte_budget(),
        calls,
        persisted: positions,
    });
    let mut service = None;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut count = 0u64;
    let mut serving: Option<Vec<u64>> = None;
    loop {
        for node in &mut nodes {
            node.drive()?;
        }
        let mut ready = true;
        for (i, n) in nodes.iter().enumerate() {
            let disk = n.raw.store();
            let term = disk.hard.term;
            let leader = n.raw.raft.state == StateRole::Leader;
            if let Some(active) = &serving {
                if !leader || active[i] != term {
                    retire()
                }
            }
            ready &= leader && disk.applied > 0 && disk.term(disk.applied)? == term;
        }
        if serving.is_none() && ready {
            let terms: Vec<_> = nodes.iter().map(|n| n.raw.store().hard.term).collect();
            eprintln!("regional leader node={} terms={terms:?}", c.node_id);
            serving = Some(terms.clone());
            regional::install(client.clone())?;
            let (cfg, bind, keys) = (cfg.clone(), bind.clone(), keys.clone());
            let projects: Vec<_> = nodes
                .iter()
                .enumerate()
                .map(|(i, n)| {
                    (
                        n.config.clone(),
                        terms[i],
                        n.applied.subscribe(),
                        cursors[i].clone(),
                        n.raw.store().floor(),
                    )
                })
                .collect();
            service = Some(tokio::spawn(async move {
                let url = cfg.database_url.clone();
                let app = loop {
                    match ChatServer::new(cfg.clone()).await {
                        Ok(app) => break app,
                        Err(e) if e.to_string().contains("单实例门禁失败") => {
                            eprintln!("waiting for previous PostgreSQL writer: {e}");
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                        Err(e) => return Err(e.into()),
                    }
                };
                projection::start(projects, &url).await?;
                while let Err(e) = regional::barrier().await {
                    eprintln!("waiting for durable prefix: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                app.run_msg(bind, keys).await?;
                Ok::<_, anyhow::Error>(())
            }));
        }
        tokio::select! {
            _=tick.tick()=>{
                count+=1;
                let coordinator=nodes[0].raw.raft.leader_id;
                for (i,node) in nodes.iter_mut().enumerate(){
                    node.raw.tick();
                    // Keep a single owner of the legacy dispatch worker and
                    // PostgreSQL advisory lock. No shard bypasses quorum.
                    if i>0 && coordinator!=0 && coordinator!=c.node_id && node.raw.raft.state==StateRole::Leader &&
                        node.raw.store().members.voters.contains(&coordinator) && count%5==0{
                        node.raw.transfer_leader(coordinator);
                    }
                    if count%10==0{
                        node.reads.retain(|_,v|v.iter().any(|tx|!tx.is_closed()));
                        if serving.is_some() && node.raw.raft.state==StateRole::Leader{
                            let persisted=*client.persisted[i].borrow();
                            if let Err(e)=node.maintain(&c,persisted).await{eprintln!("raft maintenance: {e:#}");}
                            let disk=node.raw.store();
                            let pending=disk.last_index()?.saturating_sub(persisted);
                            if pending==0{node.lag=None}
                            else if node.lag.is_none_or(|(p,_)|p!=persisted){node.lag=Some((persisted,std::time::Instant::now()))}
                            let stalled=node.lag.map_or(0,|(_,t)|t.elapsed().as_secs());
                            let bytes=disk.pending_bytes(persisted)?;
                            node.pressured=pending>=4096 || bytes>=64*1024*1024 || stalled>=10;
                            eprintln!("raft pending={pending} bytes={bytes} stalled_s={stalled} throttled={} group={i}",node.pressured);
                            eprintln!("raft node={} group={i} term={} committed={} applied={} persisted={persisted} checkpoint={}",c.node_id,disk.hard.term,disk.hard.commit,disk.applied,disk.floor());
                        }
                    }
                }
                if service.as_ref().is_some_and(|j|j.is_finished()){
                    service.take().unwrap().await??;
                    return Ok(())
                }
            }
            Some(id)=failures.recv()=>for node in &mut nodes {
                node.raw.report_snapshot(id,raft::SnapshotStatus::Failure);
                node.raw.report_unreachable(id);
            },
            Some((group,m,_permit))=incoming.recv()=>if let Err(e)=nodes[group].raw.step(m){eprintln!("raft step: {e}");},
            Some((group,call))=commands.recv()=>{
                if matches!(&call,Call::Write(..)){tokio::time::sleep(Duration::from_millis(5)).await;}
                let mut batches=BTreeMap::new();
                batches.insert(group,vec![call]);
                for _ in 0..31{
                    let Ok((g,next))=commands.try_recv() else{break};
                    batches.entry(g).or_default().push(next);
                }
                for (g,batch) in batches{
                    let path=nodes[g].config.path();
                    nodes[g].calls(batch,&path)?;
                }
            },
            _=tokio::signal::ctrl_c()=>return Ok(()),
            else=>bail!("voter stopped"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partition_v1_is_stable() {
        assert_eq!(
            [0, 1, 42, u64::MAX].map(channel_partition),
            [0, 1509, 1570, 3451]
        );
    }
    fn fixture() -> Config {
        Config {
            node_id: 1,
            cluster: "dev".into(),
            region: "east".into(),
            dir: "tmp".into(),
            archive_dir: None,
            checkpoint_entries: 8,
            groups: 1,
            group: 0,
            peers: (1..=3)
                .map(|id| Peer {
                    id,
                    region: "east".into(),
                    addr: format!("127.0.0.1:{}", 9200 + id),
                    msg: format!("127.0.0.1:{}", 9300 + id),
                    pin: "test".into(),
                    spare: false,
                })
                .collect(),
        }
    }
    #[test]
    fn archive_retry_verifies_existing_bytes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = fixture();
        c.dir = dir.path().into();
        c.archive_dir = Some(c.dir.join("archive"));
        let archive = c.archive_dir.as_ref().unwrap();
        std::fs::create_dir(archive)?;
        let mut d = Disk::open(&c.path(), &format!("{}/1", c.identity()), c.bootstrap())?;
        let entry = Entry {
            index: 1,
            term: 1,
            ..Default::default()
        };
        d.save(
            &[entry.clone()],
            Some(HardState {
                term: 1,
                vote: 1,
                commit: 1,
            }),
            &[entry],
            &BTreeMap::new(),
        )?;
        let cert = archive::publish(c.clone(), 0, 1)?;
        assert_eq!(cert, archive::publish(c.clone(), 0, 1)?);
        let path = std::fs::read_dir(archive)?.next().unwrap()?.path();
        std::fs::write(path, b"truncated")?;
        assert!(archive::publish(c.clone(), 0, 1).is_err());
        assert!(archive::publish(c, 0, 2).is_err());
        assert_eq!((d.floor(), d.last_index()?), (0, 1));
        Ok(())
    }
    #[test]
    fn fixed_regional_voters_only() {
        let mut c = fixture();
        let local = "127.0.0.1:9301";
        c.validate(local).unwrap();
        let identity = c.identity();
        c.peers.reverse();
        c.validate(local).unwrap();
        assert_eq!(identity, c.identity());
        assert!(c.validate("127.0.0.1:9302").is_err());
        c.peers[1].region = "west".into();
        assert!(c.validate(local).is_err());
        c.peers[1].region = "east".into();
        c.peers[2].id = 2;
        assert!(c.validate(local).is_err());
        c.peers.pop();
        assert!(c.validate(local).is_err());
    }
}
