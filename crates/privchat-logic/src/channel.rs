//! Initial channel rows and version allocation. Replays never allocate IDs.
use crate::identity::{USER_TYPE_PERSONAL_ASSISTANT, USER_TYPE_SYSTEM};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};

/// Read only. A miss must never reserve a channel ID or sync version.
pub async fn lookup_direct(pool: &sqlx::PgPool, left: i64, right: i64) -> Result<Option<i64>> {
    ensure!(left > 0 && left < right, "invalid direct pair");
    let id: Option<i64> = sqlx::query_scalar(
        "SELECT channel_id FROM privchat_channels WHERE channel_type=0
         AND ((direct_user1_id=$1 AND direct_user2_id=$2)
           OR (direct_user1_id=$2 AND direct_user2_id=$1)) LIMIT 1",
    )
    .bind(left)
    .bind(right)
    .fetch_optional(pool)
    .await?;
    ensure!(id.is_none_or(|n| n > 0), "invalid direct channel ID");
    Ok(id)
}

mod kind;
pub use kind::ChannelType;
mod standalone_direct;
mod group_plan;
pub mod account_detail;
pub mod device_list;
pub mod account_search;
pub mod cursors;
pub mod detail;
pub mod heads;
pub mod preference;
pub mod entities;
pub mod index;
pub mod snapshot;
pub use group_plan::GroupIntent;

pub struct InitialGroup<'a> {
    pub owner: u64,
    pub member_ids: &'a [u64],
    pub name: Option<&'a str>,
    pub description: Option<&'a str>,
    pub capacity: usize,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CreateGroup {
    pub channel: i64,
    owner: i64,
    name: String,
    description: Option<String>,
    capacity: i32,
    qr: String,
    created: i64,
    group_version: i64,
    channel_version: i64,
    members: Vec<i64>,
    member_versions: Vec<i64>,
    user_versions: Vec<i64>,
}

impl CreateGroup {
    pub fn validate(&self) -> Result<()> {
        let n = self.members.len();
        ensure!(
            self.channel > 0
                && self.owner > 0
                && self.created > 0
                && !self.name.trim().is_empty()
                && self.name.chars().count() <= 128
                && !self.qr.is_empty()
                && self.qr.len() <= 16
                && self.capacity > 0
                && n <= self.capacity as usize
                && self.members.binary_search(&self.owner).is_ok()
                && self.members.first().is_some_and(|v| *v > 0)
                && self.members.windows(2).all(|w| w[0] < w[1]),
            "invalid initial group"
        );
        ensure!(
            self.group_version > 0
                && self.channel_version > 0
                && self.member_versions.len() == n
                && self.user_versions.len() == n
                && self
                    .member_versions
                    .iter()
                    .chain(&self.user_versions)
                    .all(|v| *v > 0)
                && self.member_versions.windows(2).all(|w| w[0] < w[1])
                && self.user_versions.windows(2).all(|w| w[0] < w[1])
                && self.user_versions[0] > self.channel_version,
            "invalid initial sync versions"
        );
        Ok(())
    }

    pub async fn plan(
        tx: &mut Transaction<'_, Postgres>,
        req: InitialGroup<'_>,
        make_qr: impl FnOnce() -> String,
    ) -> Result<Self> {
        let owner = i64::try_from(req.owner)?;
        let capacity = req.capacity;
        let mut members = req
            .member_ids
            .iter()
            .copied()
            .map(i64::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        members.push(owner);
        members.sort_unstable();
        members.dedup();
        ensure!(members.len() <= capacity, "group exceeds capacity");
        let users:Vec<(i64,i16)>=sqlx::query_as("SELECT user_id,coalesce(user_type,0::smallint) FROM privchat_users WHERE user_id=ANY($1) ORDER BY user_id FOR SHARE")
            .bind(&members).fetch_all(&mut **tx).await?;
        ensure!(
            users.len() == members.len()
                && users.iter().all(|&(uid, kind)| uid == owner
                    || !matches!(kind, USER_TYPE_SYSTEM | USER_TYPE_PERSONAL_ASSISTANT)),
            "unavailable initial group member"
        );
        let (channel,group_version,channel_version)=sqlx::query_as("SELECT nextval('privchat_channels_channel_id_seq'),nextval('privchat_group_sync_version_seq'),nextval('privchat_channel_entity_sync_version_seq')")
            .fetch_one(&mut **tx).await?;
        let versions:Vec<(i64,i64)>=sqlx::query_as("SELECT nextval('privchat_group_member_sync_version_seq'),nextval('privchat_channel_entity_sync_version_seq') FROM generate_series(1,$1::integer)")
            .bind(i32::try_from(members.len())?).fetch_all(&mut **tx).await?;
        let (member_versions, user_versions) = versions.into_iter().unzip();
        let command = Self {
            channel,
            owner,
            name: req.name.context("missing group name")?.to_owned(),
            description: req.description.map(str::to_owned),
            capacity: capacity.try_into()?,
            qr: make_qr(),
            created: chrono::Utc::now().timestamp_millis(),
            group_version,
            channel_version,
            members,
            member_versions,
            user_versions,
        };
        command.validate()?;
        Ok(command)
    }

    pub async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        let id = self.channel;
        let count = i32::try_from(self.members.len())?;
        sqlx::query("INSERT INTO privchat_groups(group_id,name,description,owner_id,max_members,member_count,created_at,updated_at,qr_key,sync_version)
            VALUES($1,$2,$3,$4,$5,$6,$7,$7,$8,$9)")
            .bind(id).bind(&self.name).bind(&self.description).bind(self.owner).bind(self.capacity)
            .bind(count).bind(self.created).bind(&self.qr).bind(self.group_version).execute(&mut **tx).await?;
        // Membership triggers bump existing channels. Seed the initial version
        // explicitly after inserting the initial members, before publishing it.
        sqlx::query("INSERT INTO privchat_group_members(group_id,user_id,role,joined_at,updated_at,sync_version)
            SELECT $1,u,CASE WHEN u=$2 THEN 0 ELSE 2 END,$3,$3,v FROM unnest($4::bigint[],$5::bigint[]) AS m(u,v)")
            .bind(id).bind(self.owner).bind(self.created).bind(&self.members).bind(&self.member_versions).execute(&mut **tx).await?;
        sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,group_id,created_at,updated_at,membership_version,sync_version)
            VALUES($1,1,$1,$2,$2,$3,$4)")
            .bind(id).bind(self.created).bind(count as i64).bind(self.channel_version).execute(&mut **tx).await?;
        sqlx::query(
            "INSERT INTO privchat_channel_participants(channel_id,user_id,role,joined_at)
            SELECT $1,user_id,role,joined_at FROM privchat_group_members WHERE group_id=$1",
        )
        .bind(id)
        .execute(&mut **tx)
        .await?;
        sqlx::query("INSERT INTO privchat_user_channels(user_id,channel_id,unread_count,is_pinned,is_muted,updated_at,sync_version)
            SELECT u,$1,0,false,false,$2,v FROM unnest($3::bigint[],$4::bigint[]) AS m(u,v)")
            .bind(id).bind(self.created).bind(&self.members).bind(&self.user_versions).execute(&mut **tx).await?;
        sqlx::query("INSERT INTO privchat_channel_membership_interval(channel_id,user_id,joined_pts,created_at)
            SELECT $1,u,0,$2 FROM unnest($3::bigint[]) AS m(u)")
            .bind(id).bind(self.created).bind(&self.members).execute(&mut **tx).await?;
        Ok(())
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct CreateDirect {
    pub channel: i64,
    left: i64,
    right: i64,
    source: Option<String>,
    source_id: Option<String>,
    created: i64,
    versions: [i64; 3],
}

impl CreateDirect {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.channel > 0
                && self.left > 0
                && self.left < self.right
                && self.created > 0
                && self.versions[0] > 0
                && self.versions.windows(2).all(|w| w[0] < w[1])
                && self.source.as_ref().is_none_or(|s| s.chars().count() <= 64)
                && self
                    .source_id
                    .as_ref()
                    .is_none_or(|s| s.chars().count() <= 256),
            "invalid direct channel"
        );
        Ok(())
    }

    pub async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id,direct_user2_id,create_source,create_source_id,created_at,updated_at,sync_version)
            VALUES($1,0,$2,$3,$4,$5,$6,$6,$7)")
            .bind(self.channel).bind(self.left).bind(self.right).bind(&self.source).bind(&self.source_id)
            .bind(self.created).bind(self.versions[0]).execute(&mut **tx).await?;
        sqlx::query(
            "INSERT INTO privchat_channel_participants(channel_id,user_id,role,joined_at)
            VALUES($1,$2,2,$4),($1,$3,2,$4)",
        )
        .bind(self.channel)
        .bind(self.left)
        .bind(self.right)
        .bind(self.created)
        .execute(&mut **tx)
        .await?;
        sqlx::query("INSERT INTO privchat_user_channels(channel_id,user_id,unread_count,is_pinned,is_muted,updated_at,sync_version)
            VALUES($1,$2,0,false,false,$4,$5),($1,$3,0,false,false,$4,$6)")
            .bind(self.channel).bind(self.left).bind(self.right).bind(self.created)
            .bind(self.versions[1]).bind(self.versions[2]).execute(&mut **tx).await?;
        Ok(())
    }

    pub async fn plan(
        tx: &mut Transaction<'_, Postgres>,
        left: i64,
        right: i64,
        source: Option<&str>,
        source_id: Option<&str>,
    ) -> Result<DirectPlan> {
        ensure!(left > 0 && left < right, "invalid direct pair");
        // Allocate a sync version only for a missing side. An ordinary reopen
        // must not advance either entity sequence or write a WAL entry.
        let current: Option<(i64, i64, i64)> = sqlx::query_as(
            "SELECT c.channel_id,
              CASE WHEN l.user_id IS NULL THEN nextval('privchat_channel_entity_sync_version_seq') ELSE 0 END,
              CASE WHEN r.user_id IS NULL THEN nextval('privchat_channel_entity_sync_version_seq') ELSE 0 END
             FROM privchat_channels c
             LEFT JOIN privchat_user_channels l ON l.channel_id=c.channel_id AND l.user_id=$1
             LEFT JOIN privchat_user_channels r ON r.channel_id=c.channel_id AND r.user_id=$2
             WHERE c.channel_type=0 AND LEAST(c.direct_user1_id,c.direct_user2_id)=$1
               AND GREATEST(c.direct_user1_id,c.direct_user2_id)=$2"
        ).bind(left).bind(right).fetch_optional(&mut **tx).await?;
        if let Some((channel, a, b)) = current {
            if a == 0 && b == 0 {
                return Ok(DirectPlan::Existing(channel.try_into()?));
            }
            return Ok(DirectPlan::Repair(RepairDirect {
                channel, left, right, updated: chrono::Utc::now().timestamp_millis(),
                versions: [a, b],
            }));
        }
        let (channel,a,b,c)=sqlx::query_as("SELECT nextval('privchat_channels_channel_id_seq'),
            nextval('privchat_channel_entity_sync_version_seq'),nextval('privchat_channel_entity_sync_version_seq'),
            nextval('privchat_channel_entity_sync_version_seq')").fetch_one(&mut **tx).await?;
        Ok(DirectPlan::New(Self {
            channel,
            left,
            right,
            source: source.map(str::to_owned),
            source_id: source_id.map(str::to_owned),
            created: chrono::Utc::now().timestamp_millis(),
            versions: [a, b, c],
        }))
    }
}

/// Repair missing user views without changing channel history or settings.
#[derive(Clone, Serialize, Deserialize)]
pub struct RepairDirect {
    pub channel: i64,
    left: i64,
    right: i64,
    updated: i64,
    // Zero preserves an existing side, positive values are frozen at planning.
    versions: [i64; 2],
}

impl RepairDirect {
    pub fn validate(&self) -> Result<()> {
        let [a, b] = self.versions;
        ensure!(self.channel > 0 && self.left > 0 && self.left < self.right
            && self.updated > 0 && a >= 0 && b >= 0 && a != b,
            "invalid direct repair");
        Ok(())
    }

    pub async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        self.validate()?;
        sqlx::query_scalar::<_, i64>(
            "SELECT channel_id FROM privchat_channels WHERE channel_id=$1 AND channel_type=0
               AND LEAST(direct_user1_id,direct_user2_id)=$2
               AND GREATEST(direct_user1_id,direct_user2_id)=$3 FOR SHARE"
        ).bind(self.channel).bind(self.left).bind(self.right)
            .fetch_one(&mut **tx).await.context("direct repair pair changed")?;
        self.insert_missing(tx).await
    }

    async fn insert_missing(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        for (user, version) in [self.left, self.right].into_iter().zip(self.versions) {
            if version == 0 {
                continue;
            }
            sqlx::query(
                "INSERT INTO privchat_user_channels(channel_id,user_id,updated_at,sync_version)
                 VALUES($1,$2,$3,$4) ON CONFLICT(user_id,channel_id) DO NOTHING"
            ).bind(self.channel).bind(user).bind(self.updated).bind(version)
                .execute(&mut **tx).await?;
        }
        Ok(())
    }
}

pub enum DirectPlan {
    Existing(u64),
    Repair(RepairDirect),
    New(CreateDirect),
}

impl DirectPlan {
    /// Preview all constraints before proposing. Only Raft projection may commit the rows.
    pub async fn preview(
        pool: &sqlx::PgPool,
        left: i64,
        right: i64,
        source: Option<&str>,
        source_id: Option<&str>,
    ) -> Result<Self> {
        let mut tx = pool.begin().await?;
        let plan = CreateDirect::plan(&mut tx, left, right, source, source_id).await?;
        if let Self::New(cmd) = &plan {
            cmd.validate()?;
            cmd.persist(&mut tx).await?;
        }
        if let Self::Repair(cmd) = &plan {
            cmd.validate()?;
            // The planner only needs SELECT on the channel. The projection
            // writer rechecks and locks the canonical pair before insertion.
            cmd.insert_missing(&mut tx).await?;
        }
        tx.rollback().await?;
        Ok(plan)
    }

    #[cfg(feature = "directory-link")]
    pub(crate) fn reply(&self, left: i64, right: i64) -> Result<Vec<u8>> {
        let mut buf = Vec::with_capacity(57);
        let (tag, channel) = match self {
            Self::Existing(id) => (1, i64::try_from(*id)?),
            Self::New(cmd) => (2, cmd.channel),
            Self::Repair(cmd) => (3, cmd.channel),
        };
        ensure!(channel > 0, "invalid direct ID");
        buf.push(tag);
        for n in [left, right, channel] {
            buf.extend_from_slice(&n.to_be_bytes());
        }
        if let Self::New(cmd) = self {
            for n in std::iter::once(cmd.created).chain(cmd.versions) {
                buf.extend_from_slice(&n.to_be_bytes());
            }
        }
        if let Self::Repair(cmd) = self {
            cmd.validate()?;
            ensure!((cmd.left, cmd.right) == (left, right), "wrong repair pair");
            for n in [cmd.updated, cmd.versions[0], cmd.versions[1]] {
                buf.extend_from_slice(&n.to_be_bytes());
            }
        }
        Ok(buf)
    }

    #[cfg(feature = "directory-link")]
    pub async fn remote(
        remote: &privchat_internal::directory_link::moderation::Remote<'_>,
        left: i64,
        right: i64,
        source: Option<&str>,
        source_id: Option<&str>,
    ) -> Result<Self> {
        let reply = remote.direct(left, right, source, source_id).await?;
        Self::decode(&reply, left, right, source, source_id)
    }

    #[cfg(feature = "directory-link")]
    fn decode(
        data: &[u8],
        left: i64,
        right: i64,
        source: Option<&str>,
        source_id: Option<&str>,
    ) -> Result<Self> {
        ensure!(
            privchat_internal::directory_link::moderation::direct_plan_shape(data),
            "invalid direct reply"
        );
        let number =
            |offset: usize| i64::from_be_bytes(data[offset..offset + 8].try_into().unwrap());
        ensure!(
            left > 0 && left < right && number(1) == left && number(9) == right && number(17) > 0,
            "wrong direct pair or channel"
        );
        if data[0] == 1 {
            return Ok(Self::Existing(number(17) as u64));
        }
        if data[0] == 3 {
            let cmd = RepairDirect {
                channel: number(17), left, right, updated: number(25),
                versions: [number(33), number(41)],
            };
            cmd.validate()?;
            return Ok(Self::Repair(cmd));
        }
        let cmd = CreateDirect {
            channel: number(17),
            left,
            right,
            source: source.map(str::to_owned),
            source_id: source_id.map(str::to_owned),
            created: number(25),
            versions: [number(33), number(41), number(49)],
        };
        cmd.validate()?;
        Ok(Self::New(cmd))
    }
}

#[cfg(all(test, feature = "directory-link"))]
#[test]
fn moderation_direct_reply_is_bound_to_pair_and_version_order() {
    let cmd = DirectPlan::New(CreateDirect {
        channel: 9,
        left: 2,
        right: 3,
        source: None,
        source_id: None,
        created: 8,
        versions: [1, 2, 3],
    });
    let mut wire = cmd.reply(2, 3).unwrap();
    let decode = |data: &[u8]| DirectPlan::decode(data, 2, 3, None, None);
    assert!(matches!(decode(&wire), Ok(DirectPlan::New(_))));
    for n in 0..wire.len() {
        assert!(decode(&wire[..n]).is_err());
    }
    assert!(DirectPlan::decode(&wire, 2, 4, None, None).is_err());
    wire[56] = 2;
    assert!(decode(&wire).is_err());
    let repair = DirectPlan::Repair(RepairDirect {
        channel: 9, left: 2, right: 3, updated: 12, versions: [0, 11],
    });
    assert!(repair.reply(2, 4).is_err());
    let mut payload = repair.reply(2, 3).unwrap();
    assert!(matches!(decode(&payload), Ok(DirectPlan::Repair(_))));
    for n in 0..payload.len() {
        assert!(decode(&payload[..n]).is_err());
    }
    assert!(DirectPlan::decode(&payload, 2, 4, None, None).is_err());
    payload[41..].fill(0);
    assert!(decode(&payload).is_err());
    payload[41..].fill(255);
    assert!(decode(&payload).is_err());
    let mut old = DirectPlan::Existing(4).reply(2, 3).unwrap();
    assert!(matches!(decode(&old), Ok(DirectPlan::Existing(4))));
    old.push(0);
    assert!(decode(&old).is_err());
}

/// Only the projected private conversation for the requested pair may satisfy a read.
#[derive(sqlx::FromRow, Serialize, Deserialize)]
pub struct DirectRow {
    pub channel_id: i64,
    pub direct_user1_id: i64,
    pub direct_user2_id: i64,
    pub last_message_id: Option<i64>,
    pub last_message_at: Option<i64>,
    pub message_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub sync_version: i64,
}
impl DirectRow {
    fn check(&self, left: i64, right: i64, id: i64) -> Result<()> {
        ensure!(
            left > 0
                && left < right
                && id > 0
                && self.channel_id == id
                && self.direct_user1_id.min(self.direct_user2_id) == left
                && self.direct_user1_id.max(self.direct_user2_id) == right,
            "wrong projected direct channel"
        );
        Ok(())
    }
    pub async fn read(pool: &sqlx::PgPool, left: i64, right: i64, id: i64) -> Result<Self> {
        Self::read_from(pool, left, right, id).await
    }
    async fn read_from<'a>(conn: impl sqlx::Executor<'a,Database=Postgres>, left:i64, right:i64, id:i64)->Result<Self>{
        let row=sqlx::query_as::<_,Self>("SELECT channel_id,direct_user1_id,direct_user2_id,last_message_id,last_message_at,message_count,created_at,updated_at,sync_version FROM privchat_channels c WHERE c.channel_id=$1 AND c.channel_type=0
             AND EXISTS (SELECT FROM privchat_user_channels WHERE channel_id=c.channel_id AND user_id=$2)
             AND EXISTS (SELECT FROM privchat_user_channels WHERE channel_id=c.channel_id AND user_id=$3)")
            .bind(id).bind(left).bind(right).fetch_one(conn).await?;
        row.check(left, right, id)?;
        Ok(row)
    }
    #[cfg(feature = "directory-link")]
    fn codec() -> impl bincode::Options {
        use bincode::Options;
        bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_big_endian()
            .with_limit(80)
            .reject_trailing_bytes()
    }
    #[cfg(feature = "directory-link")]
    pub(crate) fn reply(&self) -> Result<Vec<u8>> {
        use bincode::Options;
        let mut data = vec![1];
        Self::codec().serialize_into(&mut data, self)?;
        Ok(data)
    }
    #[cfg(feature = "directory-link")]
    pub async fn remote(
        remote: &privchat_internal::directory_link::moderation::Remote<'_>,
        left: i64,
        right: i64,
        id: i64,
    ) -> Result<Self> {
        use bincode::Options;
        let data = remote.direct_read(left, right, id).await?;
        let row: Self = Self::codec().deserialize(&data[1..])?;
        row.check(left, right, id)?;
        Ok(row)
    }
}
