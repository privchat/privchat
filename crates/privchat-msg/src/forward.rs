//! Outstanding single-hop proposals. Only local apply can return a successful index.
use crate::log_context::{proposal_bytes, Binding, Ticket, TICKET_SIZE};
use anyhow::{ensure, Result};
use privchat_internal::authority;
use raft::prelude::{Message, MessageType};
use std::collections::BTreeMap;
use tokio::sync::oneshot;

pub type WriteAnswer = oneshot::Sender<Result<u64>>;
const REFUSED: &[u8] = b"shard-refused-v1";

#[derive(Default)]
pub struct Forward {
    bytes: u64,
    nonce: u64,
    applied_term: u64,
    pending: BTreeMap<Ticket, (WriteAnswer, u64)>,
    pub last: Option<Ticket>,
    pub progress: Option<(Binding, u64)>,
    pub leader_term: u64,
    pub announced: u64,
    pub refusals: u64,
    pub queue_refusals: u64,
}

impl Forward {
    pub fn nonce(&self) -> u64 {
        self.nonce
    }
    pub fn len(&self) -> usize {
        self.pending.len()
    }
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
    pub fn pending_bytes(&self) -> u64 {
        self.bytes
    }
    pub fn unresolved(&self) -> bool {
        self.pending.values().any(|(tx, _)| tx.is_closed())
    }
    pub fn take_applied(&mut self, ticket: Ticket) -> Option<WriteAnswer> {
        self.remove(ticket)
    }
    fn remove(&mut self, ticket: Ticket) -> Option<WriteAnswer> {
        let (tx, charge) = self.pending.remove(&ticket)?;
        self.bytes -= charge;
        Some(tx)
    }
    /// Call only after applying the new leader's prefix. A term change alone
    /// does not exclude an outstanding proposal from the committed prefix.
    pub fn applied_prefix(&mut self, term: u64) {
        if term <= self.applied_term {
            return;
        }
        self.applied_term = term;
        self.pending.retain(|ticket, (_, charge)| {
            if ticket.term >= term {
                return true;
            }
            self.bytes -= *charge;
            false
        });
    }

    pub fn ticket(&mut self, owner: Binding, term: u64) -> Ticket {
        self.nonce += 1;
        Ticket {
            owner,
            term,
            nonce: self.nonce,
        }
    }

    pub fn submit(
        &mut self,
        msg: &mut Message,
        replies: Vec<WriteAnswer>,
        owner: Binding,
        term: u64,
        enqueue: impl FnOnce(&Message) -> Result<bool>,
    ) -> Result<()> {
        ensure!(term >= self.applied_term, "obsolete shard term");
        ensure!(
            (1..=32).contains(&msg.entries.len()),
            "invalid proposal count"
        );
        ensure!(msg.entries.len() == replies.len(), "invalid proposal batch");
        let mut pending = Vec::with_capacity(replies.len());
        for (entry, tx) in msg.entries.iter_mut().zip(replies) {
            let ticket = self.ticket(owner, term);
            let bytes = proposal_bytes(entry, true);
            entry.context = ticket.pack(&entry.context);
            pending.push((ticket, (tx, bytes)));
        }
        if !enqueue(msg)? {
            self.queue_refusals = self.queue_refusals.saturating_add(pending.len() as u64);
            for (_, (tx, _)) in pending {
                let _ = tx.send(Err(authority::AdmissionRejected("shard send queue").into()));
            }
            return Ok(());
        }

        // The event loop cannot process a receipt until submit returns.
        for (ticket, (tx, bytes)) in pending {
            self.bytes += bytes;
            self.pending.insert(ticket, (tx, bytes));
        }
        Ok(())
    }

    pub fn refusal(node: u64, from: u64, entries: &[raft::prelude::Entry]) -> Result<Message> {
        let mut context = Vec::with_capacity(REFUSED.len() + entries.len() * TICKET_SIZE);
        context.extend_from_slice(REFUSED);
        for entry in entries {
            context.extend_from_slice(
                entry
                    .context
                    .get(..TICKET_SIZE)
                    .ok_or_else(|| anyhow::anyhow!("missing proposal ticket"))?,
            );
        }
        let mut refusal = Message {
            from: node,
            to: from,
            context,
            reject: true,
            ..Default::default()
        };
        refusal.set_msg_type(MessageType::MsgPropose);
        Ok(refusal)
    }

    pub fn receive_refusal(
        &mut self,
        m: &Message,
        owner: Binding,
        leader: u64,
        term: u64,
    ) -> Result<()> {
        let Some(body) = m.context.strip_prefix(REFUSED) else {
            return Ok(());
        };
        if !m.reject
            || m.get_msg_type() != MessageType::MsgPropose
            || m.from == 0
            || m.from != leader
            || m.to != owner.1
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
                || ticket.term != term
                || tickets.last().is_some_and(|last| *last >= ticket)
                || !self.pending.contains_key(&ticket)
            {
                return Ok(());
            }
            tickets.push(ticket);
        }
        for ticket in tickets {
            if let Some(tx) = self.remove(ticket) {
                self.refusals = self.refusals.saturating_add(1);
                let _ = tx.send(Err(authority::AdmissionRejected("shard pressure").into()));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use raft::prelude::Entry;
    const OWNER: Binding = (9, 2);

    fn batch() -> Message {
        Message {
            entries: vec![
                Entry {
                    data: vec![5; 1024],
                    ..Default::default()
                };
                2
            ],
            ..Default::default()
        }
    }

    #[test]
    fn reservations_follow_local_apply_and_proven_prefix_only() -> Result<()> {
        let mut f = Forward::default();
        let mut old = batch();
        let charge = proposal_bytes(&old.entries[0], true);
        let (a, _a) = oneshot::channel();
        let (b, mut waiting) = oneshot::channel();
        f.submit(&mut old, vec![a, b], OWNER, 5, |_| Ok(true))?;
        assert_eq!(f.pending_bytes(), 2 * charge);
        let first = Ticket::unpack(&old.entries[0].context)?.0.unwrap();
        assert!(f.take_applied(first).is_some());
        assert!(f.take_applied(first).is_none());
        assert_eq!(f.pending_bytes(), charge);
        let mut next = batch();
        let (a, _a2) = oneshot::channel();
        let (b, _b2) = oneshot::channel();
        f.submit(&mut next, vec![a, b], OWNER, 6, |_| Ok(true))?;
        assert_eq!(f.pending_bytes(), 3 * charge);
        assert!(matches!(
            waiting.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        f.applied_prefix(6);
        f.applied_prefix(6);
        assert!(matches!(
            waiting.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert_eq!(f.pending_bytes(), 2 * charge);
        let reject = Forward::refusal(3, OWNER.1, &next.entries)?;
        f.receive_refusal(&reject, OWNER, 1, 6)?;
        assert_eq!(f.len(), 2);
        f.receive_refusal(&reject, OWNER, 3, 6)?;
        f.receive_refusal(&reject, OWNER, 3, 6)?;
        assert_eq!(f.refusals, 2);
        assert_eq!(f.pending_bytes(), 0);
        assert!(f.is_empty());
        Ok(())
    }
}
