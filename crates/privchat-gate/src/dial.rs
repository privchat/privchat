//! Race only authenticated transport setup. Never race REGISTER requests:
//! a late registration could fence the link that already won.
use super::{control_packet, Config};
use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use msgtrans::{ClientEvents, TcpClientConfig, TransportClient, TransportClientBuilder};
use privchat_internal::{Lease, Registration, REGISTER};
use std::time::Duration;
use tokio::{
    task::JoinSet,
    time::{sleep, timeout},
};

const WIDTH: usize = 4;
const STAGGER: Duration = Duration::from_millis(200);

// Covers losing handshakes, completed results still in JoinSet, and rejected
// registrations. Dropping TransportClient alone only aborts its event tasks.
struct Pending(Option<TransportClient>);
impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(client) = self.0.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = client.shutdown().await;
                });
            }
        }
    }
}

async fn connect(seed: &str, pins: Vec<String>) -> Result<Pending> {
    let address = tokio::net::lookup_host(seed)
        .await?
        .next()
        .context("empty seed")?;
    let proto = TcpClientConfig::new(&address.to_string())?
        .spki_pins(pins)
        .server_name("privchat-msg")
        .connect_timeout(Duration::from_secs(4));
    let mut pending = Pending(Some(
        TransportClientBuilder::new()
            .protocol(proto)
            .build()
            .await?,
    ));
    pending.0.as_mut().unwrap().connect().await?;
    Ok(pending)
}

fn validate(lease: &Lease, floor: u64, revision: u64) -> Result<()> {
    lease.validate_contract(false)?;
    ensure!(
        lease.generation > 0 && lease.endpoints.len() <= 32,
        "invalid lease"
    );
    ensure!(
        lease.topology_term >= floor && lease.revision >= revision,
        "stale Msg topology"
    );
    if lease.revision != 0 {
        privchat_internal::Advertisement {
            revision: lease.revision,
            endpoints: lease.endpoints.clone(),
        }
        .validate()?;
    }
    Ok(())
}

async fn register(
    client: &TransportClient,
    registration: Bytes,
    floor: u64,
    revision: u64,
) -> Result<(ClientEvents, Lease, bool)> {
    let events = client.events().await?;
    let answer = control_packet(client, REGISTER, registration).await?;
    let lease: Lease =
        serde_json::from_slice(answer.payload()).context("Msg rejected registration")?;
    validate(&lease, floor, revision)?;
    Ok((
        events,
        lease,
        privchat_internal::trace_header::reply_capability(answer.metadata())?,
    ))
}

pub(super) async fn open(
    candidates: Vec<String>,
    cfg: &Config,
    secret: &str,
    min_topology_term: u64,
    min_revision: u64,
    known: &[String],
    instance: [u8; 16],
    slot: u8,
    authorized: impl Fn(&str) -> bool,
) -> Result<(
    String,
    TransportClient,
    ClientEvents,
    Lease,
    std::time::Instant,
    bool,
)> {
    let registration: Bytes = serde_json::to_vec(&Registration {
        versions: vec![privchat_internal::LINK_VERSION],
        gate: cfg.node_id.clone(),
        instance: Some(instance),
        slot,
        secret: secret.to_owned(),
        min_topology_term,
        min_revision,
    })?
    .into();
    let mut seeds = candidates.into_iter().peekable();
    let mut attempts = JoinSet::new();
    while seeds.peek().is_some() || !attempts.is_empty() {
        let delay = if attempts.is_empty() {
            Duration::ZERO
        } else {
            STAGGER
        };
        tokio::select! {
            biased;
            Some(outcome) = attempts.join_next(), if !attempts.is_empty() => {
                let (seed, result): (String, Result<Pending>) = outcome?;
                let mut pending = match result {
                    Ok(p) => p,
                    Err(e) => { eprintln!("Msg unavailable at {seed}: {e}"); continue; }
                };
                if !authorized(&seed) {continue;}
                let sent = std::time::Instant::now();
                match register(pending.0.as_ref().unwrap(), registration.clone(), min_topology_term, min_revision).await {
                    Ok((_, ref lease, _)) if lease.slot != slot => eprintln!("Msg refused pool slot {slot}"),
                    Ok((_, ref lease, _)) if min_revision != 0 && lease.revision == min_revision && lease.endpoints != known => {
                        eprintln!("Msg topology conflict at {seed} for revision {min_revision}");
                    }
                    Ok((events,lease,verify_trace)) => return Ok((seed,pending.0.take().unwrap(),events,lease,sent,verify_trace)),
                    Err(e) => eprintln!("Msg registration failed at {seed}: {e}"),
                }
            }
            _ = sleep(delay),
                if attempts.len() < WIDTH && seeds.peek().is_some() => {
                let seed = seeds.next().unwrap();
                if !authorized(&seed) {continue;}
                let pins = cfg.pins.clone();
                attempts.spawn(async move {
                    let result = timeout(Duration::from_secs(6),connect(&seed,pins))
                        .await.context("Msg connection deadline").and_then(|v| v);
                    (seed,result)
                });
            }
        }
    }
    anyhow::bail!("no Msg candidate registered")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::AsyncReadExt, net::TcpListener};

    #[test]
    fn reconnect_rejects_older_or_unversioned_topology() {
        let mut lease: Lease = serde_json::from_str(r#"{"generation":1,"endpoints":[]}"#).unwrap();
        assert!(validate(&lease, 0, 0).is_ok());
        assert!(validate(&lease, 1, 0).is_err());
        lease.topology_term = 8;
        assert!(validate(&lease, 9, 0).is_err());
        assert!(validate(&lease, 8, 0).is_ok());
        assert!(validate(&lease, 7, 0).is_ok());
        lease.revision = 3;
        lease.endpoints = vec!["127.0.0.1:9301".into()];
        assert!(validate(&lease, 7, 4).is_err());
        assert!(validate(&lease, 7, 3).is_ok());
        lease.endpoints.push("127.0.0.1:9301".into());
        assert!(validate(&lease, 7, 3).is_err());
        lease.endpoints = vec!["0.0.0.0:9301".into()];
        assert!(validate(&lease, 7, 3).is_err());
    }

    #[tokio::test]
    async fn stalled_handshakes_are_bounded_and_cancelled() -> Result<()> {
        let mut cfg: Config = toml::from_str(include_str!("../../../gate.example.toml"))?;
        cfg.pins = vec!["00".repeat(32)];
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let seeds = vec![listener.local_addr()?.to_string(); WIDTH + 1];
        let attempt = tokio::spawn(async move {
            open(seeds, &cfg, "unused", 0, 0, &[], [1; 16], 0, |_| true).await
        });
        let mut peers = Vec::new();
        timeout(Duration::from_secs(3), async {
            for _ in 0..WIDTH {
                let (mut socket, _) = listener.accept().await?;
                assert_eq!(socket.read_u8().await?, 0x16);
                peers.push(socket);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        assert!(timeout(STAGGER * 2, listener.accept()).await.is_err());
        attempt.abort();
        assert!(matches!(attempt.await, Err(e) if e.is_cancelled()));
        timeout(Duration::from_secs(2), async {
            for mut socket in peers {
                let mut bytes = Vec::new();
                if let Err(e) = socket.read_to_end(&mut bytes).await {
                    assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset);
                }
            }
        })
        .await?;
        Ok(())
    }
}
