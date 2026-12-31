use crate::config::Config;
type Budget = std::sync::Arc<tokio::sync::Semaphore>;
type Permit = tokio::sync::OwnedSemaphorePermit;
use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use msgtrans::*;
use raft::prelude::{Message, MessageType::*};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::mpsc::{self, Sender};

// Separate TCP connections prevent a snapshot or a slow AppendEntries
// stream from occupying the heartbeat queue.
pub const CONTROL: usize = 0;
pub const LOG: usize = 1;
pub const SNAPSHOT: usize = 2;
pub type Lanes<T> = [T; 3];
pub type Links = Lanes<Sender<(Bytes, Transfer)>>;
type Inbound = (usize, Message, Transfer);

const BYTES: Lanes<usize> = [4 << 20, 52 << 20, 8 << 20];
const SEND: Lanes<usize> = [32, 16, 4];
const RECEIVE: Lanes<usize> = [64, 128, 8];
pub type Transfer = (Permit, Option<(Permit, Permit)>);

// A hot group can burst up to half the lane. Reserve outbound slots
// per destination so one disconnected peer cannot consume another's slots.
pub struct Limits {
    pub total: Lanes<Budget>,
    groups: Vec<Lanes<Budget>>,
    slots: BTreeMap<u64, Vec<Lanes<Budget>>>,
    refusals: Vec<std::sync::atomic::AtomicU64>,
}

impl Limits {
    pub fn new(groups: usize, peers: Option<impl Iterator<Item = u64>>) -> Arc<Self> {
        let lanes = |counts: Lanes<usize>| counts.map(|n| Arc::new(tokio::sync::Semaphore::new(n)));
        let per_group =
            |counts: Lanes<usize>| (0..groups).map(|_| lanes(counts.map(|n| n / 2))).collect();
        let mut slots = BTreeMap::new();
        if groups > 1 {
            if let Some(ids) = peers {
                for id in ids {
                    slots.insert(id, per_group(SEND));
                }
            } else {
                slots.insert(0, per_group(RECEIVE));
            }
        }
        Arc::new(Self {
            total: lanes(BYTES),
            groups: per_group(BYTES),
            slots,
            refusals: (0..groups).map(|_| Default::default()).collect(),
        })
    }

    /// Reserve both byte and queue capacity before allocating a frame.
    pub fn enqueue(
        &self,
        group: usize,
        outbound: &BTreeMap<u64, Links>,
        m: &Message,
    ) -> Result<bool> {
        let encoded = crate::wire::len(m);
        let class = classify(m, || encoded);
        let grouped = self.groups.len() > 1;
        let len = encoded + usize::from(grouped);
        ensure!(len <= crate::FRAME_LIMIT, "oversized raft transfer");
        let links = outbound.get(&m.to).context("invalid voter route")?;
        let Some(permit) = self.reserve(group, m.to, class, len) else {
            return Ok(false);
        };
        let Ok(slot) = links[class].try_reserve() else {
            return Ok(false);
        };
        let mut data = Vec::with_capacity(len);
        if grouped {
            data.push(group as u8);
        }
        crate::wire::encode(m, &mut data)?;
        debug_assert_eq!(len, data.len());
        slot.send((Bytes::from(data), permit));
        Ok(true)
    }

    pub fn refused(&self, group: usize) -> u64 {
        self.refusals[group].load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn reserve(
        &self,
        group: usize,
        peer: u64,
        class: usize,
        len: usize,
    ) -> Option<Transfer> {
        let take = || {
            let local = if self.groups.len() > 1 {
                let slots = self.slots.get(&peer)?[group][class]
                    .clone()
                    .try_acquire_owned()
                    .ok()?;
                let bytes = self.groups[group][class]
                    .clone()
                    .try_acquire_many_owned(len as u32)
                    .ok()?;
                Some((slots, bytes))
            } else {
                None
            };
            let total = self.total[class]
                .clone()
                .try_acquire_many_owned(len as u32)
                .ok()?;
            Some((total, local))
        };
        let permit = take();
        if permit.is_none() {
            self.refusals[group].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        permit
    }
}

pub fn lane(m: &Message) -> usize {
    classify(m, || super::wire::len(m))
}

fn classify(m: &Message, encoded_len: impl FnOnce() -> usize) -> usize {
    match m.get_msg_type() {
        MsgSnapshot => SNAPSHOT,
        MsgAppend => LOG,
        MsgPropose if !m.entries.is_empty() => LOG,
        _ if encoded_len() > 64 * 1024 => LOG,
        _ => CONTROL,
    }
}

#[derive(Clone, Copy)]
pub enum Idle {
    Follower {
        local: u64,
        term: u64,
        leader: u64,
        pending_end: Option<u64>,
        read_ceiling: Option<u64>,
    },
    ShardLeader {
        coordinator: u64,
    },
}
impl Idle {
    pub fn accepts_read(self, msg: &Message) -> bool {
        if msg.reject {
            return false;
        }
        match self {
            Self::Follower {
                local,
                term,
                leader,
                read_ceiling: Some(applied),
                ..
            } => {
                msg.get_msg_type() == MsgHeartbeat
                    && msg.to == local
                    && msg.term == term
                    && msg.from == leader
                    && !msg.context.is_empty()
                    && msg.entries.is_empty()
                    && msg.commit <= applied
            }
            Self::ShardLeader { coordinator } => {
                msg.get_msg_type() == MsgReadIndex
                    && msg.term == 0
                    && msg.from == coordinator
                    && msg.entries.len() == 1
                    && !msg.entries[0].data.is_empty()
            }
            _ => false,
        }
    }

    fn accepts(self, msg: &Message) -> bool {
        match self {
            Self::Follower {
                term,
                leader,
                pending_end,
                ..
            } => {
                // A commit-only append can unblock an already durable prefix.
                // Exclude probes and stale or speculative positions. RawNode
                // still verifies the preceding term and index before apply.
                msg.get_msg_type() == MsgAppend
                    && msg.term == term
                    && msg.from == leader
                    && (!msg.entries.is_empty()
                        || (pending_end == Some(msg.index)
                            && msg.index == msg.commit
                            && msg.log_term == term))
            }
            Self::ShardLeader { coordinator } => {
                msg.get_msg_type() == MsgPropose
                    && !msg.reject
                    && msg.term == 0
                    && msg.from == coordinator
                    && !msg.entries.is_empty()
                    && msg.entries.len() <= 32
                    && msg.entries.iter().all(|e| !e.data.is_empty())
            }
        }
    }
}

// A batch only contains distinct non-coordinator groups. Even a higher
// term in a heartbeat can only change that shard's own RawNode. Never
// fold elections, membership management or forwarded writes into a batch.
pub fn batchable(group: usize, msg: &Message) -> bool {
    group != 0
        && matches!(
            msg.get_msg_type(),
            MsgAppend
                | MsgAppendResponse
                | MsgReadIndex
                | MsgReadIndexResp
                | MsgHeartbeat
                | MsgHeartbeatResponse
        )
}

pub struct Inbox {
    lanes: Lanes<mpsc::Receiver<Inbound>>,
    pending: Lanes<Option<Inbound>>,
}
pub fn inbox() -> (Lanes<Sender<Inbound>>, Inbox) {
    let (control, c) = mpsc::channel(RECEIVE[CONTROL]);
    let (log, l) = mpsc::channel(RECEIVE[LOG]);
    let (snapshot, s) = mpsc::channel(RECEIVE[SNAPSHOT]);
    (
        [control, log, snapshot],
        Inbox {
            lanes: [c, l, s],
            pending: [None, None, None],
        },
    )
}
impl Inbox {
    pub async fn recv(&mut self) -> Option<Inbound> {
        // Keep lookahead in the lane's own select branch. An endless stream
        // of duplicate-group appends cannot take priority over heartbeats.
        async fn take(
            pending: &mut Option<Inbound>,
            rx: &mut mpsc::Receiver<Inbound>,
        ) -> Option<Inbound> {
            match pending.take() {
                Some(frame) => Some(frame),
                None => rx.recv().await,
            }
        }
        let [control, log, snapshot] = &mut self.lanes;
        let [c, l, s] = &mut self.pending;
        tokio::select! {
            m=take(c,control)=>m,
            m=take(l,log)=>m,
            m=take(s,snapshot)=>m,
        }
    }
    // Only take data for an idle group. Proposal tickets, authority and
    // backpressure are still checked by receive_shard. Never bypass FIFO. A
    // cancelled receive must leave both the message and its permits intact.
    pub async fn idle_frame(
        &mut self,
        eligible: &[Option<Idle>; 16],
        reads: u64,
        accepts_reply: impl Fn(usize, &Message) -> bool,
    ) -> Option<Inbound> {
        let [control, log, _] = &mut self.lanes;
        // A previous round may have parked the response before the
        // corresponding local append finished. Recheck only the FIFO head.
        let accepts = |group: usize, msg: &Message| {
            if msg.get_msg_type() == MsgAppendResponse {
                return !msg.reject && accepts_reply(group, msg);
            }
            reads & (1 << group) == 0
                && (eligible[group].is_some_and(|idle| idle.accepts_read(msg))
                    || accepts_reply(group, msg))
        };
        if self.pending[CONTROL]
            .as_ref()
            .is_some_and(|(g, m, _)| accepts(*g, m))
        {
            return self.pending[CONTROL].take();
        }
        let next = match self.pending[LOG].take() {
            Some(frame) => frame,
            None => tokio::select! {
                biased;
                frame=log.recv()=>frame?,
                frame=control.recv(),if self.pending[CONTROL].is_none()=>{
                    let frame=frame?;
                    let group=frame.0;
                    if accepts(group, &frame.1) {
                        return Some(frame);
                    }
                    // Keep the original lane's permit across cancellation.
                    // An unrelated control frame cannot stall eligible appends.
                    self.pending[CONTROL]=Some(frame);
                    log.recv().await?
                }
            },
        };
        if eligible[next.0].is_some_and(|idle| idle.accepts(&next.1)) {
            return Some(next);
        }
        self.pending[LOG] = Some(next);
        None
    }

    // Keep both lookahead slots and permits in the inbox when a worker
    // completes first. A parked frame blocks only its own FIFO lane.
    pub async fn completed_frame(
        &mut self,
        append: impl FnOnce(usize, &Message) -> Option<tokio::time::Instant>,
        read: impl Fn(usize, &Message) -> bool,
        commit: impl Fn(usize, &Message) -> bool,
        control_open: bool,
        log_open: bool,
    ) -> (usize, Option<Inbound>) {
        let [control, log, _] = &mut self.lanes;
        let [pending, next_log, _] = &mut self.pending;
        let take_control = async {
            if pending.is_none() {
                *pending = control.recv().await;
            }
            let (group, msg, _) = pending.as_ref()?;
            if msg.reject {
                return None;
            }
            match msg.get_msg_type() {
                MsgAppendResponse => {
                    let slow_after = append(*group, msg)?;
                    // Keep the head and its permit parked if a worker finishes
                    // before the slow-disk deadline. Do not delay read replies.
                    if tokio::time::Instant::now() < slow_after {
                        tokio::time::sleep_until(slow_after).await;
                    }
                }
                MsgReadIndexResp | MsgHeartbeatResponse | MsgHeartbeat if read(*group, msg) => (),
                _ => return None,
            }
            pending.take()
        };
        let take_commit = async {
            if next_log.is_none() {
                *next_log = log.recv().await;
            }
            let (group, msg, _) = next_log.as_ref()?;
            if msg.get_msg_type() == MsgAppend
                && msg.entries.is_empty()
                && !msg.reject
                && commit(*group, msg)
            {
                next_log.take()
            } else {
                None
            }
        };
        tokio::select! {
            biased;
            next = take_control, if control_open => (CONTROL, next),
            next = take_commit, if log_open => (LOG, next),
        }
    }

    #[cfg(test)]
    async fn completed_control(
        &mut self,
        slow_after: tokio::time::Instant,
        append: impl FnOnce(usize, &Message) -> bool,
        read: impl Fn(usize, &Message) -> bool,
    ) -> Option<Inbound> {
        self.completed_frame(
            |g, m| append(g, m).then_some(slow_after),
            read,
            |_, _| false,
            true,
            false,
        )
        .await
        .1
    }

    // Only drain an already queued prefix of independent shard traffic.
    // Never wait to form a batch or pass an earlier frame in the same lane.
    pub fn next_independent(&mut self, class: usize, seen: u64) -> Option<Inbound> {
        if self.pending[class].is_some() || seen.count_ones() >= 4 {
            return None;
        }
        let next = self.lanes[class].try_recv().ok()?;
        if !batchable(next.0, &next.1) || seen & (1 << next.0) != 0 {
            self.pending[class] = Some(next);
            return None;
        }
        Some(next)
    }
}

// One round trip per TCP lane, never part of a Raft acknowledgment.
// Keep PCR1 credentials readable so a pre-handshake peer can be diagnosed.
const HELLO: &[u8] = b"PCRW\x01\xf7";
const INCOMPATIBLE: &[u8] = b"PCRW-incompatible";

#[derive(Default)]
struct PeerSessions {
    accepted: std::sync::Mutex<BTreeMap<SessionId, u64>>,
    server: std::sync::OnceLock<std::sync::Weak<TransportServer>>,
}

impl PeerSessions {
    fn accept(&self, session: SessionId, peer: u64, hello: &[u8]) -> bool {
        let mut accepted = self.accepted.lock().unwrap();
        if hello != HELLO || accepted.contains_key(&session) {
            accepted.remove(&session);
            return false;
        }
        accepted.insert(session, peer);
        true
    }

    fn allows(&self, session: SessionId, peer: u64) -> bool {
        self.accepted.lock().unwrap().get(&session) == Some(&peer)
    }

    fn forget(&self, session: SessionId) {
        self.accepted.lock().unwrap().remove(&session);
    }

    async fn close(&self, session: SessionId) {
        self.forget(session);
        if let Some(server) = self.server.get().and_then(std::sync::Weak::upgrade) {
            let _ = server.close_session(session).await;
        }
    }
}

#[test]
fn require_matching_wire_hello_per_connection_and_peer() {
    let sessions = PeerSessions::default();
    let id = SessionId::new(9);
    assert!(!sessions.allows(id, 1));
    assert!(!sessions.accept(id, 1, b"PCRW\x00"));
    assert!(!sessions.allows(id, 1));
    assert!(sessions.accept(id, 1, HELLO));
    assert!(sessions.allows(id, 1));
    assert!(!sessions.allows(id, 2));
    assert!(!sessions.allows(id.next(), 1));
    assert!(!sessions.accept(id, 2, HELLO));
    assert!(!sessions.allows(id, 1));
    assert!(sessions.accept(id.next(), 1, HELLO));
    sessions.forget(id.next());
    assert!(!sessions.allows(id.next(), 1));
}

struct Listener {
    sessions: Arc<PeerSessions>,
    budget: Arc<Limits>,
    id: u64,
    headers: BTreeMap<u64, Bytes>,
    inbound: Lanes<Sender<Inbound>>,
    groups: usize,
}
#[async_trait::async_trait]
impl SessionHandler for Listener {
    async fn on_request(&self, session: SessionId, p: Packet, reply: Responder) {
        let Some((&from, _)) = self
            .headers
            .iter()
            .find(|(_, h)| h.as_ref() == p.metadata())
        else {
            self.sessions.close(session).await;
            return;
        };
        let ok = self.sessions.accept(session, from, p.payload());
        let response = if ok { HELLO } else { INCOMPATIBLE };
        let sent = tokio::time::timeout(Duration::from_secs(1), reply.respond(response)).await;
        if !ok || !matches!(sent, Ok(Ok(_))) {
            eprintln!("Raft peer {from} failed PCRW/1 handshake; check voter versions");
            self.sessions.close(session).await;
        }
    }

    async fn on_disconnected(&self, session: SessionId, _: CloseReason) {
        self.sessions.forget(session);
    }

    async fn on_message(&self, session: SessionId, p: Packet, _: SessionSender) {
        // msgtrans also delivers unmatched responses here after cancellation.
        // A late receipt must never be dispatched as a new one-way frame.
        if p.packet_type() != msgtrans::PacketType::OneWay {
            return;
        }
        let Some((&from, _)) = self
            .headers
            .iter()
            .find(|(_, h)| h.as_ref() == p.metadata())
        else {
            self.sessions.close(session).await;
            return;
        };
        if !self.sessions.allows(session, from) {
            eprintln!(
                "Raft peer {from} sent data without PCRW/1 handshake; upgrade all voters together"
            );
            self.sessions.close(session).await;
            return;
        }
        if p.payload().len() > super::FRAME_LIMIT {
            return;
        }
        let mut data = &p.payload()[..];
        let group = if self.groups > 1 {
            let Some((&id, tail)) = data.split_first() else {
                return;
            };
            if id as usize >= self.groups {
                return;
            }
            data = tail;
            id as usize
        } else {
            0
        };
        let Ok(m) = super::wire::decode(data) else {
            eprintln!("Raft peer {from} sent invalid PCRW/1 frame; closing lane");
            self.sessions.close(session).await;
            return;
        };
        if m.to != self.id
            || m.from != from
            || !matches!(
                m.get_msg_type(),
                MsgSnapshot
                    | MsgAppend
                    | MsgAppendResponse
                    | MsgRequestVote
                    | MsgRequestVoteResponse
                    | MsgHeartbeat
                    | MsgHeartbeatResponse
                    | MsgRequestPreVote
                    | MsgRequestPreVoteResponse
                    | MsgTimeoutNow
                    | MsgReadIndex
                    | MsgPropose
                    | MsgReadIndexResp
            )
        {
            return;
        }
        let class = lane(&m);
        let Some(permit) = self.budget.reserve(group, 0, class, p.payload().len()) else {
            return;
        };
        // Only Raft's own persisted responses count. A separate transport
        // receipt would serialize each peer stream behind an extra RTT.
        let _ = self.inbound[class].send((group, m, permit)).await;
    }
}

pub async fn serve(
    c: &Config,
    certificate: &str,
    private_key: &str,
    tx: Lanes<Sender<Inbound>>,
    budget: Arc<Limits>,
    failures: Sender<(usize, u64)>,
    gates: &std::collections::HashMap<String, String>,
) -> Result<(BTreeMap<u64, Links>, privchat_internal::ingress_peer::PeerKeys)> {
    let keys: BTreeMap<String, String> =
        serde_json::from_str(&std::env::var("PRIVCHAT_RAFT_KEYS")?)
            .context("invalid Raft credentials")?;
    ensure!(
        keys.len() == c.peers.len()
            && keys
                .values()
                .collect::<std::collections::HashSet<_>>()
                .len()
                == keys.len(),
        "require distinct peer credentials"
    );
    let mut ingress_keys = privchat_internal::ingress_peer::PeerKeys::new();
    let mut headers = BTreeMap::new();
    for peer in &c.peers {
        let key = keys
            .get(&peer.id.to_string())
            .context("missing voter key")?;
        ensure!((32..=128).contains(&key.len()), "invalid voter key size");
        ensure!(!gates.values().any(|gate| gate == key), "Gate and voter keys must be distinct");
        if peer.routed {
            ingress_keys.insert(peer.id, privchat_internal::ingress_peer::PeerKey::derive(
                &c.identity(), peer.id, key.as_bytes(),
            )?);
        }
        headers.insert(
            peer.id,
            Bytes::from(serde_json::to_vec(&("PCR1", c.identity(), peer.id, key))?),
        );
    }
    let header = headers.remove(&c.node_id).context("missing node header")?;
    let own = c.peers.iter().find(|p| p.id == c.node_id).context("missing local peer")?;
    let proto = TcpServerConfig::new(&own.addr)?
        .cert_pem(std::fs::read_to_string(certificate)?)
        .key_pem(std::fs::read_to_string(private_key)?);
    let sessions = Arc::new(PeerSessions::default());
    let server = Arc::new(
        TransportServerBuilder::new()
            .protocol(proto)
            .max_connections(4 * c.peers.len())
            .build(Arc::new(Listener {
                sessions: sessions.clone(),
                budget,
                id: c.node_id,
                headers,
                inbound: tx,
                groups: c.groups,
            }))
            .await?,
    );
    let _ = sessions.server.set(Arc::downgrade(&server));
    tokio::spawn(async move {
        let result = server.serve().await;
        eprintln!("Raft listener stopped: {result:?}");
        std::process::exit(1);
    });
    Ok((outbound(c, header, failures)?, ingress_keys))
}

fn outbound(
    c: &Config,
    header: Bytes,
    failures: Sender<(usize, u64)>,
) -> Result<BTreeMap<u64, Links>> {
    let mut output = BTreeMap::new();
    for peer in &c.peers {
        if peer.id == c.node_id {
            continue;
        }
        let mut links = Vec::with_capacity(3);
        for (class, slots) in SEND.into_iter().enumerate() {
            let (send, mut receive) = mpsc::channel::<(Bytes, Transfer)>(slots);
            links.push(send);
            let multi = c.groups > 1;
            let header = header.clone();
            let lost = failures.clone();
            let id = peer.id;
            let proto = TcpClientConfig::new(&peer.addr)?
                .server_name("privchat-raft")
                .spki_pins([peer.pin.clone()])
                .connect_timeout(Duration::from_millis(600));
            tokio::spawn(async move {
                let mut active: Option<TransportClient> = None;
                let mut retry = LaneRetry::default();
                while let Some((data, _permit)) = receive.recv().await {
                    let group = if multi { data[0] as usize } else { 0 };
                    // Snapshot errors lack attempt IDs. A delayed error must
                    // not abort a newer transfer. The leader times these out.
                    let failed = || {
                        if class != SNAPSHOT {
                            let _ = lost.try_send((group, id));
                        }
                    };
                    if active.is_none() {
                        if !retry.ready(tokio::time::Instant::now()) {
                            failed();
                            continue;
                        }
                        let Ok(mut client) = TransportClientBuilder::new()
                            .protocol(proto.clone())
                            .build()
                            .await
                        else {
                            retry.failed(tokio::time::Instant::now());
                            failed();
                            continue;
                        };
                        // This outbound lane only waits for the HELLO reply via
                        // the request registry. MessageSent events must not
                        // fill an unread queue and delay disconnect handling.
                        if client.events().await.map(drop).is_err() || !matches!(
                            tokio::time::timeout(Duration::from_secs(1), client.connect()).await,
                            Ok(Ok(_))
                        ) {
                            retry.failed(tokio::time::Instant::now());
                            failed();
                            retire(client).await;
                            continue;
                        }
                        let hello = client.request_with_options(
                            Bytes::from_static(HELLO),
                            RequestOptions::new().metadata(header.clone()),
                        );
                        if !matches!(
                            tokio::time::timeout(Duration::from_secs(1), hello).await,
                            Ok(Ok(reply)) if reply.as_ref() == HELLO
                        ) {
                            eprintln!("Raft peer {id} lane {class}: PCRW/1 handshake failed or timed out; check connectivity and voter versions");
                            retry.reject_hello(tokio::time::Instant::now());
                            failed();
                            retire(client).await;
                            continue;
                        }
                        active = Some(client);
                    }
                    let send = active
                        .as_ref()
                        .unwrap()
                        .send_with_options(data, SendOptions::new().metadata(header.clone()));
                    if !matches!(
                        tokio::time::timeout(Duration::from_millis(750), send).await,
                        Ok(Ok(()))
                    ) {
                        retry.failed(tokio::time::Instant::now());
                        failed();
                        retire(active.take().unwrap()).await;
                    } else if retry.until.is_some() {
                        // A successful TLS handshake alone says nothing about
                        // a peer that closes on the first application frame.
                        retry = LaneRetry::default();
                    }
                }
            });
        }
        output.insert(
            peer.id,
            links
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid Raft lane count"))?,
        );
    }
    Ok(output)
}

// One schedule per peer and lane. Refuse stale frames via the existing
// unreachable path instead of sleeping with their permits or replaying
// earlier-term traffic. The next heartbeat can trigger a fresh dial.
#[derive(Default)]
struct LaneRetry {
    until: Option<tokio::time::Instant>,
    step: u32,
}

impl LaneRetry {
    fn ready(&self, now: tokio::time::Instant) -> bool {
        self.until.is_none_or(|at| now >= at)
    }

    fn failed(&mut self, now: tokio::time::Instant) {
        use std::hash::BuildHasher;
        // Independently jitter each failed attempt. Even at the cap the
        // delay stays below two 100 ms non-coordinator heartbeat periods.
        let floor = 10u64 << self.step;
        let jitter = std::collections::hash_map::RandomState::new().hash_one(self.step) % floor;
        self.until = Some(now + Duration::from_millis(floor + jitter));
        self.step = (self.step + 1).min(3);
    }

    fn reject_hello(&mut self, now: tokio::time::Instant) {
        self.until = Some(now + Duration::from_secs(2));
    }
}

// msgtrans owns teardown after shutdown starts. Bound how long a lane
// holds its byte permit and stalls reconnect waiting for the old socket.
async fn retire(client: TransportClient) {
    let _ = tokio::time::timeout(Duration::from_millis(500), client.shutdown()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_lane_skips_encoding_and_releases_capacity() -> Result<()> {
        let limits = Limits::new(2, Some([2].into_iter()));
        let (tx, mut rx) = mpsc::channel(1);
        let links = BTreeMap::from([(2, std::array::from_fn(|_| tx.clone()))]);
        let mut m = Message { to: 2, ..Default::default() };
        m.set_msg_type(MsgHeartbeat);
        let initial = limits.total[CONTROL].available_permits();
        assert!(limits.enqueue(1, &links, &m)?);
        let occupied = limits.total[CONTROL].available_permits();
        assert!(occupied < initial);
        // A malformed frame would fail encoding if the full queue weren't checked first.
        m.entries.push(raft::prelude::Entry { entry_type: -1, ..Default::default() });
        assert!(!limits.enqueue(1, &links, &m)?);
        assert_eq!(limits.total[CONTROL].available_permits(), occupied);
        let (frame, permit) = rx.try_recv()?;
        assert_eq!(frame[0], 1);
        assert_eq!(crate::wire::decode(&frame[1..])?.to, 2);
        drop(permit);
        assert!(limits.enqueue(1, &links, &m).is_err());
        assert_eq!(limits.total[CONTROL].available_permits(), initial);
        assert_eq!(tx.capacity(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn refused_voter_recovers_without_replaying_failed_frames() -> Result<()> {
        use tokio::time::timeout;

        let cert = rcgen::generate_simple_self_signed(vec!["privchat-raft".into()])?;
        let pin = spki_sha256_base64(cert.cert.der()).map_err(anyhow::Error::msg)?;
        let address = std::net::TcpListener::bind("127.0.0.1:0")?
            .local_addr()?
            .to_string();
        let config: Config = serde_json::from_value(serde_json::json!({
            "cluster": "test", "region": "local", "node_id": 1, "dir": ".", "groups": 2,
            "peers": [{"id": 2, "region": "local", "addr": address, "pin": pin, "msg": ""}]
        }))?;
        let header = Bytes::from_static(b"test-voter");
        let (failed, mut errors) = mpsc::channel(32);
        let links = outbound(&config, header.clone(), failed)?;
        let budget = Limits::new(2, Some(std::iter::once(2)));
        let send = |index, kind| -> Result<()> {
            let mut msg = Message {
                from: 1,
                to: 2,
                index,
                ..Default::default()
            };
            msg.set_msg_type(kind);
            let class = lane(&msg);
            let mut frame = vec![1];
            crate::wire::encode(&msg, &mut frame)?;
            let permit = budget
                .reserve(1, 2, class, frame.len())
                .context("lane exhausted")?;
            links[&2][class]
                .try_send((frame.into(), permit))
                .map_err(|_| anyhow::anyhow!("queue full"))
        };
        // No listener yet. Both frames must release their reservations and
        // report the correct partition even when the second is suppressed.
        send(1, MsgAppend)?;
        send(2, MsgAppend)?;
        for _ in 0..2 {
            assert_eq!(
                timeout(Duration::from_secs(4), errors.recv()).await?,
                Some((1, 2))
            );
        }
        let (inbound, mut inbox) = inbox();
        let sessions = Arc::new(PeerSessions::default());
        let server = Arc::new(
            TransportServerBuilder::new()
                .protocol(
                    TcpServerConfig::new(&address)?
                        .cert_pem(cert.cert.pem())
                        .key_pem(cert.signing_key.serialize_pem()),
                )
                .build(Arc::new(Listener {
                    sessions: sessions.clone(),
                    budget: Limits::new(2, None::<std::iter::Empty<u64>>),
                    id: 2,
                    headers: BTreeMap::from([(1, header)]),
                    inbound,
                    groups: 2,
                }))
                .await?,
        );
        let _ = sessions.server.set(Arc::downgrade(&server));
        let task = tokio::spawn(async move { server.serve().await });
        timeout(Duration::from_secs(3), async {
            while tokio::net::TcpStream::connect(&address).await.is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        send(3, MsgHeartbeat)?;
        let (g, heartbeat, _) = timeout(Duration::from_secs(4), inbox.recv())
            .await?
            .context("closed")?;
        assert_eq!(
            (g, heartbeat.index, heartbeat.get_msg_type()),
            (1, 3, MsgHeartbeat)
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        for index in [4, 5] {
            send(index, MsgAppend)?;
            let (g, append, _) = timeout(Duration::from_secs(4), inbox.recv())
                .await?
                .context("closed")?;
            assert_eq!(
                (g, append.index, append.get_msg_type()),
                (1, index, MsgAppend)
            );
        }
        assert!(errors.try_recv().is_err());
        timeout(Duration::from_secs(1), async {
            while budget.total[LOG].available_permits() != BYTES[LOG] {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        task.abort();
        Ok(())
    }

    #[test]
    fn lane_retry_caps_failures_without_extending_on_dropped_frames() {
        let mut lanes: Lanes<LaneRetry> = Default::default();
        let mut now = tokio::time::Instant::now();
        for floor in [10, 20, 40, 80, 80, 80] {
            assert!(lanes[LOG].ready(now));
            lanes[LOG].failed(now);
            let at = lanes[LOG].until.unwrap();
            assert!((floor..2 * floor).contains(&(at - now).as_millis()));
            assert!(!lanes[LOG].ready(at - Duration::from_millis(1)));
            assert!(lanes[CONTROL].ready(now) && lanes[SNAPSHOT].ready(now));
            now = at;
        }
        lanes[CONTROL].reject_hello(now);
        assert!(!lanes[CONTROL].ready(now + Duration::from_millis(1999)));
        assert!(lanes[CONTROL].ready(now + Duration::from_secs(2)));
        assert!(lanes[LOG].ready(now));
    }

    #[test]
    fn hot_group_cannot_take_the_last_peer_slots_or_lane_bytes() {
        for class in [CONTROL, LOG, SNAPSHOT] {
            let limits = Limits::new(16, Some([2, 3].into_iter()));
            let held: Vec<_> = (0..SEND[class] / 2)
                .map(|_| limits.reserve(0, 2, class, 1).unwrap())
                .collect();
            assert!(limits.reserve(0, 2, class, 1).is_none());
            assert!(limits.reserve(0, 3, class, 1).is_some());
            assert!(limits.reserve(15, 2, class, 1).is_some());
            drop(held);
            let inbound = Limits::new(2, None::<std::iter::Empty<u64>>);
            let size = if class == CONTROL {
                64 * 1024
            } else {
                super::super::FRAME_LIMIT
            };
            let held: Vec<_> = (0..BYTES[class] / 2 / size)
                .map(|_| inbound.reserve(0, 0, class, size).unwrap())
                .collect();
            assert!(inbound.reserve(0, 0, class, 1).is_none());
            assert_eq!(inbound.refused(0), 1);
            assert_eq!(inbound.total[class].available_permits(), BYTES[class] / 2);
            assert!(inbound.reserve(1, 0, class, size).is_some());
            drop(held);
            assert_eq!(inbound.total[class].available_permits(), BYTES[class]);
            assert_eq!(
                inbound.slots[&0][0][class].available_permits(),
                RECEIVE[class] / 2
            );
            let single = Limits::new(1, Some([2].into_iter()));
            assert!(single.reserve(0, 2, class, BYTES[class]).is_some());
        }
    }
}

#[tokio::test]
async fn lookahead_preserves_lane_order_and_reservations() {
    let (tx, mut rx) = inbox();
    let budget = Limits::new(8, None::<std::iter::Empty<u64>>);
    for (index, group) in [1, 2, 2, 0, 3, 4, 5, 6, 7].into_iter().enumerate() {
        let mut m = Message::default();
        m.set_msg_type(MsgAppend);
        m.index = index as u64;
        let permit = budget.reserve(group, 0, LOG, 1).unwrap();
        tx[LOG].try_send((group, m, permit)).unwrap();
    }
    for expected in [vec![0, 1], vec![2], vec![3], vec![4, 5, 6, 7], vec![8]] {
        let mut seen = 0;
        let mut frame = rx.recv().await;
        let mut actual = Vec::new();
        while let Some((group, m, _)) = frame.take() {
            actual.push(m.index);
            if group != 0 {
                seen |= 1 << group;
                frame = rx.next_independent(LOG, seen);
            }
        }
        assert_eq!(actual, expected);
    }
    assert_eq!(budget.total[LOG].available_permits(), BYTES[LOG]);
}

#[tokio::test]
async fn overlapping_append_requires_exact_idle_follower_binding() {
    let (tx, mut rx) = inbox();
    let budget = Limits::new(4, None::<std::iter::Empty<u64>>);
    let mut eligible = [None; 16];
    eligible[2] = Some(Idle::Follower {
        local: 1,
        term: 5,
        leader: 3,
        pending_end: Some(9),
        read_ceiling: None,
    });
    for (group, term, from, kind, data) in [
        (0, 5, 3, MsgAppend, true),
        (2, 6, 3, MsgAppend, true),
        (2, 5, 1, MsgAppend, true),
        (2, 5, 3, MsgPropose, true),
        (2, 5, 3, MsgAppend, false),
    ] {
        let mut m = Message {
            term,
            from,
            ..Default::default()
        };
        m.set_msg_type(kind);
        if data {
            m.entries.push(Default::default());
        }
        let permit = budget.reserve(group, 0, LOG, 1).unwrap();
        tx[LOG].try_send((group, m.clone(), permit)).unwrap();
        assert!(rx.idle_frame(&eligible, 0, |_, _| false).await.is_none());
        assert_eq!(budget.total[LOG].available_permits(), BYTES[LOG] - 1);
        assert_eq!(rx.recv().await.unwrap().1, m);
    }
    assert_eq!(budget.total[LOG].available_permits(), BYTES[LOG]);
}

#[test]
fn commit_only_overlap_requires_exact_pending_end() {
    for (end, index, commit, log_term, accepted) in [
        (None, 9, 9, 5, false),
        (Some(9), 9, 8, 5, false),
        (Some(9), 8, 8, 5, false),
        (Some(9), 9, 10, 5, false),
        (Some(9), 9, 9, 4, false),
        (Some(9), 9, 9, 5, true),
    ] {
        let idle = Idle::Follower {
            local: 1,
            term: 5,
            leader: 3,
            pending_end: end,
            read_ceiling: None,
        };
        let mut m = Message {
            term: 5,
            from: 3,
            index,
            commit,
            log_term,
            ..Default::default()
        };
        m.set_msg_type(MsgAppend);
        assert_eq!(idle.accepts(&m), accepted);
        m.from = 1;
        assert!(!idle.accepts(&m));
        m.from = 3;
        m.term = 6;
        assert!(!idle.accepts(&m));
    }
}

#[test]
fn overlapping_forward_excludes_control_frames_and_foreign_coordinators() {
    let idle = Idle::ShardLeader { coordinator: 3 };
    let mut msg = Message {
        from: 3,
        ..Default::default()
    };
    msg.set_msg_type(MsgPropose);
    assert!(!idle.accepts(&msg));
    msg.entries.push(Default::default());
    assert!(!idle.accepts(&msg));
    msg.entries[0].data = vec![1];
    assert!(idle.accepts(&msg));
    msg.from = 1;
    assert!(!idle.accepts(&msg));
    msg.from = 3;
    msg.reject = true;
    assert!(!idle.accepts(&msg));
    msg.reject = false;
    msg.term = 4;
    assert!(!idle.accepts(&msg));
    msg.term = 0;
    msg.entries.push(Default::default());
    assert!(!idle.accepts(&msg));
}

#[tokio::test]
async fn quorum_lookahead_stops_at_elections_coordinator_and_repeat_groups() {
    let (tx, mut rx) = inbox();
    let budget = Limits::new(8, None::<std::iter::Empty<u64>>);
    let input = [
        (1, MsgReadIndex),
        (2, MsgHeartbeatResponse),
        (3, MsgRequestVote),
        (4, MsgReadIndexResp),
        (0, MsgHeartbeat),
        (2, MsgHeartbeat),
        (2, MsgAppendResponse),
        (1, MsgHeartbeatResponse),
        (3, MsgReadIndex),
        (4, MsgHeartbeat),
        (5, MsgHeartbeat),
    ];
    for (group, kind) in input {
        let mut msg = Message::default();
        msg.set_msg_type(kind);
        assert_eq!(lane(&msg), CONTROL);
        let permit = budget.reserve(group, 0, CONTROL, 1).unwrap();
        tx[CONTROL].try_send((group, msg, permit)).unwrap();
    }
    let mut expected = input.into_iter();
    for count in [2, 1, 1, 1, 1, 4, 1] {
        let mut seen = 0;
        let mut frame = rx.recv().await;
        let mut got = 0;
        while let Some((group, msg, _permit)) = frame.take() {
            assert_eq!(Some((group, msg.get_msg_type())), expected.next());
            got += 1;
            if batchable(group, &msg) {
                seen |= 1 << group;
                frame = rx.next_independent(CONTROL, seen);
            }
        }
        assert_eq!(got, count);
    }
    assert!(expected.next().is_none());
    assert_eq!(budget.total[CONTROL].available_permits(), BYTES[CONTROL]);
}

#[tokio::test]
async fn idle_read_never_passes_a_term_change_or_advances_commit() {
    let (tx, mut rx) = inbox();
    let budget = Limits::new(3, None::<std::iter::Empty<u64>>);
    let mut eligible = [None; 16];
    let idle = Idle::Follower {
        local: 1,
        term: 5,
        leader: 2,
        read_ceiling: Some(8),
        pending_end: None,
    };
    eligible[1] = Some(idle);
    let mut heartbeat = Message {
        to: 1,
        term: 5,
        from: 2,
        commit: 8,
        context: vec![1],
        ..Default::default()
    };
    heartbeat.set_msg_type(MsgHeartbeat);
    assert!(idle.accepts_read(&heartbeat));
    assert!(!idle.accepts_read(&Message {
        to: 3,
        ..heartbeat.clone()
    }));
    for (term, from, commit) in [(4, 2, 8), (6, 2, 8), (5, 3, 8), (5, 2, 9)] {
        let bad = Message {
            term,
            from,
            commit,
            ..heartbeat.clone()
        };
        assert!(!idle.accepts_read(&bad));
        for msg in [bad.clone(), heartbeat.clone()] {
            tx[CONTROL]
                .try_send((1, msg, budget.reserve(1, 0, CONTROL, 1).unwrap()))
                .unwrap();
        }
        assert!(tokio::time::timeout(
            Duration::from_millis(5),
            rx.idle_frame(&eligible, 0, |_, _| false)
        )
        .await
        .is_err());
        assert_eq!(
            budget.total[CONTROL].available_permits(),
            BYTES[CONTROL] - 2
        );
        assert_eq!(rx.recv().await.unwrap().1, bad);
        assert_eq!(
            rx.idle_frame(&eligible, 0, |_, _| false).await.unwrap().1,
            heartbeat
        );
    }
    assert_eq!(budget.total[CONTROL].available_permits(), BYTES[CONTROL]);
}

#[tokio::test]
async fn completed_append_never_skips_a_control_frame() {
    let (tx, mut rx) = inbox();
    let budget = Limits::new(2, None::<std::iter::Empty<u64>>);
    for (kind, reject) in [
        (MsgRequestVote, false),
        (MsgAppendResponse, true),
        (MsgAppendResponse, false),
    ] {
        let mut msg = Message {
            reject,
            ..Default::default()
        };
        msg.set_msg_type(kind);
        let permit = budget.reserve(1, 0, CONTROL, 1).unwrap();
        tx[CONTROL].try_send((1, msg, permit)).unwrap();
    }
    for kind in [MsgRequestVote, MsgAppendResponse] {
        assert!(rx
            .completed_control(tokio::time::Instant::now(), |_, _| true, |_, _| false)
            .await
            .is_none());
        assert_eq!(rx.recv().await.unwrap().1.get_msg_type(), kind);
    }
    assert!(rx
        .completed_control(tokio::time::Instant::now(), |_, _| false, |_, _| false)
        .await
        .is_none());
    assert_eq!(
        budget.total[CONTROL].available_permits(),
        BYTES[CONTROL] - 1
    );
    assert!(rx
        .completed_control(tokio::time::Instant::now(), |_, _| true, |_, _| false)
        .await
        .is_some());
    assert_eq!(budget.total[CONTROL].available_permits(), BYTES[CONTROL]);
}

#[tokio::test]
async fn slow_append_retains_control_head_until_cancelled_then_read_can_finish() {
    let (tx, mut rx) = inbox();
    let budget = Limits::new(2, None::<std::iter::Empty<u64>>);
    for kind in [MsgAppendResponse, MsgReadIndexResp, MsgHeartbeatResponse] {
        let mut msg = Message::default();
        msg.set_msg_type(kind);
        let permit = budget.reserve(1, 0, CONTROL, 1).unwrap();
        tx[CONTROL].try_send((1, msg, permit)).unwrap();
    }
    let late = tokio::time::Instant::now() + Duration::from_secs(5);
    assert!(tokio::time::timeout(
        Duration::from_millis(10),
        rx.completed_control(late, |_, _| true, |_, _| true)
    )
    .await
    .is_err());
    assert_eq!(
        budget.total[CONTROL].available_permits(),
        BYTES[CONTROL] - 3
    );
    assert_eq!(rx.recv().await.unwrap().1.get_msg_type(), MsgAppendResponse);
    for kind in [MsgReadIndexResp, MsgHeartbeatResponse] {
        assert!(rx
            .completed_control(late, |_, _| true, |_, _| false)
            .await
            .is_none());
        let (_, msg, _) = tokio::time::timeout(
            Duration::from_secs(1),
            rx.completed_control(late, |_, _| false, |_, _| true),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(msg.get_msg_type(), kind);
    }
    assert_eq!(budget.total[CONTROL].available_permits(), BYTES[CONTROL]);
}

#[tokio::test]
async fn draining_commit_retains_log_order_and_cancelled_control_permits() {
    let (tx, mut rx) = inbox();
    let budget = Limits::new(2, None::<std::iter::Empty<u64>>);
    for (lane, kind) in [
        (CONTROL, MsgAppendResponse),
        (LOG, MsgPropose),
        (LOG, MsgAppend),
    ] {
        let mut msg = Message::default();
        msg.set_msg_type(kind);
        let permit = budget.reserve(1, 0, lane, 1).unwrap();
        tx[lane].try_send((1, msg, permit)).unwrap();
    }
    let later = tokio::time::Instant::now() + Duration::from_secs(5);
    let (lane, frame) = rx
        .completed_frame(|_, _| Some(later), |_, _| false, |_, _| true, true, true)
        .await;
    assert_eq!(lane, LOG);
    assert!(frame.is_none());
    assert_eq!(
        budget.total[CONTROL].available_permits(),
        BYTES[CONTROL] - 1
    );
    assert_eq!(budget.total[LOG].available_permits(), BYTES[LOG] - 2);
    let reply = rx
        .completed_control(tokio::time::Instant::now(), |_, _| true, |_, _| false)
        .await
        .unwrap()
        .1;
    assert_eq!(reply.get_msg_type(), MsgAppendResponse);
    assert_eq!(rx.recv().await.unwrap().1.get_msg_type(), MsgPropose);
    let (lane, frame) = rx
        .completed_frame(|_, _| None, |_, _| false, |_, _| true, false, true)
        .await;
    assert_eq!(lane, LOG);
    assert_eq!(frame.unwrap().1.get_msg_type(), MsgAppend);
    assert_eq!(budget.total[LOG].available_permits(), BYTES[LOG]);
    assert_eq!(budget.total[CONTROL].available_permits(), BYTES[CONTROL]);
}

#[tokio::test]
async fn parked_previous_ack_preserves_fifo_and_permits() {
    let (tx, mut rx) = inbox();
    let budget = Limits::new(2, None::<std::iter::Empty<u64>>);
    let mut ack = Message {
        index: 7,
        ..Default::default()
    };
    ack.set_msg_type(MsgAppendResponse);
    let rejected = Message {
        reject: true,
        ..ack.clone()
    };
    for msg in [rejected.clone(), ack.clone()] {
        let permit = budget.reserve(1, 0, CONTROL, 1).unwrap();
        tx[CONTROL].try_send((1, msg, permit)).unwrap();
    }
    let idle = [None; 16];
    assert!(tokio::time::timeout(
        Duration::from_millis(5),
        rx.idle_frame(&idle, 0, |_, _| true)
    )
    .await
    .is_err());
    assert_eq!(
        budget.total[CONTROL].available_permits(),
        BYTES[CONTROL] - 2
    );
    assert_eq!(rx.recv().await.unwrap().1, rejected);
    assert!(tokio::time::timeout(
        Duration::from_millis(5),
        rx.idle_frame(&idle, 0, |_, _| false)
    )
    .await
    .is_err());
    assert_eq!(
        budget.total[CONTROL].available_permits(),
        BYTES[CONTROL] - 1
    );
    let frame = tokio::time::timeout(
        Duration::from_secs(1),
        rx.idle_frame(&idle, 1 << 1, |g, m| g == 1 && *m == ack),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(frame.1, ack);
    drop(frame);
    assert_eq!(budget.total[CONTROL].available_permits(), BYTES[CONTROL]);
}
