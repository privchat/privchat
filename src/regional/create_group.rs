//! One command installs a group and all of its initial membership projections.
use super::*;
use crate::model::channel::CreateChannelRequest;
use privchat_logic::channel::{GroupIntent, InitialGroup};
use sqlx::PgPool;

#[cfg(test)]
use privchat_logic::channel::CreateGroup;

#[cfg(test)]
async fn plan(
    tx: &mut Transaction<'_, Postgres>,
    owner: u64,
    req: &CreateChannelRequest,
    capacity: usize,
) -> Result<CreateGroup> {
    CreateGroup::plan(
        tx,
        privchat_logic::channel::InitialGroup {
            owner,
            capacity,
            member_ids: &req.member_ids,
            name: req.name.as_deref(),
            description: req.description.as_deref(),
        },
        crate::rpc::qr::generate_qr_key,
    )
    .await
}

// Caller holds ORDER through cache publication.
pub(crate) async fn commit(
    pool: &PgPool,
    view: Option<&privchat_internal::directory_agent::View>,
    owner: u64,
    request: &CreateChannelRequest,
    capacity: usize,
) -> Result<u64> {
    let intent = GroupIntent::new(
        InitialGroup {
            owner,
            capacity,
            member_ids: &request.member_ids,
            name: request.name.as_deref(),
            description: request.description.as_deref(),
        },
        crate::rpc::qr::generate_qr_key(),
    )?;
    let command = if let Some(view) = view {
        intent
            .remote(&privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            })
            .await?
    } else {
        intent.preview(pool).await?
    };
    let channel = command.channel as u64;
    let image = Image::CreateGroup(Box::new(command));
    image.submit_projected().await?;
    Ok(channel)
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
        assert!(plan(&mut tx, owner, &req, 1).await.is_err());
        let group = plan(&mut tx, owner, &req, 2).await?;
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
