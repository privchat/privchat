//! A complete projected channel or a sender-only policy read. Partial reads must not be cached.
use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

const MAX_MEMBERS: usize = 8192;

#[derive(Serialize, Deserialize, sqlx::FromRow)]
pub struct Head {
    pub channel_id: i64,
    pub channel_type: i16,
    pub direct_user1_id: Option<i64>,
    pub direct_user2_id: Option<i64>,
    pub group_id: Option<i64>,
    pub last_message_id: Option<i64>,
    pub last_message_at: Option<i64>,
    pub message_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub sync_version: i64,
}

#[derive(Serialize, Deserialize, sqlx::FromRow)]
pub struct Policy {
    pub group_id: i64,
    pub name: String,
    pub description: Option<String>,
    pub avatar_url: Option<String>,
    pub allow_search: bool,
    pub join_policy: i16,
    pub allow_member_invite: bool,
    pub allow_member_add_friend: bool,
    pub all_muted: bool,
    pub owner_id: i64,
    pub max_members: Option<i32>,
    pub announcement: Option<String>,
}

#[derive(Serialize, Deserialize, sqlx::FromRow)]
pub struct Member {
    pub user_id: i64,
    pub role: i16,
    pub nickname: Option<String>,
    pub permissions: String,
    pub mute_until: Option<i64>,
    pub joined_at: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Posting {
    pub all_muted: bool,
    pub allow_member_post: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Snapshot {
    pub head: Head,
    pub policy: Option<Policy>,
    pub members: Vec<Member>,
    // Encoded only in the sender-scoped envelope, never in full snapshots.
    #[serde(skip)]
    pub posting: Option<Posting>,
}

impl Snapshot {
    fn check(&self, id: i64, sender: Option<i64>) -> Result<()> {
        let h = &self.head;
        ensure!(
            id > 0 && h.channel_id == id && sender.is_none_or(|v| v > 0),
            "wrong channel"
        );
        ensure!(
            self.posting.is_some() == (sender.is_some() && h.channel_type == 1),
            "invalid posting policy scope"
        );
        match (
            h.channel_type,
            h.group_id,
            h.direct_user1_id,
            h.direct_user2_id,
        ) {
            (0, None, Some(a), Some(b)) if a > 0 && b > 0 => {
                ensure!(
                    self.policy.is_none() && self.members.is_empty(),
                    "invalid direct snapshot"
                );
            }
            (1, Some(g), None, None) if g > 0 => match (&self.policy, sender) {
                (Some(p), None) => ensure!(
                    p.group_id == g && p.owner_id > 0 && (0..=2).contains(&p.join_policy),
                    "invalid group policy"
                ),
                (None, Some(uid)) => ensure!(
                    self.members.iter().all(|m| m.user_id == uid),
                    "wrong policy subject"
                ),
                _ => anyhow::bail!("wrong snapshot scope"),
            },
            _ => anyhow::bail!("invalid channel shape"),
        }
        ensure!(
            self.members.len() <= MAX_MEMBERS
                && self.members.windows(2).all(|w| w[0].user_id < w[1].user_id)
                && self
                    .members
                    .iter()
                    .all(|m| m.user_id > 0 && (0..=2).contains(&m.role)),
            "invalid channel members"
        );
        Ok(())
    }
}

// The send path needs just one statement snapshot, even for a large group.
// An inactive delivery row or membership produces an empty sender projection.
async fn send_policy(pool: &PgPool, id: i64, uid: i64) -> Result<Option<Snapshot>> {
    use sqlx::{FromRow, Row};
    let row=sqlx::query("SELECT c.channel_id,c.channel_type,c.direct_user1_id,c.direct_user2_id,c.group_id,g.all_muted,g.allow_member_post,
            c.last_message_id,c.last_message_at,c.message_count,c.created_at,c.updated_at,c.sync_version,
            m.user_id,m.role,p.nickname,COALESCE(p.permissions,'{}'::jsonb)::text AS permissions,
            GREATEST(m.mute_until,p.mute_until) AS mute_until,p.joined_at
        FROM privchat_channels c
        LEFT JOIN privchat_groups g ON c.channel_type=1 AND g.group_id=c.group_id
        LEFT JOIN privchat_channel_participants p ON c.channel_type=1 AND p.channel_id=c.channel_id
            AND p.user_id=$2 AND p.left_at IS NULL
        LEFT JOIN privchat_group_members m ON m.group_id=c.group_id AND m.user_id=p.user_id AND m.left_at IS NULL
        WHERE c.channel_id=$1")
        .bind(id).bind(uid).fetch_optional(pool).await?;
    let Some(row) = row else { return Ok(None) };
    let mut snapshot = Snapshot {
        head: Head::from_row(&row)?,
        policy: None,
        members: vec![],
        posting: None,
    };
    if snapshot.head.channel_type == 1 {
        snapshot.posting = Some(Posting {
            all_muted: row.try_get("all_muted")?,
            allow_member_post: row.try_get("allow_member_post")?,
        });
    }
    if row.try_get::<Option<i64>, _>("user_id")?.is_some() {
        snapshot.members.push(Member::from_row(&row)?);
    }
    snapshot.check(id, Some(uid))?;
    Ok(Some(snapshot))
}

pub async fn load(pool: &PgPool, id: i64, sender: Option<i64>) -> Result<Option<Snapshot>> {
    ensure!(id > 0 && sender.is_none_or(|v| v > 0), "invalid read");
    if let Some(uid) = sender {
        return send_policy(pool, id, uid).await;
    }
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let head=sqlx::query_as::<_,Head>("SELECT channel_id,channel_type,direct_user1_id,direct_user2_id,group_id,last_message_id,last_message_at,message_count,created_at,updated_at,sync_version FROM privchat_channels WHERE channel_id=$1")
        .bind(id).fetch_optional(&mut *tx).await?;
    let Some(head) = head else {
        tx.commit().await?;
        return Ok(None);
    };
    let mut result = Snapshot {
        head,
        policy: None,
        members: vec![],
        posting: None,
    };
    if let Some(group) = result.head.group_id {
        result.policy=Some(sqlx::query_as::<_,Policy>("SELECT group_id,name,description,avatar_url,allow_search,join_policy,allow_member_invite,allow_member_add_friend,all_muted,owner_id,max_members,settings->>'announcement' AS announcement FROM privchat_groups WHERE group_id=$1")
                .bind(group).fetch_one(&mut *tx).await?);
        // A stale delivery mirror cannot restore a departed member or grant a role.
        result.members=sqlx::query_as::<_,Member>("SELECT m.user_id,m.role,COALESCE(p.nickname,m.nickname) AS nickname,
            COALESCE(p.permissions,'{}'::jsonb)::text AS permissions,GREATEST(m.mute_until,p.mute_until) AS mute_until,
            COALESCE(p.joined_at,m.joined_at) AS joined_at
            FROM privchat_group_members m LEFT JOIN privchat_channel_participants p
            ON p.channel_id=$1 AND p.user_id=m.user_id AND p.left_at IS NULL
            WHERE m.group_id=$2 AND m.left_at IS NULL
            ORDER BY m.user_id LIMIT $3")
            .bind(id).bind(group).bind(MAX_MEMBERS as i64+1).fetch_all(&mut *tx).await?;
    }
    tx.commit().await?;
    result.check(id, sender)?;
    Ok(Some(result))
}

#[cfg(feature = "directory-link")]
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(1024 * 1024 - 1)
        .reject_trailing_bytes()
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, id: i64, sender: Option<i64>) -> Result<Vec<u8>> {
    let snapshot = load(pool, id, sender).await?;
    let mut data = vec![1];
    if sender.is_some() {
        let posting = snapshot.as_ref().and_then(|s| s.posting);
        codec().serialize_into(&mut data, &(id, sender, snapshot, posting))?;
    } else {
        codec().serialize_into(&mut data, &(id, sender, snapshot))?;
    }
    Ok(data)
}

#[cfg(feature = "directory-link")]
pub async fn remote(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    id: i64,
    sender: Option<i64>,
) -> Result<Option<Snapshot>> {
    let data = link.channel(id, sender).await?;
    decode_reply(&data, id, sender)
}

#[cfg(feature = "directory-link")]
fn decode_reply(data: &[u8], id: i64, sender: Option<i64>) -> Result<Option<Snapshot>> {
    ensure!(
        data.len() <= 1024 * 1024 && data.first() == Some(&1),
        "invalid channel reply"
    );
    type Reply = (i64, Option<i64>, Option<Snapshot>, Option<Posting>);
    let (channel, subject, mut snapshot, posting): Reply = if sender.is_some() {
        codec().deserialize(&data[1..])?
    } else {
        let (channel, subject, value) = codec().deserialize(&data[1..])?;
        (channel, subject, value, None)
    };
    ensure!((channel, subject) == (id, sender), "channel reply mismatch");
    if let Some(value) = &mut snapshot {
        value.posting = posting;
        value.check(id, sender)?;
    } else {
        ensure!(posting.is_none(), "posting policy without channel");
    }
    Ok(snapshot)
}

/// Resolve kind and active recipients from a single PostgreSQL statement snapshot.
type Recipients = Option<(u8, Vec<u64>)>;

fn checked_recipients(value: Recipients) -> Result<Recipients> {
    if let Some((kind, ids)) = &value {
        ensure!(
            match kind {
                1 => (1..=2).contains(&ids.len()),
                2 => ids.len() <= MAX_MEMBERS,
                _ => false,
            } && ids.iter().all(|&id| id > 0 && id <= i64::MAX as u64)
                && ids.windows(2).all(|pair| pair[0] < pair[1]),
            "invalid admin recipients"
        );
    }
    Ok(value)
}

pub async fn recipients(pool: &PgPool, id: i64) -> Result<Recipients> {
    ensure!(id > 0, "invalid channel");
    let row = sqlx::query_as::<_, (i16, Vec<i64>)>(
        "SELECT c.channel_type, CASE WHEN c.channel_type=0
           THEN ARRAY[c.direct_user1_id,c.direct_user2_id]
           ELSE ARRAY(SELECT m.user_id FROM privchat_group_members m
                       WHERE m.group_id=c.group_id AND m.left_at IS NULL
                       ORDER BY m.user_id LIMIT $2) END
         FROM privchat_channels c WHERE c.channel_id=$1",
    )
    .bind(id)
    .bind(MAX_MEMBERS as i64 + 1)
    .fetch_optional(pool)
    .await?;
    let Some((kind, mut ids)) = row else {
        return Ok(None);
    };
    ensure!(matches!(kind, 0 | 1), "unknown channel type");
    if kind == 0 {
        ids.sort_unstable();
        ids.dedup();
    }
    checked_recipients(Some((
        kind as u8 + 1,
        ids.into_iter().map(|v| v as u64).collect(),
    )))
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve_recipients(pool: &PgPool, id: i64) -> Result<Vec<u8>> {
    let mut data = vec![1];
    codec().serialize_into(&mut data, &(id, recipients(pool, id).await?))?;
    Ok(data)
}

#[cfg(feature = "directory-link")]
pub async fn remote_recipients(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    id: i64,
) -> Result<Recipients> {
    let data = link.admin_recipients(id).await?;
    ensure!(data.first() == Some(&1), "invalid recipients reply");
    let (channel, value): (i64, Recipients) = codec().deserialize(&data[1..])?;
    ensure!(channel == id, "wrong recipient channel");
    checked_recipients(value)
}

#[test]
fn recipient_kind_is_independent_of_group_size() {
    for kind in [1, 2] {
        let value = Some((kind, vec![1, 2]));
        assert_eq!(checked_recipients(value.clone()).unwrap(), value);
    }
    for (kind, ids) in [
        (1, vec![]),
        (1, vec![1, 2, 3]),
        (2, vec![1, 1]),
        (2, vec![0]),
        (2, vec![u64::MAX]),
        (2, (1..=MAX_MEMBERS as u64 + 1).collect()),
        (3, vec![1]),
    ] {
        assert!(checked_recipients(Some((kind, ids))).is_err());
    }
}

#[tokio::test]
async fn recipient_kind_and_active_members_in_postgres() -> Result<()> {
    let Ok(url) = std::env::var("PRIVCHAT_TEST_DATABASE_URL") else {
        eprintln!("recipient SQL fixture skipped without PRIVCHAT_TEST_DATABASE_URL");
        return Ok(());
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::raw_sql(
        "CREATE TEMP TABLE privchat_channels(channel_id bigint,channel_type smallint,
            direct_user1_id bigint,direct_user2_id bigint,group_id bigint);
         CREATE TEMP TABLE privchat_group_members(group_id bigint,user_id bigint,left_at bigint);
         INSERT INTO pg_temp.privchat_channels VALUES
            (1,0,8,2,NULL),(2,0,3,3,NULL),(3,1,NULL,NULL,100),(4,1,NULL,NULL,200);
         INSERT INTO pg_temp.privchat_group_members VALUES
            (100,8,NULL),(100,3,123),(100,2,NULL),(200,5,456);",
    )
    .execute(&pool)
    .await?;
    assert_eq!(recipients(&pool, 1).await?, Some((1, vec![2, 8])));
    assert_eq!(recipients(&pool, 2).await?, Some((1, vec![3])));
    assert_eq!(recipients(&pool, 3).await?, Some((2, vec![2, 8])));
    assert_eq!(recipients(&pool, 4).await?, Some((2, vec![])));
    assert_eq!(recipients(&pool, 5).await?, None);
    pool.close().await;
    Ok(())
}

#[cfg(feature = "directory-link")]
#[test]
fn sender_reply_requires_policy_scope_and_correlation() -> Result<()> {
    let sender = Some(2i64);
    let absent = None::<Snapshot>;
    let mut frame = vec![1];
    codec().serialize_into(&mut frame, &(1i64, sender, absent))?;
    assert!(decode_reply(&frame, 1, sender).is_err());
    frame.push(0);
    assert!(decode_reply(&frame, 1, sender)?.is_none());
    assert!(decode_reply(&frame, 1, Some(3)).is_err());
    assert!(decode_reply(&frame, 2, sender).is_err());
    frame.pop();
    frame.extend([1, 0, 1]);
    assert!(decode_reply(&frame, 1, sender).is_err());
    Ok(())
}

impl super::entities::Reads<'_> {
    pub async fn recipients(&self, id: i64) -> Result<Recipients> {
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.remote() {
            return remote_recipients(link, id).await;
        }
        recipients(self.pool()?, id).await
    }

    pub async fn channel_snapshot(&self, id:i64, sender:Option<i64>) -> Result<Option<Snapshot>> {
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.remote() {
            return remote(link, id, sender).await;
        }
        load(self.pool()?, id, sender).await
    }
}
