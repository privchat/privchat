//! Database checks and writes for frozen join requests.
use anyhow::{ensure, Result};
pub use privchat_internal::group_record::{
    Application, JoinMethod, JoinRequest, JoinRequestStatus,
};
use sqlx::{Postgres, Transaction};

pub(super) async fn moderator(
    tx: &mut Transaction<'_, Postgres>,
    ch: i64,
    actor: i64,
) -> Result<()> {
    let allowed:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_group_members WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL AND role IN (0,1) FOR SHARE)")
        .bind(ch).bind(actor).fetch_one(&mut **tx).await?;
    ensure!(allowed, "approval requires an active moderator");
    Ok(())
}

pub(super) async fn persist(
    command: &Application,
    tx: &mut Transaction<'_, Postgres>,
    ch: i64,
    user: i64,
) -> Result<()> {
    command.validate(ch, user)?;
    let changed = match command {
        Application::Create(r) => {
            let (kind, reference) = match &r.method {
                JoinMethod::MemberInvite { inviter_id } => ("member_invite", inviter_id),
                JoinMethod::QRCode { qr_code_id } => ("qrcode", qr_code_id),
            };
            sqlx::query("INSERT INTO privchat_group_join_requests
                (request_id,group_id,user_id,method_type,method_ref,status,message,created_at,updated_at,expires_at)
                VALUES ($1,$2,$3,$4,$5,0,$6,$7,$8,$9)")
                .bind(&r.request_id).bind(ch).bind(user).bind(kind).bind(reference).bind(&r.message)
                .bind(r.created_at).bind(r.updated_at).bind(r.expires_at).execute(&mut **tx).await?
        }
        Application::Reject {
            request,
            handler,
            reason,
            at,
        } => {
            moderator(tx, ch, *handler).await?;
            sqlx::query("UPDATE privchat_group_join_requests SET status=2,handler_id=$4,reject_reason=$5,updated_at=$6
                WHERE request_id=$1 AND group_id=$2 AND user_id=$3 AND status=0 AND (expires_at IS NULL OR expires_at>=$6)")
                .bind(request).bind(ch).bind(user).bind(handler).bind(reason).bind(at).execute(&mut **tx).await?
        }
        Application::Expire { request, at } => {
            sqlx::query(
                "UPDATE privchat_group_join_requests SET status=3,updated_at=$4
            WHERE request_id=$1 AND group_id=$2 AND user_id=$3 AND status=0 AND expires_at<$4",
            )
            .bind(request)
            .bind(ch)
            .bind(user)
            .bind(at)
            .execute(&mut **tx)
            .await?
        }
    };
    ensure!(
        changed.rows_affected() == 1,
        "join request predecessor mismatch"
    );
    Ok(())
}
