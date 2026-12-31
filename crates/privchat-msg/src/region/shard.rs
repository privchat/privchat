//! Group zero owns Gate sessions. Each other group admits commands only
//! after committing a binding to the current coordinator term and voter.
//! Forwarding is single-hop. The local applied log, never an RPC receipt,
//! completes a waiting client proposal.
use super::*;

pub(super) use kernel::forward::Forward;
pub(super) use kernel::log_context::{encode, Binding, Ticket, BIND};

impl<C: Inspect + 'static> Node<C> {
    pub fn ticket(&mut self) -> Ticket {
        self.forward
            .ticket(self.raw.store().owner, self.raw.raft.term)
    }
    pub fn bind_owner(&mut self, owner: Binding) -> Result<()> {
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
        if self.config.group == 0 || m.to != self.config.node_id || owner != self.raw.store().owner
        {
            return Ok(());
        }
        self.forward
            .receive_refusal(m, owner, self.raw.raft.leader_id, self.raw.raft.term)
    }

    // TTL is unnecessary for admission. Both elections are encoded and
    // duplicate serial numbers are rejected even after reconnects.
    pub fn receive_shard(&mut self, m: Message, owner: Binding) -> Result<()> {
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
        if m.get_msg_type() != MessageType::MsgPropose {
            return Ok(());
        }
        let latest = kernel::log_context::forwarded_batch(
            &self.config,
            owner,
            self.raw.raft.term,
            self.forward.last,
            &m.entries,
            |bytes| C::inspect(bytes).map(|_| ()),
        )?;
        if latest.is_none() {
            return Ok(());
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
            let refusal = Forward::refusal(self.config.node_id, from, &m.entries)?;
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
    pub fn forward_batch(&mut self, mut msg: Message, replies: Vec<WriteAnswer>) -> Result<()> {
        let to = self.raw.raft.leader_id;
        if to == 0 {
            return Ok(());
        }
        msg.to = to;
        let local = to == self.config.node_id;
        self.forward.submit(
            &mut msg,
            replies,
            self.raw.store().owner,
            self.raw.raft.term,
            |frame| {
                if local {
                    Ok(true)
                } else {
                    self.send_budget
                        .enqueue(self.config.group, &self.outbound, frame)
                }
            },
        )?;
        if local {
            self.receive_shard(msg, self.raw.store().owner)?;
        }
        Ok(())
    }
    pub fn send_progress(&mut self, owner: Binding, pos: u64) -> Result<()> {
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
