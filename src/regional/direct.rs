//! Route by the assigned channel ID. The regional coordinator serializes
//! pair lookup through projection so reverse-direction retries reuse the ID.
use super::*;
use sqlx::PgPool;

#[derive(Clone, Serialize, Deserialize)]
pub struct CreateDirect {
    pub channel: i64,
    left: i64,
    right: i64,
    source: Option<String>,
    source_id: Option<String>,
    created: i64,
    versions: [i64; 3],
}

impl CreateDirect {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.channel > 0
                && self.left > 0
                && self.left < self.right
                && self.created > 0
                && self.versions[0] > 0
                && self.versions.windows(2).all(|w| w[0] < w[1])
                && self.source.as_ref().is_none_or(|s| s.chars().count() <= 64)
                && self
                    .source_id
                    .as_ref()
                    .is_none_or(|s| s.chars().count() <= 256),
            "invalid direct channel"
        );
        Ok(())
    }

    pub(super) async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id,direct_user2_id,create_source,create_source_id,created_at,updated_at,sync_version)
            VALUES($1,0,$2,$3,$4,$5,$6,$6,$7)")
            .bind(self.channel).bind(self.left).bind(self.right).bind(&self.source).bind(&self.source_id)
            .bind(self.created).bind(self.versions[0]).execute(&mut **tx).await?;
        sqlx::query(
            "INSERT INTO privchat_channel_participants(channel_id,user_id,role,joined_at)
            VALUES($1,$2,2,$4),($1,$3,2,$4)",
        )
        .bind(self.channel)
        .bind(self.left)
        .bind(self.right)
        .bind(self.created)
        .execute(&mut **tx)
        .await?;
        sqlx::query("INSERT INTO privchat_user_channels(channel_id,user_id,unread_count,is_pinned,is_muted,updated_at,sync_version)
            VALUES($1,$2,0,false,false,$4,$5),($1,$3,0,false,false,$4,$6)")
            .bind(self.channel).bind(self.left).bind(self.right).bind(self.created)
            .bind(self.versions[1]).bind(self.versions[2]).execute(&mut **tx).await?;
        Ok(())
    }

    pub(crate) async fn get_or_create(
        pool: &PgPool,
        left: u64,
        right: u64,
        source: Option<&str>,
        source_id: Option<&str>,
    ) -> Result<(u64, bool)> {
        let left = i64::try_from(left)?;
        let right = i64::try_from(right)?;
        ensure!(left > 0 && left < right, "invalid direct pair");
        let _guard = order().await?;
        let mut tx = pool.begin().await?;
        let current:Option<i64>=sqlx::query_scalar("SELECT channel_id FROM privchat_channels WHERE channel_type=0
            AND LEAST(direct_user1_id,direct_user2_id)=$1 AND GREATEST(direct_user1_id,direct_user2_id)=$2")
            .bind(left).bind(right).fetch_optional(&mut *tx).await?;
        if let Some(id) = current {
            tx.rollback().await?;
            return Ok((id.try_into()?, false));
        }
        let (channel,a,b,c)=sqlx::query_as("SELECT nextval('privchat_channels_channel_id_seq'),
            nextval('privchat_channel_entity_sync_version_seq'),nextval('privchat_channel_entity_sync_version_seq'),
            nextval('privchat_channel_entity_sync_version_seq')").fetch_one(&mut *tx).await?;
        let image = Image::CreateDirect(Self {
            channel,
            left,
            right,
            source: source.map(str::to_owned),
            source_id: source_id.map(str::to_owned),
            created: chrono::Utc::now().timestamp_millis(),
            versions: [a, b, c],
        });
        image.persist(&mut tx).await?;
        tx.rollback().await?;
        image.submit_projected().await?;
        Ok((channel.try_into()?, true))
    }
}
