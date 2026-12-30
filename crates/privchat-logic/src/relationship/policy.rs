//! Direction is relative to the caller. All flags come from one PostgreSQL snapshot.
use anyhow::{ensure, Result};
use sqlx::PgPool;

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct Policy {
    pub outgoing: bool,
    pub incoming: bool,
    pub friends: bool,
    pub removed: bool,
    pub pending_in: bool,
}

pub async fn load(pool: &PgPool, a: i64, b: i64) -> Result<Policy> {
    ensure!(a > 0 && b > 0, "invalid policy subject");
    Ok(sqlx::query_as(
        "SELECT /* relationship policy */
        EXISTS(SELECT FROM privchat_blacklist WHERE user_id=$1 AND blocked_user_id=$2) AS outgoing,
        EXISTS(SELECT FROM privchat_blacklist WHERE user_id=$2 AND blocked_user_id=$1) AS incoming,
        COALESCE(bool_or(status=1),false) AS friends,
        COALESCE(bool_or(status=2),false) AS removed,
        COALESCE(bool_or(status=0 AND user_id=$2),false) AS pending_in
        FROM privchat_friendships
        WHERE (user_id,friend_id) IN (($1,$2),($2,$1))",
    )
    .bind(a)
    .bind(b)
    .fetch_one(pool)
    .await?)
}

#[cfg(feature = "directory-link")]
impl Policy {
    pub(crate) fn encode(self, a: i64, b: i64) -> Vec<u8> {
        let mut data = Vec::with_capacity(17);
        data.extend_from_slice(&a.to_be_bytes());
        data.extend_from_slice(&b.to_be_bytes());
        data.push(
            self.outgoing as u8
                | (self.incoming as u8) << 1
                | (self.friends as u8) << 2
                | (self.removed as u8) << 3
                | (self.pending_in as u8) << 4,
        );
        data
    }
    pub fn decode(data: &[u8], a: i64, b: i64) -> Result<Self> {
        ensure!(
            data.len() == 17
                && data[..8] == a.to_be_bytes()
                && data[8..16] == b.to_be_bytes()
                && data[16] < 32,
            "invalid relationship policy response"
        );
        let flags = data[16];
        Ok(Self {
            outgoing: flags & 1 != 0,
            incoming: flags & 2 != 0,
            friends: flags & 4 != 0,
            removed: flags & 8 != 0,
            pending_in: flags & 16 != 0,
        })
    }
}
