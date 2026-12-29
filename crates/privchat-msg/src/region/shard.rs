//! Group zero owns Gate sessions. Each other group admits commands only
//! after committing a binding to the current coordinator term and voter.
//! Forwarding is single-hop. The local applied log, never an RPC receipt,
//! completes a waiting client proposal.
use super::*;

pub(super) const BIND: &[u8] = b"owner-v1";
const REQUEST: &[u8] = b"routed-v1";
const REFUSED: &[u8] = b"shard-refused-v1";
const TICKET_SIZE: usize = REQUEST.len() + 32;
pub(super) type Binding = (u64, u64); // group 0 term, voter

pub(super) fn encode((term, id): Binding) -> [u8; 16] {
    let mut b = [0; 16];
    b[..8].copy_from_slice(&term.to_be_bytes());
    b[8..].copy_from_slice(&id.to_be_bytes());
    b
}
pub(super) fn decode(b: &[u8]) -> Result<Binding> {
    ensure!(b.len() == 16, "bad coordinator binding");
    Ok((
        u64::from_be_bytes(b[..8].try_into()?),
        u64::from_be_bytes(b[8..].try_into()?),
    ))
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, PartialOrd, Ord)]
pub(super) struct Ticket {
    pub owner: Binding,
    pub term: u64,
    pub nonce: u64,
}
impl Ticket {
    pub fn pack(self, inner: &[u8]) -> Vec<u8> {
        [
            REQUEST,
            &encode(self.owner),
            &encode((self.term, self.nonce)),
            inner,
        ]
        .concat()
    }
    pub fn unpack(ctx: &[u8]) -> Result<(Option<Self>, &[u8])> {
        let Some(b) = ctx.strip_prefix(REQUEST) else {
            return Ok((None, ctx));
        };
        ensure!(b.len() >= 32, "truncated proposal ticket");
        let owner = decode(&b[..16])?;
        let (term, nonce) = decode(&b[16..32])?;
        Ok((Some(Self { owner, term, nonce }), &b[32..]))
    }
}
// Raft fills term and index after admission. Bound both protobuf varints.
// A routed context adds the fixed ticket plus at most a key and a u32
// length prefix, including the case where context was previously empty.
pub(super) fn proposal_bytes(entry: &Entry, routed: bool) -> u64 {
    let fields = Entry {
        term: u64::MAX,
        index: u64::MAX,
        ..Default::default()
    };
    let ticket = if routed { REQUEST.len() + 32 + 6 } else { 0 };
    (entry.encoded_len() + fields.encoded_len() + ticket) as u64
}

#[derive(Default)]
pub(super) struct Forward {
    pub pending: BTreeMap<Ticket, (WriteAnswer, u64)>,
    last: Option<Ticket>,
    pub progress: Option<(Binding, u64)>,
    pub leader_term: u64,
    pub announced: u64,
    pub refusals: u64,
    pub queue_refusals: u64,
}

impl Node {
    pub(super) fn ticket(&mut self) -> Ticket {
        self.nonce += 1;
        Ticket {
            owner: self.raw.store().owner,
            term: self.raw.raft.term,
            nonce: self.nonce,
        }
    }
    pub(super) fn bind_owner(&mut self, owner: Binding) -> Result<()> {
        let disk = self.raw.store();
        if self.raw.raft.state != StateRole::Leader
            || self.raw.raft.term != self.forward.leader_term
        {
            // A previous leader's partially published checkpoint cannot be
            // proposed after another leader may have changed membership.
            self.archive = None;
            self.marker = 0;
            self.forward.progress = None;
            self.forward.leader_term = self.raw.raft.term;
        }
        if self.raw.raft.state != StateRole::Leader
            || owner.1 == 0
            || owner.0 <= disk.owner.0
            || disk.applied == 0
            || disk.term(disk.applied)? != self.raw.raft.term
            || self.raw.raft.raft_log.last_index() != disk.applied
            || self.raw.raft.has_pending_conf()
        {
            return Ok(());
        }
        self.archive = None;
        self.raw.propose([BIND, &encode(owner)].concat(), vec![])?;
        Ok(())
    }

    // A refusal is narrowly scoped to the authenticated leader and the
    // exact outstanding tickets. It never advances a cursor or returns ACK.
    fn receive_refusal(&mut self, m: &Message, owner: Binding) -> Result<()> {
        let Some(body) = m.context.strip_prefix(REFUSED) else {
            return Ok(());
        };
        if self.config.group == 0
            || m.get_msg_type() != MessageType::MsgPropose
            || m.from == 0
            || m.from != self.raw.raft.leader_id
            || m.to != self.config.node_id
            || m.to != owner.1
            || owner != self.raw.store().owner
            || m.term != 0
            || !m.entries.is_empty()
            || body.is_empty()
            || body.len() > 32 * TICKET_SIZE
            || body.len() % TICKET_SIZE != 0
        {
            return Ok(());
        }
        let mut tickets = Vec::with_capacity(body.len() / TICKET_SIZE);
        for chunk in body.chunks_exact(TICKET_SIZE) {
            let (Some(ticket), []) = Ticket::unpack(chunk)? else {
                return Ok(());
            };
            if ticket.owner != owner
                || ticket.term != self.raw.raft.term
                || tickets.last().is_some_and(|last| *last >= ticket)
                || !self.forward.pending.contains_key(&ticket)
            {
                return Ok(());
            }
            tickets.push(ticket);
        }
        for ticket in tickets {
            if let Some((tx, _)) = self.forward.pending.remove(&ticket) {
                self.forward.refusals = self.forward.refusals.saturating_add(1);
                let _ = tx.send(Err(authority::AdmissionRejected("shard pressure").into()));
            }
        }
        Ok(())
    }

    // TTL is unnecessary for admission. Both elections are encoded and
    // duplicate serial numbers are rejected even after reconnects.
    pub(super) fn receive_shard(&mut self, m: Message, owner: Binding) -> Result<()> {
        if m.reject {
            return self.receive_refusal(&m, owner);
        }
        let disk = self.raw.store();
        if self.config.group == 0
            || self.raw.raft.state != StateRole::Leader
            || owner != disk.owner
            || owner.1 != m.from
            || m.term != 0
            || disk.applied == 0
            || disk.term(disk.applied)? != self.raw.raft.term
        {
            return Ok(());
        }
        if m.get_msg_type() == MessageType::MsgReadIndex {
            if m.entries.len() != 1 {
                return Ok(());
            }
            let (Some(t), []) = Ticket::unpack(&m.entries[0].data)? else {
                return Ok(());
            };
            if t.owner == owner && t.term == self.raw.raft.term {
                self.raw.step(m)?;
            }
            return Ok(());
        }
        if m.entries.is_empty() {
            if m.context == encode(owner) && m.index <= disk.applied {
                self.forward.progress = Some((owner, m.index));
            }
            return Ok(());
        }
        if m.get_msg_type() != MessageType::MsgPropose || m.entries.len() > 32 {
            return Ok(());
        }
        let mut latest = self.forward.last;
        for e in &m.entries {
            let (Some(t), inner) = Ticket::unpack(&e.context)? else {
                return Ok(());
            };
            if t.owner != owner
                || t.term != self.raw.raft.term
                || latest.is_some_and(|v| t <= v)
                || e.get_entry_type() != EntryType::EntryNormal
                || e.index != 0
                || e.term != 0
            {
                return Ok(());
            }
            if e.data.is_empty() {
                let plan: routes::Plan = serde_json::from_slice(
                    inner
                        .strip_prefix(routes::MOVE)
                        .context("invalid handoff")?,
                )?;
                plan.validate_source(&self.config)?;
            } else {
                routes::epoch(inner)?;
                serde_json::from_slice::<regional::Image>(&e.data)?.validate()?;
            }
            latest = Some(t);
        }
        let from = m.from;
        let path = self.config.path();
        #[cfg(test)]
        let path = if from != self.config.node_id
            && std::env::var("PRIVCHAT_PARTITION_FIXTURE").as_deref() == Ok("1")
            && std::path::Path::new("fail-shard-disk-probe").exists()
        {
            path.join("missing")
        } else {
            path
        };
        if self.index_room() < m.entries.len() as u64
            || self.lag.band.paused
            || !self.disk_guard.check(&self.config.pressure, &path)
        {
            // Consume the nonces before sending. A delayed duplicate must
            // never enter Raft after capacity recovers. Restart requires a
            // new election, so the previous term's tickets remain invalid.
            self.forward.last = latest;
            let mut context = REFUSED.to_vec();
            for e in &m.entries {
                // The entire batch passed Ticket::unpack above.
                context.extend_from_slice(&e.context[..TICKET_SIZE]);
            }
            let mut refusal = Message {
                from: self.config.node_id,
                to: from,
                context,
                reject: true,
                ..Default::default()
            };
            refusal.set_msg_type(MessageType::MsgPropose);
            return if from == self.config.node_id {
                self.receive_refusal(&refusal, owner)
            } else {
                self.send(vec![refusal])
            };
        }
        let last = self.raw.raft.raft_log.last_index();
        self.raw.step(m)?;
        if self.raw.raft.raft_log.last_index() > last {
            if self.forward.announced != self.raw.raft.term {
                eprintln!(
                    "shard accepted group={} leader={} coordinator={} term={}",
                    self.config.group, self.config.node_id, from, self.raw.raft.term
                );
                self.forward.announced = self.raw.raft.term;
            }
            self.forward.last = latest;
        }
        Ok(())
    }
    pub(super) fn forward_batch(
        &mut self,
        mut msg: Message,
        replies: Vec<WriteAnswer>,
    ) -> Result<()> {
        let to = self.raw.raft.leader_id;
        if to == 0 {
            return Ok(());
        }
        msg.to = to;
        ensure!(msg.entries.len() == replies.len(), "invalid proposal batch");
        let mut pending = Vec::with_capacity(replies.len());
        for (entry, tx) in msg.entries.iter_mut().zip(replies) {
            let ticket = self.ticket();
            let bytes = proposal_bytes(entry, true);
            entry.context = ticket.pack(&entry.context);
            pending.push((ticket, (tx, bytes)));
        }
        if to != self.config.node_id && !self.enqueue(&msg)? {
            self.forward.queue_refusals = self
                .forward
                .queue_refusals
                .saturating_add(pending.len() as u64);
            for (_, (tx, _)) in pending {
                let _ = tx.send(Err(authority::AdmissionRejected("shard send queue").into()));
            }
            return Ok(());
        }
        // No response can be processed until this event-loop turn ends.
        self.forward.pending.extend(pending);
        if to == self.config.node_id {
            self.receive_shard(msg, self.raw.store().owner)?;
        }
        Ok(())
    }
    pub(super) fn send_progress(&mut self, owner: Binding, pos: u64) -> Result<()> {
        let leader = self.raw.raft.leader_id;
        if leader != 0 && leader != self.config.node_id {
            let mut m = Message {
                from: self.config.node_id,
                to: leader,
                index: pos,
                context: encode(owner).to_vec(),
                ..Default::default()
            };
            m.set_msg_type(MessageType::MsgPropose);
            self.send(vec![m])?;
        }
        Ok(())
    }
}
