//! The Arc identity is the session revision, even across equal-value rebinds.
use anyhow::{ensure, Context, Result};
use dashmap::DashMap;
use msgtrans::{ConnectionInfo, SessionId};
use privchat_internal::{Binding, Origin};
use std::{borrow::Cow, net::SocketAddr, sync::Arc};

struct Entry<T> {
    origin: Arc<Origin>,
    quic: Option<Box<ConnectionInfo>>,
    pinned: Option<Arc<T>>,
}

pub struct Sessions<T>(DashMap<SessionId, Entry<T>>);

pub struct Snapshot<T> {
    revision: Arc<Origin>,
    peer: Option<SocketAddr>,
    pub pinned: Option<Arc<T>>,
}

impl<T> Snapshot<T> {
    pub fn origin(&self) -> Cow<'_, Origin> {
        let mut origin = Cow::Borrowed(self.revision.as_ref());
        if let Some(peer) = self.peer {
            if peer != origin.client || peer != origin.peer {
                let local = origin.to_mut();
                local.client = peer;
                local.peer = peer;
            }
        }
        origin
    }
}

impl<T> Sessions<T> {
    pub fn new() -> Self {
        Self(DashMap::new())
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn insert(&self, id: SessionId, origin: Origin, info: ConnectionInfo) {
        self.0.insert(
            id,
            Entry {
                quic: (origin.transport == 2).then(|| Box::new(info)),
                origin: Arc::new(origin),
                pinned: None,
            },
        );
    }

    pub fn snapshot(&self, id: SessionId) -> Result<Snapshot<T>> {
        let entry = self.0.get(&id).context("missing session")?;
        Ok(Snapshot {
            revision: entry.origin.clone(),
            peer: entry.quic.as_ref().map(|info| info.current_peer_addr()),
            pinned: entry.pinned.clone(),
        })
    }

    pub fn current(&self, id: SessionId, snapshot: &Snapshot<T>) -> bool {
        self.0
            .get(&id)
            .is_some_and(|e| Arc::ptr_eq(&e.origin, &snapshot.revision))
    }

    pub fn confirm(
        &self,
        id: SessionId,
        snapshot: &Snapshot<T>,
        binding: Option<Binding>,
        accepted: Option<Arc<T>>,
    ) -> Result<()> {
        if binding == snapshot.revision.binding && accepted.is_none() {
            ensure!(self.current(id, snapshot), "stale response");
            return Ok(());
        }
        ensure!(snapshot.pinned.is_none(), "catalog binding changed");
        let mut next = (*snapshot.revision).clone();
        next.binding = binding;
        let next = Arc::new(next);
        let mut entry = self.0.get_mut(&id).context("retired session")?;
        ensure!(
            Arc::ptr_eq(&entry.origin, &snapshot.revision),
            "stale response"
        );
        entry.origin = next;
        entry.pinned = accepted;
        Ok(())
    }

    pub fn delivery(&self, id: SessionId, generation: u64) -> Result<Arc<Origin>> {
        Ok(self
            .0
            .get(&id)
            .filter(|e| e.origin.generation == generation)
            .context("stale target")?
            .origin
            .clone())
    }

    pub fn delivered(&self, id: SessionId, origin: &Arc<Origin>, closing: bool) -> bool {
        self.0
            .get(&id)
            .map_or(closing, |e| Arc::ptr_eq(&e.origin, origin))
    }

    pub fn remove(&self, id: SessionId) -> Option<u64> {
        self.0.remove(&id).map(|(_, e)| e.origin.generation)
    }

    pub fn ids(&self, generation: u64) -> Vec<SessionId> {
        self.0
            .iter()
            .filter(|e| e.origin.generation == generation)
            .map(|e| *e.key())
            .collect()
    }

    pub fn retire(&self, id: SessionId, generation: u64) -> bool {
        self.0
            .remove_if(&id, |_, e| e.origin.generation == generation)
            .is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn origin(id: u64) -> Origin {
        let client = "127.0.0.1:1234".parse().unwrap();
        Origin {
            gate: "gate-0".to_owned(),
            generation: 1,
            session: id,
            client,
            peer: client,
            source: 0,
            transport: 1,
            binding: Some(Binding {
                generation: 1,
                user: id,
                device: format!("device-{id}"),
                epoch: 1,
            }),
        }
    }

    #[test]
    fn unchanged_replies_share_revision_and_reject_retired_rebinds() {
        let sessions = Sessions::<()>::new();
        let id = SessionId::new(1);
        sessions.insert(id, origin(1), ConnectionInfo::default());
        let initial = sessions.snapshot(id).unwrap();
        assert!(matches!(initial.origin(), Cow::Borrowed(_)));
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    sessions
                        .confirm(id, &initial, initial.origin().binding.clone(), None)
                        .unwrap()
                });
            }
        });
        let delivery = sessions.delivery(id, 1).unwrap();
        sessions.confirm(id, &initial, None, None).unwrap();
        let anon = sessions.snapshot(id).unwrap();
        sessions
            .confirm(id, &anon, origin(1).binding, None)
            .unwrap();
        assert!(!sessions.delivered(id, &delivery, false));
        assert!(sessions
            .confirm(id, &initial, origin(1).binding, None)
            .is_err());
        assert!(sessions.confirm(id, &initial, None, None).is_err());
        let renewed = sessions.snapshot(id).unwrap();
        sessions.insert(id, origin(1), ConnectionInfo::default());
        assert!(!sessions.current(id, &renewed));
        assert!(!sessions.retire(id, 2));
        assert!(sessions.retire(id, 1));
        assert!(!sessions.delivered(id, &delivery, false));
        assert!(sessions.delivered(id, &delivery, true));
    }

    #[test]
    fn publication_replaces_revision_and_freezes_binding() {
        let sessions = Sessions::new();
        let id = SessionId::new(1);
        sessions.insert(id, origin(1), ConnectionInfo::default());
        let before = sessions.snapshot(id).unwrap();
        sessions
            .confirm(id, &before, origin(1).binding, Some(Arc::new(42)))
            .unwrap();
        assert!(!sessions.current(id, &before));
        let pinned = sessions.snapshot(id).unwrap();
        assert_eq!(pinned.pinned.as_deref(), Some(&42));
        assert!(sessions.confirm(id, &pinned, None, None).is_err());
        assert!(sessions.current(id, &pinned));
    }

    #[test]
    fn quic_migration_does_not_mutate_shared_origin() {
        let sessions = Sessions::<()>::new();
        let id = SessionId::new(1);
        let mut entry = origin(1);
        entry.transport = 2;
        let mut info = ConnectionInfo::default();
        info.peer_addr = "127.0.0.2:1234".parse().unwrap();
        let migrated = info.peer_addr;
        sessions.insert(id, entry, info);
        let snap = sessions.snapshot(id).unwrap();
        let frame = snap.origin();
        assert_eq!((frame.peer, frame.client), (migrated, migrated));
        assert_eq!(snap.revision.client, origin(1).client);
        assert!(sessions.current(id, &snap));
    }

    #[test]
    #[ignore = "optimized registry benchmark, run with --ignored --nocapture"]
    fn lookup_cost() {
        use std::hint::black_box;
        use std::time::Instant;
        const COUNT: u64 = 4096;
        const N: u64 = 50000;
        let replies: Vec<_> = (0..=COUNT).map(|i| origin(i).binding).collect();
        let old = DashMap::new();
        let new = Sessions::<()>::new();
        for i in 1..=COUNT {
            let id = SessionId::new(i);
            old.insert(id, (origin(i), ConnectionInfo::default(), None::<Arc<()>>));
            new.insert(id, origin(i), ConnectionInfo::default());
        }
        for (readers, hot, change) in [
            (1, false, false),
            (4, false, false),
            (4, true, false),
            (4, false, true),
        ] {
            let mut samples = [[0f64; 7]; 2];
            for round in 0..7 {
                for side in [round % 2, 1 - round % 2] {
                    let start = Instant::now();
                    std::thread::scope(|s| {
                        for t in 0..readers {
                            let (old, new, replies) = (&old, &new, &replies);
                            s.spawn(move || {
                                for j in 0..N {
                                    let i = if hot {
                                        1
                                    } else {
                                        1 + (j * readers + t) % COUNT
                                    };
                                    let id = SessionId::new(i);
                                    let mut reply = replies[i as usize].clone();
                                    if change {
                                        reply.as_mut().unwrap().epoch =
                                            2 + j * readers / (COUNT * 16);
                                    }
                                    if side == 0 {
                                        let (prior, info, pin) = old.get(&id).unwrap().clone();
                                        black_box((&prior, &info, &pin));
                                        let mut entry = old.get_mut(&id).unwrap();
                                        assert!(
                                            entry.0.generation == prior.generation
                                                && entry.0.binding == prior.binding
                                        );
                                        entry.0.binding = reply;
                                    } else {
                                        let snap = new.snapshot(id).unwrap();
                                        black_box((snap.origin(), &snap.pinned));
                                        new.confirm(id, &snap, reply, None).unwrap();
                                    }
                                }
                            });
                        }
                    });
                    samples[side][round] = start.elapsed().as_nanos() as f64 / (N * readers) as f64;
                }
            }
            for s in &mut samples {
                s.sort_by(f64::total_cmp);
            }
            println!("sessions readers={readers} hot={hot} rebind={change} ns/op previous={:.2} snapshot={:.2}",samples[0][3],samples[1][3]);
        }
    }
}
