//! In-process boundary between the Msg listener and the session application.
//! None of these types are serialized onto the client or service link.
use crate::{
    directory_agent::View, ingress_peer::PeerKeys, Binding, HopBudget, Origin, DROP_SESSION,
    REQUEST, WRITE,
};
use bytes::{BufMut, Bytes, BytesMut};
use msgtrans::{Packet, Responder, SessionHandler, SessionId, TransportServer};
use msgtrans::{RequestOptions, SendOptions, TransportError};
use std::{collections::HashMap, future::Future, net::SocketAddr, sync::Arc, time::Instant};
use std::{sync::Weak, time::Duration};
use tokio_util::sync::CancellationToken;

pub trait Routes: Send + Sync {
    fn resolve(&self, id: SessionId) -> Option<(SessionId, Arc<Origin>, CancellationToken)>;
    fn delivery_live(
        &self,
        id: SessionId,
        link: SessionId,
        origin: &Origin,
        closing_ack: bool,
    ) -> bool;
}

pub struct Frame {
    pub received: Instant,
    pub trace: Option<[u8; 16]>,
    pub budget: Option<HopBudget>,
    pub moderation: Option<View>,
    pub routes: Arc<dyn Routes>,
    pub link: SessionId,
    pub origin: Origin,
    pub retired: CancellationToken,
}

/// Static dispatch on every inbound frame. Only listener startup uses a boxed future.
pub trait Sessions: SessionHandler {
    fn current(&self, id: SessionId) -> impl Future<Output = (Option<Binding>, bool)> + Send;
    fn update_peer(&self, id: SessionId, peer: SocketAddr);
    fn dispatch(
        self: Arc<Self>,
        id: SessionId,
        packet: Packet,
        reply: Option<Responder>,
        frame: Frame,
    ) -> impl Future<Output = ()> + Send;
}

pub struct Settings {
    pub bind: String,
    pub certificate: String,
    pub key: String,
    pub keys: HashMap<String, String>,
    pub advertised: Vec<String>,
    pub term: u64,
    pub ingress_keys: PeerKeys,
    pub directory: Option<View>,
}

#[async_trait::async_trait]
pub trait Listener<B: Sessions>: Send + Sync {
    async fn build(
        &self,
        backend: Arc<B>,
        settings: Settings,
    ) -> anyhow::Result<(Arc<TransportServer>, GateDelivery)>;
}

fn dead() -> TransportError {
    TransportError::connection_error("Gate session unavailable", true)
}
pub struct GateDelivery {
    server: Weak<TransportServer>,
    routes: Option<Arc<dyn Routes>>,
}
impl GateDelivery {
    pub fn local(server: &Arc<TransportServer>) -> Self {
        Self::new(server, None)
    }
    pub fn new(server: &Arc<TransportServer>, routes: Option<Arc<dyn Routes>>) -> Self {
        Self {
            server: Arc::downgrade(server),
            routes,
        }
    }
    async fn remote(
        &self,
        id: SessionId,
        op: u8,
        biz: u8,
        data: Bytes,
    ) -> Result<Bytes, TransportError> {
        let routes = self.routes.as_ref().unwrap();
        let (link, origin, retired) = routes.resolve(id).ok_or_else(dead)?;
        if retired.is_cancelled() || !routes.delivery_live(id, link, &origin, false) {
            return Err(dead());
        }
        let mut buf = BytesMut::with_capacity(10 + data.len());
        buf.put_u8(op);
        buf.put_u64(origin.session);
        buf.put_u8(biz);
        buf.extend_from_slice(&data);
        let server = self.server.upgrade().ok_or_else(dead)?;
        let pending = server.request_with_options(
            link,
            buf.freeze(),
            RequestOptions::new().timeout(Duration::from_secs(12)),
        );
        let result = tokio::select! {
            biased;
            _ = retired.cancelled(), if op != DROP_SESSION => return Err(dead()),
            reply = tokio::time::timeout(Duration::from_secs(12), pending) => {
                reply.map_err(|_| dead())??
            },
        };
        if result.first() != Some(&1)
            || !routes.delivery_live(id, link, &origin, op == DROP_SESSION)
        {
            return Err(dead());
        }
        Ok(result.slice(1..))
    }
    pub async fn send_with_options(
        &self,
        id: SessionId,
        data: Bytes,
        biz: u8,
    ) -> Result<(), TransportError> {
        if self.routes.is_none() {
            self.server
                .upgrade()
                .ok_or_else(dead)?
                .send_with_options(id, data, SendOptions::new().biz_type(biz))
                .await?;
        } else {
            self.remote(id, WRITE, biz, data).await?;
        }
        Ok(())
    }
    pub async fn request_with_options(
        &self,
        id: SessionId,
        data: Bytes,
        biz: u8,
    ) -> Result<Bytes, TransportError> {
        if self.routes.is_none() {
            self.server
                .upgrade()
                .ok_or_else(dead)?
                .request_with_options(id, data, RequestOptions::new().biz_type(biz))
                .await
        } else {
            self.remote(id, REQUEST, biz, data).await
        }
    }
    pub async fn close_session(&self, id: SessionId) -> Result<(), TransportError> {
        if self.routes.is_none() {
            return self
                .server
                .upgrade()
                .ok_or_else(dead)?
                .close_session(id)
                .await;
        }
        self.remote(id, DROP_SESSION, 0, Bytes::new())
            .await
            .map(|_| ())
    }
    pub async fn force_close_session(&self, id: SessionId) -> Result<(), TransportError> {
        if self.routes.is_none() {
            return self
                .server
                .upgrade()
                .ok_or_else(dead)?
                .force_close_session(id)
                .await;
        }
        self.close_session(id).await
    }
}
