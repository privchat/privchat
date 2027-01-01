//! In-process boundary between the Msg listener and the session application.
//! None of these types are serialized onto the client or service link.
use crate::{directory_agent::View, ingress_peer::PeerKeys, Binding, HopBudget, Origin};
use msgtrans::{Packet, Responder, SessionHandler, SessionId, TransportServer};
use std::{collections::HashMap, future::Future, net::SocketAddr, sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;

pub trait Routes: Send + Sync {
    fn resolve(&self, id: SessionId) -> Option<(SessionId, Origin, CancellationToken)>;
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
    ) -> anyhow::Result<(Arc<TransportServer>, Arc<dyn Routes>)>;
}
