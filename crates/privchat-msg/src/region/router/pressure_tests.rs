//! Use actual msgtrans sessions so a transport reset cannot masquerade as
//! a retryable RPC rejection. No database or existing cluster is contacted.
use super::*;
use privchat_internal::{split_response, Binding};
use privchat_protocol::{
    decode_message, encode_message, protocol::MessageType, rpc::routes::sync, ErrorCode,
    RpcRequest, RpcResponse,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

#[derive(Default)]
struct Writer {
    started: Notify,
    forwarded: Notify,
    dispatched: AtomicUsize,
    corrections: AtomicUsize,
    frozen: AtomicUsize,
    budgets: Mutex<Vec<Duration>>,
}

#[async_trait::async_trait]
impl SessionHandler for Writer {
    async fn on_connected(&self, _: SessionId, _: ConnectionInfo) {}
    async fn on_disconnected(&self, _: SessionId, _: CloseReason) {}
    async fn on_message(&self, _: SessionId, p: Packet, _: SessionSender) {
        if p.payload().as_ref() == b"proxy-origin" {
            let (origin, _, _) = Origin::decode_link(p.metadata(), true).unwrap();
            assert_eq!(origin.source, 3);
            assert_eq!(origin.client.to_string(), "203.0.113.10:6789");
            assert_eq!(origin.peer.to_string(), "127.0.0.1:3210");
            self.forwarded.notify_one();
        }
    }
    async fn on_request(&self, _: SessionId, p: Packet, r: Responder) {
        match p.metadata() {
            ROUTE_CHALLENGE => r.respond_detached(vec![2; 32]),
            REGISTER => {
                r.respond_with_options(
                    serde_json::to_vec(&Lease {
                        contract: Some(privchat_internal::LinkContract::v1(true)),
                        generation: 7,
                        slot: 0,
                        endpoints: vec![],
                        topology_term: 4,
                        revision: 0,
                    })
                    .unwrap(),
                    SendOptions::new().metadata(Bytes::from_static(trace_header::REPLY_TRACE_V1)),
                )
                .await
                .unwrap();
            }
            OPEN => {
                let (origin, _, _) = Origin::decode_link(p.payload(), true).unwrap();
                assert_eq!(origin.source, 3);
                assert_eq!(origin.client.to_string(), "203.0.113.10:6789");
                assert_eq!(origin.peer.to_string(), "127.0.0.1:3210");
                r.respond_detached(b"opened".to_vec())
            }
            HEARTBEAT => r.respond_detached(b"ok".to_vec()),
            _ => {
                let (route, header) = Route::parse(p.metadata()).unwrap().unwrap();
                let (_, trace, budget) = Origin::decode_link(header, true).unwrap();
                if route.channel == 45 {
                    self.frozen.fetch_add(1, Ordering::Relaxed);
                    r.respond_detached(Bytes::from_static(FROZEN));
                    return;
                }
                if route.channel == 43 {
                    assert_eq!(trace, Some([7; 16]));
                    self.budgets.lock().unwrap().push(budget.unwrap().remaining);
                    if route.epoch == 0 {
                        tokio::time::sleep(Duration::from_millis(35)).await;
                    }
                }
                if (route.channel == 43 && route.epoch == 0) || matches!(route.channel, 44 | 46) {
                    self.corrections.fetch_add(1, Ordering::Relaxed);
                    let next = Route {
                        epoch: route.epoch + 1,
                        term: 4,
                        leader: 1,
                        ..route
                    };
                    let echo = if route.channel == 46 {
                        Some([8; 16])
                    } else {
                        trace
                    };
                    r.respond_with_options(
                        [b"\0\0".as_slice(), &next.header(&[])].concat(),
                        trace_header::reply_options(echo),
                    )
                    .await
                    .unwrap();
                    return;
                }
                self.dispatched.fetch_add(1, Ordering::Relaxed);
                if ingress_channel(p.biz_type(), p.payload()) == Some(42) {
                    // Dispatched, but no receipt. The ingress deadline must
                    // affect only this request and must not reissue it.
                    self.started.notify_one();
                    return;
                }
                r.respond_with_options(
                    b"other partition".to_vec(),
                    trace_header::reply_options(trace),
                )
                .await
                .unwrap();
            }
        }
    }
}

async fn expect_busy_send(gate: &TransportClient, origin: &Origin, channel_id: u64) -> Result<()> {
    use privchat_protocol::protocol::{SendMessageRequest, SendMessageResponse};
    let data = encode_message(&SendMessageRequest {
        channel_id,
        client_seq: 123,
        ..Default::default()
    })?;
    let opts = RequestOptions::new()
        .biz_type(MessageType::SendMessageRequest as u8)
        .metadata(origin.encode_request(None, Some(Duration::from_secs(2)))?)
        .timeout(Duration::from_secs(3));
    let (binding, body) = split_response(gate.request_with_options(data.into(), opts).await?)?;
    assert_eq!(binding, origin.binding);
    let reply: SendMessageResponse = decode_message(&body)?;
    assert_eq!(reply.client_seq, 123);
    assert_eq!(reply.reason_code, ErrorCode::ServiceUnavailable.code());
    assert_eq!((reply.server_message_id, reply.message_seq), (0, 0));
    Ok(())
}

async fn ready(address: &str) -> Result<()> {
    timeout(Duration::from_secs(3), async {
        while tokio::net::TcpStream::connect(address).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

fn request(channel: u64, origin: &Origin) -> (Bytes, RequestOptions) {
    let rpc = RpcRequest {
        route: sync::SUBMIT.into(),
        body: format!(r#"{{"channel_id":{channel}}}"#).into_bytes(),
    };
    (
        encode_message(&rpc).unwrap().into(),
        RequestOptions::new()
            .biz_type(MessageType::RpcRequest as u8)
            .metadata(origin.encode().unwrap())
            .timeout(Duration::from_secs(18)),
    )
}

fn assert_busy(answer: Bytes, origin: &Origin) -> Result<()> {
    let (binding, body) = split_response(answer)?;
    assert_eq!(binding, origin.binding);
    let rpc: RpcResponse = decode_message(&body)?;
    assert_eq!(rpc.code, ErrorCode::ServiceUnavailable.code() as i32);
    assert!(rpc.data.is_none());
    Ok(())
}

#[tokio::test]
async fn saturated_partition_and_unknown_write_do_not_evict_other_sessions() -> Result<()> {
    exercise(2048).await
}

#[tokio::test]
async fn saturated_link_refuses_writes_while_renewals_continue() -> Result<()> {
    exercise(1).await
}

async fn exercise(request_limit: usize) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cert = rcgen::generate_simple_self_signed(vec!["privchat-msg".into()])?;
    let pin = spki_sha256_base64(cert.cert.der()).map_err(anyhow::Error::msg)?;
    let crt = dir.path().join("server.crt");
    let key = dir.path().join("server.key");
    std::fs::write(&crt, cert.cert.pem())?;
    std::fs::write(&key, cert.signing_key.serialize_pem())?;
    let tls = Tls {
        certificate: crt.to_str().unwrap(),
        key: key.to_str().unwrap(),
    };
    let reserve = std::net::TcpListener::bind("127.0.0.1:0")?;
    let entrance = reserve.local_addr()?.to_string();
    let direct = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .to_string();
    let writer = Arc::new(Writer::default());
    let upstream = TransportServerBuilder::new()
        .protocol(
            TcpServerConfig::new(&direct)?
                .cert_pem(cert.cert.pem())
                .key_pem(cert.signing_key.serialize_pem()),
        )
        .build(writer.clone())
        .await?;
    let upstream_task = tokio::spawn(async move { upstream.serve().await });
    ready(&direct).await?;
    let mut c = crate::ingress::fixture();
    c.peers[0].msg = direct;
    c.peers[0].pin = pin.clone();
    let secret = "x".repeat(32);
    let keys = HashMap::from([("gate".to_owned(), secret.clone())]);
    let (_owner, rx) = watch::channel((4, 1));
    let bytes = Arc::new(Semaphore::new(65536));
    drop(reserve);
    let server = build_with_limits(
        &c,
        tls,
        &keys,
        &entrance,
        rx,
        bytes.clone(),
        1,
        request_limit,
        Leaders::default(),
        PeerKey::derive("test", 1, &[1; 32])?,
    )
    .await?;
    let listener = server.clone();
    let server_task = tokio::spawn(async move { listener.serve().await });
    ready(&entrance).await?;
    let mut gate = TransportClientBuilder::new()
        .protocol(
            TcpClientConfig::new(&entrance)?
                .server_name("privchat-msg")
                .spki_pins([pin]),
        )
        .build()
        .await?;
    gate.connect().await?;
    let mut events = gate.events().await?;
    let hello = serde_json::to_vec(&serde_json::json!({"gate":"gate", "secret":secret}))?;
    let lease = gate
        .request_packet_with_options(
            hello.into(),
            RequestOptions::new().metadata(Bytes::from_static(REGISTER)),
        )
        .await?;
    assert!(trace_header::reply_capability(lease.metadata())?);
    assert_eq!(
        serde_json::from_slice::<Lease>(lease.payload())?.generation,
        7
    );
    // Retiring one virtual session drops its in-flight reverse request.
    // Deliver its response after the waiter has been removed, before any
    // new traffic. This must not be parsed as a new one-way PCFH frame.
    let sessions = server.active_sessions().await;
    assert_eq!(sessions.len(), 1);
    let late = timeout(Duration::from_secs(3), async {
        let pending = server.request_with_options(
            sessions[0],
            Bytes::from_static(b"retired"),
            RequestOptions::new().timeout(Duration::from_secs(5)),
        );
        tokio::pin!(pending);
        loop {
            tokio::select! {
                result = &mut pending => panic!("unexpected early result {result:?}"),
                event = events.next() => match event {
                    Some(ClientEvent::Request(request)) => break request,
                    Some(ClientEvent::Disconnected { .. }) | None => panic!("early disconnect"),
                    _ => {}
                }
            }
        }
    })
    .await?;
    late.respond(vec![1]).await?;
    let check = gate
        .request_with_options(
            Bytes::new(),
            RequestOptions::new()
                .metadata(Bytes::from_static(HEARTBEAT))
                .timeout(Duration::from_secs(2)),
        )
        .await?;
    assert_eq!(check.as_ref(), b"ok");
    let mut origin = Origin {
        gate: "gate".into(),
        generation: 7,
        session: 1,
        client: "203.0.113.10:6789".parse()?,
        peer: "127.0.0.1:3210".parse()?,
        transport: 1,
        source: 3,
        binding: Some(Binding {
            generation: 22,
            user: 3,
            device: "device".into(),
            epoch: 4,
        }),
    };
    let mut open = origin.clone();
    open.binding = None;
    let opened = gate
        .request_with_options(
            open.encode()?,
            RequestOptions::new()
                .metadata(Bytes::from_static(OPEN))
                .timeout(Duration::from_secs(2)),
        )
        .await?;
    assert_eq!(opened.as_ref(), b"opened");
    gate.send_with_options(
        Bytes::from_static(b"proxy-origin"),
        SendOptions::new().metadata(origin.encode()?),
    )
    .await?;
    timeout(Duration::from_secs(2), writer.forwarded.notified()).await?;
    let (data, opts) = request(42, &origin);
    let gate = Arc::new(gate);
    let slow = gate.clone();
    let pending = tokio::spawn(async move { slow.request_with_options(data, opts).await });
    timeout(Duration::from_secs(3), writer.started.notified()).await?;
    origin.session = 2;
    let (data, opts) = request(42, &origin);
    assert_busy(gate.request_with_options(data, opts).await?, &origin)?;
    if request_limit == 1 {
        // More requests than the refusal lane can hold. No rejected write
        // may reach the upstream writer or prevent lease renewal.
        let burst = futures::future::join_all((0..64).map(|_| {
            let (data, opts) = request(1, &origin);
            gate.request_with_options(data, opts)
        }));
        let (busy, heartbeat) = tokio::join!(
            burst,
            gate.request_with_options(
                Bytes::new(),
                RequestOptions::new()
                    .metadata(Bytes::from_static(HEARTBEAT))
                    .timeout(Duration::from_secs(2))
            ),
        );
        for response in busy {
            assert_busy(response?, &origin)?;
        }
        assert_eq!(heartbeat?.as_ref(), b"ok");
        assert!(pending.await??.is_empty());
        assert_eq!(writer.dispatched.load(Ordering::Relaxed), 1);
        let (data, opts) = request(1, &origin);
        assert_eq!(
            gate.request_with_options(data, opts).await?.as_ref(),
            b"other partition"
        );
        assert_eq!(writer.dispatched.load(Ordering::Relaxed), 2);
        gate.shutdown().await?;
        server_task.abort();
        upstream_task.abort();
        return Ok(());
    }
    let (data, opts) = request(1, &origin);
    assert_eq!(
        gate.request_with_options(data, opts).await?.as_ref(),
        b"other partition"
    );
    let held = bytes.try_acquire_many(bytes.available_permits() as u32)?;
    let (data, opts) = request(1, &origin);
    assert_busy(gate.request_with_options(data, opts).await?, &origin)?;
    expect_busy_send(&gate, &origin, 1).await?;
    let heartbeat = || {
        gate.request_with_options(
            Bytes::new(),
            RequestOptions::new()
                .metadata(Bytes::from_static(HEARTBEAT))
                .timeout(Duration::from_secs(2)),
        )
    };
    assert_eq!(heartbeat().await?.as_ref(), b"ok");
    drop(held);
    assert!(pending.await??.is_empty());
    assert_eq!(heartbeat().await?.as_ref(), b"ok");
    let (data, opts) = request(1, &origin);
    assert_eq!(
        gate.request_with_options(data, opts).await?.as_ref(),
        b"other partition"
    );
    assert_eq!(writer.dispatched.load(Ordering::Relaxed), 3);
    expect_busy_send(&gate, &origin, 45).await?;
    assert_eq!(writer.frozen.load(Ordering::Relaxed), 1);
    assert_eq!(heartbeat().await?.as_ref(), b"ok");
    // One stale placement, then a cache hit. Neither duplicates the write.
    for _ in 0..2 {
        let (data, opts) = request(43, &origin);
        let opts =
            opts.metadata(origin.encode_request(Some([7; 16]), Some(Duration::from_secs(2)))?);
        let reply = gate.request_packet_with_options(data, opts).await?;
        trace_header::verify_reply(true, Some([7; 16]), reply.metadata())?;
        assert_eq!(reply.payload().as_ref(), b"other partition");
    }
    {
        let budgets = writer.budgets.lock().unwrap();
        assert_eq!(budgets.len(), 3);
        assert!(budgets.iter().all(|b| *b <= Duration::from_secs(2)));
        assert!(budgets[1] + Duration::from_millis(30) <= budgets[0]);
    }
    let (data, opts) = request(43, &origin);
    let opts = opts.metadata(origin.encode_request(None, Some(Duration::ZERO))?);
    assert_busy(gate.request_with_options(data, opts).await?, &origin)?;
    assert_eq!(writer.budgets.lock().unwrap().len(), 3);
    assert_eq!(writer.corrections.load(Ordering::Relaxed), 1);
    let (data, opts) = request(44, &origin);
    assert_busy(gate.request_with_options(data, opts).await?, &origin)?;
    assert_eq!(writer.corrections.load(Ordering::Relaxed), 3);
    // A correction from a different request must never trigger a second dispatch.
    let (data, opts) = request(46, &origin);
    let opts = opts.metadata(origin.encode_request(Some([7; 16]), Some(Duration::from_secs(2)))?);
    let bad = gate.request_packet_with_options(data, opts).await?;
    assert!(bad.payload().is_empty() && bad.metadata().is_empty());
    assert_eq!(writer.corrections.load(Ordering::Relaxed), 4);
    assert_eq!(heartbeat().await?.as_ref(), b"ok");
    assert_eq!(writer.dispatched.load(Ordering::Relaxed), 5);
    gate.shutdown().await?;
    server_task.abort();
    upstream_task.abort();
    Ok(())
}
