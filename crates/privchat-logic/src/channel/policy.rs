//! Full policy access for embedded callers. Regional writes use ordered changes.
use sqlx::PgPool;

#[derive(sqlx::FromRow, serde::Serialize, serde::Deserialize)]
pub struct Fields {
    pub allow_search: bool,
    pub join_policy: i16,
    pub allow_member_invite: bool,
    pub allow_member_add_friend: bool,
    pub all_muted: bool,
    pub allow_member_post: bool,
    pub forbid_forward: bool,
}

pub async fn load(pool: &PgPool, group_id: i64) -> sqlx::Result<Option<Fields>> {
    sqlx::query_as::<_, Fields>(
            "SELECT allow_search, join_policy, allow_member_invite, allow_member_add_friend, all_muted, allow_member_post, forbid_forward \
             FROM privchat_groups WHERE group_id = $1",
        )
        .bind(group_id)
        .fetch_optional(pool)
        .await
}

#[derive(Default, Serialize, Deserialize)]
pub struct Patch {
    pub allow_search: Option<bool>,
    pub join_policy: Option<i16>,
    pub allow_member_invite: Option<bool>,
    pub allow_member_add_friend: Option<bool>,
    pub all_muted: Option<bool>,
    pub allow_member_post: Option<bool>,
    pub forbid_forward: Option<bool>,
}

pub async fn update(
    pool: &PgPool,
    group_id: i64,
    patch: Patch,
    updated_at: i64,
) -> sqlx::Result<()> {
    let Patch {
        allow_search,
        join_policy,
        allow_member_invite,
        allow_member_add_friend,
        all_muted,
        allow_member_post,
        forbid_forward,
    } = patch;
    sqlx::query(
        "UPDATE privchat_groups SET \
             allow_search = COALESCE($2, allow_search), \
             join_policy = COALESCE($3, join_policy), \
             allow_member_invite = COALESCE($4, allow_member_invite), \
             allow_member_add_friend = COALESCE($5, allow_member_add_friend), \
             all_muted = COALESCE($6, all_muted), \
             allow_member_post = COALESCE($7, allow_member_post), \
             forbid_forward = COALESCE($8, forbid_forward), \
             updated_at = $9 \
             WHERE group_id = $1",
    )
    .bind(group_id)
    .bind(allow_search)
    .bind(join_policy)
    .bind(allow_member_invite)
    .bind(allow_member_add_friend)
    .bind(all_muted)
    .bind(allow_member_post)
    .bind(forbid_forward)
    .bind(updated_at)
    .execute(pool)
    .await?;
    Ok(())
}

use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use privchat_protocol::rpc::group::settings::GroupSettingsData;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, sqlx::FromRow)]
struct Settings {
    #[sqlx(flatten)]
    policy: Fields,
    max_members: i32,
    announcement: Option<String>,
    description: Option<String>,
    created_at: i64,
    updated_at: i64,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Policy(Option<Fields>),
    Settings(Option<Settings>),
    Friendship(Option<bool>),
}

async fn query(pool: &PgPool, [group, viewer, target]: [i64; 3]) -> Result<Reply> {
    ensure!(
        group > 0 && viewer >= 0 && target >= 0 && (viewer > 0 || target == 0),
        "invalid group scope"
    );
    if viewer == 0 {
        return Ok(Reply::Policy(load(pool, group).await?));
    }
    if target == 0 {
        let row = sqlx::query_as::<_, Settings>(
            "SELECT /* member group settings */ g.allow_search,g.join_policy,g.allow_member_invite,
             g.allow_member_add_friend,g.all_muted,g.allow_member_post,g.forbid_forward,
             COALESCE(g.max_members,500) AS max_members,g.settings->>'announcement' AS announcement,
             g.description,g.created_at,g.updated_at
             FROM privchat_groups g JOIN privchat_group_members m USING(group_id)
             WHERE g.group_id=$1 AND g.status=0 AND m.user_id=$2 AND m.left_at IS NULL",
        )
        .bind(group)
        .bind(viewer)
        .fetch_optional(pool)
        .await?;
        return Ok(Reply::Settings(row));
    }
    let decision = sqlx::query_scalar::<_,bool>(
        "SELECT /* group friendship */ g.allow_member_add_friend OR a.role IN (0,1) OR b.role IN (0,1)
         FROM privchat_groups g
         JOIN privchat_group_members a ON a.group_id=g.group_id AND a.user_id=$2 AND a.left_at IS NULL
         JOIN privchat_group_members b ON b.group_id=g.group_id AND b.user_id=$3 AND b.left_at IS NULL
         WHERE g.group_id=$1 AND g.status=0")
        .bind(group).bind(viewer).bind(target).fetch_optional(pool).await?;
    Ok(Reply::Friendship(decision))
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
pub(crate) async fn serve(pool: &PgPool, ids: [i64; 3]) -> Result<Vec<u8>> {
    let mut data = vec![1];
    codec().serialize_into(&mut data, &(ids, query(pool, ids).await?))?;
    Ok(data)
}

#[cfg(feature = "directory-link")]
fn decode(ids: [i64; 3], data: &[u8]) -> Result<Reply> {
    ensure!(
        data.first() == Some(&1) && data.len() <= 1024 * 1024,
        "invalid group reply"
    );
    let (echo, value): ([i64; 3], Reply) = codec().deserialize(&data[1..])?;
    ensure!(echo == ids, "group reply mismatch");
    ensure!(
        matches!(
            (&value, ids),
            (Reply::Policy(_), [_, 0, 0])
                | (Reply::Settings(_), [_, 1..=i64::MAX, 0])
                | (Reply::Friendship(_), [_, 1..=i64::MAX, 1..=i64::MAX])
        ),
        "wrong group scope"
    );
    Ok(value)
}

fn id(value: u64) -> Result<i64> {
    ensure!(value > 0, "missing group read ID");
    Ok(value.try_into()?)
}

impl super::entities::Reads<'_> {
    async fn group_read(&self, ids: [i64; 3]) -> Result<Reply> {
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            return decode(ids, &remote.group_read(ids).await?);
        }
        query(self.pool()?, ids).await
    }

    pub async fn group_policy(&self, group: u64) -> Result<Option<Fields>> {
        let Reply::Policy(row) = self.group_read([id(group)?, 0, 0]).await? else {
            anyhow::bail!("expected group policy")
        };
        if let Some(p) = &row {
            ensure!((0..=2).contains(&p.join_policy), "invalid join policy");
        }
        Ok(row)
    }

    pub async fn group_friendship(
        &self,
        group: u64,
        viewer: u64,
        target: u64,
    ) -> Result<Option<bool>> {
        let Reply::Friendship(value) = self
            .group_read([id(group)?, id(viewer)?, id(target)?])
            .await?
        else {
            anyhow::bail!("expected group friendship")
        };
        Ok(value)
    }

    pub async fn group_settings(
        &self,
        group: u64,
        viewer: u64,
    ) -> Result<Option<GroupSettingsData>> {
        let Reply::Settings(row) = self.group_read([id(group)?, id(viewer)?, 0]).await? else {
            anyhow::bail!("expected group settings")
        };
        let Some(s) = row else { return Ok(None) };
        let p = s.policy;
        ensure!((0..=2).contains(&p.join_policy), "invalid join policy");
        Ok(Some(GroupSettingsData {
            join_need_approval: p.join_policy == 1,
            member_can_invite: p.allow_member_invite,
            allow_member_add_friend: p.allow_member_add_friend,
            allow_search: p.allow_search,
            join_policy: p.join_policy.try_into()?,
            all_muted: p.all_muted,
            allow_member_post: p.allow_member_post,
            forbid_forward: p.forbid_forward,
            max_members: s.max_members.try_into()?,
            announcement: s.announcement,
            description: s.description,
            created_at: s.created_at.try_into()?,
            updated_at: s.updated_at.try_into()?,
        }))
    }
}

#[cfg(feature = "directory-link")]
#[test]
fn group_read_checks_scope_identity_and_framing() -> Result<()> {
    let ids = [1i64, 2, 3];
    let mut data = vec![1];
    codec().serialize_into(&mut data, &(ids, Reply::Friendship(Some(false))))?;
    assert!(matches!(
        decode(ids, &data)?,
        Reply::Friendship(Some(false))
    ));
    assert!(decode([1, 3, 2], &data).is_err());
    assert!(decode(ids, &data[..data.len() - 1]).is_err());
    data.push(0);
    assert!(decode(ids, &data).is_err());
    data.truncate(1);
    codec().serialize_into(&mut data, &(ids, Reply::Policy(None)))?;
    assert!(decode(ids, &data).is_err());
    Ok(())
}

#[derive(Serialize, Deserialize)]
pub enum Mutation {
    Settings {
        patch: Patch,
        description: Option<String>,
        announcement: Option<String>,
        max_members: Option<i32>,
    },
    Mute(bool),
}

#[derive(Serialize, Deserialize)]
pub enum Outcome {
    Forbidden,
    Invalid,
    Applied {
        previous_mute: bool,
        description_changed: bool,
    },
}

async fn apply(
    conn: &mut sqlx::PgConnection,
    group: i64,
    actor: i64,
    change: Mutation,
) -> Result<Outcome> {
    ensure!(group > 0 && actor > 0, "invalid group write scope");
    let Some((owner,previous_mute,old)) = sqlx::query_as::<_,(i64,bool,Option<String>)>(
        "SELECT owner_id, all_muted, description FROM privchat_groups WHERE group_id=$1 AND status=0 FOR UPDATE")
        .bind(group).fetch_optional(&mut *conn).await? else {return Ok(Outcome::Forbidden)};
    let role = sqlx::query_scalar::<_, i16>(
        "SELECT role FROM privchat_group_members
        WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL FOR SHARE",
    )
    .bind(group)
    .bind(actor)
    .fetch_optional(&mut *conn)
    .await?;
    let is_owner = actor == owner && role == Some(0);
    let (p, description, announcement, max_members) = match change {
        Mutation::Settings {
            patch,
            description,
            announcement,
            max_members,
        } if is_owner => (patch, description, announcement, max_members),
        Mutation::Mute(muted) if is_owner || role == Some(1) => (
            Patch {
                all_muted: Some(muted),
                ..Default::default()
            },
            None,
            None,
            None,
        ),
        _ => return Ok(Outcome::Forbidden),
    };
    if p.join_policy.is_some_and(|n| !(0..=2).contains(&n)) {
        return Ok(Outcome::Invalid);
    }
    if let Some(limit) = max_members {
        if limit <= 0
            || sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM privchat_group_members WHERE group_id=$1 AND left_at IS NULL",
            )
            .bind(group)
            .fetch_one(&mut *conn)
            .await?
                > i64::from(limit)
        {
            return Ok(Outcome::Invalid);
        }
    }
    let description_changed = description.is_some() && old != description;
    let result=sqlx::query("UPDATE privchat_groups SET
        allow_search=COALESCE($2,allow_search),join_policy=COALESCE($3,join_policy),
        allow_member_invite=COALESCE($4,allow_member_invite),allow_member_add_friend=COALESCE($5,allow_member_add_friend),
        all_muted=COALESCE($6,all_muted),allow_member_post=COALESCE($7,allow_member_post),
        forbid_forward=COALESCE($8,forbid_forward),description=COALESCE($9,description),
        settings=CASE WHEN $10::text IS NULL THEN settings ELSE jsonb_set(COALESCE(settings,'{}'::jsonb),'{announcement}',to_jsonb($10::text)) END,
        max_members=COALESCE($11,max_members),updated_at=$12 WHERE group_id=$1")
        .bind(group).bind(p.allow_search).bind(p.join_policy).bind(p.allow_member_invite)
        .bind(p.allow_member_add_friend).bind(p.all_muted).bind(p.allow_member_post)
        .bind(p.forbid_forward).bind(description).bind(announcement).bind(max_members)
        .bind(chrono::Utc::now().timestamp_millis()).execute(conn).await?;
    ensure!(result.rows_affected() == 1, "group write lost");
    Ok(Outcome::Applied {
        previous_mute,
        description_changed,
    })
}

#[cfg(feature = "directory-link")]
pub(crate) async fn write_in(conn: &mut sqlx::PgConnection, data: &[u8]) -> Result<Vec<u8>> {
    ensure!(data.len() <= 65536, "oversize group settings");
    let (version, group, actor, change): (u8, i64, i64, Mutation) =
        codec().with_limit(65536).deserialize(data)?;
    ensure!(version == 1, "group write version");
    Ok(codec().serialize(&(
        version,
        group,
        actor,
        apply(conn, group, actor, change).await?,
    ))?)
}

impl super::entities::Reads<'_> {
    pub async fn write_policy(&self, group: u64, actor: u64, change: Mutation) -> Result<Outcome> {
        let (group, actor) = (id(group)?, id(actor)?);
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            let request = codec()
                .with_limit(65536)
                .serialize(&(1u8, group, actor, change))?;
            let reply = remote.group_write(&request).await?;
            let (v, g, a, value): (u8, i64, i64, Outcome) = codec().deserialize(&reply)?;
            ensure!((v, g, a) == (1, group, actor), "group write reply mismatch");
            return Ok(value);
        }
        let mut tx = self.pool()?.begin().await?;
        let result = apply(&mut tx, group, actor, change).await?;
        tx.commit().await?;
        Ok(result)
    }
}
