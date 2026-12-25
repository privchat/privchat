//! Race only authenticated transport setup. Never race REGISTER requests:
//! a late registration could fence the link that already won.
use super::{control, Config};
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

async fn register(client: &TransportClient, registration: Bytes) -> Result<(ClientEvents, Lease)> {
    let events = client.events().await?;
    let answer = client
        .request_with_options(registration, control(REGISTER))
        .await?;
    let lease: Lease = serde_json::from_slice(&answer).context("Msg rejected registration")?;
    ensure!(
        lease.generation > 0 && lease.endpoints.len() <= 32,
        "invalid lease"
    );
    Ok((events, lease))
}

pub(super) async fn open(
    candidates: Vec<String>,
    cfg: &Config,
    secret: &str,
) -> Result<(String, TransportClient, ClientEvents, Lease)> {
    let registration: Bytes = serde_json::to_vec(&Registration {
        gate: cfg.node_id.clone(),
        secret: secret.to_owned(),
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
                match register(pending.0.as_ref().unwrap(), registration.clone()).await {
                    Ok((events,lease)) => return Ok((seed,pending.0.take().unwrap(),events,lease)),
                    Err(e) => eprintln!("Msg registration failed at {seed}: {e}"),
                }
            }
            _ = sleep(delay),
                if attempts.len() < WIDTH && seeds.peek().is_some() => {
                let seed = seeds.next().unwrap();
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

    #[tokio::test]
    async fn stalled_handshakes_are_bounded_and_cancelled() -> Result<()> {
        let mut cfg: Config = toml::from_str(include_str!("../../../gate.example.toml"))?;
        cfg.pins = vec!["00".repeat(32)];
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let seeds = vec![listener.local_addr()?.to_string(); WIDTH + 1];
        let attempt = tokio::spawn(async move { open(seeds, &cfg, "unused").await });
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
