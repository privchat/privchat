//! Keyset pages of projected memberships. Flag bits are hidden, pinned, muted.
use anyhow::{ensure, Result};
pub const PAGE: usize = 256;
pub async fn load(pool: &sqlx::PgPool, user: i64, after: i64) -> Result<Vec<(i64, u8)>> {
    ensure!(user > 0 && after >= 0, "invalid index cursor");
    let rows=sqlx::query_as::<_,(i64,bool,bool,bool)>("SELECT c.channel_id,COALESCE(u.is_hidden,false),COALESCE(u.is_pinned,false),COALESCE(u.is_muted,false)
FROM privchat_channel_participants p JOIN privchat_channels c ON c.channel_id=p.channel_id
LEFT JOIN privchat_user_channels u ON u.user_id=p.user_id AND u.channel_id=p.channel_id
WHERE p.user_id=$1 AND p.left_at IS NULL AND p.channel_id>$2 AND (
(c.channel_type=0 AND $1 IN (c.direct_user1_id,c.direct_user2_id)) OR
(c.channel_type=1 AND EXISTS(SELECT 1 FROM privchat_group_members m WHERE m.group_id=c.group_id AND m.user_id=$1 AND m.left_at IS NULL)))
ORDER BY c.channel_id LIMIT $3").bind(user).bind(after).bind(PAGE as i64).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|(id, h, p, m)| (id, h as u8 | (p as u8) << 1 | (m as u8) << 2))
        .collect())
}
#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &sqlx::PgPool, user: i64, after: i64) -> Result<Vec<u8>> {
    let rows = load(pool, user, after).await?;
    let mut out = vec![1];
    out.extend(user.to_be_bytes());
    out.extend(after.to_be_bytes());
    for (id, flags) in rows {
        out.extend(id.to_be_bytes());
        out.push(flags);
    }
    Ok(out)
}
#[cfg(feature = "directory-link")]
pub async fn remote(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    user: i64,
    after: i64,
) -> Result<Vec<(i64, u8)>> {
    let b = link.channel_index(user, after).await?;
    ensure!(
        b.len() >= 17
            && b.len() <= 17 + 9 * PAGE
            && (b.len() - 17) % 9 == 0
            && b[0] == 1
            && b[1..9] == user.to_be_bytes()
            && b[9..17] == after.to_be_bytes(),
        "invalid channel index reply"
    );
    let mut prev = after;
    let mut rows = Vec::new();
    for row in b[17..].chunks_exact(9) {
        let id = i64::from_be_bytes(row[..8].try_into()?);
        ensure!(id > prev && row[8] < 8, "invalid channel index entry");
        rows.push((id, row[8]));
        prev = id;
    }
    Ok(rows)
}

impl super::access::Request<'_> {
    pub async fn channel_index(&self, user: i64, after: i64) -> Result<Vec<(i64, u8)>> {
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.remote()? {
            let page = remote(link, user, after).await?;
            self.remote()?;
            return Ok(page);
        }
        load(self.pool()?, user, after).await
    }

    /// Reject a page set if the grant changed while hydrating channel snapshots.
    pub fn finish_index(&self) -> Result<()> {
        #[cfg(feature = "directory-link")]
        self.remote()?;
        Ok(())
    }
}
