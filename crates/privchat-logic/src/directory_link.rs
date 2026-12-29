//! Isolated msgtrans control listener. Only the operator's certificate map
//! can supply a role, node identity, capabilities and advertised endpoint.
use crate::directory::{Directory, Principal};
use anyhow::{ensure, Result};
use msgtrans::{
    CloseReason, ConnectionInfo, Packet, Responder, SessionHandler, SessionId, SessionSender,
    TcpServerConfig, TransportServer, TransportServerBuilder,
};
use privchat_internal::directory_link::{Answer, Call, Request, DEADLINE, HEADER};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use tokio::sync::Semaphore;

struct Handler {
    directory: Directory,
    allowed: HashMap<[u8; 32], Principal>,
    peers: Mutex<HashMap<SessionId, Principal>>,
    permits: Semaphore,
}

impl Handler {
    async fn dispatch(&self, who: &Principal, request: Request) -> Result<Answer> {
        let d = &self.directory;
        Ok(match request.call {
            Call::Identity => Answer::Identity {
                version: d.version().await?,
                cluster: d.cluster().to_owned(),
                role: who.role,
                node: who.node.clone(),
                address: who.address,
            },
            Call::Version => Answer::Version(d.version().await?),
            Call::Register {
                epoch,
                boot,
                previous,
            } => match d
                .register_or_prove(who, epoch, boot, request.id, previous)
                .await?
            {
                crate::directory::Registration::Live(grant) => Answer::Granted(grant),
                crate::directory::Registration::ExpiredProof(token) => Answer::ExpiredProof(token),
            },
            Call::Renew { token, seq, ready } => {
                Answer::Granted(d.renew(who, token, seq, ready).await?)
            }
            Call::Discover { token, role, from } => {
                Answer::Directory(d.discover(who, token, role, from).await?)
            }
            Call::Drain(t) => Answer::Withdrawn(d.drain(who, t).await?),
            Call::Unregister(t) => Answer::Withdrawn(d.unregister(who, t).await?),
        })
    }
}

#[async_trait::async_trait]
impl SessionHandler for Handler {
    async fn on_connected(&self, id: SessionId, info: ConnectionInfo) {
        let Some(cert) = info.tcp_peer_certificate else {
            return;
        };
        let key: [u8; 32] = Sha256::digest(cert.as_ref()).into();
        if let Some(who) = self.allowed.get(&key) {
            self.peers.lock().unwrap().insert(id, who.clone());
        }
    }
    async fn on_disconnected(&self, id: SessionId, _: CloseReason) {
        self.peers.lock().unwrap().remove(&id);
    }
    async fn on_message(&self, _: SessionId, _: Packet, _: SessionSender) {}
    async fn on_request(&self, id: SessionId, packet: Packet, reply: Responder) {
        let Ok(trace) = privchat_internal::trace_header::decode(HEADER, packet.ext_header()) else {
            return;
        };
        let Ok(request) = Request::decode(packet.payload()) else {
            return;
        };
        let who = self.peers.lock().unwrap().get(&id).cloned();
        let answer = match (who, self.permits.try_acquire()) {
            (None, _) => Answer::Denied,
            (_, Err(_)) => Answer::Busy,
            (Some(who), Ok(_permit)) => {
                let outcome =
                    tokio::time::timeout(DEADLINE / 2, self.dispatch(&who, request)).await;
                let answer = match outcome {
                    Ok(Ok(value)) => value,
                    Ok(Err(err))
                        if err.downcast_ref::<sqlx::Error>().is_some_and(|e| {
                            !matches!(e, sqlx::Error::RowNotFound)
                                && !e
                                    .as_database_error()
                                    .is_some_and(|e| e.is_unique_violation())
                        }) =>
                    {
                        Answer::Busy
                    }
                    Ok(Err(_)) => Answer::Denied,
                    Err(_) => Answer::Busy,
                };
                tracing::debug!(traceId=%trace.simple(),request_id=%request.id.simple(),node=%who.node,
                    accepted=!matches!(answer,Answer::Busy|Answer::Denied),"directory request");
                answer
            }
        };
        if let Ok(frame) = request.reply(answer) {
            let Ok(header) = privchat_internal::trace_header::encode(HEADER, trace) else {
                return;
            };
            let options = msgtrans::SendOptions::new().ext_header(header);
            let _ = tokio::time::timeout(DEADLINE / 2, reply.respond_with_options(frame, options))
                .await;
        }
    }
}

/// Keys are SHA-256 fingerprints of verified client leaf certificates in DER.
/// Do not expose this listener on a client-facing port.
pub async fn listener(
    directory: Directory,
    addr: SocketAddr,
    cert: &str,
    key: &str,
    ca: &str,
    allowed: HashMap<[u8; 32], Principal>,
    max_inflight: usize,
) -> Result<TransportServer> {
    ensure!(
        !allowed.is_empty() && (1..=4096).contains(&max_inflight),
        "invalid directory listener limits"
    );
    let tcp = TcpServerConfig::new(&addr.to_string())?
        .cert_pem(cert)
        .key_pem(key)
        .require_client_ca_pem(ca);
    Ok(TransportServerBuilder::new()
        .protocol(tcp)
        .limits(
            msgtrans::ServerLimits::new()
                .max_payload_size(160)
                .max_ext_header_size(64),
        )
        .max_connections(allowed.len().saturating_mul(4).max(16))
        .build(Arc::new(Handler {
            directory,
            allowed,
            peers: Mutex::default(),
            permits: Semaphore::new(max_inflight),
        }))
        .await?)
}
