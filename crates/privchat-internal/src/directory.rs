//! Control-plane data only. Service leases never confer business write authority.
use std::net::SocketAddr;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
#[repr(i16)]
pub enum Role {
    Gate = 1,
    Msg = 2,
    File = 3,
    Logic = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    pub epoch: Uuid,
    pub revision: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub epoch: Uuid,
    pub generation: i64,
    pub lease: Uuid,
    pub boot: Uuid,
}

pub struct Grant {
    pub token: Token,
    pub revision: i64,
    pub remaining_ms: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub address: SocketAddr,
    pub ready: i64,
    pub remaining_ms: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub node: String,
    pub generation: i64,
    /// None removes the node, including when it is draining or not ready.
    pub endpoint: Option<Endpoint>,
}

#[derive(Debug)]
pub struct Update {
    pub role: Role,
    /// None requires replacement of the entire role snapshot.
    pub from: Option<Version>,
    pub through: Version,
    pub changes: Vec<Change>,
}

use anyhow::{ensure, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

pub const MAX_NODES: usize = 4096;
pub const TTL_MS: u32 = 30_000;
pub const RENEW_AFTER_MS: u32 = 10_000;
const MARGIN_MS: u32 = 250;

fn deadline(sent: Instant, remaining: u32) -> Result<Instant> {
    ensure!(remaining <= TTL_MS, "invalid directory lease duration");
    sent.checked_add(Duration::from_millis(
        remaining.saturating_sub(MARGIN_MS).into(),
    ))
    .ok_or_else(|| anyhow::anyhow!("directory clock overflow"))
}

impl Grant {
    pub fn deadline(&self, sent: Instant) -> Result<Instant> {
        deadline(sent, self.remaining_ms)
    }
}

#[derive(Clone)]
struct Candidate {
    generation: i64,
    address: SocketAddr,
    ready: i64,
    expires: Instant,
}

/// One cache per authenticated directory epoch and role. A restart or
/// restore with a different epoch requires a new cache and full snapshot.
pub struct Cache {
    role: Role,
    epoch: Uuid,
    version: Option<Version>,
    entries: BTreeMap<String, Candidate>,
}

impl Cache {
    pub fn new(role: Role, epoch: Uuid) -> Self {
        Self {
            role,
            epoch,
            version: None,
            entries: BTreeMap::new(),
        }
    }

    pub fn version(&self) -> Option<Version> {
        self.version
    }

    /// Apply only complete authenticated responses. TTL counts from the
    /// request send time, including network transit and any local queuing.
    pub fn apply(&mut self, update: Update, sent: Instant, now: Instant) -> Result<()> {
        let end = update.through;
        ensure!(
            sent <= now
                && update.role == self.role
                && end.epoch == self.epoch
                && !end.epoch.is_nil()
                && end.revision >= 0
                && update.changes.len() <= MAX_NODES,
            "invalid directory response"
        );
        ensure!(
            self.version.is_none_or(|v| v.revision <= end.revision),
            "stale directory response"
        );
        if let Some(from) = update.from {
            ensure!(
                self.version == Some(from),
                "directory gap requires snapshot"
            );
            ensure!(
                from != end || update.changes.is_empty(),
                "changes without revision"
            );
        }
        let mut keys = BTreeSet::new();
        let mut staged = Vec::with_capacity(update.changes.len());
        let mut size = if update.from.is_some() {
            self.entries.len()
        } else {
            0
        };
        for change in &update.changes {
            ensure!(
                change.generation > 0
                    && (1..=128).contains(&change.node.len())
                    && keys.insert(change.node.as_str()),
                "invalid or duplicate directory entry"
            );
            if let Some(old) = self.entries.get(&change.node) {
                ensure!(
                    change.generation >= old.generation,
                    "service generation regressed"
                );
                if update.from.is_some() {
                    size -= 1;
                }
            }
            let candidate = if let Some(ep) = &change.endpoint {
                ensure!(
                    ep.ready > 0
                        && ep.address.port() != 0
                        && !ep.address.ip().is_unspecified()
                        && !ep.address.ip().is_multicast(),
                    "invalid service endpoint"
                );
                let expires = deadline(sent, ep.remaining_ms)?;
                if expires > now {
                    size += 1;
                    Some(Candidate {
                        generation: change.generation,
                        address: ep.address,
                        ready: ep.ready,
                        expires,
                    })
                } else {
                    None
                }
            } else {
                None
            };
            staged.push(candidate);
        }
        ensure!(size <= MAX_NODES, "directory capacity exceeded");
        if update.from.is_none() {
            self.entries.clear();
        }
        for (change, candidate) in update.changes.into_iter().zip(staged) {
            match candidate {
                Some(value) => {
                    self.entries.insert(change.node, value);
                }
                None => {
                    self.entries.remove(&change.node);
                }
            }
        }
        self.version = Some(end);
        Ok(())
    }

    pub fn eligible(
        &self,
        now: Instant,
        caller_deadline: Instant,
        required: i64,
    ) -> impl Iterator<Item = (&str, SocketAddr, i64)> {
        self.entries
            .iter()
            .filter(move |(_, entry)| {
                required > 0
                    && now < caller_deadline
                    && now < entry.expires
                    && entry.ready & required == required
            })
            .map(|(name, entry)| (name.as_str(), entry.address, entry.generation))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gaps_duplicates_and_late_snapshots_never_extend_a_lease() -> Result<()> {
        let start = Instant::now();
        let later = start + Duration::from_millis(500);
        let caller = start + Duration::from_secs(10);
        let epoch = Uuid::new_v4();
        let v = |revision| Version { epoch, revision };
        let mut cache = Cache::new(Role::File, epoch);
        let node = Change {
            node: "a".into(),
            generation: 2,
            endpoint: Some(Endpoint {
                address: "127.0.0.1:9000".parse()?,
                ready: 3,
                remaining_ms: 1000,
            }),
        };
        let snapshot = |revision| Update {
            role: Role::File,
            from: None,
            through: v(revision),
            changes: vec![node.clone()],
        };
        cache.apply(snapshot(4), start, later)?;
        assert_eq!(cache.eligible(later, caller, 1).count(), 1);
        assert_eq!(cache.eligible(later, later, 1).count(), 0);
        assert_eq!(cache.eligible(later, caller, 4).count(), 0);
        let mut duplicate = snapshot(5);
        duplicate.changes.push(node.clone());
        assert!(cache.apply(duplicate, start, later).is_err());
        let mut gap = snapshot(7);
        gap.from = Some(v(6));
        assert!(cache.apply(gap, start, later).is_err());
        let mut regression = snapshot(6);
        regression.changes[0].generation = 1;
        assert!(cache.apply(regression, start, later).is_err());
        assert!(cache.apply(snapshot(3), start, later).is_err());
        assert_eq!(cache.version(), Some(v(4)));
        assert_eq!(cache.eligible(later, caller, 3).count(), 1);
        let expired = start + Duration::from_millis(750);
        assert_eq!(cache.eligible(expired, caller, 3).count(), 0);
        cache.apply(snapshot(4), start, expired)?;
        assert_eq!(cache.eligible(expired, caller, 3).count(), 0);
        Ok(())
    }
}
