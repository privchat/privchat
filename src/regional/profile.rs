//! Description edits have no timeline position. A rename carries its original
//! system message and outbox in the same replicated command and transaction.
use super::*;

#[derive(Serialize, Deserialize)]
pub struct GroupProfile {
    pub channel: i64,
    pub(crate) operator: i64,
    pub(crate) previous_name: String,
    pub(crate) previous_description: Option<String>,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) updated_at: i64,
    pub(crate) sync_version: i64,
    pub(crate) notice: Option<Box<Image>>,
}
impl GroupProfile {
    pub(super) fn position(&self) -> Option<(i64, i64)> {
        match self.notice.as_deref() {
            Some(i @ Image::V1(_)) => i.position(),
            _ => None,
        }
    }
    pub(super) fn validate(&self) -> Result<()> {
        let renamed = self.name != self.previous_name;
        ensure!(
            self.channel > 0
                && self.operator > 0
                && self.updated_at > 0
                && self.sync_version > 0
                && (renamed || self.description != self.previous_description),
            "invalid group profile change"
        );
        ensure!(
            renamed == self.notice.is_some(),
            "missing or unexpected group notice"
        );
        if let Some(image) = self.notice.as_deref() {
            let Image::V1(event) = image else {
                anyhow::bail!("unexpected group notice type")
            };
            ensure!(
                event.rename.is_none()
                    && event.revoke.is_none()
                    && event.commit["channel_id"].as_i64() == Some(self.channel),
                "invalid group notice"
            );
            image.validate()?;
        }
        Ok(())
    }
    pub(super) async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        privchat_logic::profile::ProfileUpdate {
            channel: self.channel,
            operator: self.operator,
            previous_name: self.previous_name.as_str(),
            previous_description: self.previous_description.as_deref(),
            name: self.name.as_str(),
            description: self.description.as_deref(),
            updated_at: self.updated_at,
            sync_version: self.sync_version,
        }
        .persist(tx)
        .await?;
        if let Some(Image::V1(event)) = self.notice.as_deref() {
            persist_event(event, tx).await?;
        }
        Ok(())
    }
}
