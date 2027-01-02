//! One active device row anchors each list. A missing device yields no rows,
//! while an active device with no contacts yields a single null peer.
use anyhow::{ensure, Result};
use privchat_internal::{client_rpc::RPCMessageResponse as Reply, Binding};
use privchat_protocol::{
    rpc::{
        account::search::SearchedUser,
        contact::friend::{FriendPendingItem, FriendPendingResponse},
        BlacklistListRequest,
    },
    ErrorCode,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const PENDING:&str="SELECT /* bound pending */ f.user_id,f.request_message,f.created_at,u.user_id,u.username,u.display_name,u.avatar_url,u.user_type
 FROM public.privchat_devices d LEFT JOIN public.privchat_friendships f ON f.friend_id=d.user_id AND f.status=0
 LEFT JOIN public.privchat_users u ON u.user_id=f.user_id AND u.sync_version>0
 WHERE d.user_id=$1 AND d.device_id=$2 AND d.session_version=$3 AND d.session_state=0
 ORDER BY f.updated_at DESC,f.user_id LIMIT 1025";
const BLOCKS: &str = "SELECT /* bound blocks */ b.blocked_user_id,b.reason,b.created_at
 FROM public.privchat_devices d LEFT JOIN public.privchat_blacklist b ON b.user_id=d.user_id
 WHERE d.user_id=$1 AND d.device_id=$2 AND d.session_version=$3 AND d.session_state=0
 ORDER BY b.created_at DESC,b.blocked_user_id LIMIT 1025";

pub(crate) async fn verify(pool: &PgPool) -> Result<()> {
    for sql in [PENDING, BLOCKS] {
        sqlx::query(sql)
            .bind(0i64)
            .bind(Uuid::nil())
            .bind(0i64)
            .fetch_optional(pool)
            .await?;
    }
    Ok(())
}

fn oversized() -> Result<Vec<u8>> {
    Reply::error(
        ErrorCode::PayloadTooLarge.code() as i32,
        "contact list exceeds direct response limit".into(),
    )
    .encode()
}
fn encode(value: Value) -> Result<Vec<u8>> {
    let bytes = Reply::success(value).encode()?;
    if bytes.len() > 65536 {
        return oversized();
    }
    Ok(bytes)
}

type PendingRow = (
    Option<i64>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i16>,
);
type BlockRow = (Option<i64>, Option<String>, Option<i64>);

pub(crate) async fn bound(
    pool: &PgPool,
    b: &Binding,
    pending: bool,
    body: Value,
) -> Result<Vec<u8>> {
    let user = i64::try_from(b.user)?;
    let device = Uuid::parse_str(&b.device)?;
    let version = i64::try_from(b.epoch)?;
    if pending {
        let rows = sqlx::query_as::<_, PendingRow>(PENDING)
            .bind(user)
            .bind(device)
            .bind(version)
            .fetch_all(pool)
            .await?;
        ensure!(!rows.is_empty(), "inactive device");
        if rows.len() > 1024 {
            return oversized();
        }
        let mut requests = Vec::with_capacity(rows.len());
        for (id, message, time, profile, name, nick, avatar_url, kind) in rows {
            let Some(id) = id else { continue };
            let from_user_id = u64::try_from(id)?;
            let user = SearchedUser {
                user_id: from_user_id,
                username: if profile.is_none() {
                    format!("user{id}")
                } else {
                    name.unwrap_or_default()
                },
                nickname: nick.unwrap_or_default(),
                avatar_url,
                user_type: kind.unwrap_or_default(),
                search_session_id: 0,
                is_friend: false,
                can_send_message: false,
                is_follow: false,
            };
            requests.push(FriendPendingItem {
                from_user_id,
                user,
                message,
                created_at: time.unwrap_or_default().max(0) as u64,
            });
        }
        encode(serde_json::to_value(FriendPendingResponse {
            total: requests.len(),
            requests,
        })?)
    } else {
        if let Err(e) = serde_json::from_value::<BlacklistListRequest>(body) {
            return Reply::error(
                ErrorCode::InvalidParams.code() as i32,
                format!("请求参数格式错误: {e}"),
            )
            .encode();
        }
        let rows = sqlx::query_as::<_, BlockRow>(BLOCKS)
            .bind(user)
            .bind(device)
            .bind(version)
            .fetch_all(pool)
            .await?;
        ensure!(!rows.is_empty(), "inactive device");
        if rows.len() > 1024 {
            return oversized();
        }
        let mut users = Vec::with_capacity(rows.len());
        for (peer, reason, time) in rows {
            let Some(peer) = peer else { continue };
            let blocked_at = time
                .and_then(chrono::DateTime::from_timestamp_millis)
                .ok_or_else(|| anyhow::anyhow!("invalid block timestamp"))?;
            users.push(json!({"user_id":user,"blocked_user_id":peer,"reason":reason,"blocked_at":blocked_at}));
        }
        encode(json!({"success":true,"users":users}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_oversized_encoded_reply() {
        assert_eq!(
            encode(json!({"users":["x".repeat(65536)]})).unwrap(),
            oversized().unwrap()
        );
    }
}
