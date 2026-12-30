//! Single-writer Direct creation. Both user views commit with the pair.
use super::{CreateDirect, DirectPlan, DirectRow};
use anyhow::{ensure, Result};
use sqlx::{PgPool, Postgres, Transaction};

impl DirectRow {
    pub async fn open(
        pool: &PgPool,
        left: i64,
        right: i64,
        source: Option<&str>,
        source_id: Option<&str>,
    ) -> Result<(Self, bool)> {
        let mut tx = pool.begin().await?;
        let result = Self::open_in(&mut tx, left, right, source, source_id).await?;
        tx.commit().await?;
        Ok(result)
    }

    pub(crate) async fn open_in(
        tx: &mut Transaction<'_, Postgres>,
        left: i64,
        right: i64,
        source: Option<&str>,
        source_id: Option<&str>,
    ) -> Result<(Self, bool)> {
        ensure!(
            left > 0
                && left < right
                && source != Some(crate::relationship::SOURCE)
                && source.is_none_or(|s| s.chars().count() <= 64 && !s.contains('\0'))
                && source_id.is_none_or(|s| s.chars().count() <= 256 && !s.contains('\0')),
            "invalid Direct request"
        );
        // Keep the old repository's lock key during a standalone upgrade.
        let key = (left << 32) ^ (right & 0xffff_ffff);
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(key)
            .execute(&mut **tx)
            .await?;
        let allowed: bool = sqlx::query_scalar(
            "SELECT count(*)=2 FROM privchat_users
            WHERE user_id IN ($1,$2) AND user_type<>3",
        )
        .bind(left)
        .bind(right)
        .fetch_one(&mut **tx)
        .await?;
        ensure!(allowed, "Direct requires two ordinary or system accounts");
        let (id, created) = match CreateDirect::plan(tx, left, right, source, source_id).await? {
            DirectPlan::Existing(id) => (i64::try_from(id)?, false),
            DirectPlan::Repair(cmd) => {
                cmd.validate()?;
                cmd.insert_missing(tx).await?;
                (cmd.channel, false)
            }
            DirectPlan::New(cmd) => {
                cmd.validate()?;
                cmd.persist(tx).await?;
                (cmd.channel, true)
            }
        };
        let row = Self::read_from(&mut **tx, left, right, id).await?;
        Ok((row, created))
    }

    #[cfg(feature = "directory-link")]
    pub async fn open_remote(
        remote: &privchat_internal::directory_link::moderation::Remote<'_>,
        left: i64,
        right: i64,
        source: Option<&str>,
        source_id: Option<&str>,
    ) -> Result<(Self, bool)> {
        use bincode::Options;
        let data = remote.open_direct(left, right, source, source_id).await?;
        ensure!(
            matches!(data.first(), Some(1 | 2)) && data.len() <= 81,
            "invalid Direct write reply"
        );
        let row: Self = Self::codec().deserialize(&data[1..])?;
        row.check(left, right, row.channel_id)?;
        ensure!(row.sync_version > 0, "invalid Direct version");
        Ok((row, data[0] == 2))
    }
}
