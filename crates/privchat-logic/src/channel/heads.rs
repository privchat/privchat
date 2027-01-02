//! Return only visible projected heads in one PostgreSQL statement.
pub async fn visible(
    pool: &sqlx::PgPool,
    ids: &[i64],
    user_id: i64,
) -> Result<std::collections::HashMap<i64, i64>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (i64, i64)>(
        "SELECT c.channel_id, COALESCE(p.current_pts, 0)
         FROM privchat_channels c LEFT JOIN privchat_channel_pts p USING(channel_id)
         WHERE c.channel_id=ANY($1) AND
         ((c.channel_type=0 AND $2 IN (c.direct_user1_id,c.direct_user2_id)) OR
         (c.channel_type=1 AND EXISTS(SELECT 1 FROM privchat_group_members m
          WHERE m.group_id=c.group_id AND m.user_id=$2 AND m.left_at IS NULL)))",
    )
    .bind(ids)
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

impl super::entities::Reads<'_> {
    /// Read all pages under the caller's membership guard. Never expose a
    /// partial map after a failed remote page, even if the first page succeeded.
    pub async fn visible_heads(
        &self,
        viewer: u64,
        ids: &[i64],
    ) -> anyhow::Result<std::collections::HashMap<i64, i64>> {
        let viewer = i64::try_from(viewer)?;
        anyhow::ensure!(viewer > 0, "invalid heads viewer");
        #[cfg(feature = "directory-link")]
        const PAGE: usize = privchat_internal::directory_link::moderation::MAX_HEADS;
        #[cfg(not(feature = "directory-link"))]
        const PAGE: usize = 2048;
        anyhow::ensure!(
            ids.first().is_none_or(|&id| id > 0) && ids.windows(2).all(|w| w[0] < w[1]),
            "invalid heads sequence"
        );
        // Reuse the first result map for single-channel and single-page
        // requests. A failure on any later page still drops the whole result.
        let mut heads: Option<std::collections::HashMap<i64, i64>> = None;
        for page in ids.chunks(PAGE) {
            #[cfg(feature = "directory-link")]
            let rows = if let Some(remote) = self.remote() {
                remote.visible_heads(viewer, page).await?
            } else {
                visible(self.pool()?, page, viewer).await?
            };
            #[cfg(not(feature = "directory-link"))]
            let rows = visible(self.pool()?, page, viewer).await?;
            match &mut heads {
                Some(previous) => previous.extend(rows),
                None => heads = Some(rows),
            }
        }
        Ok(heads.unwrap_or_default())
    }
}

/// For internal callers that have already selected the authorized channels.
/// Keep duplicates, input order and zero for a channel without a counter.
pub async fn current(pool: &sqlx::PgPool, channels: &[u64]) -> anyhow::Result<Vec<(u64, u64)>> {
    let mut result = Vec::with_capacity(channels.len());
    for page in channels.chunks(2048) {
        let ids = page
            .iter()
            .copied()
            .map(i64::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        let rows = sqlx::query_as::<_, (i64, i64)>(
            "SELECT c.channel_id, COALESCE(p.current_pts,0)
             FROM unnest($1::bigint[]) WITH ORDINALITY c(channel_id,ord)
             LEFT JOIN privchat_channel_pts p USING(channel_id) ORDER BY c.ord",
        )
        .bind(&ids)
        .fetch_all(pool)
        .await?;
        for (id, pts) in rows {
            result.push((u64::try_from(id)?, u64::try_from(pts)?));
        }
    }
    Ok(result)
}
