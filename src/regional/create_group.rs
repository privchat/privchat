//! One command installs a group and all of its initial membership projections.
use super::*;
use crate::model::channel::CreateChannelRequest;
use crate::rpc::helpers::{USER_TYPE_PERSONAL_ASSISTANT, USER_TYPE_SYSTEM};
use sqlx::PgPool;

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
    pub(super) fn validate(&self) -> Result<()> {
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

    async fn plan(
        tx: &mut Transaction<'_, Postgres>,
        owner: u64,
        req: &CreateChannelRequest,
        capacity: usize,
    ) -> Result<Self> {
        let owner = i64::try_from(owner)?;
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
            name: req.name.clone().context("missing group name")?,
            description: req.description.clone(),
            capacity: capacity.try_into()?,
            qr: crate::rpc::qr::generate_qr_key(),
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

    pub(super) async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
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

    // Caller holds ORDER through cache publication.
    pub(crate) async fn commit(
        pool: &PgPool,
        owner: u64,
        request: &CreateChannelRequest,
        capacity: usize,
    ) -> Result<u64> {
        let mut tx = pool.begin().await?;
        let command = Self::plan(&mut tx, owner, request, capacity).await?;
        let channel = command.channel as u64;
        let image = Image::CreateGroup(Box::new(command));
        image.persist(&mut tx).await?;
        tx.rollback().await?;
        image.submit_projected().await?;
        Ok(channel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Acquire;
    #[tokio::test]
    #[ignore = "requires a disposable, migrated PRIVCHAT_TEST_DATABASE_URL"]
    async fn regional_create_group_replay_in_postgres() -> Result<()> {
        let pool = PgPool::connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?).await?;
        let mut tx = pool.begin().await?;
        let owner = 99331001;
        let member = 99331002;
        for user in [owner, member] {
            sqlx::query("INSERT INTO privchat_users(user_id,username,qr_key) VALUES($1,$2,$3)")
                .bind(user as i64)
                .bind(format!("group_{user}"))
                .bind(crate::rpc::qr::generate_qr_key())
                .execute(&mut *tx)
                .await?;
        }
        let req = CreateChannelRequest {
            channel_type: crate::model::channel::ChannelType::Group,
            name: Some("atomic".into()),
            description: Some("frozen".into()),
            member_ids: vec![member, owner, member],
            is_public: Some(false),
            max_members: Some(2),
        };
        assert!(CreateGroup::plan(&mut tx, owner, &req, 1).await.is_err());
        let group = CreateGroup::plan(&mut tx, owner, &req, 2).await?;
        let id = group.channel;
        let image = Image::CreateGroup(Box::new(group));
        let mut preview = tx.begin().await?;
        image.persist(&mut preview).await?;
        preview.rollback().await?;
        let replay: Image = serde_json::from_slice(&serde_json::to_vec(&image)?)?;
        // Force the last insert to fail after the group, channel and participants were written.
        let mut failed = tx.begin().await?;
        sqlx::query("ALTER TABLE privchat_channel_membership_interval ADD CONSTRAINT fail_initial_interval CHECK (joined_pts>0) NOT VALID")
            .execute(&mut *failed).await?;
        assert!(replay.persist(&mut failed).await.is_err());
        failed.rollback().await?;
        let empty:bool=sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM privchat_groups WHERE group_id=$1) AND NOT EXISTS(SELECT 1 FROM privchat_channels WHERE channel_id=$1)")
            .bind(id).fetch_one(&mut *tx).await?;
        assert!(empty);
        replay.persist(&mut tx).await?;
        let rows:Vec<(i64,i16,i16,i64,i32,i64)>=sqlx::query_as("SELECT m.user_id,m.role,p.role,i.joined_pts,g.member_count,c.membership_version
            FROM privchat_groups g JOIN privchat_channels c ON c.group_id=g.group_id
            JOIN privchat_group_members m ON m.group_id=g.group_id
            JOIN privchat_channel_participants p ON p.channel_id=c.channel_id AND p.user_id=m.user_id
            JOIN privchat_user_channels u ON u.channel_id=c.channel_id AND u.user_id=m.user_id
            JOIN privchat_channel_membership_interval i ON i.channel_id=c.channel_id AND i.user_id=m.user_id
            WHERE g.group_id=$1 ORDER BY m.user_id").bind(id).fetch_all(&mut *tx).await?;
        assert_eq!(
            rows,
            [
                (owner as i64, 0, 0, 0, 2, 2),
                (member as i64, 2, 2, 0, 2, 2)
            ]
        );
        let mut duplicate = tx.begin().await?;
        assert!(replay.persist(&mut duplicate).await.is_err());
        duplicate.rollback().await?;
        tx.rollback().await?;
        Ok(())
    }
}
