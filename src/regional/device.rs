use super::{failure, order, Image, SubmitImage};
use crate::error::Result;
use privchat_logic::identity::device::command::{Action, Command, Outcome};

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
        let trace = crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4);
        let (result, change) = self
            .sessions
            .device(&request, regional, trace)
            .await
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
