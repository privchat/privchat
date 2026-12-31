use crate::regional::{self, Image, SubmitImage};
use crate::repository::PgMessageRepository;
use crate::service::message_service::MessageService;
use anyhow::{Context, Result};
use privchat_logic::membership::{join_notice::GroupJoinNotice, Change, Membership};
use sqlx::Acquire;

fn change() -> Change {
    Change::Join {
        role: 2,
        inviter: None,
    }
}

/// The order guard covers planning, preflight, proposal and projection.
pub(crate) async fn commit(
    repo: &PgMessageRepository,
    view: Option<&privchat_internal::directory_agent::View>,
    group: u64,
    user: u64,
    name: &str,
) -> Result<Option<u64>> {
    let _order = regional::order().await?;
    let pool = repo.pool();
    let (ch, uid) = (i64::try_from(group)?, i64::try_from(user)?);
    if regional::enabled() {
        let Some(m) = regional::membership::preflight(view, pool, ch, uid, change()).await? else {
            return Ok(None);
        };
        let mut tx = pool.begin().await?;
        let mut preview = tx.begin().await?;
        let (image, id) = stage(repo, &mut preview, m, user, name).await?;
        preview.rollback().await?;
        image.persist(&mut tx).await?;
        tx.rollback().await?;
        image.submit_projected().await?;
        Ok(Some(id))
    } else {
        let mut tx = pool.begin().await?;
        // Match send lock order (PTS then channel). Use a new snapshot for
        // the membership check after a concurrent first join has committed.
        sqlx::query(
            "INSERT INTO privchat_channel_pts(channel_id,current_pts,created_at,updated_at)
            VALUES ($1,0,now_millis(),now_millis()) ON CONFLICT(channel_id) DO NOTHING",
        )
        .bind(ch)
        .execute(&mut *tx)
        .await?;
        sqlx::query("SELECT current_pts FROM privchat_channel_pts WHERE channel_id=$1 FOR UPDATE")
            .bind(ch)
            .fetch_one(&mut *tx)
            .await?;
        let Some(m) = Membership::plan(&mut tx, ch, uid, change()).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        let (_, id) = stage(repo, &mut tx, m, user, name).await?;
        tx.commit().await?;
        Ok(Some(id))
    }
}

pub(crate) async fn stage(
    repo: &PgMessageRepository,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    membership: Membership,
    user: u64,
    name: &str,
) -> Result<(Image, u64)> {
    membership.persist(tx).await?;
    let content = serde_json::json!({"message_type":"system","template":"system.member_joined",
        "refs":[{"type":"user","target_id":user.to_string(),"text":name}]})
    .to_string();
    let event = MessageService::persist_group_system_message_in_transaction(
        repo,
        tx,
        membership.channel as u64,
        content,
    )
    .await?;
    let Image::V1(notice) = Image::capture(tx, event as i64, None, None).await? else {
        anyhow::bail!("missing join notice")
    };
    let id = notice.commit["server_msg_id"]
        .as_u64()
        .context("missing announcement message ID")?;
    let joined = GroupJoinNotice {
        membership,
        notice: *notice,
    };
    joined.validate()?;
    joined.check_audience(tx).await?;
    Ok((Image::GroupJoinNotice(Box::new(joined)), id))
}
