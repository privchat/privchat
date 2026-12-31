use super::{failure, order, Image, SubmitImage};
use crate::error::Result;
use privchat_logic::identity::device::command::{self, Action, Command, Outcome};

impl crate::auth::DeviceManagerDb {
    pub(crate) async fn device_command(
        &self,
        user: u64,
        action: Action,
        now: i64,
    ) -> Result<Outcome> {
        let observation = matches!(action, Action::Observe(..));
        let _guard = if observation {
            None
        } else {
            order().await.map_err(failure)?
        };
        let regional = super::enabled();
        let request = Command {
            user: i64::try_from(user).map_err(failure)?,
            action,
            now,
        };
        let (result, change) = if let Some(view) = self.session_reader.get() {
            let link = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            command::remote(&link, &request, regional).await
        } else {
            command::execute(self.pool(), &request, regional).await
        }
        .map_err(failure)?;
        if let Some(change) = change {
            Image::Device(Box::new(change))
                .submit_projected()
                .await
                .map_err(failure)?;
        }
        Ok(result)
    }
}
