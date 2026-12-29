//! Compare and update the group profile in the caller's timeline transaction.
use anyhow::{ensure, Result};
use sqlx::{Postgres, Transaction};

pub struct ProfileUpdate<'a> {
    pub channel: i64,
    pub operator: i64,
    pub previous_name: &'a str,
    pub previous_description: Option<&'a str>,
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub updated_at: i64,
    pub sync_version: i64,
}

impl ProfileUpdate<'_> {
    pub async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        let version: Option<i64> = sqlx::query_scalar(
            "UPDATE privchat_groups g SET name=$2,description=$3,updated_at=$4,sync_version=$5
 WHERE g.group_id=$1 AND g.status=0 AND g.name=$6 AND g.description IS NOT DISTINCT FROM $7
 AND EXISTS (SELECT 1 FROM privchat_group_members m WHERE m.group_id=g.group_id
 AND m.user_id=$8 AND m.left_at IS NULL AND m.role IN (0,1)) RETURNING g.sync_version",
        )
        .bind(self.channel)
        .bind(self.name)
        .bind(self.description)
        .bind(self.updated_at)
        .bind(self.sync_version)
        .bind(self.previous_name)
        .bind(self.previous_description)
        .bind(self.operator)
        .fetch_optional(&mut **tx)
        .await?;
        ensure!(
            version == Some(self.sync_version),
            "group profile predecessor or version mismatch"
        );
        Ok(())
    }
}
