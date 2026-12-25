//! Optional, untrusted bootstrap hints. Only the static config supplies trust.
use super::Config;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    net::SocketAddr,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_BYTES: u64 = 64 * 1024;
const TTL: u64 = 24 * 60 * 60;
const NAME: &str = "msg-discovery-v1.json";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hints {
    gate: String,
    seeds: Vec<String>,
    pins: Vec<String>,
    saved: u64,
    endpoints: Vec<SocketAddr>,
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn private(dir: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    ensure!(meta.is_dir(), "expected private cache directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "discovery directory requires mode 0700"
        );
    }
    Ok(())
}

impl Hints {
    fn new(cfg: &Config, peers: &[String], saved: u64) -> Self {
        let mut endpoints = Vec::new();
        for addr in peers.iter().filter_map(|s| s.parse::<SocketAddr>().ok()) {
            if addr.port() != 0 && !addr.ip().is_unspecified() && !endpoints.contains(&addr) {
                endpoints.push(addr);
            }
        }
        Self {
            gate: cfg.node_id.clone(),
            seeds: cfg.seeds.clone(),
            pins: cfg.pins.clone(),
            saved,
            endpoints,
        }
    }

    fn read(dir: &Path, cfg: &Config, time: u64) -> Result<Vec<String>> {
        private(dir)?;
        let path = dir.join(NAME);
        let meta = match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            other => other?,
        };
        ensure!(
            meta.is_file() && meta.len() <= MAX_BYTES,
            "invalid discovery file"
        );
        let mut buf = Vec::new();
        fs::File::open(path)?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut buf)?;
        ensure!(buf.len() as u64 <= MAX_BYTES, "oversized discovery file");
        let hints: Self = serde_json::from_slice(&buf)?;
        ensure!(hints.endpoints.len() <= 32, "too many hints");
        if hints.gate != cfg.node_id
            || hints.seeds != cfg.seeds
            || hints.pins != cfg.pins
            || !time.checked_sub(hints.saved).is_some_and(|age| age < TTL)
        {
            return Ok(vec![]);
        }
        Ok(hints
            .endpoints
            .into_iter()
            .filter(|a| a.port() != 0 && !a.ip().is_unspecified())
            .map(|a| a.to_string())
            .collect())
    }

    fn save(self, dir: &Path) -> Result<()> {
        private(dir)?;
        let target = dir.join(NAME);
        let bytes = serde_json::to_vec(&self)?;
        ensure!(bytes.len() as u64 <= MAX_BYTES, "oversized discovery file");
        let temp = dir.join(format!(".{NAME}.{}", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        let result = (|| -> Result<()> {
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, target)?;
            #[cfg(unix)]
            fs::File::open(dir)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
}

pub(super) fn load(cfg: &Config) -> Vec<String> {
    let Some(dir) = &cfg.discovery_dir else {
        return vec![];
    };
    now()
        .and_then(|t| Hints::read(dir, cfg, t))
        .unwrap_or_else(|_| {
            eprintln!("Gate discovery cache unavailable, using configured seeds");
            vec![]
        })
}

// A slow disk must not block registration, heartbeat or inbound delivery.
// Serialize publications and coalesce changes to the newest pending lease.
pub(super) struct Writer(Option<tokio::sync::watch::Sender<Option<Hints>>>);

impl Writer {
    pub(super) fn new(cfg: &Config) -> Self {
        let Some(dir) = cfg.discovery_dir.clone() else {
            return Self(None);
        };
        let (tx, mut rx) = tokio::sync::watch::channel::<Option<Hints>>(None);
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                let Some(hints) = rx.borrow_and_update().clone() else {
                    continue;
                };
                let path = dir.clone();
                if !matches!(
                    tokio::task::spawn_blocking(move || hints.save(&path)).await,
                    Ok(Ok(()))
                ) {
                    eprintln!("Gate discovery cache write failed");
                }
            }
        });
        Self(Some(tx))
    }

    pub(super) fn refresh(&self, cfg: &Config, peers: &[String]) {
        if let (Some(tx), Ok(time)) = (&self.0, now()) {
            tx.send_replace(Some(Hints::new(cfg, peers, time)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_expire_and_are_scoped_to_current_config() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "gate-discovery-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
        let mut cfg: Config = toml::from_str(include_str!("../../../gate.example.toml"))?;
        cfg.discovery_dir = Some(dir.clone());
        assert!(load(&cfg).is_empty());
        let peers = [
            "127.0.0.1:1122",
            "[::1]:1234",
            "127.0.0.1:1122",
            "host:9",
            "0.0.0.0:12",
            "127.0.0.1:0",
        ]
        .map(String::from);
        Hints::new(&cfg, &peers, 100).save(&dir)?;
        assert_eq!(Hints::read(&dir, &cfg, 101)?, &peers[..2]);
        for time in [99, 100 + TTL] {
            assert!(Hints::read(&dir, &cfg, time)?.is_empty());
        }
        cfg.pins.push("different".into());
        assert!(Hints::read(&dir, &cfg, 101)?.is_empty());
        cfg.pins.pop();
        cfg.seeds.push("different".into());
        assert!(Hints::read(&dir, &cfg, 101)?.is_empty());
        cfg.seeds.pop();
        cfg.node_id.push('x');
        assert!(Hints::read(&dir, &cfg, 101)?.is_empty());
        Hints::new(&cfg, &[], 100).save(&dir)?;
        assert!(Hints::read(&dir, &cfg, 101)?.is_empty());
        for invalid in [vec![b'{'], vec![b'x'; MAX_BYTES as usize + 1]] {
            fs::write(dir.join(NAME), invalid)?;
            assert!(load(&cfg).is_empty());
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
