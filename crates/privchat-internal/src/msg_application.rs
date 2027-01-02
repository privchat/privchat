//! In-process hooks for the business application hosted by Msg.
//! Neither the storage implementation nor the voter crosses this boundary.
use crate::{
    authority::Authority,
    directory_agent::View,
    gate_sessions::{Listener, Sessions},
    ingress_peer::PeerKeys,
    ports::EmbeddedProjection,
    remote_projection::WriterSession,
};
use anyhow::Result;
use std::{collections::HashMap, future::Future, sync::Arc};

#[derive(Default)]
pub struct Standalone {
    pub history: Option<View>,
    pub login_writer: Option<(String, String)>,
    pub message_writer: Option<View>,
    pub channels: Option<(View, String, String)>,
    pub admin: Option<View>,
}

pub enum Role {
    Standalone(Standalone),
    Coordinator { remote_projection: bool },
}

pub struct Entrance {
    pub bind: String,
    pub keys: HashMap<String, String>,
    pub endpoints: Vec<String>,
    pub term: u64,
    pub ingress_keys: PeerKeys,
}

pub trait Application: Send + Sync + 'static {
    fn source(&self) -> Result<&impl EmbeddedProjection>;
    fn writer(&self) -> Result<&(impl WriterSession + Sync)>;
    fn serve(&self, entrance: Entrance) -> impl Future<Output = Result<()>> + Send;
}

pub trait Factory: Clone + Send + Sync + 'static {
    type Handler: Sessions;
    type App: Application;

    fn tls_paths(&self) -> Result<(&str, &str)>;
    fn install(authority: Arc<dyn Authority>) -> Result<()>;
    fn read_reached();
    fn publish_order_wait(emit: impl FnMut(&str, &str, u64));

    fn create(
        self,
        role: Role,
        listener: impl Listener<Self::Handler> + 'static,
        directory: Option<View>,
    ) -> impl Future<Output = Result<Box<Self::App>>> + Send;
}
