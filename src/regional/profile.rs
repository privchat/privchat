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
        let version: Option<i64> = sqlx::query_scalar(
            "UPDATE privchat_groups g SET name=$2,description=$3,updated_at=$4,sync_version=$5
 WHERE g.group_id=$1 AND g.status=0 AND g.name=$6 AND g.description IS NOT DISTINCT FROM $7
 AND EXISTS (SELECT 1 FROM privchat_group_members m WHERE m.group_id=g.group_id
 AND m.user_id=$8 AND m.left_at IS NULL AND m.role IN (0,1)) RETURNING g.sync_version",
        )
        .bind(self.channel)
        .bind(&self.name)
        .bind(&self.description)
        .bind(self.updated_at)
        .bind(self.sync_version)
        .bind(&self.previous_name)
        .bind(&self.previous_description)
        .bind(self.operator)
        .fetch_optional(&mut **tx)
        .await?;
        ensure!(
            version == Some(self.sync_version),
            "group profile predecessor or version mismatch"
        );
        if let Some(Image::V1(event)) = self.notice.as_deref() {
            persist_event(event, tx).await?;
        }
        Ok(())
    }
}
