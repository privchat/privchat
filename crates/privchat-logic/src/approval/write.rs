//! Fenced standalone approval writes. The caller owns the writer lease transaction.
use super::{codec, id, JoinMethod, JoinRequest, JoinRequestRow, JoinRequestStatus, MAX_REPLY};
use crate::{
    application::Application,
    membership::{Change, Membership},
};
use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};

#[derive(Serialize, Deserialize)]
pub enum Command {
    Create(JoinRequest),
    Approve {
        request: String,
        group: u64,
        user: u64,
        handler: u64,
    },
    Reject {
        request: String,
        handler: u64,
        reason: Option<String>,
    },
    Expire(String),
}
#[derive(Serialize, Deserialize)]
pub enum Reply {
    Pending(JoinRequest),
    Changed,
    Unchanged,
}

impl Command {
    async fn apply(&self, tx: &mut Transaction<'_, Postgres>) -> Result<Reply> {
        let (group, user) = match self {
            Self::Create(r) => (id(r.group_id)?, id(r.user_id)?),
            Self::Approve { group, user, .. } => (id(*group)?, id(*user)?),
            Self::Reject { request, .. } | Self::Expire(request) => {
                let Some(pair): Option<(i64, i64)> = sqlx::query_as(
                    "SELECT group_id,user_id
                FROM privchat_group_join_requests
                WHERE request_id=$1 AND status=0",
                )
                .bind(request)
                .fetch_optional(&mut **tx)
                .await?
                else {
                    return Ok(Reply::Unchanged);
                };
                pair
            }
        };
        // Serialize on the same channel/group pair as membership and QR changes.
        let state = sqlx::query_scalar::<_, i16>(
            "SELECT g.status::smallint
                FROM privchat_groups g
                JOIN privchat_channels c ON c.channel_id=g.group_id AND c.channel_type=1
                WHERE g.group_id=$1
                FOR UPDATE OF c,g",
        )
        .bind(group)
        .fetch_optional(&mut **tx)
        .await?;
        let now = Utc::now();
        if let Self::Expire(request) = self {
            // Deleted groups may leave an orphaned pending row.
            let n = sqlx::query(
                "UPDATE privchat_group_join_requests SET status=3,updated_at=$4
                WHERE request_id=$1 AND group_id=$2 AND user_id=$3 AND status=0 AND expires_at<$4",
            )
            .bind(request)
            .bind(group)
            .bind(user)
            .bind(now)
            .execute(&mut **tx)
            .await?
            .rows_affected();
            return Ok(if n == 1 {
                Reply::Changed
            } else {
                Reply::Unchanged
            });
        }
        ensure!(state == Some(0), "inactive approval group");
        if matches!(self, Self::Create(..) | Self::Approve { .. }) {
            let kind: Option<i16> = sqlx::query_scalar(
                "SELECT user_type FROM privchat_users WHERE user_id=$1 FOR SHARE",
            )
            .bind(user)
            .fetch_optional(&mut **tx)
            .await?;
            ensure!(
                kind.is_some_and(|k| k != crate::identity::USER_TYPE_SYSTEM
                    && k != crate::identity::USER_TYPE_PERSONAL_ASSISTANT),
                "ineligible group member"
            );
        }
        let change = match self {
            Self::Create(r) => {
                ensure!(
                    r.expires_at.is_none_or(|end| end >= now),
                    "expired application"
                );
                match &r.method {
                    JoinMethod::QRCode { qr_code_id } => {
                        Membership::check_qr(tx, group, qr_code_id, 1).await?
                    }
                    JoinMethod::MemberInvite { inviter_id } => {
                        let actor = id(inviter_id.parse()?)?;
                        let valid: bool = sqlx::query_scalar(
                            "SELECT EXISTS(SELECT 1
                FROM privchat_group_members m
                JOIN privchat_groups g USING(group_id)
                WHERE m.group_id=$1 AND m.user_id=$2 AND m.left_at IS NULL
                AND ( g.allow_member_invite OR m.role IN (0,1)))",
                        )
                        .bind(group)
                        .bind(actor)
                        .fetch_one(&mut **tx)
                        .await?;
                        ensure!(valid, "invalid inviter");
                    }
                }
                let old = sqlx::query_as::<_, JoinRequestRow>(
                    "SELECT *
                FROM privchat_group_join_requests
                WHERE group_id=$1 AND user_id=$2 AND status=0
                FOR UPDATE",
                )
                .bind(group)
                .bind(user)
                .fetch_optional(&mut **tx)
                .await?;
                if let Some(row) = old {
                    if row.expires_at.is_none_or(|end| end >= now) {
                        return Ok(Reply::Pending(row.into()));
                    }
                    crate::application::persist(
                        &Application::Expire {
                            request: row.request_id,
                            at: now,
                        },
                        tx,
                        group,
                        user,
                    )
                    .await?;
                }
                Change::Application(Application::Create(Box::new(r.clone())))
            }
            Self::Approve {
                request, handler, ..
            } => Change::Approve {
                request: request.clone(),
                handler: id(*handler)?,
                at: now,
            },
            Self::Reject {
                request,
                handler,
                reason,
            } => {
                let pending: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1
                FROM privchat_group_join_requests
                WHERE request_id=$1 AND group_id=$2 AND user_id=$3 AND status=0
                AND ( expires_at IS NULL OR expires_at>=$4)
                FOR UPDATE)",
                )
                .bind(request)
                .bind(group)
                .bind(user)
                .bind(now)
                .fetch_one(&mut **tx)
                .await?;
                if !pending {
                    return Ok(Reply::Unchanged);
                }
                Change::Application(Application::Reject {
                    request: request.clone(),
                    handler: id(*handler)?,
                    reason: reason.clone(),
                    at: now,
                })
            }
            Self::Expire(_) => unreachable!(),
        };
        let Some(command) = Membership::plan(tx, group, user, change).await? else {
            return Ok(Reply::Unchanged);
        };
        command.persist(tx).await?;
        Ok(match self {
            Self::Create(row) => Reply::Pending(row.clone()),
            _ => Reply::Changed,
        })
    }
}

#[cfg(feature = "directory-link")]
pub(crate) async fn write_reply(
    tx: &mut Transaction<'_, Postgres>,
    data: &[u8],
) -> Result<Vec<u8>> {
    use sha2::{Digest, Sha256};
    let cmd: Command = codec().deserialize(data)?;
    let reply = cmd.apply(tx).await?;
    let out = codec().serialize(&(<[u8; 32]>::from(Sha256::digest(data)), reply))?;
    ensure!(out.len() <= MAX_REPLY, "approval response too large");
    Ok(out)
}
impl crate::channel::access::Request<'_> {
    pub async fn change_approval(&self, cmd: Command) -> Result<Reply> {
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote()? {
            ensure!(!self.regional(), "regional approval requires Raft");
            use sha2::{Digest, Sha256};
            let data = codec().serialize(&cmd)?;
            let bytes = remote.approval_write(&data).await?;
            self.remote()?;
            ensure!(bytes.len() <= MAX_REPLY, "approval reply too large");
            let (binding, reply): ([u8; 32], Reply) = codec().deserialize(&bytes)?;
            ensure!(
                binding == <[u8; 32]>::from(Sha256::digest(data)),
                "approval reply mismatch"
            );
            match (&cmd, &reply) {
                (Command::Create(r), Reply::Pending(row)) => ensure!(
                    row.group_id == r.group_id
                        && row.user_id == r.user_id
                        && row.status == JoinRequestStatus::Pending,
                    "wrong pending applicant"
                ),
                (Command::Create(_), _) | (_, Reply::Pending(_)) => {
                    anyhow::bail!("unexpected approval result")
                }
                _ => (),
            }
            return Ok(reply);
        }
        let mut tx = self.pool()?.begin().await?;
        let reply = cmd.apply(&mut tx).await?;
        tx.commit().await?;
        Ok(reply)
    }
}
