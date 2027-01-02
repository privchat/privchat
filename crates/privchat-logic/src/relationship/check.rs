//! Directional contact RPCs. The body can only select the peer.
use privchat_internal::Binding;
use privchat_protocol::rpc::{contact::friend::FriendCheckRequest, BlacklistCheckRequest};
use serde_json::{json, Value};

#[derive(Clone, Copy)]
pub enum Check {
    Friend,
    Blocked,
}

impl Check {
    pub fn target(self, body: Value) -> Result<u64, String> {
        let target = match self {
            Self::Friend => serde_json::from_value::<FriendCheckRequest>(body).map(|r| r.friend_id),
            Self::Blocked => {
                serde_json::from_value::<BlacklistCheckRequest>(body).map(|r| r.target_user_id)
            }
        }
        .map_err(|e| format!("请求参数格式错误: {e}"))?;
        if !(1..=i64::MAX as u64).contains(&target) {
            return Err("无效的联系人编号".into());
        }
        Ok(target)
    }

    pub fn response(self, user: u64, peer: u64, value: bool) -> Value {
        match self {
            Self::Friend => json!({"user_id": user, "friend_id": peer, "is_friend": value}),
            Self::Blocked => json!({"success":true, "blocked": value}),
        }
    }

    pub async fn bound(
        self,
        pool: &sqlx::PgPool,
        binding: &Binding,
        peer: u64,
    ) -> anyhow::Result<Value> {
        // An inactive device yields no row. Only an active device may receive false.
        let query = match self {
            Self::Friend => FRIEND,
            Self::Blocked => BLOCKED,
        };
        let value: bool = sqlx::query_scalar(query)
            .bind(i64::try_from(binding.user)?)
            .bind(i64::try_from(peer)?)
            .bind(uuid::Uuid::parse_str(&binding.device)?)
            .bind(i64::try_from(binding.epoch)?)
            .fetch_one(pool)
            .await?;
        Ok(self.response(binding.user, peer, value))
    }
}

macro_rules! bound_query {
    ($condition:literal) => {
        concat!(
            "SELECT /* bound contact */ EXISTS(SELECT 1 FROM ",
            $condition,
            ")
            FROM public.privchat_devices WHERE user_id=$1 AND device_id=$3
            AND session_version=$4 AND session_state=0"
        )
    };
}

const FRIEND: &str = bound_query!(
    "public.privchat_friendships WHERE status=1 AND (user_id,friend_id) IN (($1,$2),($2,$1))"
);
const BLOCKED: &str =
    bound_query!("public.privchat_blacklist WHERE user_id=$1 AND blocked_user_id=$2");

pub(crate) async fn verify(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    for query in [FRIEND, BLOCKED] {
        sqlx::query(query)
            .bind(0i64)
            .bind(0i64)
            .bind(uuid::Uuid::nil())
            .bind(0i64)
            .fetch_optional(pool)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bodies_only_select_a_positive_peer() {
        for (check, key) in [
            (Check::Friend, "friend_id"),
            (Check::Blocked, "target_user_id"),
        ] {
            for id in [0, u64::MAX] {
                assert!(check.target(json!({"user_id":1, (key):id})).is_err());
            }
            assert_eq!(check.target(json!({"user_id":1,(key):2})).unwrap(), 2);
        }
        assert_eq!(
            Check::Friend.response(3, 2, true),
            json!({"user_id":3,"friend_id":2,"is_friend":true})
        );
        assert_eq!(
            Check::Blocked.response(3, 2, false),
            json!({"success":true,"blocked":false})
        );
    }
}
