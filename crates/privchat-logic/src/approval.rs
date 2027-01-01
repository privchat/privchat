//! PostgreSQL owner for join requests. Lists use a stable time and ID order.
pub mod write;
use crate::application::{JoinMethod, JoinRequest, JoinRequestStatus};
use anyhow::{ensure, Result};
use bincode::Options;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

/// DB 行（原始列），再转成领域模型 `JoinRequest`。
#[derive(sqlx::FromRow)]
pub(crate) struct JoinRequestRow {
    request_id: String,
    group_id: i64,
    user_id: i64,
    method_type: String,
    method_ref: Option<String>,
    status: i16,
    message: Option<String>,
    handler_id: Option<i64>,
    reject_reason: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
}

fn status_to_i16(s: JoinRequestStatus) -> i16 {
    match s {
        JoinRequestStatus::Pending => 0,
        JoinRequestStatus::Approved => 1,
        JoinRequestStatus::Rejected => 2,
        JoinRequestStatus::Expired => 3,
    }
}

fn status_from_i16(v: i16) -> JoinRequestStatus {
    match v {
        1 => JoinRequestStatus::Approved,
        2 => JoinRequestStatus::Rejected,
        3 => JoinRequestStatus::Expired,
        _ => JoinRequestStatus::Pending,
    }
}

/// `JoinMethod` → (method_type, method_ref)。
fn method_to_columns(m: &JoinMethod) -> (&'static str, String) {
    match m {
        JoinMethod::MemberInvite { inviter_id } => ("member_invite", inviter_id.clone()),
        JoinMethod::QRCode { qr_code_id } => ("qrcode", qr_code_id.clone()),
    }
}

/// (method_type, method_ref) → `JoinMethod`。未知类型兜底为空 QRCode，避免 panic。
fn method_from_columns(method_type: &str, method_ref: Option<String>) -> JoinMethod {
    let r = method_ref.unwrap_or_default();
    match method_type {
        "member_invite" => JoinMethod::MemberInvite { inviter_id: r },
        _ => JoinMethod::QRCode { qr_code_id: r },
    }
}

impl From<JoinRequestRow> for JoinRequest {
    fn from(r: JoinRequestRow) -> Self {
        JoinRequest {
            request_id: r.request_id,
            group_id: r.group_id as u64,
            user_id: r.user_id as u64,
            method: method_from_columns(&r.method_type, r.method_ref),
            status: status_from_i16(r.status),
            message: r.message,
            created_at: r.created_at,
            updated_at: r.updated_at,
            expires_at: r.expires_at,
            handler_id: r.handler_id.map(|v| v as u64),
            reject_reason: r.reject_reason,
        }
    }
}

pub async fn insert(pool: &PgPool, req: &JoinRequest) -> Result<()> {
    let (method_type, method_ref) = method_to_columns(&req.method);
    sqlx::query(
        r#"
            INSERT INTO privchat_group_join_requests
                (request_id, group_id, user_id, method_type, method_ref, status,
                 message, handler_id, reject_reason, created_at, updated_at, expires_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
            ON CONFLICT (request_id) DO NOTHING
            "#,
    )
    .bind(&req.request_id)
    .bind(req.group_id as i64)
    .bind(req.user_id as i64)
    .bind(method_type)
    .bind(method_ref)
    .bind(status_to_i16(req.status))
    .bind(&req.message)
    .bind(req.handler_id.map(|v| v as i64))
    .bind(&req.reject_reason)
    .bind(req.created_at)
    .bind(req.updated_at)
    .bind(req.expires_at)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn update(
    pool: &PgPool,
    request_id: &str,
    status: JoinRequestStatus,
    handler_id: Option<u64>,
    reject_reason: Option<&str>,
    updated_at: DateTime<Utc>,
    pending_only: bool,
) -> Result<bool> {
    let result=sqlx::query("UPDATE privchat_group_join_requests SET status=$2,handler_id=$3,reject_reason=$4,updated_at=$5 WHERE request_id=$1 AND (NOT $6 OR status=0)")
        .bind(request_id).bind(status_to_i16(status)).bind(handler_id.map(|id|id as i64))
        .bind(reject_reason).bind(updated_at).bind(pending_only).execute(pool).await?;
    Ok(result.rows_affected() > 0)
}

pub async fn load_pending(pool: &PgPool) -> Result<Vec<JoinRequest>> {
    let rows = sqlx::query_as::<_, JoinRequestRow>(
        "SELECT * FROM privchat_group_join_requests WHERE status=0",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

pub const PAGE: usize = 64;
const MAX_REPLY: usize = 512 * 1024;
pub type Cursor = (DateTime<Utc>, String);

#[derive(Serialize, Deserialize)]
pub enum Read {
    One(String),
    Pending {
        group: u64,
        user: u64,
        qr: Option<String>,
    },
    Group(u64, Option<Cursor>),
    History(u64, Option<Cursor>),
    Expired(DateTime<Utc>),
    Moderated(u64, u64, Option<Cursor>),
    Moderator(u64,u64),
}

#[derive(Serialize, Deserialize)]
pub enum Answer {
    Row(Option<JoinRequest>),
    QrChanged,
    Page(Vec<JoinRequest>, bool),
    Expired(Vec<String>),
    Allowed(bool),
}

fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_big_endian()
        .with_fixint_encoding()
        .with_limit(MAX_REPLY as u64)
        .reject_trailing_bytes()
}

fn id(value: u64) -> Result<i64> {
    ensure!(value > 0, "invalid approval identifier");
    Ok(value.try_into()?)
}

impl Read {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut data = vec![1];
        codec().serialize_into(&mut data, self)?;
        ensure!(data.len() <= 65536, "approval query too large");
        Ok(data)
    }

    pub async fn execute(&self, pool: &PgPool) -> Result<Answer> {
        match self{
            Self::One(key)=>{
                let row=sqlx::query_as::<_,JoinRequestRow>("SELECT * FROM privchat_group_join_requests WHERE request_id=$1")
                    .bind(key).fetch_optional(pool).await?;
                Ok(Answer::Row(row.map(Into::into)))
            }
            Self::Pending{group,user,qr}=>{
                let (group,user)=(id(*group)?,id(*user)?);
                if let Some(key)=qr{
                    let current:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_groups WHERE group_id=$1 AND status=0 AND join_policy=1 AND qr_key=$2)")
                        .bind(group).bind(key).fetch_one(pool).await?;
                    if !current{return Ok(Answer::QrChanged);}
                }
                let row=sqlx::query_as::<_,JoinRequestRow>("SELECT * FROM privchat_group_join_requests WHERE group_id=$1 AND user_id=$2 AND status=0")
                    .bind(group).bind(user).fetch_optional(pool).await?;
                Ok(Answer::Row(row.map(Into::into)))
            }
            Self::Moderator(group,actor)=>{
                let ok:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_groups g JOIN privchat_group_members m USING(group_id) WHERE g.group_id=$1 AND g.status=0 AND m.user_id=$2 AND m.role IN (0,1) AND m.left_at IS NULL)")
                    .bind(id(*group)?).bind(id(*actor)?).fetch_one(pool).await?;
                Ok(Answer::Allowed(ok))
            }
            Self::Group(..)=>anyhow::bail!("moderator required"),
            Self::History(subject,cursor)|Self::Moderated(subject,_,cursor)=>{
                let mut tx=pool.begin().await?;
                if let Self::Moderated(_,actor,_)=self{
                    let ok:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_groups g JOIN privchat_group_members m USING(group_id) WHERE g.group_id=$1 AND g.status=0 AND m.user_id=$2 AND m.role IN (0,1) AND m.left_at IS NULL FOR SHARE OF g,m)")
                        .bind(id(*subject)?).bind(id(*actor)?).fetch_one(&mut *tx).await?;
                    if !ok {return Ok(Answer::Allowed(false))}
                }
                let predicate=if matches!(self,Self::Moderated(..)){"group_id=$1 AND status=0"}else{"user_id=$1"};
                let sql=format!(r#"SELECT * FROM privchat_group_join_requests WHERE {predicate}
                    AND ($2::timestamptz IS NULL OR (created_at,request_id COLLATE "C") < ($2,$3))
                    ORDER BY created_at DESC, request_id COLLATE "C" DESC LIMIT $4"#);
                let rows=sqlx::query_as::<_,JoinRequestRow>(&sql)
                    .bind(id(*subject)?).bind(cursor.as_ref().map(|c|c.0)).bind(cursor.as_ref().map(|c|&c.1))
                    .bind((PAGE+1) as i64).fetch_all(&mut *tx).await?;
                tx.commit().await?;
                let mut more=rows.len()>PAGE;
                let mut out=Vec::new();
                let mut size=16;
                for row in rows.into_iter().take(PAGE){
                    let req=JoinRequest::from(row);
                    size+=codec().serialized_size(&req)? as usize;
                    if size>MAX_REPLY{
                        ensure!(!out.is_empty(),"oversize approval row");
                        more=true;
                        break;
                    }
                    out.push(req);
                }
                Ok(Answer::Page(out,more))
            }
            Self::Expired(at)=>Ok(Answer::Expired(sqlx::query_scalar("SELECT request_id FROM privchat_group_join_requests WHERE status=0 AND expires_at<$1 ORDER BY expires_at, request_id LIMIT 128")
                .bind(at).fetch_all(pool).await?))
        }
    }

    pub fn decode_reply(&self, data: &[u8]) -> Result<Answer> {
        ensure!(
            data.len() <= MAX_REPLY && data.first() == Some(&1),
            "approval unavailable"
        );
        let answer: Answer = codec().deserialize(&data[1..])?;
        let valid = match (self, &answer) {
            (Self::One(key), Answer::Row(row)) => row.as_ref().is_none_or(|r| r.request_id == *key),
            (Self::Pending { qr: Some(_), .. }, Answer::QrChanged) => true,
            (Self::Pending { group, user, .. }, Answer::Row(row)) => row.as_ref().is_none_or(|r| {
                r.group_id == *group && r.user_id == *user && r.status == JoinRequestStatus::Pending
            }),
            (Self::Expired(_), Answer::Expired(ids)) => ids.len() <= 128,
            (Self::Moderator(..), Answer::Allowed(_)) | (Self::Moderated(..), Answer::Allowed(false)) => true,
            (Self::History(_, cursor) | Self::Moderated(_, _, cursor), Answer::Page(rows, more)) => {
                ensure!(
                    rows.len() <= PAGE && (!more || !rows.is_empty()),
                    "invalid approval page"
                );
                let mut prev = cursor.as_ref().map(|c| (c.0, c.1.as_str()));
                for row in rows {
                    let current = (row.created_at, row.request_id.as_str());
                    ensure!(prev.is_none_or(|p| p > current), "unordered approvals");
                    prev = Some(current);
                    ensure!(
                        match self {
                            Self::Moderated(g, _, _) =>
                                row.group_id == *g && row.status == JoinRequestStatus::Pending,
                            Self::History(u, _) => row.user_id == *u,
                            _ => false,
                        },
                        "wrong approval subject"
                    );
                }
                true
            }
            _ => false,
        };
        ensure!(valid, "invalid approval answer");
        Ok(answer)
    }
}
pub async fn serve(pool: &PgPool, data: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        data.first() == Some(&1) && data.len() <= 65536,
        "invalid approval query"
    );
    let query: Read = codec().deserialize(&data[1..])?;
    let answer = query.execute(pool).await?;
    let mut out = vec![1];
    codec().serialize_into(&mut out, &answer)?;
    ensure!(out.len() <= MAX_REPLY, "oversize approval reply");
    Ok(out)
}
