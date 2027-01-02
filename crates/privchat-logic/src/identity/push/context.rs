use super::{preference::PushPreference, PUSH_PREFERENCE_KEY};
use anyhow::{ensure, Result};
use sqlx::PgPool;

/// 生成推送时需要的收件人侧状态快照。
#[derive(Debug, Clone, Copy)]
pub struct PushContext {
    pub muted: bool,
    pub unread_total: i64,
    pub show_preview: bool,
    pub global_mute: bool,
}

impl Default for PushContext {
    fn default() -> Self {
        let preference = PushPreference::default();
        Self {
            muted: false,
            unread_total: 0,
            show_preview: preference.show_preview,
            global_mute: preference.global_mute,
        }
    }
}

pub(super) const ENABLED: &str = "SELECT COUNT(*) > 0 AND COUNT(*) = COUNT(*) FILTER (WHERE apns_armed)
        FROM privchat_user_devices WHERE user_id=$1";

async fn enabled(pool: &PgPool, user: i64) -> Result<bool> {
    Ok(sqlx::query_scalar(ENABLED)
    .bind(user)
    .fetch_one(pool)
    .await?)
}

async fn snapshot(pool: &PgPool, user: i64, channel: i64) -> Result<PushContext> {
    let (muted,unread_total,value):(Option<bool>,i64,Option<serde_json::Value>)=sqlx::query_as(
        "SELECT (SELECT is_muted FROM privchat_user_channels WHERE user_id=$1 AND channel_id=$2),
        (SELECT COALESCE(SUM(unread_count),0)::bigint FROM privchat_user_channels
         WHERE user_id=$1 AND unread_count>0),
        (SELECT value_json FROM privchat_user_settings WHERE user_id=$1 AND setting_key=$3)")
        .bind(user).bind(channel).bind(PUSH_PREFERENCE_KEY).fetch_one(pool).await?;
    let p = PushPreference::from_json(value.as_ref());
    Ok(PushContext {
        muted: muted.unwrap_or(false),
        unread_total,
        show_preview: p.show_preview,
        global_mute: p.global_mute,
    })
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, q: &[u8]) -> Result<Vec<u8>> {
    ensure!(matches!(q.len(), 8 | 16), "invalid push read");
    let user = i64::from_be_bytes(q[..8].try_into()?);
    ensure!(user > 0, "invalid push user");
    let mut reply = q.to_vec();
    if q.len() == 8 {
        reply.push(u8::from(enabled(pool, user).await?));
    } else {
        let channel = i64::from_be_bytes(q[8..].try_into()?);
        ensure!(channel >= 0, "invalid push channel");
        let p = snapshot(pool, user, channel).await?;
        reply
            .push(u8::from(p.show_preview) | u8::from(p.global_mute) << 1 | u8::from(p.muted) << 2);
        reply.extend(p.unread_total.to_be_bytes());
    }
    Ok(reply)
}

impl crate::channel::entities::Reads<'_> {
    pub async fn push_context(&self, user: u64, channel: u64) -> Result<PushContext> {
        let (user, channel) = (i64::try_from(user)?, i64::try_from(channel)?);
        ensure!(user > 0, "invalid push user");
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            let mut q = [0; 16];
            q[..8].copy_from_slice(&user.to_be_bytes());
            q[8..].copy_from_slice(&channel.to_be_bytes());
            let reply = remote.push_read(&q).await?;
            let bits = reply[16];
            let unread_total = i64::from_be_bytes(reply[17..].try_into()?);
            ensure!(bits < 8 && unread_total >= 0, "invalid push context");
            return Ok(PushContext {
                muted: bits & 4 != 0,
                global_mute: bits & 2 != 0,
                show_preview: bits & 1 != 0,
                unread_total,
            });
        }
        snapshot(self.pool()?, user, channel).await
    }

    pub async fn push_enabled(&self, user: u64) -> Result<bool> {
        let user = i64::try_from(user)?;
        ensure!(user > 0, "invalid push user");
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            let reply = remote.push_read(&user.to_be_bytes()).await?;
            ensure!(reply[8] <= 1, "invalid push status");
            return Ok(reply[8] == 1);
        }
        enabled(self.pool()?, user).await
    }
}
