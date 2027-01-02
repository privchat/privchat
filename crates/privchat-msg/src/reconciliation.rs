//! Read-only recovery evidence from a newly elected coordinator. No database
//! access and no inference from a projected cursor or from an uncommitted tail.
use crate::{
    bootstrap, config::Config, log_context as shard, projector::Journal, storage::Reader,
    voter::Leadership,
};
use anyhow::{ensure, Context, Result};
use raft::prelude::EntryType;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

pub use privchat_internal::admission_claim::Claim;

/// Hash the original WAL bytes, never a parsed and reserialized event.
pub fn bind_payloads(request: [u8; 16], writer_term: u64, entries: &[impl AsRef<[u8]>]) -> Result<Claim> {
    ensure!(
        request != [0; 16] && writer_term > 0 && (1..=2).contains(&entries.len()),
        "invalid admission batch"
    );
    let mut messages = Vec::with_capacity(entries.len());
    let mut previous = None;
    for data in entries {
        let data = data.as_ref();
        let (channel, id, pts) =
            crate::image::message_identity(data)?.context("expected message entry")?;
        ensure!(id > 0, "invalid message identity");
        if let Some((ch, prior, old)) = previous {
            ensure!(
                ch == channel && pts.checked_sub(1) == Some(prior) && id != old,
                "nonconsecutive admission batch"
            );
        }
        messages.push((id, Sha256::digest(data).into()));
        previous = Some((channel, pts, id));
    }
    Ok(Claim {
        request,
        writer_term,
        channel: previous.context("empty admission")?.0,
        messages,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Boundary {
    pub term: u64,
    pub applied: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Match {
    pub group: usize,
    pub index: u64,
    pub term: u64,
    pub pts: i64,
}

#[derive(Debug)]
pub struct Evidence {
    pub coordinator_term: u64,
    pub boundaries: Vec<Boundary>,
    pub prefixes: Vec<([u8; 16], Vec<Match>)>,
}

use privchat_internal::directory_link::admissions::{
    settlement::{Group, Prefix, Proof},
    Inventory,
};

impl Evidence {
    pub(crate) fn settlement(
        self,
        identities: impl ExactSizeIterator<Item = String>,
        inventory: Inventory,
    ) -> Result<Proof> {
        ensure!(
            identities.len() == self.boundaries.len()
                && inventory.bound.len() == self.prefixes.len(),
            "incomplete WAL evidence"
        );
        let mut groups = Vec::new();
        for (identity, boundary) in identities.zip(self.boundaries) {
            groups.push(Group {
                identity,
                term: boundary.term.try_into()?,
                applied: boundary.applied.try_into()?,
            });
        }
        let mut prefixes = Vec::new();
        for (claim, (id, chain)) in inventory.bound.iter().zip(self.prefixes) {
            ensure!(claim.request == id, "mismatched reconciliation order");
            prefixes.push(match chain.first() {
                None => Prefix::default(),
                Some(first) => Prefix {
                    count: chain.len().try_into()?,
                    group: first.group.try_into()?,
                    index: first.index.try_into()?,
                    term: first.term.try_into()?,
                    pts: first.pts,
                },
            });
        }
        let proof = Proof {
            term: self.coordinator_term.try_into()?,
            groups,
            inventory,
            prefixes,
        };
        proof.validate()?;
        Ok(proof)
    }
}

impl Leadership {
    /// Only available before bind consumes the elected leadership.
    pub async fn reconcile(&self, claims: Vec<Claim>) -> Result<Evidence> {
        bootstrap::validate_serving(&self.projects, self.term, &self.client.persisted)?;
        reconcile(&self.projects, self.term, claims).await
    }
}

pub(crate) async fn reconcile(
    projects: &[bootstrap::Projector],
    term: u64,
    claims: Vec<Claim>,
) -> Result<Evidence> {
    let configs = projects.iter().map(|p| p.0.clone()).collect::<Vec<_>>();
    tokio::task::spawn_blocking(move || scan(&configs, term, &claims)).await?
}

fn boundary(reader: &Reader, c: &Config, term: u64) -> Result<Boundary> {
    let view = reader
        .read()
        .map_err(|_| anyhow::anyhow!("poisoned admission journal"))?;
    let log = &view.log;
    let s = &log.state;
    ensure!(
        s.identity == format!("{}/{}", c.identity(), c.node_id) && log.floor() == 0,
        "foreign or compacted admission history"
    );
    ensure!(
        s.applied > 0
            && s.applied <= s.hard.commit
            && s.hard.term > 0
            && log.term(s.applied)? == s.hard.term,
        "unconfirmed group prefix"
    );
    if c.group == 0 {
        ensure!(s.hard.term == term, "coordinator changed");
    } else {
        ensure!(
            shard::decode(&s.owner)? == (term, c.node_id),
            "unbound shard"
        );
    }
    Ok(Boundary {
        term: s.hard.term,
        applied: s.applied,
    })
}

fn scan(configs: &[Config], term: u64, claims: &[Claim]) -> Result<Evidence> {
    ensure!(
        configs.len().is_power_of_two() && configs.len() <= 16 && term > 0,
        "invalid recovery layout"
    );
    let mut requests = HashSet::new();
    let mut wanted = HashMap::new();
    let mut prefixes = Vec::new();
    for (i, q) in claims.iter().enumerate() {
        ensure!(
            q.request != [0; 16]
                && requests.insert(q.request)
                && q.channel > 0
                && (1..term).contains(&q.writer_term)
                && (1..=2).contains(&q.messages.len()),
            "invalid admission claim"
        );
        for (n, &(id, _)) in q.messages.iter().enumerate() {
            ensure!(
                id > 0 && wanted.insert(id, (i, n)).is_none(),
                "ambiguous admission message"
            );
        }
        prefixes.push((q.request, Vec::<Match>::new()));
    }
    let mut readers = Vec::new();
    let mut boundaries = Vec::new();
    for (group, c) in configs.iter().enumerate() {
        ensure!(
            c.group == group && c.groups == configs.len() && c.node_id == configs[0].node_id,
            "missing admission group"
        );
        let reader = Reader::open(&c.path())?;
        boundaries.push(boundary(&reader, c, term)?);
        readers.push(reader);
    }
    for (group, reader) in readers.iter().enumerate() {
        let end = boundaries[group].applied;
        let mut seen = 0u64;
        while seen < end {
            let before = seen;
            reader.visit_applied(seen + 1, end.min(seen.saturating_add(32)), |e| {
                ensure!(
                    e.index == seen + 1 && e.term > 0,
                    "invalid admission WAL position"
                );
                seen = e.index;
                if e.data.is_empty() || e.get_entry_type() != EntryType::EntryNormal {
                    return Ok(true);
                }
                let Some((channel, id, pts)) = crate::image::message_identity(&e.data)? else {
                    return Ok(true);
                };
                let Some(&(i, n)) = wanted.get(&id) else {
                    return Ok(true);
                };
                let q = &claims[i];
                let chain = &mut prefixes[i].1;
                let digest: [u8; 32] = Sha256::digest(&e.data).into();
                ensure!(
                    q.channel == channel && q.messages[n].1 == digest && chain.len() == n,
                    "conflicting admission record"
                );
                let (ticket, ctx) = shard::Ticket::unpack(&e.context)?;
                shard::epoch(ctx)?;
                if group == 0 {
                    ensure!(
                        ticket.is_none() && e.term == q.writer_term,
                        "wrong coordinator term"
                    );
                } else {
                    let t = ticket.context("missing admission shard ticket")?;
                    ensure!(
                        t.term == e.term && t.owner.0 == q.writer_term,
                        "wrong shard generation"
                    );
                }
                if let Some(prev) = chain.last() {
                    ensure!(
                        prev.group == group
                            && prev.term == e.term
                            && prev.index.checked_add(1) == Some(e.index)
                            && prev.pts.checked_add(1) == Some(pts),
                        "nonconsecutive admission prefix"
                    );
                }
                chain.push(Match {
                    group,
                    index: e.index,
                    term: e.term,
                    pts,
                });
                Ok(true)
            })?;
            ensure!(seen > before, "empty admission WAL page");
        }
    }
    for ((reader, c), expected) in readers.iter().zip(configs).zip(&boundaries) {
        ensure!(
            boundary(reader, c, term)? == *expected,
            "admission prefix changed"
        );
    }
    Ok(Evidence {
        coordinator_term: term,
        boundaries,
        prefixes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{storage::Disk, voter::BusinessImage};
    use raft::prelude::{Entry, HardState};
    use serde_json::json;

    fn row(id: i64) -> Vec<u8> {
        serde_json::to_vec(&json!({"V1":{
            "commit":{"channel_id":41,"pts":id,"id":id,"sender_id":17,"created_at":1,
                "server_msg_id":id,"canonical_event":"x","local_message_id":id},
            "message":{"channel_id":41,"pts":id,"message_id":id,"sender_id":17},
            "registry":{"device_id":"test","decision":"accepted","channel_id":41,"pts":id,
                "sender_id":17,"server_msg_id":id,"local_message_id":id},
            "outbox":{"event_id":id,"channel_id":41,"pts":id,"sender_id":17,"event_kind":1},
            "files":[], "recipients":[17]
        }}))
        .unwrap()
    }
    fn claim(ids: &[i64]) -> Claim {
        Claim {
            request: [ids[0] as u8; 16],
            writer_term: 2,
            channel: 41,
            messages: ids
                .iter()
                .map(|&id| (id, Sha256::digest(row(id)).into()))
                .collect(),
        }
    }

    #[test]
    fn binds_exact_bytes_only_for_an_ordered_batch() -> Result<()> {
        let q = bind_payloads([2; 16], 2, &[row(2), row(3)])?;
        assert_eq!(q, claim(&[2, 3]));
        let mut padded = row(2);
        padded.push(b' ');
        let different = bind_payloads([2; 16], 2, &[padded, row(3)])?;
        assert_ne!(q.messages[0].1, different.messages[0].1);
        assert_eq!(q.messages[1], different.messages[1]);
        for entries in [
            vec![],
            vec![row(1), row(1)],
            vec![row(1), row(3)],
            vec![row(1), row(2), row(3)],
            vec![br#""Rejected""#.to_vec()],
        ] {
            assert!(bind_payloads([1; 16], 2, &entries).is_err());
        }
        assert!(bind_payloads([0; 16], 2, &[row(1)]).is_err());
        Ok(())
    }

    #[test]
    fn two_native_journals_preserve_only_the_applied_prefix() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c: Config = serde_json::from_value(json!({
            "cluster":"fixture","region":"one","node_id":1,"dir":dir.path(),"groups":2,
            "peers":[{"id":1,"region":"one","addr":"","pin":"","msg":"m"}]
        }))?;
        let mut configs = vec![c.clone()];
        c.group = 1;
        configs.push(c);
        let open = |c: &Config| {
            Disk::<BusinessImage>::open(&c.path(), &format!("{}/1", c.identity()), vec![1, 2, 3])
        };
        let mut primary = open(&configs[0])?;
        let mut second = open(&configs[1])?;
        let hard = |term, commit| {
            Some(HardState {
                term,
                commit,
                vote: 1,
            })
        };
        let entry = |index, term| Entry {
            index,
            term,
            ..Default::default()
        };
        let bind = |index, term, owner| Entry {
            context: [shard::BIND, &shard::encode(owner)].concat(),
            ..entry(index, term)
        };
        let send = |index, id| Entry {
            data: row(id),
            context: shard::Ticket {
                owner: (2, 2),
                term: 5,
                nonce: index,
            }
            .pack(&[shard::DATA, &0i64.to_be_bytes()].concat()),
            ..entry(index, 5)
        };
        let mut a = vec![Entry {
            data: row(1),
            ..entry(1, 2)
        }];
        a.extend((2..=35).map(|i| entry(i, 3)));
        a.push(Entry {
            data: row(4),
            ..entry(36, 3)
        });
        primary.save(&a, hard(3, 35), &a[..35], &Default::default())?;
        let b = vec![
            bind(1, 5, (2, 2)),
            send(2, 2),
            send(3, 3),
            bind(4, 6, (3, 1)),
        ];
        second.save(&b[..3], hard(5, 3), &b[..3], &Default::default())?;
        ensure!(scan(&configs, 3, &[claim(&[1])]).is_err(), "unbound group");
        second.save(&b[3..], hard(6, 4), &b[3..], &Default::default())?;
        let verify = || -> Result<()> {
            let bound = bind_payloads([2; 16], 2, &[row(2), row(3)])?;
            let result = scan(&configs, 3, &[claim(&[1]), bound, claim(&[4])])?;
            ensure!(
                result.boundaries
                    == [
                        Boundary {
                            term: 3,
                            applied: 35
                        },
                        Boundary {
                            term: 6,
                            applied: 4
                        }
                    ]
            );
            ensure!(result.prefixes[0].1[0].group == 0 && result.prefixes[1].1.len() == 2);
            ensure!(
                result.prefixes[1].1[1]
                    == Match {
                        group: 1,
                        index: 3,
                        term: 5,
                        pts: 3
                    }
            );
            ensure!(result.prefixes[2].1.is_empty(), "uncommitted tail counted");
            let bound = vec![claim(&[1]), claim(&[2, 3]), claim(&[4])];
            let proof = scan(&configs, 3, &bound)?.settlement(
                configs.iter().map(Config::identity),
                Inventory {
                    bound,
                    ..Default::default()
                },
            )?;
            ensure!(proof.prefixes.iter().map(|p| p.count).eq([1, 2, 0]));
            let bound = vec![claim(&[3, 4])];
            let partial = scan(&configs, 3, &bound)?.settlement(
                configs.iter().map(Config::identity),
                Inventory {
                    bound,
                    ..Default::default()
                },
            )?;
            ensure!(
                partial.prefixes
                    == [Prefix {
                        count: 1,
                        group: 1,
                        index: 3,
                        term: 5,
                        pts: 3
                    }]
            );
            ensure!(scan(&configs, 3, &[claim(&[3, 4])])?.prefixes[0].1.len() == 1);
            ensure!(
                scan(&configs, 3, &[claim(&[1, 2])]).is_err(),
                "mixed groups"
            );
            ensure!(
                scan(&configs, 3, &[claim(&[3, 2])]).is_err(),
                "out of order"
            );
            ensure!(scan(&configs, 3, &[claim(&[2]), claim(&[2])]).is_err());
            ensure!(scan(&configs[..1], 3, &[claim(&[1])]).is_err());
            let mut wrong = claim(&[2]);
            wrong.messages[0].1[0] ^= 1;
            ensure!(scan(&configs, 3, &[wrong]).is_err());
            let mut stale = claim(&[2]);
            stale.writer_term = 1;
            ensure!(scan(&configs, 3, &[stale]).is_err());
            Ok(())
        };
        verify()?;
        drop((primary, second));
        let (mut primary, _second) = (open(&configs[0])?, open(&configs[1])?);
        verify()?;
        let snapshot = raft::prelude::Snapshot {
            data: [configs[0].identity().as_bytes(), &[0; 32]].concat(),
            metadata: Some(raft::prelude::SnapshotMetadata {
                index: 37,
                term: 3,
                conf_state: Some(primary.members.clone()),
            }),
        };
        primary.install(snapshot, hard(3, 37).unwrap())?;
        let err = scan(&configs, 3, &[claim(&[1])]).unwrap_err();
        ensure!(err.to_string().contains("compacted admission history"));
        Ok(())
    }
}
