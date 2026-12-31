//! Direction is relative to the caller. All flags come from one PostgreSQL snapshot.
use anyhow::{ensure, Result};
use sqlx::{FromRow, PgPool, Row};

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct Policy {
    pub outgoing: bool,
    pub incoming: bool,
    pub friends: bool,
    pub removed: bool,
    pub pending_in: bool,
    pub assistant: bool,
    pub authorized: bool,
    #[sqlx(skip)]
    pub allow_stranger: bool,
}

macro_rules! policy_sql {
    ($marker:literal, $extra:literal) => {
        concat!("SELECT /* relationship ", $marker, " */
        EXISTS(SELECT FROM privchat_blacklist WHERE user_id=$1 AND blocked_user_id=$2) AS outgoing,
        EXISTS(SELECT FROM privchat_blacklist WHERE user_id=$2 AND blocked_user_id=$1) AS incoming,
        COALESCE(bool_or(status=1),false) AS friends,
        COALESCE(bool_or(status=2),false) AS removed,
        COALESCE(bool_or(status=0 AND user_id=$2),false) AS pending_in, ", $extra, "
        FROM privchat_friendships
        WHERE (user_id,friend_id) IN (($1,$2),($2,$1))")
    };
}

pub async fn load(pool: &PgPool, a: i64, b: i64, channel: Option<i64>) -> Result<Policy> {
    ensure!(a > 0 && b > 0, "invalid policy subject");
    if let Some(id) = channel {
        ensure!(id > 0 && a != b, "invalid direct channel");
        // Same ownership predicates as identity::system_sender::OWNER_SQL, in
        // either direction. Ordinary friends cannot bypass an assistant binding.
        let row = sqlx::query(concat!(
            "SELECT /* relationship direct policy */ p.*,
               CASE WHEN NOT (p.assistant OR p.incoming OR p.outgoing OR p.friends OR p.removed)
                    THEN (SELECT privacy_settings FROM privchat_users WHERE user_id=$2)
               END AS settings FROM (",
            policy_sql!(
                "direct binding",
                "
          EXISTS(SELECT FROM privchat_users WHERE user_id IN ($1,$2) AND user_type=3) AS assistant,
          EXISTS(SELECT FROM privchat_channels c
            JOIN privchat_users o ON o.user_id IN ($1,$2) AND o.user_type=0 AND o.status=0
            JOIN privchat_users a ON a.user_id IN ($1,$2) AND a.user_type=3 AND a.status=0
            WHERE c.channel_id=$3 AND c.channel_type=0 AND c.create_source=$4
              AND c.create_source_id=o.user_id::text
              AND (c.direct_user1_id,c.direct_user2_id) IN (($1,$2),($2,$1))) AS authorized"
            ),
            ") AS p"
        ))
        .bind(a)
        .bind(b)
        .bind(id)
        .bind(super::SOURCE)
        .fetch_one(pool)
        .await?;
        let mut policy = Policy::from_row(&row)?;
        if policy.needs_privacy() {
            // Missing users and SQL NULL must not inherit a permissive default.
            let value: serde_json::Value = row.try_get("settings")?;
            policy.allow_stranger =
                crate::privacy::UserPrivacySettings::from_stored(b as u64, Some(value))?
                    .allow_receive_message_from_non_friend;
        }
        Ok(policy)
    } else {
        Ok(sqlx::query_as(policy_sql!(
            "policy",
            "false AS assistant, false AS authorized"
        ))
        .bind(a)
        .bind(b)
        .fetch_one(pool)
        .await?)
    }
}

impl Policy {
    fn needs_privacy(&self) -> bool {
        !(self.assistant || self.incoming || self.outgoing || self.friends || self.removed)
    }
}

#[cfg(feature = "directory-link")]
impl Policy {
    pub(crate) fn encode(self, a: i64, b: i64, channel: Option<i64>) -> Vec<u8> {
        let mut data = Vec::with_capacity(if channel.is_some() { 26 } else { 17 });
        data.extend_from_slice(&a.to_be_bytes());
        data.extend_from_slice(&b.to_be_bytes());
        data.push(
            self.outgoing as u8
                | (self.incoming as u8) << 1
                | (self.friends as u8) << 2
                | (self.removed as u8) << 3
                | (self.pending_in as u8) << 4
                | (self.assistant as u8) << 5
                | (self.authorized as u8) << 6,
        );
        if let Some(id) = channel {
            data.extend_from_slice(&id.to_be_bytes());
            data.push(self.allow_stranger as u8);
        }
        data
    }
    pub fn decode(data: &[u8], a: i64, b: i64, channel: Option<i64>) -> Result<Self> {
        ensure!(
            data.len() >= 17
                && data[..8] == a.to_be_bytes()
                && data[8..16] == b.to_be_bytes()
                && match channel {
                    None => data.len() == 17 && data[16] < 32,
                    Some(id) =>
                        id > 0
                            && data.len() == 26
                            && data[17..25] == id.to_be_bytes()
                            && data[25] <= 1
                            && data[16] < 128
                            && data[16] & 96 != 64,
                },
            "invalid relationship policy response"
        );
        let flags = data[16];
        let policy = Self {
            outgoing: flags & 1 != 0,
            incoming: flags & 2 != 0,
            friends: flags & 4 != 0,
            removed: flags & 8 != 0,
            pending_in: flags & 16 != 0,
            assistant: flags & 32 != 0,
            authorized: flags & 64 != 0,
            allow_stranger: channel.is_some() && data[25] == 1,
        };
        ensure!(
            !policy.allow_stranger || policy.needs_privacy(),
            "unexpected stranger authorization"
        );
        Ok(policy)
    }
}

#[cfg(all(test, feature = "directory-link"))]
#[test]
fn direct_response_binds_sender_peer_channel_and_kind() -> Result<()> {
    let policy = Policy {
        outgoing: true,
        incoming: false,
        friends: true,
        removed: false,
        pending_in: false,
        assistant: true,
        authorized: true,
        allow_stranger: false,
    };
    let mut wire = policy.encode(1, 2, Some(3));
    assert_eq!(Policy::decode(&wire, 1, 2, Some(3))?, policy);
    assert!(Policy::decode(&wire, 2, 1, Some(3)).is_err());
    assert!(Policy::decode(&wire, 1, 2, Some(4)).is_err());
    assert!(Policy::decode(&wire, 1, 2, None).is_err());
    assert!(Policy::decode(&wire[..17], 1, 2, Some(3)).is_err());
    assert!(Policy::decode(&wire[..25], 1, 2, Some(3)).is_err());
    wire[25] = 1;
    assert!(Policy::decode(&wire, 1, 2, Some(3)).is_err());
    wire[16] = 0;
    assert!(Policy::decode(&wire, 1, 2, Some(3))?.allow_stranger);
    wire[25] = 2;
    assert!(Policy::decode(&wire, 1, 2, Some(3)).is_err());
    wire[25] = 0;
    wire[16] = 64;
    assert!(Policy::decode(&wire, 1, 2, Some(3)).is_err());
    wire[16] = 128;
    assert!(Policy::decode(&wire, 1, 2, Some(3)).is_err());
    Ok(())
}
