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
