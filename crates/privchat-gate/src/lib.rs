//! Public listeners shared by embedded and remote Gate.
mod proxy;
use anyhow::Result;
use msgtrans::*;
use std::sync::Arc;

pub struct Listeners {
    pub tcp: String,
    pub ws: String,
    pub quic: String,
    pub cert: String,
    pub key: String,
    pub limit: usize,
}
impl Listeners {
    pub async fn build(self, handler: Arc<dyn SessionHandler>) -> Result<Arc<TransportServer>> {
        let tcp = TcpServerConfig::new(&self.tcp)?
            .cert_pem(self.cert.clone())
            .key_pem(self.key.clone());
        let ws = WebSocketServerConfig::new(&self.ws)?.path("/gate");
        let (tcp, ws) = proxy::configure(tcp, ws)?;
        let quic = QuicServerConfig::new(&self.quic)?
            .cert_pem(self.cert)
            .key_pem(self.key);
        Ok(Arc::new(
            TransportServerBuilder::new()
                .max_connections(self.limit)
                .frame_policy(FramePolicy::Lenient)
                .protocol(tcp)
                .protocol(ws)
                .protocol(quic)
                .build(handler)
                .await?,
        ))
    }
}

pub use privchat_internal::link::{decode_source, source_code};
