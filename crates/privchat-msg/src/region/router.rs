//! Gate-facing msgtrans endpoint. Only the group-zero coordinator owns the
//! application session and may dispatch authenticated commands to shard leaders.
//! Never redial or retry a request on a replacement application session.
use crate::{
    admission::byte_budget,
    config::{channel_partition, Config},
    directory::{Directory, Leaders},
    ingress::Tls,
};
use privchat_internal::ingress::{ingress_channel, Route, FROZEN};
use privchat_internal::ingress_peer::PeerKey;
use privchat_internal::{trace_header, ForwardHeader, ROUTE_CHALLENGE};

use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use futures::{stream::FuturesUnordered, StreamExt};
use msgtrans::*;
use privchat_internal::{Lease, Origin, Registration, CLOSE, HEARTBEAT, OPEN, REGISTER};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore},
    time::{timeout, timeout_at, Instant},
};

type Owner = (u64, u64);
const CONTROL: Duration = Duration::from_secs(4);
const REQUEST: Duration = Duration::from_secs(14);

struct Work {
    packet: Packet,
    reply: Option<Responder>,
    arrival: Instant,
    _bytes: Option<OwnedSemaphorePermit>,
}

struct Inbox {
    tx: mpsc::Sender<Work>,
    heartbeat: mpsc::Sender<Work>,
    lease: Arc<OnceLock<(String, u64)>>,
    // Dropping the sender cancels even a non-empty pending queue.
    _closed: tokio::sync::oneshot::Sender<()>,
}

struct Router {
    key: PeerKey,
    server: OnceLock<Weak<TransportServer>>,
    owner: watch::Receiver<Owner>,
    targets: HashMap<u64, (String, String)>,
    keys: Arc<HashMap<String, String>>,
    links: Mutex<HashMap<SessionId, Inbox>>,
    bytes: Arc<Semaphore>,
    directory: Arc<Directory>,
    partitions: Arc<[Semaphore]>,
    request_limit: usize,
}

pub(super) async fn build(
    c: &Config,
    tls: Tls<'_>,
    keys: &HashMap<String, String>,
    bind: &str,
    owner: watch::Receiver<Owner>,
    leaders: Leaders,
    key: PeerKey,
) -> Result<Arc<TransportServer>> {
    build_with_limits(
        c,
        tls,
        keys,
        bind,
        owner,
        byte_budget(),
        512,
        2048,
        leaders,
        key,
    )
    .await
}

async fn build_with_limits(
    c: &Config,
    tls: Tls<'_>,
    keys: &HashMap<String, String>,
    bind: &str,
    owner: watch::Receiver<Owner>,
    bytes: Arc<Semaphore>,
    partition_limit: usize,
    request_limit: usize,
    leaders: Leaders,
    key: PeerKey,
) -> Result<Arc<TransportServer>> {
    ensure!(
        !keys.is_empty() && keys.values().all(|k| k.len() >= 32),
        "missing Gate keys"
    );
    let listener = TcpServerConfig::new(bind)?
        .cert_pem(std::fs::read_to_string(tls.certificate)?)
        .key_pem(std::fs::read_to_string(tls.key)?);
    let router = Arc::new(Router {
        key,
        server: OnceLock::new(),
        owner,
        targets: c
            .peers
            .iter()
            .map(|p| (p.id, (p.msg.clone(), p.pin.clone())))
            .collect(),
        keys: Arc::new(keys.clone()),
        links: Mutex::default(),
        bytes,
        directory: Arc::new(Directory::new(leaders, c.groups)),
        request_limit,
        partitions: (0..4096).map(|_| Semaphore::new(partition_limit)).collect(),
    });
    let server = Arc::new(
        TransportServerBuilder::new()
            .limits(ServerLimits::new().max_metadata_size(1024))
            .max_connections(keys.len().saturating_mul(4) + 16)
            .protocol(listener)
            .build(router.clone())
            .await?,
    );
    router.server.set(Arc::downgrade(&server)).unwrap();
    Ok(server)
}

#[derive(serde::Deserialize)]
struct Hello {
    #[serde(default)]
    via: Option<privchat_internal::RoutedHop>,
    #[serde(flatten)]
    registration: Registration,
}

fn authorize(data: &[u8], keys: &HashMap<String, String>, term: u64) -> Result<Registration> {
    ensure!(data.len() < 4096, "large registration");
    let hello: Hello = serde_json::from_slice(data).context("invalid registration")?;
    let mut reg = hello.registration;
    ensure!(hello.via.is_none(), "nested Msg hop");
    ensure!(
        keys.get(&reg.gate) == Some(&reg.secret),
        "invalid Gate identity"
    );
    ensure!(
        term > 0 && reg.min_topology_term <= term,
        "stale coordinator"
    );
    reg.negotiate(true)?;
    reg.min_topology_term = term;
    Ok(reg)
}

fn forward_registration(reg: &Registration, key: &PeerKey, nonce: &[u8; 32]) -> Result<Bytes> {
    let mut forwarded = serde_json::to_value(reg)?;
    forwarded["via"] = serde_json::to_value(key.sign(nonce, reg, reg.min_topology_term)?)?;
    let data = serde_json::to_vec(&forwarded)?;
    ensure!(data.len() < 4096, "large forwarded registration");
    Ok(data.into())
}

impl Router {
    fn server(&self) -> Option<Arc<TransportServer>> {
        self.server.get()?.upgrade()
    }

    async fn enqueue(&self, id: SessionId, packet: Packet, reply: Option<Responder>) {
        let arrival = Instant::now();
        let heartbeat = packet.metadata() == HEARTBEAT
            && reply.is_some()
            && matches!(packet.payload_len(), 0 | 8);
        let (tx, lease) = {
            let links = self.links.lock().unwrap();
            let Some(inbox) = links.get(&id) else { return };
            let tx = if heartbeat {
                &inbox.heartbeat
            } else {
                &inbox.tx
            };
            (tx.clone(), inbox.lease.clone())
        };
        // A link has at most one tiny queued renewal outside the data budget.
        let size = packet
            .payload_len()
            .saturating_add(packet.metadata_length())
            .saturating_add(512);
        let permit = if heartbeat {
            None
        } else {
            u32::try_from(size)
                .ok()
                .and_then(|n| self.bytes.clone().try_acquire_many_owned(n).ok())
        };
        if heartbeat || permit.is_some() {
            if let Ok(slot) = tx.try_reserve() {
                slot.send(Work {
                    packet,
                    reply,
                    arrival,
                    _bytes: permit,
                });
                return;
            }
        }
        if let (Some((gate, generation)), Some(reply)) = (lease.get(), reply) {
            if let Ok(answer) = refusal(&packet, gate, *generation) {
                let _ = timeout(
                    Duration::from_millis(100),
                    reply.respond_with_options(answer, refusal_options(&packet)),
                )
                .await;
                return;
            }
        }
        if let Some(server) = self.server() {
            let _ = server.force_close_session(id).await;
        }
    }
}

#[async_trait::async_trait]
impl SessionHandler for Router {
    async fn on_connected(&self, id: SessionId, _: ConnectionInfo) {
        let (tx, mut rx) = mpsc::channel(512);
        let (heartbeat, mut renewals) = mpsc::channel(1);
        let identity = Arc::new(OnceLock::new());
        let (closed, disconnected) = tokio::sync::oneshot::channel();
        self.links.lock().unwrap().insert(
            id,
            Inbox {
                tx,
                heartbeat,
                lease: identity.clone(),
                _closed: closed,
            },
        );
        let mut owner = self.owner.clone();
        let (term, leader) = *owner.borrow_and_update();
        let Some(server) = self.server() else { return };
        let Some((address, pin)) = self.targets.get(&leader).cloned() else {
            let _ = server.force_close_session(id).await;
            return;
        };
        let keys = self.keys.clone();
        let key = self.key.clone();
        let partitions = self.partitions.clone();
        let request_limit = self.request_limit;
        let directory = self.directory.clone();
        let bytes = self.bytes.clone();
        tokio::spawn(async move {
            let mut client = None;
            let result = tokio::select! {
                biased;
                _ = owner.changed() => {
                    eprintln!("Msg ingress closed id={id:?} cause=owner previous=({term},{leader}) current={:?}", *owner.borrow());
                    Ok(())
                },
                _ = disconnected => {
                    eprintln!("Msg ingress closed id={id:?} cause=gate_disconnect");
                    Ok(())
                },
                result = async {
                    let (gate, generation, mut events, verify_trace) = timeout(CONTROL, async {
                        let first: Work = rx.recv().await.context("closed before registration")?;
                        ensure!(first.packet.metadata() == REGISTER, "registration required");
                        let reply = first.reply.context("missing registration responder")?;
                        let reg = authorize(first.packet.payload(), &keys, term)?;
                        let tcp = TcpClientConfig::new(&address)?.server_name("privchat-msg")
                            .spki_pins([pin]).connect_timeout(Duration::from_secs(2));
                        let upstream = client.insert(TransportClientBuilder::new().protocol(tcp).build().await?);
                        upstream.connect().await?;
                        let events = upstream.events().await?;
                        let nonce = upstream.request_with_options(Bytes::new(),
                            RequestOptions::new().metadata(Bytes::from_static(ROUTE_CHALLENGE)).timeout(CONTROL)).await?;
                        let data = forward_registration(&reg, &key, nonce.as_ref().try_into()?)?;
                        let answer = upstream.request_packet_with_options(data,
                            RequestOptions::new().metadata(Bytes::from_static(REGISTER)).timeout(CONTROL)).await?;
                        let lease: Lease = serde_json::from_slice(answer.payload())?;
                        lease.validate_contract(true)?;
                        ensure!(lease.generation != 0 && lease.slot == reg.slot && lease.topology_term == term,
                            "coordinator lease mismatch");
                        let _ = identity.set((reg.gate.clone(), lease.generation));
                        let verify_trace=trace_header::reply_capability(answer.metadata())?;
                        let opts=SendOptions::new().metadata(Bytes::copy_from_slice(answer.metadata()));
                        reply.respond_with_options(answer.into_payload(),opts).await?;
                        Ok::<_,anyhow::Error>((reg.gate, lease.generation, events, verify_trace))
                    }).await??;
                    let upstream = client.as_ref().unwrap();
                    let mut requests = FuturesUnordered::new();
                    let mut deliveries = FuturesUnordered::new();
                    let mut renewal = FuturesUnordered::new();
                    let mut rejected = FuturesUnordered::new();
                    // A slow busy response must not block polling the lease or
                    // unrelated completions. Stop dequeuing at the fixed cap.
                    let mut refusals = FuturesUnordered::new();
                    loop {
                        tokio::select! {
                            biased;
                            Some(done) = renewal.next() => { done?; }
                            Some(work) = renewals.recv(), if renewal.is_empty() => {
                                renewal.push(forward(upstream, &gate, generation, verify_trace, &partitions, &directory, work));
                            }
                            Some(done) = refusals.next() => { done?; }
                            Some(done) = requests.next() => { done?; }
                            Some(done) = deliveries.next() => { done?; }
                            Some(_) = rejected.next() => {}
                            event = events.next(), if rejected.len() < 32 => match event {
                                Some(ClientEvent::Request(p)) => {
                                    let n = u32::try_from(p.payload().len().saturating_add(512))?;
                                    let Ok(permit) = bytes.clone().try_acquire_many_owned(n) else {
                                        rejected.push(timeout(Duration::from_millis(100), p.respond(vec![0]))); continue;
                                    };
                                    if deliveries.len() >= 2048 {
                                        rejected.push(timeout(Duration::from_millis(100), p.respond(vec![0]))); continue;
                                    }
                                    deliveries.push(deliver(&server, id, p, permit));
                                }
                                Some(ClientEvent::Disconnected { reason }) => {
                                    let cause = match reason {
                                        CloseReason::Timeout => "timeout",
                                        CloseReason::Error(_) => "error",
                                        CloseReason::Normal => "normal",
                                        CloseReason::Forced => "forced",
                                        _ => "unknown",
                                    };
                                    eprintln!("Msg ingress closed id={id:?} cause=upstream_{cause}");
                                    break;
                                }
                                None => {
                                    eprintln!("Msg ingress closed id={id:?} cause=events_closed");
                                    break;
                                }
                                _ => {}
                            },
                            item = rx.recv(), if requests.len() < request_limit || refusals.len() < 32 => {
                                let Some(work) = item else { break };
                                if requests.len() >= request_limit {
                                    refusals.push(reject(work, &gate, generation));
                                    continue;
                                }
                                requests.push(forward(upstream, &gate, generation, verify_trace, &partitions, &directory, work));
                            }
                        }
                    }
                    Ok::<_,anyhow::Error>(())
                } => result,
            };
            if result.is_err() {
                // Never print registration or request data.
                eprintln!("Msg ingress link ended before clean shutdown");
            }
            let _ = server.force_close_session(id).await;
            if let Some(client) = client {
                let _ = client.shutdown().await;
            }
        });
    }

    async fn on_request(&self, id: SessionId, packet: Packet, reply: Responder) {
        self.enqueue(id, packet, Some(reply)).await;
    }
    async fn on_message(&self, id: SessionId, packet: Packet, _: SessionSender) {
        // msgtrans also delivers unmatched responses here after cancellation.
        // A late receipt must never be dispatched as a new one-way frame.
        if packet.packet_type() != msgtrans::PacketType::OneWay {
            return;
        }
        self.enqueue(id, packet, None).await;
    }
    async fn on_disconnected(&self, id: SessionId, _: CloseReason) {
        self.links.lock().unwrap().remove(&id);
    }
}

async fn deliver(
    server: &TransportServer,
    id: SessionId,
    p: ClientRequest,
    _bytes: OwnedSemaphorePermit,
) -> Result<()> {
    let limit = Duration::from_millis(11500);
    let request = server.request_with_options(
        id,
        p.payload().clone(),
        RequestOptions::new().timeout(limit),
    );
    let result = timeout(limit, request).await.ok().and_then(Result::ok);
    let _ = timeout(
        Duration::from_millis(400),
        p.respond(result.unwrap_or_else(|| Bytes::from_static(&[0]))),
    )
    .await;
    Ok(())
}

// Only for requests known never to have reached the coordinator. Preserve
// the original Gate binding without treating it as permission to execute.
fn refusal_options(p: &Packet) -> SendOptions {
    trace_header::reply_options(
        Origin::decode_traced(p.metadata())
            .ok()
            .and_then(|(_, trace)| trace),
    )
}

fn refusal(p: &Packet, gate: &str, generation: u64) -> Result<Bytes> {
    use privchat_protocol::{encode_message, protocol::MessageType, ErrorCode, RpcResponse};
    if p.metadata() == OPEN {
        return Ok(Bytes::new());
    }
    let origin = Origin::decode(p.metadata())?;
    ensure!(
        origin.gate == gate && origin.generation == generation,
        "foreign Gate frame"
    );
    if p.biz_type() == MessageType::SendMessageRequest as u8 {
        return privchat_internal::ingress::refuse_unavailable_send(&origin.binding, p.payload());
    }
    if p.biz_type() != MessageType::RpcRequest as u8 {
        return Ok(Bytes::new());
    }
    let payload = encode_message(&RpcResponse {
        code: ErrorCode::ServiceUnavailable.code() as i32,
        message: "Msg ingress busy".into(),
        data: None,
    })?;
    privchat_internal::response(&origin.binding, payload.into())
}

async fn reject(work: Work, gate: &str, generation: u64) -> Result<()> {
    let reply = work.reply.context("one-way ingress backlog")?;
    let _ = timeout(
        Duration::from_millis(100),
        reply.respond_with_options(
            refusal(&work.packet, gate, generation)?,
            refusal_options(&work.packet),
        ),
    )
    .await;
    Ok(())
}

async fn forward(
    client: &TransportClient,
    gate: &str,
    generation: u64,
    verify_trace: bool,
    partitions: &[Semaphore],
    directory: &Directory,
    work: Work,
) -> Result<()> {
    let p = &work.packet;
    let ext = p.metadata();
    let control = matches!(ext, HEARTBEAT | OPEN | CLOSE);
    let mut forward = None;
    if ext != HEARTBEAT && ext != CLOSE {
        let (origin, incoming) = ForwardHeader::parse(if ext == OPEN { p.payload() } else { ext })?;
        ensure!(
            origin.gate == gate && origin.generation == generation,
            "foreign Gate frame"
        );
        forward = Some(incoming);
    }
    let trace = forward.as_ref().and_then(ForwardHeader::trace);
    let budget = forward.as_ref().and_then(ForwardHeader::remaining);
    let limit = if control { CONTROL } else { REQUEST };
    let deadline = work.arrival + budget.map_or(limit, |b| b.min(limit));
    let channel = if !control && work.reply.is_some() {
        ingress_channel(p.biz_type(), p.payload())
    } else {
        None
    };
    let lane = channel
        .map(|channel| {
            static FIRST: std::sync::Once = std::sync::Once::new();
            FIRST.call_once(|| eprintln!("Msg ingress classified first channel write"));
            partitions[channel_partition(channel)].try_acquire()
        })
        .transpose();
    let Ok(_lane) = lane else {
        return reject(work, gate, generation).await;
    };
    if Instant::now() >= deadline && !control {
        return reject(work, gate, generation).await;
    }
    let forwarded = || {
        forward.as_ref().map_or_else(
            || Bytes::copy_from_slice(ext),
            |b| b.forward(deadline.saturating_duration_since(Instant::now())),
        )
    };
    let body = if ext == OPEN {
        forwarded()
    } else {
        p.payload().clone()
    };
    let header = || {
        if ext == OPEN {
            Bytes::from_static(OPEN)
        } else {
            forwarded()
        }
    };
    if let Some(reply) = work.reply {
        let mut hint = channel.map(|key| directory.resolve(key));
        let mut retried = false;
        let result = loop {
            let header = header();
            let routed = hint.map(|route| route.header(&header)).unwrap_or(header);
            if Instant::now() >= deadline && !control {
                let _ = timeout(
                    Duration::from_millis(100),
                    reply.respond_with_options(refusal(p, gate, generation)?, refusal_options(p)),
                )
                .await;
                return Ok(());
            }
            let result = timeout_at(
                deadline,
                client.request_packet_with_options(
                    body.clone(),
                    RequestOptions::new()
                        .biz_type(p.biz_type())
                        .metadata(routed)
                        .timeout(deadline.saturating_duration_since(Instant::now())),
                ),
            )
            .await
            .map(|r| -> Result<Bytes> {
                let packet = r?;
                if !control {
                    trace_header::verify_reply(verify_trace, trace, packet.metadata())?;
                }
                Ok(packet.into_payload())
            });
            let (Some(previous), Ok(Ok(answer))) = (hint, &result) else {
                break result;
            };
            if answer.as_ref() == FROZEN {
                let _ = timeout(
                    Duration::from_millis(100),
                    reply.respond_with_options(refusal(p, gate, generation)?, refusal_options(p)),
                )
                .await;
                return Ok(());
            }
            let Some(next) = Route::correction(answer)? else {
                break result;
            };
            if retried || directory.refresh(previous, next).is_err() {
                let _ = timeout(
                    Duration::from_millis(100),
                    reply.respond_with_options(refusal(p, gate, generation)?, refusal_options(p)),
                )
                .await;
                return Ok(());
            }
            hint = Some(next);
            retried = true;
        };
        if control {
            timeout_at(deadline, reply.respond(result??)).await??;
        } else {
            // A dispatched write can still commit. Never turn an uncertain
            // outcome into a definitive refusal or replay it from this hop.
            // Empty framing makes the Gate retire only the affected session.
            let (answer, opts) = match result {
                Ok(Ok(body)) if verify_trace => (body, trace_header::reply_options(trace)),
                Ok(Ok(body)) => (body, SendOptions::new()),
                _ => (Bytes::new(), SendOptions::new()),
            };
            let _ = timeout(
                Duration::from_millis(500),
                reply.respond_with_options(answer, opts),
            )
            .await;
        }
    } else {
        timeout_at(
            deadline,
            client.send_with_options(
                body,
                SendOptions::new().biz_type(p.biz_type()).metadata(header()),
            ),
        )
        .await??;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_send_preserves_binding_and_client_sequence() -> Result<()> {
        use privchat_protocol::protocol::{MessageType, SendMessageRequest, SendMessageResponse};
        let addr = "127.0.0.1:3456".parse()?;
        let origin = Origin {
            gate: "gate".into(),
            generation: 5,
            session: 2,
            client: addr,
            peer: addr,
            transport: 1,
            source: 1,
            binding: Some(privchat_internal::Binding {
                user: 3,
                device: "test".into(),
                generation: 7,
                epoch: 8,
            }),
        };
        let mut p = Packet::new(msgtrans::PacketType::Request, 17);
        p.set_biz_type(MessageType::SendMessageRequest as u8);
        p.set_metadata(origin.encode_request(None, Some(REQUEST))?);
        p.set_payload(privchat_protocol::encode_message(&SendMessageRequest {
            channel_id: 42,
            client_seq: u32::MAX,
            ..Default::default()
        })?);
        assert!(refusal(&p, "gate", 6).is_err());
        let (binding, body) = privchat_internal::split_response(refusal(&p, "gate", 5)?)?;
        assert_eq!(binding, origin.binding);
        let answer: SendMessageResponse = privchat_protocol::decode_message(&body)?;
        assert_eq!(answer.client_seq, u32::MAX);
        assert_eq!(
            answer.reason_code,
            privchat_protocol::ErrorCode::ServiceUnavailable.code()
        );
        assert_eq!((answer.server_message_id, answer.message_seq), (0, 0));
        p.set_payload(Bytes::from_static(b"bad"));
        assert!(refusal(&p, "gate", 5)?.is_empty());
        Ok(())
    }

    #[test]
    fn verified_channel_keys_match_direct_and_submit_payloads() {
        use privchat_protocol::{
            encode_message,
            protocol::{MessageType, SendMessageRequest},
            rpc::routes::sync,
            RpcRequest,
        };
        let direct = SendMessageRequest {
            channel_id: u64::MAX,
            payload: vec![0; 8192],
            ..Default::default()
        };
        let bytes = encode_message(&direct).unwrap();
        let send = MessageType::SendMessageRequest as u8;
        assert_eq!(ingress_channel(send, &bytes), Some(u64::MAX));
        assert_eq!(ingress_channel(send, &bytes[..5]), None);
        let mut rpc = RpcRequest {
            route: sync::SUBMIT.into(),
            body: br#"{"channel_id":23,"content":"hi"}"#.to_vec(),
        };
        let key = |r: &RpcRequest| {
            ingress_channel(MessageType::RpcRequest as u8, &encode_message(r).unwrap())
        };
        assert_eq!(key(&rpc), Some(23));
        rpc.route = "unrelated".into();
        assert_eq!(key(&rpc), None);
    }

    #[test]
    fn rejects_foreign_gate_stale_owner_and_second_hop() {
        let keys = HashMap::from([("a".to_string(), "credential".to_string())]);
        let data = br#"{"gate":"a","secret":"credential","slot":1,"min_topology_term":4,"min_revision":8}"#;
        assert!(authorize(data, &HashMap::new(), 4).is_err());
        assert!(authorize(data, &keys, 3).is_err());
        let reg = authorize(data, &keys, 5).unwrap();
        let key = PeerKey::derive("test", 2, &[1; 32]).unwrap();
        let hop = forward_registration(&reg, &key, &[2; 32]).unwrap();
        let reg: Registration = serde_json::from_slice(&hop).unwrap();
        assert_eq!(
            (reg.slot, reg.min_topology_term, reg.min_revision),
            (1, 5, 8)
        );
        assert!(authorize(&hop, &keys, 5).is_err());
        let hello: Hello = serde_json::from_slice(&hop).unwrap();
        key.verify(&[2; 32], &hello.registration, 5, &hello.via.unwrap())
            .unwrap();
        let bad = br#"{"gate":"a","secret":"credential","versions":[2]}"#;
        assert!(authorize(bad, &keys, 5).is_err());
    }
}

#[cfg(test)]
#[path = "router/pressure_tests.rs"]
mod pressure_tests;
