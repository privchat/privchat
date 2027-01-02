//! Group QR lookups and fenced standalone mutations. Regional commits use Membership.
use crate::{
    application::{Application, JoinMethod, JoinRequest, JoinRequestStatus},
    approval::JoinRequestRow,
    membership::{Change, Membership},
};
use anyhow::{ensure, Context, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};

#[derive(PartialEq, Serialize, Deserialize)]
pub enum Request {
    Get(u64, u64),
    Resolve(String),
    Candidate(u64, u64, String),
    Rotate(u64, u64, String),
    Join {
        group: u64,
        user: u64,
        key: String,
        approval: bool,
        message: Option<String>,
    },
}
#[derive(Serialize, Deserialize)]
pub enum Reply {
    Missing,
    Forbidden,
    Conflict,
    Full,
    AlreadyMember,
    Key(String),
    Resolved(u64, i16),
    Joined,
    Pending(JoinRequest),
}

fn valid_id(id: u64) -> bool {
    id > 0 && id <= i64::MAX as u64
}
fn candidate(key: &str) -> bool {
    key.len() == 16 && key.bytes().all(|b| b.is_ascii_alphanumeric())
}
impl Request {
    fn write(&self) -> bool {
        matches!(self, Self::Rotate(..) | Self::Join { .. })
    }
    fn validate(&self) -> Result<()> {
        let ok = match self {
            Self::Get(g, u) => valid_id(*g) && valid_id(*u),
            Self::Resolve(k) => candidate(k),
            Self::Candidate(g, u, k) | Self::Rotate(g, u, k) => {
                valid_id(*g) && valid_id(*u) && candidate(k)
            }
            Self::Join {
                group,
                user,
                key,
                message,
                ..
            } => {
                valid_id(*group)
                    && valid_id(*user)
                    && candidate(key)
                    && message.as_ref().is_none_or(|m| m.len() <= 8192)
            }
        };
        ensure!(ok, "invalid group QR request");
        Ok(())
    }

    async fn read(&self, pool: &PgPool) -> Result<Reply> {
        match self {
            Self::Resolve(key) => {
                let row: Option<(i64, i16)> = sqlx::query_as(
                    "SELECT group_id,join_policy FROM privchat_groups WHERE qr_key=$1 AND status=0",
                )
                .bind(key)
                .fetch_optional(pool)
                .await?;
                Ok(match row {
                    Some((id, policy)) if id > 0 => Reply::Resolved(id as u64, policy),
                    _ => Reply::Missing,
                })
            }
            Self::Get(g, u) | Self::Candidate(g, u, _) => {
                let next = if let Self::Candidate(_, _, n) = self {
                    Some(n)
                } else {
                    None
                };
                let row:Option<(String,i64,Option<i16>,bool)>=sqlx::query_as(
                    "SELECT g.qr_key,g.owner_id,m.role,EXISTS(SELECT 1 FROM privchat_groups WHERE qr_key=$3)
                     FROM privchat_groups g LEFT JOIN privchat_group_members m
                     ON m.group_id=g.group_id AND m.user_id=$2 AND m.left_at IS NULL
                     WHERE g.group_id=$1 AND g.status=0")
                    .bind(*g as i64).bind(*u as i64).bind(next).fetch_optional(pool).await?;
                let Some((key, owner, role, used)) = row else {
                    return Ok(Reply::Missing);
                };
                if !matches!(role, Some(0..=2))
                    || next.is_some() && !can_rotate(owner, *u as i64, role)
                {
                    return Ok(Reply::Forbidden);
                }
                Ok(if used {
                    Reply::Conflict
                } else {
                    Reply::Key(key)
                })
            }
            _ => anyhow::bail!("group QR write on read connection"),
        }
    }

    async fn apply(&self, tx: &mut Transaction<'_, Postgres>) -> Result<Reply> {
        let (g, u) = match self {
            Self::Rotate(g, u, _)
            | Self::Join {
                group: g, user: u, ..
            } => (*g as i64, *u as i64),
            _ => anyhow::bail!("group QR read on write connection"),
        };
        if matches!(self, Self::Join { .. }) {
            let kind: Option<i16> = sqlx::query_scalar(
                "SELECT user_type FROM privchat_users WHERE user_id=$1 FOR SHARE",
            )
            .bind(u)
            .fetch_optional(&mut **tx)
            .await?;
            if matches!(
                kind,
                None | Some(
                    crate::identity::USER_TYPE_SYSTEM
                        | crate::identity::USER_TYPE_PERSONAL_ASSISTANT
                )
            ) {
                return Ok(Reply::Forbidden);
            }
        }
        // Take the channel and group locks before re-reading membership in a fresh snapshot.
        let row: Option<(String, i16, i64)> = sqlx::query_as(
            "SELECT g.qr_key,g.join_policy,g.owner_id FROM privchat_channels c
             JOIN privchat_groups g ON g.group_id=c.channel_id
             WHERE c.channel_id=$1 AND c.channel_type=1 AND g.status=0 FOR UPDATE OF c,g",
        )
        .bind(g)
        .fetch_optional(&mut **tx)
        .await?;
        let Some((current, policy, owner)) = row else {
            return Ok(Reply::Missing);
        };
        let role:Option<i16>=sqlx::query_scalar("SELECT role FROM privchat_group_members WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL FOR SHARE")
            .bind(g).bind(u).fetch_optional(&mut **tx).await?;
        if let Self::Rotate(_, _, next) = self {
            if !can_rotate(owner, u, role) {
                return Ok(Reply::Forbidden);
            }
            if next == &current {
                return Ok(Reply::Conflict);
            }
            // A uniqueness violation must not abort the outer writer lease check.
            use sqlx::Acquire;
            let mut save = tx.begin().await?;
            let result=sqlx::query("UPDATE privchat_groups SET qr_key=$1,updated_at=$2 WHERE group_id=$3 AND qr_key=$4")
                .bind(next).bind(Utc::now().timestamp_millis()).bind(g).bind(&current).execute(&mut *save).await;
            match result {
                Ok(done) => {
                    ensure!(done.rows_affected() == 1, "group QR predecessor changed");
                    save.commit().await?;
                    return Ok(Reply::Key(current));
                }
                Err(e)
                    if e.as_database_error().is_some_and(|db| {
                        db.is_unique_violation()
                            && db.constraint() == Some("ux_privchat_groups_qr_key")
                    }) =>
                {
                    save.rollback().await?;
                    return Ok(Reply::Conflict);
                }
                Err(e) => return Err(e.into()),
            }
        }
        let Self::Join {
            key,
            approval,
            message,
            ..
        } = self
        else {
            unreachable!()
        };
        if current != *key {
            return Ok(Reply::Missing);
        }
        if policy != if *approval { 1 } else { 2 } {
            return Ok(Reply::Forbidden);
        }
        if role.is_some() {
            return Ok(Reply::AlreadyMember);
        }
        let full:bool=sqlx::query_scalar("SELECT max_members IS NOT NULL AND max_members<=(SELECT count(*) FROM privchat_group_members WHERE group_id=$1 AND left_at IS NULL) FROM privchat_groups WHERE group_id=$1")
            .bind(g).fetch_one(&mut **tx).await?;
        if full {
            return Ok(Reply::Full);
        }
        let now = Utc::now();
        let (change, reply) = if *approval {
            let pending=sqlx::query_as::<_,JoinRequestRow>("SELECT * FROM privchat_group_join_requests WHERE group_id=$1 AND user_id=$2 AND status=0 FOR UPDATE")
                .bind(g).bind(u).fetch_optional(&mut **tx).await?;
            if let Some(row) = pending {
                let req = JoinRequest::from(row);
                if req.expires_at.is_none_or(|t| t >= now) {
                    return Ok(Reply::Pending(req));
                }
                sqlx::query("UPDATE privchat_group_join_requests SET status=3,updated_at=$2 WHERE request_id=$1 AND status=0")
                    .bind(req.request_id).bind(now).execute(&mut **tx).await?;
            }
            let req = JoinRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                group_id: g as u64,
                user_id: u as u64,
                method: JoinMethod::QRCode {
                    qr_code_id: key.clone(),
                },
                status: JoinRequestStatus::Pending,
                message: message.clone(),
                created_at: now,
                updated_at: now,
                expires_at: Some(now + chrono::Duration::hours(72)),
                handler_id: None,
                reject_reason: None,
            };
            (
                Change::Application(Application::Create(Box::new(req.clone()))),
                Reply::Pending(req),
            )
        } else {
            (Change::QrJoin { key: key.clone() }, Reply::Joined)
        };
        let command = Membership::plan(tx, g, u, change)
            .await?
            .context("missing QR admission")?;
        command.persist(tx).await?;
        Ok(reply)
    }
}

fn can_rotate(owner: i64, user: i64, role: Option<i16>) -> bool {
    matches!(role, Some(0 | 1)) && (role == Some(0)) == (user == owner)
}

#[cfg(feature = "directory-link")]
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(16384)
        .reject_trailing_bytes()
}
#[cfg(feature = "directory-link")]
fn response(q: &Request, reply: Reply) -> Result<Vec<u8>> {
    // Bind the request without repeating a potentially large application message.
    use sha2::{Digest, Sha256};
    let binding: [u8; 32] = Sha256::digest(codec().serialize(q)?).into();
    Ok(codec().serialize(&(q.write(), binding, reply))?)
}
#[cfg(feature = "directory-link")]
pub(crate) async fn read_reply(pool: &PgPool, data: &[u8]) -> Result<Vec<u8>> {
    let q: Request = codec().deserialize(data)?;
    q.validate()?;
    response(&q, q.read(pool).await?)
}
#[cfg(feature = "directory-link")]
pub(crate) async fn write_reply(
    tx: &mut Transaction<'_, Postgres>,
    data: &[u8],
) -> Result<Vec<u8>> {
    let q: Request = codec().deserialize(data)?;
    q.validate()?;
    response(&q, q.apply(tx).await?)
}
impl super::entities::Reads<'_> {
    pub async fn group_qr(&self, q: Request) -> Result<Reply> {
        q.validate()?;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            use sha2::{Digest, Sha256};
            let request = codec().serialize(&q)?;
            let bytes = remote.group_qr(&request, q.write()).await?;
            let (write, binding, reply): (bool, [u8; 32], Reply) = codec().deserialize(&bytes)?;
            ensure!(
                write == q.write() && binding == <[u8; 32]>::from(Sha256::digest(request)),
                "QR reply mismatch"
            );
            if let Reply::Pending(r) = &reply {
                ensure!(
                    matches!(q,Request::Join{group,user,approval:true,..} if group==r.group_id && user==r.user_id)
                        && r.status == JoinRequestStatus::Pending,
                    "invalid pending application"
                );
            }
            return Ok(reply);
        }
        if !q.write() {
            return q.read(self.pool()?).await;
        }
        let mut tx = self.pool()?.begin().await?;
        let reply = q.apply(&mut tx).await?;
        tx.commit().await?;
        Ok(reply)
    }
}
