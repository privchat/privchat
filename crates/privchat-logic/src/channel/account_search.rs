//! Exact account search. Resolve the first matching source before applying
//! visibility, so a hidden match cannot fall through to a different user.
use super::entities::Reads;
use crate::privacy::{SearchType, UserPrivacySettings, PLATFORM_KEY_USERNAME_SEARCHABLE};
use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

#[derive(Serialize, Deserialize)]
pub struct Hit {
    pub id: u64,
    pub hit_by: Option<SearchType>,
    pub username: String,
    pub nickname: String,
    pub avatar_url: Option<String>,
    pub user_type: i16,
    pub friend: bool,
    pub followed: bool,
    pub can_send: bool,
}

fn check(viewer: i64, query: &str, result: Option<&Hit>) -> Result<()> {
    ensure!(
        viewer > 0
            && (1..=1024).contains(&query.len())
            && query.trim() == query
            && !query.contains('\0'),
        "invalid account search"
    );
    if let Some(hit) = result {
        ensure!(
            (1..=i64::MAX as u64).contains(&hit.id)
                && hit.user_type != 3
                && (!hit.followed || hit.user_type == 2),
            "invalid account hit"
        );
        match hit.hit_by {
            Some(SearchType::Username) => ensure!(
                query.to_lowercase() == hit.username.to_lowercase(),
                "wrong account name"
            ),
            None => ensure!(
                query.parse::<u64>().ok() == Some(hit.id),
                "wrong account ID"
            ),
            Some(SearchType::Email | SearchType::Phone) => (),
            _ => anyhow::bail!("invalid search source"),
        }
        ensure!(
            hit.friend || hit.hit_by == Some(SearchType::Username) || hit.username.is_empty(),
            "unrequested username"
        );
    }
    Ok(())
}

async fn load(pool: &PgPool, viewer: i64, query: &str) -> Result<Option<Hit>> {
    check(viewer, query, None)?;
    #[derive(sqlx::FromRow)]
    struct Row {
        user_id: i64,
        kind: i32,
        username: Option<String>,
        display_name: Option<String>,
        avatar_url: Option<String>,
        user_type: i16,
        privacy_settings: Option<serde_json::Value>,
        friend: bool,
        blocked: bool,
        followed: bool,
    }
    let uid = query
        .parse::<u64>()
        .ok()
        .and_then(|v| i64::try_from(v).ok())
        .filter(|v| *v > 0);
    let row=sqlx::query_as::<_,Row>(r#"SELECT /* account search */
        u.user_id,h.kind,u.username,u.display_name,u.avatar_url,COALESCE(u.user_type,0)::smallint AS user_type,
        u.privacy_settings,
        EXISTS(SELECT 1 FROM privchat_friendships WHERE status=1 AND
            (user_id,friend_id) IN (($1,u.user_id),(u.user_id,$1))) AS friend,
        EXISTS(SELECT 1 FROM privchat_blacklist WHERE
            (user_id,blocked_user_id) IN (($1,u.user_id),(u.user_id,$1))) AS blocked,
        EXISTS(SELECT 1 FROM privchat_bot_follow WHERE user_id=$1 AND bot_user_id=u.user_id AND status=1) AS followed
        FROM (
            SELECT user_id,1 AS kind FROM privchat_users WHERE LOWER(username)=LOWER($2)
                AND COALESCE((SELECT (value #>> '{}')::boolean FROM privchat_platform_settings WHERE key=$5),true)
            UNION ALL SELECT user_id,2 FROM privchat_users WHERE user_id=$3
            UNION ALL SELECT user_id,3 FROM privchat_users WHERE phone=$4
            UNION ALL SELECT user_id,4 FROM privchat_users WHERE LOWER(email)=LOWER($2)
            ORDER BY kind,user_id LIMIT 1
        ) h JOIN privchat_users u ON u.user_id=h.user_id WHERE u.user_type IS DISTINCT FROM 3"#)
        .bind(viewer).bind(query.to_lowercase()).bind(uid).bind(query).bind(PLATFORM_KEY_USERNAME_SEARCHABLE)
        .fetch_optional(pool).await?;
    let Some(r) = row else { return Ok(None) };
    let hit_by = match r.kind {
        1 => Some(SearchType::Username),
        2 => None,
        3 => Some(SearchType::Phone),
        4 => Some(SearchType::Email),
        _ => anyhow::bail!("invalid match"),
    };
    let id = u64::try_from(r.user_id)?;
    let settings = UserPrivacySettings::from_stored(id, r.privacy_settings)?;
    if !settings.allows_search(hit_by.unwrap_or(SearchType::Username)) {
        return Ok(None);
    }
    let hit = Hit {
        id,
        hit_by,
        username: if r.friend || r.kind == 1 {
            r.username.unwrap_or_default()
        } else {
            String::new()
        },
        nickname: r.display_name.unwrap_or_default(),
        avatar_url: r.avatar_url,
        user_type: r.user_type,
        friend: r.friend,
        followed: r.user_type == 2 && r.followed,
        can_send: !r.blocked && (r.friend || settings.allow_receive_message_from_non_friend),
    };
    check(viewer, query, Some(&hit))?;
    Ok(Some(hit))
}

#[cfg(feature = "directory-link")]
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(65536)
        .reject_trailing_bytes()
}
#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, viewer: i64, query: &str) -> Result<Vec<u8>> {
    Ok(codec().serialize(&(viewer, query, load(pool, viewer, query).await?))?)
}

impl Reads<'_> {
    pub async fn search(&self, viewer: u64, query: &str) -> Result<Option<Hit>> {
        let viewer = i64::try_from(viewer)?;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = &self.remote {
            check(viewer, query, None)?;
            let bytes = remote.account_search(viewer, query).await?;
            ensure!(bytes.len() <= 65536, "oversized search reply");
            let (who, key, hit): (i64, &str, Option<Hit>) = codec().deserialize(&bytes)?;
            ensure!(viewer == who && key == query, "mismatched search");
            check(viewer, query, hit.as_ref())?;
            return Ok(hit);
        }
        load(self.pool, viewer, query).await
    }
}
