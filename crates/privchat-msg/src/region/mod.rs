//! Fixed regional voter set. A single group owns all logical partitions.
//! Only a leader that has committed its own term may start the Msg runtime.
mod disk;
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
}
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Config {
    cluster: String,
    region: String,
    node_id: u64,
    dir: PathBuf,
    peers: Vec<Peer>,
}
impl Config {
    fn identity(&self) -> String {
        serde_json::to_string(&(
            "regional-v1",
            &self.cluster,
            &self.region,
            self.peers.iter().map(|p| p.id).collect::<Vec<_>>(),
        ))
        .unwrap()
    }
    fn validate(&mut self, bind: &str) -> Result<()> {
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
            matches!(self.peers.len(), 3 | 5 | 7),
            "require 3, 5 or 7 fixed voters"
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
type Answer = oneshot::Sender<u64>;
enum Call {
    Read(Answer),
    Write(Vec<u8>, Answer),
}
struct Client {
    calls: mpsc::Sender<Call>,
    persisted: watch::Receiver<u64>,
}
#[async_trait::async_trait]
impl Authority for Client {
    async fn replicate(&self, bytes: Vec<u8>) -> Result<()> {
        ensure!(
            bytes.len() <= FRAME_LIMIT / 2,
            "event exceeds regional entry budget"
        );
        let (tx, rx) = oneshot::channel();
        self.calls
            .try_send(Call::Write(bytes, tx))
            .map_err(|_| anyhow::anyhow!("proposal queue unavailable"))?;
        timeout(Duration::from_secs(6), rx)
            .await
            .context("outcome unknown")??;
        Ok(())
    }
    async fn barrier(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.calls
            .try_send(Call::Read(tx))
            .map_err(|_| anyhow::anyhow!("read queue unavailable"))?;
        let mut pos = self.persisted.clone();
        timeout(Duration::from_secs(6), async move {
            let idx = rx.await?;
            pos.wait_for(|n| *n >= idx).await?;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("read barrier timed out")?
    }
}

struct Node {
    raw: RawNode<Disk>,
    outbound: BTreeMap<u64, mpsc::Sender<Bytes>>,
    reads: HashMap<Vec<u8>, Vec<Answer>>,
    writes: BTreeMap<u64, Answer>,
    nonce: u64,
    applied: watch::Sender<u64>,
}
impl Node {
    fn send(&mut self, msgs: Vec<Message>) -> Result<()> {
        for m in msgs {
            let to = m.to;
            let p = Bytes::from(m.encode_to_vec());
            ensure!(p.len() <= FRAME_LIMIT, "oversized raft transfer");
            if self
                .outbound
                .get(&to)
                .context("invalid voter route")?
                .try_send(p)
                .is_err()
            {
                self.raw.report_unreachable(to);
            }
        }
        Ok(())
    }
    fn drive(&mut self) -> Result<()> {
        while self.raw.has_ready() {
            let mut r = self.raw.ready();
            ensure!(
                r.snapshot().is_empty(),
                "unexpected snapshot on retained-log group"
            );
            let committed = r.take_committed_entries();
            let reads = r.take_read_states();
            // raft-rs separates leader replication traffic from messages
            // requiring stable storage. Let remote fsync overlap local fsync.
            // No vote receipt or client ACK can cross the flush below.
            self.send(r.take_messages())?;
            let before = self.raw.store().applied;
            self.raw
                .mut_store()
                .flush(r.entries(), r.hs().cloned(), &committed)?;
            self.send(r.take_persisted_messages())?;
            let mut light = self.raw.advance_append(r);
            let hs = light.commit_index().map(|commit| {
                let mut hs = self.raw.store().hard.clone();
                hs.commit = commit;
                hs
            });
            self.raw
                .mut_store()
                .flush(&[], hs, &light.take_committed_entries())?;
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
                Call::Write(data, tx) => {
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
        if entries.is_empty() || fs2::available_space(path)? < 512 * 1024 * 1024 {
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
    let path = c.dir.join("raft.sqlite");
    ensure!(
        path.exists() || std::env::var("PRIVCHAT_RAFT_BOOTSTRAP").as_deref() == Ok("1"),
        "missing voter journal: explicitly bootstrap only a new cluster"
    );
    let disk = Disk::open(
        &path,
        &format!("{}/{}", c.identity(), c.node_id),
        c.peers.iter().map(|p| p.id).collect(),
    )?;
    let config = raft::Config {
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
    let (applied, rx) = watch::channel(disk.applied);
    let (tx, mut incoming) = mpsc::channel(64);
    let (lost, mut failures) = mpsc::channel(32);
    let (calls, mut commands) = mpsc::channel(128);
    let (persisted, pos) = watch::channel(0);
    let client = Arc::new(Client {
        calls,
        persisted: pos,
    });
    let mut node = Node {
        raw: RawNode::new(
            &config,
            disk,
            &slog::Logger::root(slog::Discard, slog::o!()),
        )?,
        outbound: net::serve(&c, &cfg, tx, lost).await?,
        reads: HashMap::new(),
        writes: BTreeMap::new(),
        nonce: 0,
        applied,
    };
    let mut service = None;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut count = 0;
    let mut serving_term = None;
    loop {
        node.drive()?;
        let store = node.raw.store();
        let term = store.hard.term;
        let leader = node.raw.raft.state == StateRole::Leader;
        if let Some(prev) = serving_term {
            if !leader || term != prev {
                retire()
            }
        } else if leader && store.applied > 0 && store.term(store.applied)? == term {
            serving_term = Some(term);
            eprintln!(
                "regional leader node={} term={term} index={}",
                c.node_id, store.applied
            );
            regional::install(client.clone())?;
            let (cfg, c, bind, keys, rx, persisted) = (
                cfg.clone(),
                c.clone(),
                bind.clone(),
                keys.clone(),
                rx.clone(),
                persisted.clone(),
            );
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
                projection::start(&c, &url, term, rx, persisted).await?;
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
                node.raw.tick();
                count+=1;
                if count%10==0 {
                    node.reads.retain(|_,v|v.iter().any(|tx|!tx.is_closed()));
                    if leader{
                        let disk=node.raw.store();
                        eprintln!("raft node={} term={term} committed={} applied={} persisted={}",c.node_id,disk.hard.commit,disk.applied,*client.persisted.borrow());
                    }
                    if service.as_ref().is_some_and(|j|j.is_finished()){
                        service.take().unwrap().await??;
                        return Ok(())
                    }
                }
            }
            Some(id)=failures.recv()=>node.raw.report_unreachable(id),
            Some(m)=incoming.recv()=>{if let Err(e)=node.raw.step(m){eprintln!("raft step: {e}");}}
            Some(call)=commands.recv()=>{
                // Group concurrent proposals in one journal sync. Never defer
                // ballots or heartbeats by more than this bounded window.
                if matches!(&call,Call::Write(..)){
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let mut batch=vec![call];
                for _ in 0..31{
                    let Ok(next)=commands.try_recv() else {break};
                    batch.push(next);
                }
                node.calls(batch,&path)?;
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
    fn fixed_regional_voters_only() {
        let mut c = Config {
            node_id: 1,
            cluster: "dev".into(),
            region: "east".into(),
            dir: "tmp".into(),
            peers: (1..=3)
                .map(|id| Peer {
                    id,
                    region: "east".into(),
                    addr: format!("127.0.0.1:{}", 9200 + id),
                    msg: format!("127.0.0.1:{}", 9300 + id),
                    pin: "test".into(),
                })
                .collect(),
        };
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
