//! Binary service-directory control channel. The peer identity and permitted
//! endpoint come from the authenticated session, never from a wire field.
use crate::directory::*;
use crate::gate_routes::{Publication as RoutePublication, Service, REQUEST_COUNT, TABLE_SHA256};
use anyhow::{bail, ensure, Result};
use bytes::{BufMut, Bytes, BytesMut};
use msgtrans::{RequestOptions, TcpClientConfig, TransportClient, TransportClientBuilder};
use std::{net::SocketAddr, time::Duration};
use uuid::Uuid;

pub const HEADER: &[u8] = b"PC/directory/1";
pub const DEADLINE: Duration = Duration::from_secs(5);
const MAX_RESPONSE: usize = 1024 * 1024;

#[derive(Clone, Copy)]
pub enum Call {
    Identity,
    Version,
    Register {
        epoch: Uuid,
        boot: Uuid,
        previous: Option<Token>,
    },
    Renew {
        token: Token,
        seq: i64,
        ready: i64,
    },
    Discover {
        token: Token,
        role: Role,
        from: Option<Version>,
    },
    Drain(Token),
    Unregister(Token),
    LogicRoutes(Token),
}

pub enum Answer {
    LogicRoutes(RoutePublication),
    Identity {
        version: Version,
        cluster: String,
        role: Role,
        node: String,
        address: SocketAddr,
    },
    Version(Version),
    Granted(Grant),
    ExpiredProof(Token),
    Directory(Update),
    Withdrawn(i64),
    Denied,
    Busy,
}

#[derive(Clone, Copy)]
pub struct Request {
    pub id: Uuid,
    pub call: Call,
}

fn put_token(b: &mut BytesMut, t: Token) {
    b.put_slice(t.epoch.as_bytes());
    b.put_i64(t.generation);
    b.put_slice(t.lease.as_bytes());
    b.put_slice(t.boot.as_bytes());
}
fn put_version(b: &mut BytesMut, v: Version) {
    b.put_slice(v.epoch.as_bytes());
    b.put_i64(v.revision);
}
fn put_from(b: &mut BytesMut, v: Option<Version>) {
    b.put_u8(v.is_some() as u8);
    if let Some(v) = v {
        put_version(b, v);
    }
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let Some((bytes, rest)) = self.0.split_at_checked(n) else {
            bail!("short directory frame")
        };
        self.0 = rest;
        Ok(bytes)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn flag(&mut self) -> Result<bool> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => bail!("invalid flag"),
        }
    }
    fn number(&mut self) -> Result<i64> {
        Ok(i64::from_be_bytes(self.take(8)?.try_into()?))
    }
    fn id(&mut self) -> Result<Uuid> {
        let id = Uuid::from_slice(self.take(16)?)?;
        ensure!(!id.is_nil(), "zero identifier");
        Ok(id)
    }
    fn token(&mut self) -> Result<Token> {
        let t = Token {
            epoch: self.id()?,
            generation: self.number()?,
            lease: self.id()?,
            boot: self.id()?,
        };
        ensure!(t.generation > 0, "invalid generation");
        Ok(t)
    }
    fn version(&mut self) -> Result<Version> {
        let v = Version {
            epoch: self.id()?,
            revision: self.number()?,
        };
        ensure!(v.revision >= 0, "invalid revision");
        Ok(v)
    }
    fn from(&mut self) -> Result<Option<Version>> {
        if self.flag()? {
            Ok(Some(self.version()?))
        } else {
            Ok(None)
        }
    }
    fn role(&mut self) -> Result<Role> {
        match self.byte()? {
            1 => Ok(Role::Gate),
            2 => Ok(Role::Msg),
            3 => Ok(Role::File),
            4 => Ok(Role::Logic),
            _ => bail!("invalid role"),
        }
    }
    fn text(&mut self) -> Result<&'a str> {
        let n = self.byte()? as usize;
        ensure!((1..=128).contains(&n), "bad string length");
        Ok(std::str::from_utf8(self.take(n)?)?)
    }
    fn ttl(&mut self) -> Result<u32> {
        let ttl = u32::from_be_bytes(self.take(4)?.try_into()?);
        ensure!((1..=TTL_MS).contains(&ttl), "invalid TTL");
        Ok(ttl)
    }
}

impl Request {
    pub fn new(call: Call) -> Self {
        Self {
            id: Uuid::new_v4(),
            call,
        }
    }
    pub fn encode(&self) -> Result<Bytes> {
        ensure!(!self.id.is_nil(), "missing correlation");
        let mut b = BytesMut::with_capacity(160);
        b.put_slice(self.id.as_bytes());
        match self.call {
            Call::LogicRoutes(token) => {
                b.put_u8(8);
                put_token(&mut b, token);
            }
            Call::Identity => b.put_u8(7),
            Call::Version => b.put_u8(1),
            Call::Register {
                epoch,
                boot,
                previous,
            } => {
                b.put_u8(2);
                b.put_slice(epoch.as_bytes());
                b.put_slice(boot.as_bytes());
                b.put_u8(previous.is_some() as u8);
                if let Some(t) = previous {
                    put_token(&mut b, t);
                }
            }
            Call::Renew { token, seq, ready } => {
                b.put_u8(3);
                put_token(&mut b, token);
                b.put_i64(seq);
                b.put_i64(ready);
            }
            Call::Discover { token, role, from } => {
                b.put_u8(4);
                put_token(&mut b, token);
                b.put_u8(role as u8);
                put_from(&mut b, from);
            }
            Call::Drain(t) => {
                b.put_u8(5);
                put_token(&mut b, t);
            }
            Call::Unregister(t) => {
                b.put_u8(6);
                put_token(&mut b, t);
            }
        }
        Ok(b.freeze())
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        ensure!(data.len() <= 160, "oversize directory request");
        let mut r = Reader(data);
        let id = r.id()?;
        let call = match r.byte()? {
            8 => Call::LogicRoutes(r.token()?),
            7 => Call::Identity,
            1 => Call::Version,
            2 => Call::Register {
                epoch: r.id()?,
                boot: r.id()?,
                previous: if r.flag()? { Some(r.token()?) } else { None },
            },
            3 => Call::Renew {
                token: r.token()?,
                seq: r.number()?,
                ready: r.number()?,
            },
            4 => Call::Discover {
                token: r.token()?,
                role: r.role()?,
                from: r.from()?,
            },
            5 => Call::Drain(r.token()?),
            6 => Call::Unregister(r.token()?),
            _ => bail!("unknown directory method"),
        };
        ensure!(r.0.is_empty(), "trailing request bytes");
        Ok(Self { id, call })
    }

    pub fn reply(&self, answer: Answer) -> Result<Bytes> {
        let mut b = BytesMut::with_capacity(160);
        b.put_slice(self.id.as_bytes());
        match answer {
            Answer::LogicRoutes(routes) => {
                ensure!(matches!(self.call, Call::LogicRoutes(_)) && routes.role() == Service::Logic,
                    "invalid Logic publication");
                b.put_u8(7);
                b.put_slice(&hex::decode(TABLE_SHA256)?);
                b.put_u16(routes.ids().len().try_into()?);
                for &id in routes.ids() {
                    b.put_u16(id);
                }
            }
            Answer::Identity {
                version,
                cluster,
                role,
                node,
                address,
            } => {
                b.put_u8(5);
                put_version(&mut b, version);
                b.put_u8(role as u8);
                for field in [cluster, node, address.to_string()] {
                    ensure!(
                        (1..=128).contains(&field.len()),
                        "invalid directory identity"
                    );
                    b.put_u8(field.len() as u8);
                    b.put_slice(field.as_bytes());
                }
            }
            Answer::Denied => b.put_u8(0),
            Answer::Busy => b.put_u8(255),
            Answer::Version(v) => {
                b.put_u8(1);
                put_version(&mut b, v);
            }
            Answer::ExpiredProof(token) => {
                b.put_u8(6);
                put_token(&mut b, token);
            }
            Answer::Granted(g) => {
                b.put_u8(2);
                put_token(&mut b, g.token);
                b.put_i64(g.revision);
                b.put_u32(g.remaining_ms);
            }
            Answer::Withdrawn(rev) => {
                b.put_u8(3);
                b.put_i64(rev);
            }
            Answer::Directory(update) => {
                ensure!(update.changes.len() <= MAX_NODES, "oversize directory");
                b.put_u8(4);
                b.put_u8(update.role as u8);
                put_from(&mut b, update.from);
                put_version(&mut b, update.through);
                b.put_u16(update.changes.len() as u16);
                for change in update.changes {
                    ensure!((1..=128).contains(&change.node.len()), "invalid node");
                    b.put_u8(change.node.len() as u8);
                    b.put_slice(change.node.as_bytes());
                    b.put_i64(change.generation);
                    b.put_u8(change.endpoint.is_some() as u8);
                    if let Some(e) = change.endpoint {
                        let addr = e.address.to_string();
                        b.put_u8(addr.len() as u8);
                        b.put_slice(addr.as_bytes());
                        b.put_i64(e.ready);
                        b.put_u32(e.remaining_ms);
                    }
                }
            }
        }
        ensure!(b.len() <= MAX_RESPONSE, "oversize reply");
        Ok(b.freeze())
    }
    pub fn answer(&self, data: &[u8]) -> Result<Answer> {
        ensure!(data.len() <= MAX_RESPONSE, "oversize directory response");
        let mut r = Reader(data);
        ensure!(r.id()? == self.id, "mismatched directory response");
        let answer = match (r.byte()?, self.call) {
            (7, Call::LogicRoutes(_)) => {
                let digest = hex::encode(r.take(32)?);
                let count = u16::from_be_bytes(r.take(2)?.try_into()?) as usize;
                ensure!(count <= REQUEST_COUNT && r.0.len() == count * 2, "invalid method count");
                let ids: Vec<_> = r.take(count * 2)?.chunks_exact(2)
                    .map(|v| u16::from_be_bytes([v[0], v[1]])).collect();
                Answer::LogicRoutes(RoutePublication::peer(Service::Logic, &digest, &ids)
                    .map_err(|_| anyhow::anyhow!("incompatible Logic methods"))?)
            }
            (0, _) => Answer::Denied,
            (255, _) => Answer::Busy,
            (5, Call::Identity) => Answer::Identity {
                version: r.version()?,
                role: r.role()?,
                cluster: r.text()?.into(),
                node: r.text()?.into(),
                address: r.text()?.parse()?,
            },
            (
                6,
                Call::Register {
                    epoch,
                    boot,
                    previous,
                },
            ) => {
                let proof = r.token()?;
                ensure!(
                    proof.epoch == epoch
                        && proof.boot == boot
                        && previous.is_none_or(|old| proof.generation > old.generation),
                    "foreign registration proof"
                );
                Answer::ExpiredProof(proof)
            }
            (1, Call::Version) => Answer::Version(r.version()?),
            (2, Call::Register { .. } | Call::Renew { .. }) => {
                let token = r.token()?;
                match self.call {
                    Call::Register { epoch, boot, .. } => ensure!(
                        epoch == token.epoch && boot == token.boot,
                        "foreign registration"
                    ),
                    Call::Renew { token: old, .. } => ensure!(old == token, "foreign renewal"),
                    _ => unreachable!(),
                }
                let revision = r.number()?;
                ensure!(revision > 0, "invalid revision");
                Answer::Granted(Grant {
                    token,
                    revision,
                    remaining_ms: r.ttl()?,
                })
            }
            (3, Call::Drain(_) | Call::Unregister(_)) => Answer::Withdrawn(r.number()?),
            (4, Call::Discover { token, role, from }) => {
                ensure!(
                    r.role()? == role && r.from()? == from,
                    "foreign directory scope"
                );
                let through = r.version()?;
                ensure!(through.epoch == token.epoch, "foreign epoch");
                let count = u16::from_be_bytes(r.take(2)?.try_into()?) as usize;
                ensure!(count <= MAX_NODES, "oversize directory");
                let mut changes = Vec::with_capacity(count);
                for _ in 0..count {
                    let node = r.text()?.to_owned();
                    let generation = r.number()?;
                    let endpoint = if r.flag()? {
                        Some(Endpoint {
                            address: r.text()?.parse()?,
                            ready: r.number()?,
                            remaining_ms: r.ttl()?,
                        })
                    } else {
                        None
                    };
                    changes.push(Change {
                        node,
                        generation,
                        endpoint,
                    });
                }
                Answer::Directory(Update {
                    role,
                    from,
                    through,
                    changes,
                })
            }
            _ => bail!("unexpected directory result"),
        };
        ensure!(r.0.is_empty(), "trailing response bytes");
        Ok(answer)
    }
}

// These clients receive replies through msgtrans's request registry. They
// never consume unsolicited packets or MessageSent events. Leaving the
// receiver attached fills both bounded queues and eventually blocks replies.
pub(crate) async fn connect_rpc(client: &mut TransportClient) -> Result<()> {
    drop(client.events().await?);
    client.connect().await?;
    Ok(())
}

/// The caller retains the original Request across an ambiguous retry.
pub struct Client(TransportClient);
impl Client {
    pub(crate) async fn connected(&self) -> bool {
        self.0.is_connected().await
    }
    pub async fn connect(
        addr: SocketAddr,
        name: &str,
        ca: &str,
        cert: &str,
        key: &str,
    ) -> Result<Self> {
        let tcp = TcpClientConfig::new(&addr.to_string())?
            .ca_cert_pem(ca)
            .server_name(name)
            .client_identity_pem(cert, key)
            .connect_timeout(DEADLINE);
        let mut client = TransportClientBuilder::new().protocol(tcp).build().await?;
        connect_rpc(&mut client).await?;
        Ok(Self(client))
    }
    async fn traced_request(&self, selector: &[u8], trace: Uuid, data: Bytes, timeout: Duration) -> Result<Bytes> {
        let expected = crate::trace_header::encode(selector, trace)?;
        let opts = RequestOptions::new().metadata(expected.clone()).timeout(timeout);
        let reply = self.0.request_packet_with_options(data, opts).await?;
        crate::trace_header::checked_payload(reply, &expected)
    }

    pub async fn call(&self, request: &Request, trace: Uuid) -> Result<Answer> {
        let data = tokio::time::timeout(
            DEADLINE,
            self.traced_request(HEADER, trace, request.encode()?, DEADLINE),
        )
        .await??;
        request.answer(&data)
    }
    pub async fn shutdown(self) -> Result<()> {
        self.0.shutdown().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace_header;

    #[test]
    fn logic_routes_are_correlated_bounded_and_role_scoped() -> Result<()> {
        let token = Token {
            epoch: Uuid::new_v4(), boot: Uuid::new_v4(), generation: 3, lease: Uuid::new_v4(),
        };
        let req = Request::new(Call::LogicRoutes(token));
        let bytes = req.encode()?;
        assert_eq!(bytes.len(), 73);
        assert_eq!(bytes[16], 8);
        let decoded = Request::decode(&bytes)?;
        assert!(matches!(decoded.call, Call::LogicRoutes(t) if t == token));
        let routes = RoutePublication::peer(Service::Logic, TABLE_SHA256, &[37, 88]).unwrap();
        let reply = decoded.reply(Answer::LogicRoutes(routes))?;
        assert_eq!(reply[16], 7);
        assert_eq!(&reply[49..], &[0, 2, 0, 37, 0, 88]);
        assert!(matches!(req.answer(&reply)?, Answer::LogicRoutes(p) if p.ids() == [37, 88]));
        assert!(Request::new(req.call).answer(&reply).is_err());
        assert!(req.answer(&[reply.as_ref(), &[0]].concat()).is_err());
        for n in 0..reply.len() {
            assert!(req.answer(&reply[..n]).is_err());
        }
        for (offset, value) in [(17, reply[17] ^ 1), (49, 255), (54, 37), (54, 104)] {
            let mut bad = reply.to_vec();
            bad[offset] = value;
            assert!(req.answer(&bad).is_err());
        }
        Ok(())
    }

    #[test]
    fn expired_proof_is_scoped_to_a_newer_registration() -> Result<()> {
        let epoch = Uuid::new_v4();
        let boot = Uuid::new_v4();
        let old = Token {
            epoch,
            boot,
            generation: 1,
            lease: Uuid::new_v4(),
        };
        let proof = Token {
            generation: 2,
            lease: Uuid::new_v4(),
            ..old
        };
        let req = Request::new(Call::Register {
            epoch,
            boot,
            previous: Some(old),
        });
        let wire = req.reply(Answer::ExpiredProof(proof))?;
        assert!(matches!(req.answer(&wire)?,Answer::ExpiredProof(t) if t==proof));
        for invalid in [
            old,
            Token {
                epoch: Uuid::new_v4(),
                ..proof
            },
            Token {
                boot: Uuid::new_v4(),
                ..proof
            },
        ] {
            assert!(req
                .answer(&req.reply(Answer::ExpiredProof(invalid))?)
                .is_err());
        }
        let renew = Request::new(Call::Renew {
            token: old,
            seq: 1,
            ready: 1,
        });
        assert!(renew
            .answer(&renew.reply(Answer::ExpiredProof(proof))?)
            .is_err());
        Ok(())
    }

    #[test]
    fn tracing_changes_only_the_extension() -> Result<()> {
        let req = Request::new(Call::Version);
        let wire = req.encode()?;
        assert_eq!(wire.len(), 17);
        let version = Version {
            epoch: Uuid::new_v4(),
            revision: 3,
        };
        let response = req.reply(Answer::Version(version))?;
        assert_eq!(response.len(), 41);
        for trace in [Uuid::from_u128(1), Uuid::from_u128(2)] {
            let header = trace_header::encode(HEADER, trace)?;
            assert_eq!(trace_header::decode(HEADER, &header)?, trace);
            let received = Request::decode(&wire)?;
            assert_eq!(received.encode()?, wire);
            assert_eq!(received.reply(Answer::Version(version))?, response);
        }
        assert!(Request::new(Call::Version).answer(&response).is_err());
        Ok(())
    }

    #[test]
    fn reject_truncated_or_mismatched_discovery() -> Result<()> {
        let token = Token {
            epoch: Uuid::new_v4(),
            generation: 4,
            lease: Uuid::new_v4(),
            boot: Uuid::new_v4(),
        };
        let from = Version {
            epoch: token.epoch,
            revision: 5,
        };
        let req = Request::new(Call::Discover {
            token,
            role: Role::File,
            from: Some(from),
        });
        let wire = req.encode()?;
        for i in 0..wire.len() {
            assert!(Request::decode(&wire[..i]).is_err());
        }
        assert!(Request::decode(&[wire.as_ref(), &[0]].concat()).is_err());
        let reply = req.reply(Answer::Directory(Update {
            role: Role::File,
            from: Some(from),
            through: Version {
                revision: 6,
                ..from
            },
            changes: vec![Change {
                node: "file".into(),
                generation: 1,
                endpoint: Some(Endpoint {
                    address: "[::1]:9876".parse()?,
                    ready: 2,
                    remaining_ms: 300,
                }),
            }],
        }))?;
        assert!(matches!(req.answer(&reply)?, Answer::Directory(_)));
        for i in 0..reply.len() {
            assert!(req.answer(&reply[..i]).is_err());
        }
        let mut other = req;
        other.call = Call::Discover {
            token,
            role: Role::Gate,
            from: Some(from),
        };
        assert!(other.answer(&reply).is_err());
        Ok(())
    }
}

/// Independent business selector. This never participates in directory revisioning.
pub const PUBLICATION: &[u8] = b"PC/logic/publication/1";

pub struct Publication {
    pub file_id: u64,
    pub uploader: u64,
    pub size: u64,
    pub sha256: [u8; 32],
}
impl Publication {
    pub fn encode(&self, token: Token) -> Result<Bytes> {
        let mut b = BytesMut::with_capacity(112);
        put_token(&mut b, token);
        b.put_u64(self.file_id);
        b.put_u64(self.uploader);
        b.put_u64(self.size);
        b.put_slice(&self.sha256);
        let bytes = b.freeze();
        Self::decode(&bytes)?;
        Ok(bytes)
    }
    pub fn decode(data: &[u8]) -> Result<(Token, Self)> {
        ensure!(data.len() == 112, "invalid publication frame");
        let mut r = Reader(data);
        let token = r.token()?;
        let (file_id, uploader, size) = (r.number()?, r.number()?, r.number()?);
        ensure!(
            file_id > 0 && uploader > 0 && size >= 0,
            "invalid publication identity"
        );
        Ok((
            token,
            Self {
                file_id: file_id as u64,
                uploader: uploader as u64,
                size: size as u64,
                sha256: r.take(32)?.try_into()?,
            },
        ))
    }
}

impl Client {
    pub(crate) async fn published(
        &self,
        query: &Publication,
        token: Token,
        trace: Uuid,
    ) -> Result<bool> {
        let response = self.traced_request(PUBLICATION, trace, query.encode(token)?, DEADLINE / 2).await?;
        match response.as_ref() {
            [1] => Ok(true),
            [2] => Ok(false),
            _ => bail!("publication lookup unavailable"),
        }
    }
}

#[test]
fn publication_frame_has_no_optional_identity_fields() {
    let token = Token {
        epoch: Uuid::new_v4(),
        generation: 2,
        boot: Uuid::new_v4(),
        lease: Uuid::new_v4(),
    };
    let mut q = Publication {
        file_id: 7,
        uploader: 99,
        size: 42,
        sha256: [5; 32],
    };
    let b = q.encode(token).unwrap();
    let (t, decoded) = Publication::decode(&b).unwrap();
    assert!(t == token);
    assert_eq!(decoded.encode(t).unwrap(), b);
    for n in 0..b.len() {
        assert!(Publication::decode(&b[..n]).is_err());
    }
    let mut bad = b.to_vec();
    bad.push(0);
    assert!(Publication::decode(&bad).is_err());
    q.file_id = u64::MAX;
    assert!(q.encode(token).is_err());
}
pub mod admissions;
pub mod bootstrap;
pub mod catalog;
pub mod moderation;
pub mod projection;

pub mod publish;
pub mod issuance;
pub mod claim;
pub mod download;

#[cfg(test)]
mod rpc_pipe {
    use super::*;
    use msgtrans::{
        ClientLimits, Packet, Responder, SessionHandler, SessionId, SessionSender, TcpServerConfig,
        TransportServerBuilder,
    };
    use std::sync::Arc;

    struct Echo;

    #[async_trait::async_trait]
    impl SessionHandler for Echo {
        async fn on_message(&self, _: SessionId, _: Packet, _: SessionSender) {}
        async fn on_request(&self, _: SessionId, packet: Packet, reply: Responder) {
            let mut metadata = packet.metadata().to_vec();
            if !metadata.is_empty() {
                match packet.payload().as_ref() {
                    b"wrong" => *metadata.last_mut().unwrap() ^= 1,
                    b"missing" => metadata.clear(),
                    b"extra" => metadata.push(0),
                    _ => {}
                }
            }
            let _ = reply.respond_with_options(packet.into_payload(),
                msgtrans::SendOptions::new().metadata(metadata.into())).await;
        }
    }

    #[tokio::test]
    async fn rpc_pipe_replies_outlive_both_event_queues() -> Result<()> {
        let addr = std::net::TcpListener::bind("127.0.0.1:0")?
            .local_addr()?
            .to_string();
        let server = TransportServerBuilder::new()
            .protocol(TcpServerConfig::new(&addr)?)
            .build(Arc::new(Echo))
            .await?;
        let listener = server.clone();
        let task = tokio::spawn(async move { listener.serve().await });
        tokio::time::sleep(Duration::from_millis(150)).await;
        for (limits, requests) in [
            (ClientLimits::new().pipe_capacity(4), 64u32),
            (ClientLimits::new(), 20_000),
        ] {
            let mut client = TransportClientBuilder::new()
                .limits(limits)
                .protocol(TcpClientConfig::new(&addr)?)
                .build()
                .await?;
            connect_rpc(&mut client).await?;
            for i in 1..=requests {
                let payload = i.to_be_bytes();
                let response = tokio::time::timeout(Duration::from_secs(2), client.request(&payload))
                    .await
                    .unwrap_or_else(|_| panic!("RPC stalled at request {i}"))?;
                assert_eq!(response.as_ref(), &payload);
            }
            let client = Client(client);
            let trace = Uuid::new_v4();
            for body in ["wrong", "missing", "extra", "valid"] {
                let result = client.traced_request(HEADER, trace, Bytes::copy_from_slice(body.as_bytes()), DEADLINE).await;
                if body == "valid" {
                    assert_eq!(result?.as_ref(), body.as_bytes());
                } else {
                    assert!(result.unwrap_err().to_string().contains("response metadata mismatch"));
                }
            }
            client.shutdown().await?;
        }
        server.shutdown().await;
        task.await??;
        Ok(())
    }
}
