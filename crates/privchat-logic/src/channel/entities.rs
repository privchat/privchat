//! Channel, group, roster and public profile entity pages. Include one extra row for has_more.
//! Hidden channels still sync. A deleted cursor restarts the since window.
use anyhow::{ensure, Result};
use bincode::Options;
use privchat_internal::moderation::EntityQuery;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

#[derive(Debug, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct ChannelSyncRow {
    pub channel_id: i64,
    pub channel_type: i16,
    pub direct_user1_id: Option<i64>,
    pub direct_user2_id: Option<i64>,
    pub group_id: Option<i64>,
    pub last_message_at: Option<i64>,
    pub group_name: Option<String>,
    pub group_avatar_url: Option<String>,
    pub peer_display_name: Option<String>,
    pub peer_username: Option<String>,
    pub peer_avatar_url: Option<String>,
    pub unread_count: i32,
    pub is_pinned: bool,
    pub is_muted: bool,
    pub sync_version: i64,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct GroupSyncRow {
    pub group_id: i64,
    pub name: String,
    pub description: Option<String>,
    pub avatar_url: Option<String>,
    pub owner_id: i64,
    pub member_count: i32,
    pub created_at: i64,
    pub updated_at: i64,
    pub sync_version: i64,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct GroupMemberSyncRow {
    pub group_id: i64,
    pub user_id: i64,
    pub role: i16,
    pub nickname: Option<String>,
    pub mute_until: Option<i64>,
    pub joined_at: i64,
    pub left_at: Option<i64>,
    pub updated_at: i64,
    pub sync_version: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Profile {
    pub user_id: i64,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub user_type: i16,
    pub status: i16,
    pub updated_at: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct UserSyncRow {
    pub sync_version: i64,
    // A private assistant hidden from this reader advances the cursor
    // without sending its identifier or profile to Msg.
    pub profile: Option<Profile>,
}

async fn profiles(pool: &PgPool, q: EntityQuery, limit: i64) -> Result<Vec<UserSyncRow>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        sync_version: i64,
        visible: bool,
        user_id: i64,
        username: Option<String>,
        display_name: Option<String>,
        avatar_url: Option<String>,
        user_type: i16,
        status: i16,
        updated_at: i64,
    }

    // One PostgreSQL snapshot for membership, ownership and public fields.
    // Scoped lookups retain the original self + requested user contract.
    let rows = sqlx::query_as::<_,Row>(r#"SELECT /* related profile page */ page.*,
        (page.user_id=$1 OR page.user_type<>3 OR EXISTS (
            SELECT 1 FROM privchat_channels c
            JOIN privchat_users o ON o.user_id=$1 AND o.user_type=0 AND o.status=0
            JOIN privchat_users a ON a.user_id=page.user_id AND a.user_type=3 AND a.status=0
            WHERE c.channel_type=0 AND c.create_source=$5
              AND c.create_source_id=($1::bigint)::text
              AND ((c.direct_user1_id=$1 AND c.direct_user2_id=page.user_id) OR
                   (c.direct_user2_id=$1 AND c.direct_user1_id=page.user_id))
        )) AS visible
    FROM (
        WITH mine AS (
            SELECT c.channel_type,c.direct_user1_id,c.direct_user2_id,c.group_id
            FROM privchat_channel_participants p
            JOIN privchat_channels c ON c.channel_id=p.channel_id
            WHERE $2::bigint=0 AND p.user_id=$1 AND p.left_at IS NULL
        ), related(id) AS (
            SELECT $1::bigint
            UNION SELECT $2::bigint WHERE $2>0
            UNION SELECT friend_id FROM privchat_friendships
                WHERE $2=0 AND user_id=$1 AND status=1
            UNION SELECT CASE WHEN direct_user1_id=$1 THEN direct_user2_id ELSE direct_user1_id END
                FROM mine WHERE channel_type=0 AND $1 IN (direct_user1_id,direct_user2_id)
            UNION SELECT m.user_id FROM mine c
                JOIN privchat_group_members own ON own.group_id=c.group_id AND own.user_id=$1 AND own.left_at IS NULL
                JOIN privchat_group_members m ON m.group_id=c.group_id AND m.left_at IS NULL
                WHERE c.channel_type=1
        )
        SELECT u.user_id,CASE WHEN u.user_id=$1 THEN u.username END AS username,
            u.display_name,u.avatar_url,COALESCE(u.user_type,0)::smallint AS user_type,
            COALESCE(u.status,0)::smallint AS status,u.updated_at,u.sync_version
        FROM related JOIN privchat_users u ON u.user_id=related.id
        WHERE u.sync_version>$3 ORDER BY u.sync_version,u.user_id LIMIT $4
    ) page ORDER BY page.sync_version,page.user_id"#)
        .bind(q.user).bind(q.scope).bind(q.since).bind(limit).bind(crate::relationship::SOURCE)
        .fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|r| UserSyncRow {
            sync_version: r.sync_version,
            profile: r.visible.then_some(Profile {
                user_id: r.user_id,
                username: r.username,
                display_name: r.display_name,
                avatar_url: r.avatar_url,
                user_type: r.user_type,
                status: r.status,
                updated_at: r.updated_at,
            }),
        })
        .collect())
}

#[derive(Debug, Serialize, Deserialize, sqlx::FromRow)]
pub struct FriendRow {
    pub peer_id: i64,
    pub outgoing: bool,
    pub status: i16,
    pub alias: Option<String>,
    pub request_message: Option<String>,
    pub source: Option<String>,
    pub source_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub sync_version: i64,
    pub username: Option<String>,
    pub nickname: Option<String>,
    pub avatar_url: Option<String>,
    pub user_type: Option<i16>,
    pub profile_version: Option<i64>,
}

#[derive(Serialize, Deserialize)]
enum Page {
    Channel(Vec<ChannelSyncRow>),
    Group(Vec<GroupSyncRow>),
    GroupMember(Vec<GroupMemberSyncRow>),
    User(Vec<UserSyncRow>),
    Friend(Vec<FriendRow>),
}

async fn load(pool: &PgPool, q: EntityQuery) -> Result<(Page, bool)> {
    q.check()?;
    let limit = i64::from(q.limit) + 1;
    let page = match q.kind {
        1 => Page::Channel(
            sqlx::query_as::<_, ChannelSyncRow>(
                r#"SELECT /* channel entity page */
    c.channel_id,
    c.channel_type,
    c.direct_user1_id,
    c.direct_user2_id,
    c.group_id,
    c.last_message_at,
    g.name AS group_name,
    g.avatar_url AS group_avatar_url,
    pu.display_name AS peer_display_name,
    pu.username AS peer_username,
    pu.avatar_url AS peer_avatar_url,
    COALESCE(uc.unread_count,0) AS unread_count,
    COALESCE(uc.is_pinned,false) AS is_pinned,
    COALESCE(uc.is_muted,false) AS is_muted,
    GREATEST(c.sync_version, uc.sync_version) AS sync_version
FROM privchat_user_channels uc
INNER JOIN privchat_channels c
    ON c.channel_id = uc.channel_id
LEFT JOIN privchat_groups g
    ON g.group_id = c.group_id
LEFT JOIN privchat_users pu
    ON c.channel_type = 0
   AND pu.user_id = CASE
        WHEN c.direct_user1_id = $1 THEN c.direct_user2_id
        ELSE c.direct_user1_id
    END
WHERE uc.user_id = $1
  AND (c.sync_version > $2 OR uc.sync_version > $2)
  AND (
    $3::BIGINT IS NULL
    OR (GREATEST(c.sync_version, uc.sync_version), c.channel_id) > (
        COALESCE(
            (
                SELECT GREATEST(c2.sync_version, uc2.sync_version)
                FROM privchat_user_channels uc2
                INNER JOIN privchat_channels c2
                    ON c2.channel_id = uc2.channel_id
                WHERE uc2.user_id = $1 AND uc2.channel_id = $3
            ),
            -1
        ),
        $3
    )
  )
ORDER BY GREATEST(c.sync_version, uc.sync_version) ASC, c.channel_id ASC
LIMIT $4

"#,
            )
            .bind(q.user)
            .bind(q.since)
            .bind((q.scope > 0).then_some(q.scope))
            .bind(limit)
            .fetch_all(pool)
            .await?,
        ),
        2 => Page::Group(
            sqlx::query_as::<_, GroupSyncRow>(
                r#"
SELECT
    g.group_id,
    g.name,
    g.description,
    g.avatar_url,
    g.owner_id,
    g.member_count,
    g.created_at,
    g.updated_at,
    g.sync_version
FROM privchat_groups g
INNER JOIN privchat_group_members gm
    ON gm.group_id = g.group_id
WHERE gm.user_id = $1
  AND gm.left_at IS NULL
  AND g.status = 0
  AND g.sync_version > $2
ORDER BY g.sync_version ASC, g.group_id ASC
LIMIT $3

"#,
            )
            .bind(q.user)
            .bind(q.since)
            .bind(limit)
            .fetch_all(pool)
            .await?,
        ),
        3 => Page::GroupMember(
            sqlx::query_as::<_, GroupMemberSyncRow>(
                r#"
SELECT
    group_id,
    user_id,
    role,
    nickname,
    mute_until,
    joined_at,
    left_at,
    updated_at,
    sync_version
FROM privchat_group_members
WHERE group_id = $1
  AND sync_version > $2
  AND EXISTS (
      SELECT 1 FROM privchat_group_members me
      JOIN privchat_groups g ON g.group_id=me.group_id AND g.status=0
      JOIN privchat_channels c ON c.group_id=g.group_id AND c.channel_type=1
      JOIN privchat_channel_participants p ON p.channel_id=c.channel_id
          AND p.user_id=me.user_id AND p.left_at IS NULL
      WHERE me.group_id=$1 AND me.user_id=$3 AND me.left_at IS NULL
  )
ORDER BY sync_version ASC, user_id ASC
LIMIT $4

"#,
            )
            .bind(q.scope)
            .bind(q.since)
            .bind(q.user)
            .bind(limit)
            .fetch_all(pool)
            .await?,
        ),
        5 => Page::Friend(
            sqlx::query_as::<_, FriendRow>(
                r#"SELECT /* friendship page */
                    f.peer_id, f.outgoing, f.status, CASE WHEN f.outgoing THEN f.alias END AS alias,
                    f.request_message, f.source, f.source_id, f.created_at, f.updated_at, f.sync_version,
                    CASE WHEN u.user_type IS DISTINCT FROM 3 THEN u.username END AS username,
                    u.display_name AS nickname, u.avatar_url, u.user_type, u.sync_version AS profile_version
                FROM (
                    SELECT CASE WHEN user_id=$1 THEN friend_id ELSE user_id END AS peer_id,
                        user_id=$1 AS outgoing, status, alias, request_message, source, source_id,
                        created_at, updated_at, sync_version
                    FROM privchat_friendships
                    WHERE (user_id=$1 OR friend_id=$1) AND sync_version>$2
                    ORDER BY sync_version, user_id, friend_id LIMIT $3
                ) f
                LEFT JOIN privchat_users u ON f.status<>2 AND u.user_id=f.peer_id
                ORDER BY f.sync_version"#,
            )
            .bind(q.user)
            .bind(q.since)
            .bind(limit)
            .fetch_all(pool)
            .await?,
        ),
        4 => Page::User(profiles(pool, q, limit).await?),
        _ => anyhow::bail!("invalid page kind"),
    };
    let (page, more) = match page {
        Page::Friend(rows) => {
            let (v, m) = take_sync_page(rows, q.limit)?;
            (Page::Friend(v), m)
        }
        Page::User(rows) => {
            let (v, m) = take_sync_page(rows, q.limit)?;
            (Page::User(v), m)
        }
        Page::Channel(rows) => {
            let (v, m) = take_sync_page(rows, q.limit)?;
            (Page::Channel(v), m)
        }
        Page::Group(rows) => {
            let (v, m) = take_sync_page(rows, q.limit)?;
            (Page::Group(v), m)
        }
        Page::GroupMember(rows) => {
            let (v, m) = take_sync_page(rows, q.limit)?;
            (Page::GroupMember(v), m)
        }
    };
    page.check(q, more)?;
    Ok((page, more))
}

fn friend_query(user: u64, since: u64, limit: u8) -> Result<EntityQuery> {
    let q = EntityQuery {
        user: user.try_into()?,
        since: since.try_into()?,
        scope: 0,
        kind: 5,
        limit,
    };
    q.check()?;
    Ok(q)
}

#[cfg(feature = "directory-link")]
pub(crate) async fn remote_friends(
    remote: &privchat_internal::directory_link::moderation::Remote<'_>,
    user: u64,
    since: u64,
    limit: u8,
) -> Result<(Vec<FriendRow>, bool)> {
    let q = friend_query(user, since, limit)?;
    let (Page::Friend(rows), more) = decode(q, &remote.entities(q).await?)? else {
        anyhow::bail!("wrong page kind")
    };
    Ok((rows, more))
}

/// A remote request cannot retain or fall back to the caller's database.
pub enum Reads<'a> {
    Embedded(&'a PgPool),
    #[cfg(feature = "directory-link")]
    Linked(privchat_internal::directory_link::moderation::Remote<'a>),
}

impl<'a> Reads<'a> {
    #[cfg(feature = "directory-link")]
    pub fn bind(
        remote: Option<privchat_internal::directory_link::moderation::Remote<'a>>,
        pool: impl FnOnce() -> &'a PgPool,
    ) -> Self {
        match remote {
            Some(link) => Self::Linked(link),
            None => Self::Embedded(pool()),
        }
    }

    #[cfg(feature = "directory-link")]
    pub fn remote(&self) -> Option<&privchat_internal::directory_link::moderation::Remote<'a>> {
        match self {
            Self::Linked(link) => Some(link),
            Self::Embedded(_) => None,
        }
    }

    pub(crate) fn pool(&self) -> Result<&'a PgPool> {
        match self {
            Self::Embedded(pool) => Ok(pool),
            #[cfg(feature = "directory-link")]
            Self::Linked(_) => anyhow::bail!("linked Logic request has no local database"),
        }
    }
}

impl Reads<'_> {
    async fn read(&self, q: EntityQuery) -> Result<(Page, bool)> {
        q.check()?;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            return decode(q, &remote.entities(q).await?);
        }
        load(self.pool()?, q).await
    }
    pub async fn friends(
        &self,
        user: u64,
        since: u64,
        limit: u8,
    ) -> Result<(Vec<FriendRow>, bool)> {
        let q = friend_query(user, since, limit)?;
        let (Page::Friend(rows), more) = self.read(q).await? else {
            anyhow::bail!("wrong page kind")
        };
        Ok((rows, more))
    }
    pub async fn users(
        &self,
        user: u64,
        since: u64,
        scope: Option<u64>,
        limit: u8,
    ) -> Result<(Vec<UserSyncRow>, bool)> {
        let q = EntityQuery {
            user: i64::try_from(user)?,
            since: i64::try_from(since)?,
            scope: i64::try_from(match scope {
                Some(0) => user,
                Some(id) => id,
                None => 0,
            })?,
            kind: 4,
            limit,
        };
        let (Page::User(rows), more) = self.read(q).await? else {
            anyhow::bail!("wrong page kind")
        };
        Ok((rows, more))
    }
    pub async fn channels(
        &self,
        user: u64,
        since: u64,
        after: Option<u64>,
        limit: u8,
    ) -> Result<(Vec<ChannelSyncRow>, bool)> {
        let q = EntityQuery {
            user: i64::try_from(user)?,
            since: i64::try_from(since)?,
            scope: i64::try_from(after.unwrap_or(0))?,
            kind: 1,
            limit,
        };
        let (Page::Channel(rows), more) = self.read(q).await? else {
            anyhow::bail!("wrong page kind")
        };
        Ok((rows, more))
    }
    pub async fn groups(
        &self,
        user: u64,
        since: u64,
        limit: u8,
    ) -> Result<(Vec<GroupSyncRow>, bool)> {
        let q = EntityQuery {
            user: i64::try_from(user)?,
            since: i64::try_from(since)?,
            scope: i64::try_from(0)?,
            kind: 2,
            limit,
        };
        let (Page::Group(rows), more) = self.read(q).await? else {
            anyhow::bail!("wrong page kind")
        };
        Ok((rows, more))
    }
    pub async fn members(
        &self,
        user: u64,
        since: u64,
        group: u64,
        limit: u8,
    ) -> Result<(Vec<GroupMemberSyncRow>, bool)> {
        let q = EntityQuery {
            user: i64::try_from(user)?,
            since: i64::try_from(since)?,
            scope: i64::try_from(group)?,
            kind: 3,
            limit,
        };
        let (Page::GroupMember(rows), more) = self.read(q).await? else {
            anyhow::bail!("wrong page kind")
        };
        Ok((rows, more))
    }
}

impl Page {
    fn check(&self, q: EntityQuery, more: bool) -> Result<()> {
        let mut last = (q.since, i64::MAX);
        let mut advance = |version: i64, id: i64| -> Result<()> {
            ensure!(id > 0 && (version, id) > last, "invalid entity page order");
            last = (version, id);
            Ok(())
        };
        let count = match self {
            Self::Channel(rows) if q.kind == 1 => {
                for r in rows {
                    advance(r.sync_version, r.channel_id)?;
                    ensure!(
                        r.channel_id != q.scope
                            && r.unread_count >= 0
                            && match (
                                r.channel_type,
                                r.direct_user1_id,
                                r.direct_user2_id,
                                r.group_id
                            ) {
                                (0, Some(a), Some(b), None) =>
                                    a > 0 && b > 0 && (a == q.user || b == q.user),
                                (1, None, None, Some(g)) => g > 0,
                                _ => false,
                            },
                        "invalid channel identity"
                    );
                }
                rows.len()
            }
            Self::Group(rows) if q.kind == 2 => {
                for r in rows {
                    advance(r.sync_version, r.group_id)?;
                }
                rows.len()
            }
            Self::GroupMember(rows) if q.kind == 3 => {
                for r in rows {
                    ensure!(r.group_id == q.scope, "wrong roster");
                    advance(r.sync_version, r.user_id)?;
                }
                rows.len()
            }
            Self::Friend(rows) if q.kind == 5 => {
                let mut version = q.since;
                for r in rows {
                    ensure!(
                        r.peer_id > 0
                            && r.sync_version > version
                            && (r.outgoing || r.alias.is_none())
                            && (r.user_type != Some(3) || r.username.is_none()),
                        "invalid friendship page"
                    );
                    version = r.sync_version;
                }
                rows.len()
            }
            Self::User(rows) if q.kind == 4 => {
                let mut version = q.since;
                for row in rows {
                    ensure!(row.sync_version > version, "invalid profile cursor");
                    version = row.sync_version;
                    if let Some(p) = &row.profile {
                        ensure!(
                            p.user_id > 0
                                && (p.user_id == q.user || p.username.is_none())
                                && (q.scope == 0 || p.user_id == q.user || p.user_id == q.scope),
                            "invalid public profile"
                        );
                    }
                }
                rows.len()
            }
            _ => anyhow::bail!("unexpected entity page"),
        };
        ensure!(
            count <= usize::from(q.limit) && (!more || count > 0),
            "oversized entity page"
        );
        Ok(())
    }
}

// Reserve space for the envelope, request echo, enum tag and row count.
// No lookahead row is sent over the link. A single unrepresentable item
// fails the call instead of returning an empty successful page.
fn take_sync_page<T: Serialize>(mut rows: Vec<T>, limit: u8) -> Result<(Vec<T>, bool)> {
    let mut left = 1024 * 1024 - 128;
    let mut n = 0;
    for row in rows.iter().take(limit as usize) {
        let size = codec().serialized_size(row)?;
        if size > left {
            break;
        }
        left -= size;
        n += 1;
    }
    ensure!(n > 0 || rows.is_empty(), "entity too large");
    let more = n < rows.len();
    rows.truncate(n);
    Ok((rows, more))
}

fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(1024 * 1024 - 1)
        .reject_trailing_bytes()
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, q: EntityQuery) -> Result<Vec<u8>> {
    let page = load(pool, q).await?;
    Ok(codec().serialize(&(q, page))?)
}

#[cfg(feature = "directory-link")]
fn decode(q: EntityQuery, bytes: &[u8]) -> Result<(Page, bool)> {
    ensure!(bytes.len() < 1024 * 1024, "oversized entity reply");
    let (echo, (page, more)): (EntityQuery, (Page, bool)) = codec().deserialize(bytes)?;
    ensure!(echo == q, "entity request mismatch");
    page.check(q, more)?;
    Ok((page, more))
}

#[cfg(all(test, feature = "directory-link"))]
#[test]
fn bind_entity_pages_to_user_kind_scope_version_and_limit() -> Result<()> {
    let q = EntityQuery {
        user: 11,
        since: 4,
        scope: 22,
        kind: 3,
        limit: 1,
    };
    let row = |group_id, user_id, sync_version| GroupMemberSyncRow {
        group_id,
        user_id,
        role: 2,
        nickname: None,
        mute_until: None,
        joined_at: 1,
        left_at: None,
        updated_at: 1,
        sync_version,
    };
    let mut bytes = codec().serialize(&(q, (Page::GroupMember(vec![row(22, 11, 5)]), true)))?;
    decode(q, &bytes)?;
    for mismatch in [
        EntityQuery { user: 12, ..q },
        EntityQuery { scope: 33, ..q },
        EntityQuery { since: 1, ..q },
        EntityQuery { limit: 2, ..q },
    ] {
        assert!(decode(mismatch, &bytes).is_err());
    }
    bytes.push(0);
    assert!(decode(q, &bytes).is_err());
    for bad in [
        Page::Group(vec![]),
        Page::GroupMember(vec![row(33, 11, 5)]),
        Page::GroupMember(vec![row(22, 11, 4)]),
        Page::GroupMember(vec![row(22, 12, 6), row(22, 11, 5)]),
        Page::GroupMember(vec![row(22, 11, 5), row(22, 12, 6), row(22, 13, 7)]),
    ] {
        assert!(decode(q, &codec().serialize(&(q, (bad, false)))?).is_err());
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn take_sync_page_reports_has_more_only_when_over_limit() {
    let (page, has_more) = take_sync_page(vec![1, 2, 3], 2).unwrap();
    assert_eq!(page, vec![1, 2]);
    assert!(has_more);

    let (page, has_more) = take_sync_page(vec![1, 2], 2).unwrap();
    assert_eq!(page, vec![1, 2]);
    assert!(!has_more);
    let (page, more) = take_sync_page(vec![vec![0u8; 600000]; 2], 2).unwrap();
    assert!(more && page.len() == 1);
    assert!(take_sync_page(vec![vec![0u8; 1024 * 1024]], 1).is_err());
}

#[cfg(all(test, feature = "directory-link"))]
#[test]
fn profile_reply_rejects_wrong_scope_peer_names_and_cursor_replay() -> Result<()> {
    let q = EntityQuery {
        user: 10,
        scope: 20,
        since: 1,
        limit: 3,
        kind: 4,
    };
    let row = |id, username: Option<&str>, version| UserSyncRow {
        sync_version: version,
        profile: Some(Profile {
            user_id: id,
            username: username.map(str::to_owned),
            display_name: None,
            avatar_url: None,
            user_type: 0,
            status: 0,
            updated_at: 1,
        }),
    };
    let wire = |rows| codec().serialize(&(q, (Page::User(rows), false)));
    decode(q, &wire(vec![row(10, Some("me"), 2), row(20, None, 3)])?)?;
    for rows in [
        vec![row(20, Some("peer"), 2)],
        vec![row(21, None, 2)],
        vec![row(10, None, 1)],
        vec![row(10, None, 2), row(20, None, 2)],
    ] {
        assert!(decode(q, &wire(rows)?).is_err());
    }
    Ok(())
}
