//! Compatibility adapter for the business services still hosted by Msg.
use super::{ChatServer, PrivchatSessionHandler, ServerConfig};
use crate::regional;
use anyhow::{Context, Result};
use privchat_internal::{
    authority::Authority,
    directory_agent::View,
    gate_sessions::Listener,
    msg_application::{Application, Entrance, Factory, Role},
    ports::EmbeddedProjection,
    remote_projection::WriterSession,
};
use std::sync::Arc;

impl Factory for ServerConfig {
    type Handler = PrivchatSessionHandler;
    type App = ChatServer;

    fn tls_paths(&self) -> Result<(&str, &str)> {
        Ok((
            self.tls_cert_path
                .as_deref()
                .context("missing TLS certificate")?,
            self.tls_key_path.as_deref().context("missing TLS key")?,
        ))
    }
    fn install(authority: Arc<dyn Authority>) -> Result<()> {
        regional::install(authority)
    }
    fn read_reached() {
        regional::submit_read_index_reached()
    }
    fn publish_order_wait(emit: impl FnMut(&str, &str, u64)) {
        regional::order_wait::publish(emit)
    }
    async fn create(
        self,
        role: Role,
        listener: impl Listener<Self::Handler> + 'static,
        directory: Option<View>,
    ) -> Result<Box<ChatServer>> {
        let app = match role {
            Role::Coordinator { remote_projection } => ChatServer::new_coordinator(
                self,
                remote_projection,
                directory
                    .as_ref()
                    .filter(|v| v.remote_moderation_plans())
                    .cloned(),
            )
            .await?
            .with_msg_listener(listener),
            Role::Standalone(single) => ChatServer::initialize(
                self,
                super::StartupRole::StandaloneMsg,
                false,
                single.channels.as_ref().map(|(view, _, _)| view.clone()),
                single.message_writer,
                super::LoginMode::standalone(
                    single.history.clone(),
                    single.login_writer.is_some(),
                )?,
            )
            .await?
            .with_msg_listener(listener)
            .with_standalone_login(single.history, single.login_writer)
            .await?
            .with_standalone_channels(single.channels)
            .await?
            .with_standalone_admin_reads(single.admin)?,
        };
        Ok(Box::new(app.with_msg_directory(directory)))
    }
}

impl Application for ChatServer {
    fn source(&self) -> Result<&impl EmbeddedProjection> {
        self.projection_source()
    }
    fn writer(&self) -> Result<&(impl WriterSession + Sync)> {
        self.projection_writer()
    }
    async fn serve(&self, entrance: Entrance) -> Result<()> {
        let Entrance {
            bind,
            keys,
            endpoints,
            term,
            ingress_keys,
        } = entrance;
        self.run_msg_with_routes(bind, keys, endpoints, term, ingress_keys)
            .await?;
        Ok(())
    }
}
