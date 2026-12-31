//! One hop to the direct Msg listener. Optional routed mode terminates
//! msgtrans on this node and pins the upstream coordinator separately.
use crate::config::Config;
use anyhow::Result;
use std::{collections::HashMap, net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
    time::timeout,
};

type Owner = (u64, u64);

/// The caller owns configuration and certificate rotation.
#[derive(Clone, Copy)]
pub struct Tls<'a> {
    pub certificate: &'a str,
    pub key: &'a str,
}

pub struct Ingress {
    owner: watch::Sender<Owner>,
    tasks: JoinSet<Result<()>>,
}

impl Ingress {
    pub async fn start(
        c: &Config,
        tls: Tls<'_>,
        keys: &HashMap<String, String>,
        leaders: crate::directory::Leaders,
        ingress_keys: &privchat_internal::ingress_peer::PeerKeys,
    ) -> Result<Self> {
        let (owner, rx) = watch::channel((0, 0));
        let mut tasks = JoinSet::new();
        let local = c
            .peers
            .iter()
            .find(|p| p.id == c.node_id)
            .ok_or_else(|| anyhow::anyhow!("missing local ingress peer"))?;
        if let Some(bind) = &local.ingress {
            if local.routed {
                let key = ingress_keys
                    .get(&c.node_id)
                    .ok_or_else(|| anyhow::anyhow!("missing local Msg ingress key"))?;
                let server =
                    crate::router::build(c, tls, keys, bind, rx, leaders, key.clone()).await?;
                tasks.spawn(async move {
                    server.serve().await?;
                    Ok(())
                });
                return Ok(Self { owner, tasks });
            }
            let gates = keys.len();
            let listener = TcpListener::bind(bind).await?;
            let targets = c
                .peers
                .iter()
                .map(|p| Ok((p.id, p.msg.parse()?)))
                .collect::<Result<HashMap<u64, SocketAddr>>>()?;
            tasks.spawn(serve(listener, targets, rx, gates.saturating_mul(4) + 16));
        }
        Ok(Self { owner, tasks })
    }

    pub fn update(&self, next: Owner) {
        if *self.owner.borrow() != next {
            self.owner.send_replace(next);
        }
    }

    pub async fn stopped(&mut self) -> Result<()> {
        if self.tasks.is_empty() {
            return std::future::pending().await;
        }
        self.tasks.join_next().await.unwrap()?
    }
}

async fn serve(
    listener: TcpListener,
    targets: HashMap<u64, SocketAddr>,
    owner: watch::Receiver<Owner>,
    limit: usize,
) -> Result<()> {
    let mut links = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            Some(done) = links.join_next(), if !links.is_empty() => { done?; }
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(pair) => pair,
                    Err(e) => {
                        eprintln!("Msg ingress accept: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                if links.len() >= limit { continue; }
                let mut current = owner.clone();
                let (_, id) = *current.borrow_and_update();
                let Some(&direct) = targets.get(&id) else { continue };
                links.spawn(async move {
                    tokio::select! {
                        biased;
                        _ = current.changed() => {}
                        _ = relay(stream, direct) => {}
                    }
                });
            }
        }
    }
}

async fn relay(mut gate: TcpStream, direct: SocketAddr) -> std::io::Result<()> {
    gate.set_nodelay(true)?;
    // Never consume a coordinator slot for an idle TCP health probe.
    let mut first = [0; 1];
    if timeout(Duration::from_secs(3), gate.peek(&mut first)).await?? == 0 {
        return Ok(());
    }
    let mut msg = timeout(Duration::from_secs(2), TcpStream::connect(direct)).await??;
    msg.set_nodelay(true)?;
    let (mut gr, mut gw) = gate.split();
    let (mut mr, mut mw) = msg.split();
    // A live lease has heartbeat traffic in both directions. Close both
    // halves on idle, stalled write, EOF or owner change.
    async fn pump(
        r: &mut tokio::net::tcp::ReadHalf<'_>,
        w: &mut tokio::net::tcp::WriteHalf<'_>,
    ) -> std::io::Result<()> {
        let mut buf = [0; 8192];
        let idle = Duration::from_secs(privchat_internal::LEASE_SECS);
        loop {
            let n = timeout(idle, r.read(&mut buf)).await??;
            if n == 0 {
                return Ok(());
            }
            timeout(idle, w.write_all(&buf[..n])).await??;
        }
    }
    tokio::select! {
        result = pump(&mut gr, &mut mw) => result,
        result = pump(&mut mr, &mut gw) => result,
    }
}

#[cfg(test)]
pub(crate) fn fixture() -> Config {
    let peers: Vec<_> = (1..=3)
        .map(|id| {
            serde_json::json!({
                "id":id, "region":"east", "pin":"test",
                "addr":format!("127.0.0.1:{}",9200+id), "msg":format!("127.0.0.1:{}",9300+id)
            })
        })
        .collect();
    serde_json::from_value(serde_json::json!({
        "cluster":"dev", "node_id":1, "region":"east", "dir":"tmp", "peers":peers
    }))
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_shared_ports() {
        let mut c = super::fixture();
        let bind = &c.peers[0].msg.clone();
        c.peers[1].ingress = Some("127.0.0.1:9402".into());
        c.validate(bind).unwrap();
        for invalid in [
            &c.peers[0].msg,
            &c.peers[1].addr,
            c.peers[1].ingress.as_ref().unwrap(),
        ] {
            let mut bad = c.clone();
            bad.peers[2].ingress = Some(invalid.clone());
            assert!(bad.validate(bind).is_err());
        }
    }

    #[tokio::test]
    async fn one_hop_closes_on_term_change_even_with_same_owner() -> Result<()> {
        timeout(Duration::from_secs(5), async {
            let direct = TcpListener::bind("127.0.0.1:0").await?;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let bind = listener.local_addr()?;
            let (owner, rx) = watch::channel((1, 1));
            let mut ingress = Ingress {
                owner,
                tasks: JoinSet::new(),
            };
            ingress.tasks.spawn(serve(
                listener,
                HashMap::from([(1, direct.local_addr()?)]),
                rx,
                1,
            ));
            let mut gate = TcpStream::connect(bind).await?;
            gate.write_all(b"opaque").await?;
            let (mut msg, _) = direct.accept().await?;
            let mut bytes = [0; 6];
            msg.read_exact(&mut bytes).await?;
            assert_eq!(&bytes, b"opaque");
            ingress.update((1, 1));
            msg.write_all(b"return").await?;
            gate.read_exact(&mut bytes).await?;
            assert_eq!(&bytes, b"return");
            let mut extra = TcpStream::connect(bind).await?;
            assert_eq!(extra.read(&mut bytes).await?, 0);
            ingress.update((2, 1));
            assert_eq!(gate.read(&mut bytes).await?, 0);
            assert_eq!(msg.read(&mut bytes).await?, 0);
            Ok(())
        })
        .await?
    }
}
