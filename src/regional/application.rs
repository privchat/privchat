//! Pending join requests share the group's partition and ordering guard.
use super::{
    membership::{Change, Membership},
    *,
};
use crate::service::approval_service::{JoinMethod, JoinRequest, JoinRequestStatus};
use chrono::{DateTime, Utc};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum Application {
    Create(Box<JoinRequest>),
    Reject {
        request: String,
        handler: i64,
        reason: Option<String>,
        at: DateTime<Utc>,
    },
    Expire {
        request: String,
        at: DateTime<Utc>,
    },
}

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

impl Application {
    pub(super) fn validate(&self, ch: i64, user: i64) -> Result<()> {
        match self {
            Self::Create(r) => ensure!(
                r.group_id == ch as u64
                    && r.user_id == user as u64
                    && !r.request_id.is_empty()
                    && r.status == JoinRequestStatus::Pending
                    && r.handler_id.is_none()
                    && r.reject_reason.is_none(),
                "invalid pending request"
            ),
            Self::Reject {
                request, handler, ..
            } => ensure!(!request.is_empty() && *handler > 0, "invalid rejection"),
            Self::Expire { request, .. } => ensure!(!request.is_empty(), "invalid expiration"),
        }
        Ok(())
    }

    pub(super) async fn persist(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        ch: i64,
        user: i64,
    ) -> Result<()> {
        self.validate(ch, user)?;
        let changed = match self {
            Self::Create(r) => {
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
            Self::Reject {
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
            Self::Expire { request, at } => {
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

    // The caller holds ORDER from the pending-row lookup until projection.
    pub(crate) async fn commit(self, pool: &sqlx::PgPool, ch: u64, user: u64) -> Result<()> {
        let mut tx = pool.begin().await?;
        let action = Membership::plan(
            &mut tx,
            ch.try_into()?,
            user.try_into()?,
            Change::Application(self),
        )
        .await?
        .context("request not applicable")?;
        let image = Image::Membership(action);
        image.persist(&mut tx).await?;
        tx.rollback().await?;
        image.submit_projected().await
    }
}
