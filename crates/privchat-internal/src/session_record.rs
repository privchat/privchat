//! Durable device, login and push records. No storage or live session dependencies.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

// The existing JSON projection and WAL must retain native JSON values.
// Only the non-self-describing binary RPC needs a length-delimited JSON field.
pub mod optional_json {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::Value;
    pub fn serialize<S: Serializer>(v: &Option<Value>, s: S) -> Result<S::Ok, S::Error> {
        if s.is_human_readable() {
            return v.serialize(s);
        }
        v.as_ref().map(Value::to_string).serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
        if d.is_human_readable() {
            return Option::deserialize(d);
        }
        Option::<String>::deserialize(d)?
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(serde::de::Error::custom)
    }
}

/// 登录日志记录
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    #[serde(with = "optional_json", default)]
    pub risk_factors: Option<serde_json::Value>, // JSONB
    pub is_new_device: bool,
    pub is_new_location: bool,

    // 通知状态
    pub notification_sent: bool,
    pub notification_method: Option<String>,
    pub notification_sent_at: Option<i64>,

    // 其他
    #[serde(with = "optional_json", default)]
    pub metadata: Option<serde_json::Value>, // JSONB
    pub created_at: i64,
}

impl LoginLog {
    /// 是否为可疑登录
    pub fn is_suspicious(&self) -> bool {
        self.status == 1 || self.risk_score > 70
    }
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
}

pub mod push {
    use super::*;
    use chrono::NaiveDateTime;
    use serde_json::Value;
    #[derive(Serialize, Deserialize, PartialEq)]
    pub struct Device {
        pub id: i64,
        pub platform: String,
        pub vendor: String,
        pub push_token: Option<String>,
        pub apns_armed: Option<bool>,
        pub created_at: NaiveDateTime,
        pub updated_at: NaiveDateTime,
        pub locale: Option<String>,
        pub push_sound: bool,
        pub push_revision: i64,
    }
    pub type Stamp = (i64, i64);
    impl Device {
        pub fn stamp(&self) -> Stamp {
            (self.id, self.push_revision)
        }
    }
    #[derive(Serialize, Deserialize)]
    pub enum Push {
        Preference {
            user: i64,
            value: Value,
            version: i64,
            updated: i64,
        },
        Device {
            user: i64,
            key: String,
            previous: Option<Stamp>,
            next: Option<Device>,
        },
    }
    impl Push {
        pub fn user(&self) -> i64 {
            match self {
                Self::Device { user, .. } | Self::Preference { user, .. } => *user,
            }
        }
        pub fn validate(&self) -> Result<()> {
            ensure!(self.user() > 0, "invalid push owner");
            match self {
                Self::Preference {
                    version,
                    value,
                    updated,
                    ..
                } => ensure!(
                    *version > 0 && *updated > 0 && value.is_object(),
                    "invalid push preference"
                ),
                Self::Device {
                    key,
                    previous,
                    next,
                    ..
                } => {
                    ensure!(
                        !key.is_empty()
                            && key.chars().count() <= 128
                            && previous.is_none_or(|(id, v)| id > 0 && v > 0),
                        "invalid device key"
                    );
                    match (previous, next) {
                        (Some(_), None) => (),
                        (None, Some(d)) if d.id > 0 && d.push_revision == 1 => (),
                        (Some((id, v)), Some(d))
                            if d.id == *id && v.checked_add(1) == Some(d.push_revision) =>
                        {
                            ()
                        }
                        _ => anyhow::bail!("invalid device revision"),
                    }
                }
            }
            Ok(())
        }
    }
}
pub mod device {
    use super::*;
    // This is the archived session state vocabulary. Logic checks it against
    // the complete SessionState conversion table in its tests.
    pub fn valid_state(code: i16) -> bool {
        matches!(code, 0..=4)
    }
    #[derive(Serialize, Deserialize, PartialEq)]
    pub struct Row {
        pub device_id: Uuid,
        pub device_type: String,
        pub device_name: Option<String>,
        pub device_model: Option<String>,
        pub os_version: Option<String>,
        pub app_version: Option<String>,
        pub created_at: i64,
        pub session_version: i64,
        pub session_state: i16,
        pub kicked_at: Option<i64>,
        pub kicked_by_device_id: Option<Uuid>,
        pub kicked_reason: Option<String>,
    }

    #[derive(Serialize, Deserialize)]
    pub struct DeviceChange {
        pub user: i64,
        pub changes: Vec<(Option<(i64, i16)>, Row)>,
    }
    impl DeviceChange {
        pub fn user(&self) -> i64 {
            self.user
        }
        pub fn validate(&self) -> Result<()> {
            ensure!(
                self.user > 0 && !self.changes.is_empty(),
                "missing device change"
            );
            let mut last = None;
            for (prior, row) in &self.changes {
                ensure!(
                    last.is_none_or(|id| id < row.device_id),
                    "unordered device change"
                );
                last = Some(row.device_id);
                ensure!(valid_state(row.session_state), "invalid device state");
                match prior {
                    None => ensure!(
                        row.session_version == 1 && row.session_state == 0,
                        "invalid initial session"
                    ),
                    Some((v, state)) => ensure!(
                        *v > 0
                            && valid_state(*state)
                            && (v.checked_add(1) == Some(row.session_version)
                                || (*v == row.session_version && row.session_state == 0)),
                        "invalid device version transition"
                    ),
                }
            }
            Ok(())
        }
    }
}
