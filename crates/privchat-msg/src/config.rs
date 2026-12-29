//! Single-region voter identity, partitioning and retention limits.
use anyhow::{ensure, Result};
use serde::Deserialize;
use std::{collections::HashSet, path::PathBuf};

fn checkpoint_default() -> u64 {
    8192
}
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    pub id: u64,
    pub region: String,
    pub addr: String,
    pub pin: String,
    pub msg: String,
    pub ingress: Option<String>,
    #[serde(default)]
    pub routed: bool,
    #[serde(default)]
    pub spare: bool,
}
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub cluster: String,
    pub region: String,
    pub node_id: u64,
    pub dir: PathBuf,
    pub peers: Vec<Peer>,
    #[serde(default = "checkpoint_default")]
    pub checkpoint_entries: u64,
    #[serde(default)]
    pub pressure: Limits,
    pub archive_dir: Option<PathBuf>,
    #[serde(default = "one")]
    pub groups: usize,
    #[serde(skip)]
    pub group: usize,
}
fn one() -> usize {
    1
}
impl Config {
    pub fn path(&self) -> PathBuf {
        if self.group == 0 {
            self.dir.join("raft.wal")
        } else {
            self.dir
                .join(format!("group-{}", self.group))
                .join("raft.wal")
        }
    }
    // Decide once for the whole voter, before creating even group zero.
    pub fn new_voter(&self, bootstrap: bool) -> Result<bool> {
        let mut present = 0;
        for group in 0..self.groups {
            let path = Self {
                group,
                ..self.clone()
            }
            .path();
            if path.try_exists()? {
                ensure!(
                    std::fs::symlink_metadata(&path)?.is_file()
                        && std::fs::symlink_metadata(path.with_file_name("owner"))?.is_file(),
                    "invalid voter journal or owner"
                );
                present += 1;
            } else {
                ensure!(
                    bootstrap && !path.parent().unwrap().join("owner").try_exists()?,
                    "missing voter journal, bootstrap only on a new machine"
                );
            }
        }
        ensure!(
            present == 0 || present == self.groups,
            "incomplete voter journal set"
        );
        Ok(present == 0)
    }
    pub fn bootstrap(&self) -> Vec<u64> {
        self.peers
            .iter()
            .filter(|p| !p.spare)
            .map(|p| p.id)
            .collect()
    }
    pub fn identity(&self) -> String {
        let id =
            serde_json::to_string(&("regional-v1", &self.cluster, &self.region, self.bootstrap()))
                .unwrap();
        if self.groups == 1 {
            id
        } else {
            format!("{id}/groups-{}/{}", self.groups, self.group)
        }
    }
    pub fn validate(&mut self, bind: &str) -> Result<()> {
        self.pressure.validate()?;
        ensure!(
            self.groups.is_power_of_two() && self.groups <= 16,
            "groups must be 1,2,4,8 or 16"
        );
        self.pressure
            .validate_index(self.groups, self.checkpoint_entries)?;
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
            ensure!(
                !p.routed || p.ingress.is_some(),
                "routed Msg requires ingress"
            );
            ensure!(!p.pin.is_empty(), "missing voter pin");
            for s in [&p.addr, &p.msg].into_iter().chain(&p.ingress) {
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
pub fn channel_partition(channel: u64) -> usize {
    let mut x = channel;
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    ((x ^ (x >> 31)) & 4095) as usize
}
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub wal_index_bytes: u64,
    pub pending_entries: u64,
    pub pending_bytes: u64,
    pub projection_timeout_seconds: u64,
    pub stall_seconds: u64,
    pub oldest_seconds: u64,
    pub min_free_bytes: u64,
    pub warning_percent: u8,
    pub resume_percent: u8,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            wal_index_bytes: 1 << 30,
            pending_entries: 4096,
            pending_bytes: 64 << 20,
            projection_timeout_seconds: 60,
            stall_seconds: 10,
            oldest_seconds: 30,
            min_free_bytes: 512 << 20,
            warning_percent: 80,
            resume_percent: 60,
        }
    }
}

// Charge every retained entry, even if it has no timeline position. The
// charge covers a Location, a one-entry channel tree, and overlap during
// checkpoint replacement. This is an admission unit, not an RSS measurement.
pub const INDEX_CHARGE: u64 = 2048;

impl Limits {
    pub fn index_slots(&self, groups: usize) -> u64 {
        self.wal_index_bytes / INDEX_CHARGE / groups as u64
    }

    pub fn validate_index(&self, groups: usize, checkpoint: u64) -> Result<()> {
        let slots = self.index_slots(groups);
        ensure!(
            slots >= 1024
                && checkpoint <= Self::admission(slots) * self.resume_percent as u64 / 100,
            "wal_index_bytes too small for group count, checkpoint_entries and resume_percent"
        );
        Ok(())
    }

    pub fn admission(slots: u64) -> u64 {
        // Keep control traffic and archive markers live under business pressure.
        slots - (slots / 8).max(1)
    }
}

impl Limits {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=86400).contains(&self.projection_timeout_seconds),
            "projection_timeout_seconds must be between 1 and 86400"
        );
        ensure!(
            self.pending_entries > 0
                && self.pending_bytes > 0
                && self.min_free_bytes > 0
                && self.stall_seconds > 0
                && self.oldest_seconds > 0,
            "all pressure thresholds must be positive"
        );
        ensure!(
            self.resume_percent > 0
                && self.resume_percent < self.warning_percent
                && self.warning_percent < 100,
            "pressure requires 0 < resume_percent < warning_percent < 100"
        );
        Ok(())
    }
}
