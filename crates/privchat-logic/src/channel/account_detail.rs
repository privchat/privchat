//! Account detail is a viewer-specific projection. Never cache it as a full profile.
use super::entities::Reads;
use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use privchat_internal::moderation::AccountDetailQuery;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Access {
    pub owner_assistant: bool,
    pub friend: bool,
    pub blocked: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Profile {
    pub username: String,
    pub nickname: String,
    pub avatar_url: Option<String>,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub user_type: i16,
    pub sync_version: i64,
    pub followed: bool,
    pub can_send: bool,
}

type Reply = Option<(Access, Option<Profile>)>;

fn check(q: AccountDetailQuery, value: &Reply) -> Result<()> {
    let Some((access, profile)) = value else {
        return Ok(());
    };
    let peer = q.viewer != q.target;
    ensure!(
        !access.owner_assistant || (peer && q.origin != 0),
        "invalid assistant source"
    );
    ensure!(
        profile.is_some() == (q.mode != 0),
        "unexpected detail projection"
    );
    if let Some(p) = profile {
        ensure!(
            !access.blocked || !p.can_send,
            "blocked profile may not send"
        );
        ensure!(
            p.sync_version > 0 && (!p.followed || p.user_type == 2),
            "invalid detail fields"
        );
        ensure!(
            !peer || (p.phone.is_none() && p.email.is_none()),
            "private peer fields"
        );
        ensure!(
            (q.mode == 2 && (!peer || p.user_type != 3)) || p.username.is_empty(),
            "unexpected username"
        );
        ensure!(
            (peer && p.user_type == 3) == access.owner_assistant,
            "invalid assistant projection"
        );
    }
    Ok(())
}

async fn load(pool: &PgPool, q: AccountDetailQuery) -> Result<Reply> {
    q.check()?;
    #[derive(sqlx::FromRow)]
    struct Row {
        owner_assistant: bool,
        friend: bool,
        blocked: bool,
        privacy: Option<serde_json::Value>,
        followed: bool,
        username: Option<String>,
        nickname: Option<String>,
        avatar_url: Option<String>,
        phone: Option<String>,
        email: Option<String>,
        user_type: i16,
        sync_version: i64,
    }
    // The second read checks reachability again in the same statement as the
    // fields. The caller also compares the relationship to the access decision.
    static SQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let sql = SQL.get_or_init(|| format!(r#"SELECT /* account detail */
        a.owner_assistant, a.friend, a.blocked, a.user_type, a.sync_version,
        CASE WHEN $5<>0 AND NOT (a.friend OR a.owner_assistant OR a.blocked)
            THEN a.privacy_settings END AS privacy,
        CASE WHEN $5=2 AND ($1=$2 OR a.user_type<>3) THEN a.username END AS username,
        CASE WHEN $5<>0 THEN a.display_name END AS nickname,
        CASE WHEN $5<>0 THEN a.avatar_url END AS avatar_url,
        CASE WHEN $5<>0 AND $1=$2 THEN a.phone END AS phone,
        CASE WHEN $5<>0 AND $1=$2 THEN a.email END AS email,
        $5<>0 AND a.user_type=2 AND EXISTS(SELECT 1 FROM privchat_bot_follow
            WHERE user_id=$1 AND bot_user_id=$2 AND status=1) AS followed
        FROM (
            SELECT COALESCE(t.user_type,0)::smallint AS user_type, t.sync_version, t.username,t.display_name,t.avatar_url,t.phone,t.email,t.privacy_settings,
                EXISTS(SELECT 1 FROM privchat_blacklist WHERE
                    (user_id,blocked_user_id) IN (($1,$2),($2,$1))) AS blocked,
                EXISTS(SELECT 1 FROM privchat_friendships WHERE status=1 AND
                    ((user_id=$1 AND friend_id=$2) OR (user_id=$2 AND friend_id=$1))) AS friend,
                t.user_type IS NOT DISTINCT FROM 3 AND EXISTS(
                    SELECT 1 FROM ({}) owned WHERE
                    ($4::bigint>0 AND owned.channel_id=$4) OR
                    ($4=-1 AND EXISTS(SELECT 1 FROM privchat_friendships
                        WHERE user_id=$1 AND friend_id=$2 AND status=1))) AS owner_assistant
            FROM privchat_users t WHERE t.user_id=$2
        ) a
        WHERE $1=$2 OR a.user_type<>3 OR a.owner_assistant"#,
        crate::identity::system_sender::OWNER_SQL));
    let row = sqlx::query_as::<_, Row>(sql)
        .bind(q.viewer)
        .bind(q.target)
        .bind(crate::relationship::SOURCE)
        .bind(q.origin)
        .bind(i32::from(q.mode))
        .fetch_optional(pool)
        .await?;
    let result = row
        .map(|r| -> Result<_> {
            let can_send = !r.blocked
                && (r.friend
                    || r.owner_assistant
                    || crate::privacy::UserPrivacySettings::from_stored(
                        q.target as u64,
                        r.privacy,
                    )?
                    .allow_receive_message_from_non_friend);
            Ok((
                Access {
                    owner_assistant: r.owner_assistant,
                    friend: r.friend,
                    blocked: r.blocked,
                },
                (q.mode != 0).then_some(Profile {
                    username: r.username.unwrap_or_default(),
                    nickname: r.nickname.unwrap_or_default(),
                    avatar_url: r.avatar_url,
                    phone: r.phone,
                    email: r.email,
                    user_type: r.user_type,
                    sync_version: r.sync_version,
                    followed: r.followed,
                    can_send,
                }),
            ))
        })
        .transpose()?;
    check(q, &result)?;
    Ok(result)
}

#[cfg(feature = "directory-link")]
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(64 * 1024)
        .reject_trailing_bytes()
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, q: AccountDetailQuery) -> Result<Vec<u8>> {
    Ok(codec().serialize(&(q, load(pool, q).await?))?)
}

impl Reads<'_> {
    async fn detail_query(&self, q: AccountDetailQuery) -> Result<Reply> {
        q.check()?;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            let data = remote.account_detail(q).await?;
            ensure!(data.len() <= 64 * 1024, "oversized detail response");
            let (echo, reply): (AccountDetailQuery, Reply) = codec().deserialize(&data)?;
            ensure!(echo == q, "detail request mismatch");
            check(q, &reply)?;
            return Ok(reply);
        }
        load(self.pool()?, q).await
    }

    pub async fn detail_access(&self, q: AccountDetailQuery) -> Result<Option<Access>> {
        ensure!(q.mode == 0, "expected detail probe");
        Ok(self.detail_query(q).await?.map(|(access, _)| access))
    }

    pub async fn authorized_detail(
        &self,
        mut q: AccountDetailQuery,
        access: Access,
        username: bool,
    ) -> Result<Option<Profile>> {
        q.mode = if username { 2 } else { 1 };
        let Some((actual, p)) = self.detail_query(q).await? else {
            return Ok(None);
        };
        ensure!(actual == access, "detail access changed");
        Ok(p)
    }
}

#[test]
fn detail_rejects_private_peer_fields_and_unrequested_profiles() {
    let q = AccountDetailQuery {
        viewer: 1,
        target: 2,
        origin: 0,
        mode: 1,
    };
    let access = Access {
        owner_assistant: false,
        friend: false,
        blocked: false,
    };
    let profile = || Profile {
        username: String::new(),
        nickname: String::new(),
        avatar_url: None,
        phone: None,
        email: None,
        user_type: 0,
        sync_version: 1,
        followed: false,
        can_send: true,
    };
    let reply = |p| Some((access, Some(p)));
    assert!(check(q, &reply(profile())).is_ok());
    assert!(check(AccountDetailQuery { mode: 0, ..q }, &reply(profile())).is_err());
    assert!(check(
        q,
        &reply(Profile {
            email: Some("x".into()),
            ..profile()
        })
    )
    .is_err());
    assert!(check(
        q,
        &reply(Profile {
            phone: Some("x".into()),
            ..profile()
        })
    )
    .is_err());
    assert!(check(
        q,
        &reply(Profile {
            username: "hidden".into(),
            ..profile()
        })
    )
    .is_err());
    assert!(check(
        q,
        &reply(Profile {
            user_type: 3,
            ..profile()
        })
    )
    .is_err());
}
