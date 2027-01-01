//! Msg orders refresh operations. Logic owns token storage and preflight.
use super::{order, Image, SubmitImage};
use crate::repository::RefreshTokenRepository;
use anyhow::Result;
use privchat_logic::identity::refresh::store::{Command, Reply};

impl RefreshTokenRepository {
    pub(crate) async fn execute(&self, request: Command, regional: bool) -> Result<Reply> {
        let trace = crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4);
        self.sessions.refresh(&request, regional, trace).await
    }

    pub(crate) async fn change(&self, request: Command) -> Result<u64> {
        let _guard = order().await?;
        let reply = self.execute(request, super::enabled()).await?;
        if let Some(change) = reply.image {
            Image::Refresh(Box::new(change)).submit_projected().await?;
        }
        Ok(reply.count)
    }
}
