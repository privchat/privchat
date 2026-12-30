use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;
pub mod history;
pub mod planning;
pub mod standalone;
/// 登录日志记录
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct LoginLog {
    pub log_id: i64,
    pub user_id: i64,
    pub device_id: Uuid,

    // Token 信息
    pub token_jti: String,
    pub token_created_at: i64,
    pub token_first_used_at: i64,

    // 设备信息
    pub device_type: String,
    pub device_name: Option<String>,
    pub device_model: Option<String>,
    pub os_version: Option<String>,
    pub app_id: String,
    pub app_version: Option<String>,

    // 网络信息
    pub ip_address: String,
    pub user_agent: Option<String>,

    // 登录方式
    pub login_method: String,
    pub auth_source: Option<String>,

    // 安全信息
    pub status: i16, // 0: Success, 1: Suspicious, 2: Blocked
    pub risk_score: i16,
    #[serde(with = "planning::optional_json", default)]
    pub risk_factors: Option<serde_json::Value>, // JSONB
    pub is_new_device: bool,
    pub is_new_location: bool,

    // 通知状态
    pub notification_sent: bool,
    pub notification_method: Option<String>,
    pub notification_sent_at: Option<i64>,

    // 其他
    #[serde(with = "planning::optional_json", default)]
    pub metadata: Option<serde_json::Value>, // JSONB
    pub created_at: i64,
}

impl LoginLog {
    /// 是否为可疑登录
    pub fn is_suspicious(&self) -> bool {
        self.status == 1 || self.risk_score > 70
    }
}

/// 创建登录日志的请求（简化版）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateLoginLogRequest {
    pub user_id: i64,
    pub device_id: Uuid,
    pub token_jti: String,
    pub token_created_at: i64,
    pub device_type: String,
    pub device_name: Option<String>,
    pub device_model: Option<String>,
    pub os_version: Option<String>,
    pub app_id: String,
    pub app_version: Option<String>,
    pub ip_address: String,
    pub user_agent: Option<String>,
    pub login_method: String,
    pub auth_source: Option<String>,
    pub status: i16, // 0: Success, 1: Suspicious, 2: Blocked
    pub risk_score: i16,
    pub is_new_device: bool,
    pub is_new_location: bool,
    pub risk_factors: Option<Vec<String>>,
    #[serde(with = "planning::optional_json", default)]
    pub metadata: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize)]
pub enum LoginAudit {
    Created(Box<LoginLog>),
    Notified {
        user: i64,
        id: i64,
        method: String,
        at: i64,
    },
    // Explicit intent keeps replay independent of current policy and token age.
    Queued(Box<LoginLog>),
}
impl LoginAudit {
    pub fn user(&self) -> i64 {
        match self {
            Self::Created(row) | Self::Queued(row) => row.user_id,
            Self::Notified { user, .. } => *user,
        }
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(self.user() > 0, "invalid audit user");
        if let Self::Queued(row) = self {
            ensure!(row.is_new_device, "queued login requires a new device");
        }
        match self {
            Self::Created(row) | Self::Queued(row) => ensure!(
                row.log_id > 0
                    && !row.token_jti.is_empty()
                    && row.created_at > 0
                    && row.token_first_used_at > 0
                    && !row.notification_sent
                    && row.notification_sent_at.is_none()
                    && row.notification_method.is_none(),
                "invalid audit record"
            ),
            Self::Notified { id, method, at, .. } => ensure!(
                *id > 0 && *at > 0 && !method.is_empty(),
                "invalid notification receipt"
            ),
        }
        Ok(())
    }
    pub async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        match self {
            Self::Created(row) | Self::Queued(row) => {
                let inserted=sqlx::query("INSERT INTO privchat_login_logs
                (log_id,user_id,device_id,token_jti,token_created_at,token_first_used_at,
                 device_type,device_name,device_model,os_version,app_id,app_version,ip_address,
                 user_agent,login_method,auth_source,status,risk_score,is_new_device,is_new_location,
                 risk_factors,metadata,created_at)
                VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23)
                ON CONFLICT(log_id) DO NOTHING")
                    .bind(row.log_id).bind(row.user_id).bind(row.device_id).bind(&row.token_jti)
                    .bind(row.token_created_at).bind(row.token_first_used_at).bind(&row.device_type)
                    .bind(&row.device_name).bind(&row.device_model).bind(&row.os_version).bind(&row.app_id)
                    .bind(&row.app_version).bind(&row.ip_address).bind(&row.user_agent).bind(&row.login_method)
                    .bind(&row.auth_source).bind(row.status).bind(row.risk_score).bind(row.is_new_device)
                    .bind(row.is_new_location).bind(&row.risk_factors).bind(&row.metadata).bind(row.created_at)
                    .execute(&mut **tx).await?;
                if inserted.rows_affected() == 1 && matches!(self, Self::Queued(_)) {
                    sqlx::query("INSERT INTO public.privchat_login_notices(log_id) VALUES($1)")
                        .bind(row.log_id).execute(&mut **tx).await?;
                }
                if inserted.rows_affected() == 0 {
                    let mut old = sqlx::query_as::<_, LoginLog>(
                        "SELECT * FROM privchat_login_logs WHERE log_id=$1 FOR UPDATE",
                    )
                    .bind(row.log_id)
                    .fetch_one(&mut **tx)
                    .await?;
                    old.notification_sent = false;
                    old.notification_method = None;
                    old.notification_sent_at = None;
                    ensure!(
                        serde_json::to_value(old)? == serde_json::to_value(row)?,
                        "audit ID collision"
                    );
                }
            }
            Self::Notified {
                user,
                id,
                method,
                at,
            } => {
                let n=sqlx::query("UPDATE privchat_login_logs SET notification_sent=true,notification_method=$3,notification_sent_at=$4
                    WHERE log_id=$1 AND user_id=$2 AND NOT notification_sent")
                    .bind(id).bind(user).bind(method).bind(at).execute(&mut **tx).await?;
                if n.rows_affected() == 0 {
                    let same:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_login_logs
                        WHERE log_id=$1 AND user_id=$2 AND notification_sent AND notification_method=$3 AND notification_sent_at=$4)")
                        .bind(id).bind(user).bind(method).bind(at).fetch_one(&mut **tx).await?;
                    ensure!(same, "missing or conflicting audit receipt");
                }
            }
        }
        Ok(())
    }
}

pub async fn plan(
    tx: &mut Transaction<'_, Postgres>,
    req: CreateLoginLogRequest,
) -> Result<(LoginLog, bool)> {
    if let Some(old) = sqlx::query_as::<_, LoginLog>(
        "SELECT * FROM privchat_login_logs WHERE token_jti=$1 ORDER BY log_id LIMIT 1",
    )
    .bind(&req.token_jti)
    .fetch_optional(&mut **tx)
    .await?
    {
        ensure!(
            old.user_id == req.user_id && old.device_id == req.device_id,
            "audit identity mismatch"
        );
        return Ok((old, false));
    }
    let (log_id, now, is_new_device): (i64, i64, bool) = sqlx::query_as(
        "SELECT nextval('privchat_login_logs_log_id_seq'),now_millis(),
        NOT EXISTS(SELECT 1 FROM privchat_login_logs WHERE user_id=$1 AND device_id=$2)",
    )
    .bind(req.user_id)
    .bind(req.device_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok((materialize(req, log_id, now, is_new_device)?, true))
}

fn materialize(req: CreateLoginLogRequest, log_id: i64, now: i64, is_new_device: bool) -> Result<LoginLog> {
    Ok(LoginLog {
        log_id,
        user_id: req.user_id,
        device_id: req.device_id,
        token_jti: req.token_jti,
        token_created_at: req.token_created_at,
        token_first_used_at: now,
        device_type: req.device_type,
        device_name: req.device_name,
        device_model: req.device_model,
        os_version: req.os_version,
        app_id: req.app_id,
        app_version: req.app_version,
        ip_address: req.ip_address,
        user_agent: req.user_agent,
        login_method: req.login_method,
        auth_source: req.auth_source,
        status: req.status,
        risk_score: req.risk_score,
        risk_factors: req.risk_factors.map(serde_json::to_value).transpose()?,
        is_new_device,
        is_new_location: req.is_new_location,
        notification_sent: false,
        notification_method: None,
        notification_sent_at: None,
        metadata: req.metadata,
        created_at: now,
    })
}
pub async fn lock(tx: &mut Transaction<'_, Postgres>, id: i64) -> Result<LoginLog> {
    let row = sqlx::query_as::<_, LoginLog>(
        "SELECT * FROM privchat_login_logs WHERE log_id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row)
}
