use super::Config;
use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use msgtrans::*;
use prost::Message as _;
use raft::prelude::{Message, MessageType::*};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::mpsc::{self, Sender};

struct Listener {
    id: u64,
    headers: BTreeMap<u64, Bytes>,
    inbound: Sender<Message>,
}
#[async_trait::async_trait]
impl SessionHandler for Listener {
    async fn on_request(&self, _: SessionId, _: Packet, _: Responder) {}
    async fn on_message(&self, _: SessionId, p: Packet, _: SessionSender) {
        let allowed = self
            .headers
            .iter()
            .find(|(_, h)| h.as_ref() == p.ext_header());
        let Some((&from, _)) = allowed else { return };
        if p.payload().len() > super::FRAME_LIMIT {
            return;
        }
        let Ok(m) = Message::decode(p.payload().as_ref()) else {
            return;
        };
        if m.to != self.id
            || m.from != from
            || !matches!(
                m.get_msg_type(),
                MsgAppend
                    | MsgAppendResponse
                    | MsgRequestVote
                    | MsgRequestVoteResponse
                    | MsgHeartbeat
                    | MsgHeartbeatResponse
                    | MsgRequestPreVote
                    | MsgRequestPreVoteResponse
                    | MsgTimeoutNow
                    | MsgReadIndexResp
            )
        {
            return;
        }
        // Only Raft's own persisted responses count. A separate transport
        // receipt would serialize each peer stream behind an extra RTT.
        let _ = self.inbound.send(m).await;
    }
}

pub async fn serve(
    c: &Config,
    cfg: &privchat::config::ServerConfig,
    tx: Sender<Message>,
    failures: Sender<u64>,
) -> Result<BTreeMap<u64, Sender<Bytes>>> {
    let keys: BTreeMap<String, String> =
        serde_json::from_str(&std::env::var("PRIVCHAT_RAFT_KEYS")?)
            .context("invalid Raft credentials")?;
    ensure!(
        keys.len() == c.peers.len()
            && keys
                .values()
                .collect::<std::collections::HashSet<_>>()
                .len()
                == keys.len(),
        "require distinct peer credentials"
    );
    let mut headers = BTreeMap::new();
    for peer in &c.peers {
        let key = keys
            .get(&peer.id.to_string())
            .context("missing voter key")?;
        ensure!((32..=128).contains(&key.len()), "invalid voter key size");
        headers.insert(
            peer.id,
            Bytes::from(serde_json::to_vec(&("PCR1", c.identity(), peer.id, key))?),
        );
    }
    let header = headers.remove(&c.node_id).unwrap();
    let own = c.peers.iter().find(|p| p.id == c.node_id).unwrap();
    let proto = TcpServerConfig::new(&own.addr)?
        .cert_pem(std::fs::read_to_string(
            cfg.tls_cert_path
                .as_ref()
                .context("missing TLS certificate")?,
        )?)
        .key_pem(std::fs::read_to_string(
            cfg.tls_key_path.as_ref().context("missing TLS key")?,
        )?);
    let server = Arc::new(
        TransportServerBuilder::new()
            .protocol(proto)
            .max_connections(4 * c.peers.len())
            .build(Arc::new(Listener {
                id: c.node_id,
                headers,
                inbound: tx,
            }))
            .await?,
    );
    tokio::spawn(async move {
        let result = server.serve().await;
        eprintln!("Raft listener stopped: {result:?}");
        std::process::exit(1);
    });
    let mut output = BTreeMap::new();
    for peer in &c.peers {
        if peer.id == c.node_id {
            continue;
        }
        let (send, mut receive) = mpsc::channel::<Bytes>(16);
        output.insert(peer.id, send);
        let header = header.clone();
        let lost = failures.clone();
        let id = peer.id;
        let proto = TcpClientConfig::new(&peer.addr)?
            .server_name("privchat-raft")
            .spki_pins([peer.pin.clone()])
            .connect_timeout(Duration::from_millis(600));
        tokio::spawn(async move {
            let mut active: Option<TransportClient> = None;
            while let Some(data) = receive.recv().await {
                if active.is_none() {
                    let Ok(mut client) = TransportClientBuilder::new()
                        .protocol(proto.clone())
                        .build()
                        .await
                    else {
                        break;
                    };
                    if !matches!(
                        tokio::time::timeout(Duration::from_secs(1), client.connect()).await,
                        Ok(Ok(_))
                    ) {
                        let _ = lost.try_send(id);
                        let _ = client.shutdown().await;
                        continue;
                    }
                    active = Some(client);
                }
                let send = active
                    .as_ref()
                    .unwrap()
                    .send_with_options(data, SendOptions::new().ext_header(header.clone()));
                if !matches!(
                    tokio::time::timeout(Duration::from_millis(750), send).await,
                    Ok(Ok(()))
                ) {
                    let _ = lost.try_send(id);
                    let _ = active.take().unwrap().shutdown().await;
                }
            }
        });
    }
    Ok(output)
}
