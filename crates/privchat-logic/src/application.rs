//! Join request state and projection within a group transaction.
use anyhow::{ensure, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};

/// 加群请求状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinRequestStatus {
    Pending = 0,  // 待审批
    Approved = 1, // 已同意
    Rejected = 2, // 已拒绝
    Expired = 3,  // 已过期
}

/// 加群方式
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinMethod {
    /// 成员邀请
    MemberInvite { inviter_id: String },
    /// 二维码
    QRCode { qr_code_id: String },
}

/// 加群请求
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinRequest {
    pub request_id: String,
    pub group_id: u64,
    pub user_id: u64,
    pub method: JoinMethod,
    pub status: JoinRequestStatus,
    pub message: Option<String>, // 申请消息
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub handler_id: Option<u64>,       // 处理人ID
    pub reject_reason: Option<String>, // 拒绝原因
}

#[derive(Clone, Serialize, Deserialize)]
pub enum Application {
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
}
