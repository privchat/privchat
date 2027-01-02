use super::{Device, Push};
use anyhow::{ensure, Result};
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};

/// 推送平台
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum PushVendor {
    Apns,
    Fcm,
    Hms,    // Huawei / HarmonyOS push
    Xiaomi, // Mi Push
    Oppo,   // HeyTap Push
    Vivo,   // Vivo Push
    Honor,  // Honor Push (通常与 HMS 生态兼容)
    Lenovo, // Lenovo Push
    Zte,    // ZTE Push
    Meizu,  // Meizu Push
}

impl PushVendor {
    pub fn as_str(&self) -> &'static str {
        match self {
            PushVendor::Apns => "apns",
            PushVendor::Fcm => "fcm",
            PushVendor::Hms => "hms",
            PushVendor::Xiaomi => "xiaomi",
            PushVendor::Oppo => "oppo",
            PushVendor::Vivo => "vivo",
            PushVendor::Honor => "honor",
            PushVendor::Lenovo => "lenovo",
            PushVendor::Zte => "zte",
            PushVendor::Meizu => "meizu",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "apns" => Some(PushVendor::Apns),
            "fcm" => Some(PushVendor::Fcm),
            "hms" | "huawei" | "huawei_push" | "harmony" | "harmonyos" => Some(PushVendor::Hms),
            "xiaomi" | "mi" | "mipush" | "mi_push" => Some(PushVendor::Xiaomi),
            "oppo" | "heytap" | "heytap_push" => Some(PushVendor::Oppo),
            "vivo" | "vivo_push" => Some(PushVendor::Vivo),
            "honor" | "honor_push" => Some(PushVendor::Honor),
            "lenovo" | "lenovo_push" => Some(PushVendor::Lenovo),
            "zte" | "zte_push" => Some(PushVendor::Zte),
            "meizu" | "meizu_push" => Some(PushVendor::Meizu),
            _ => None,
        }
    }
}

/// 用户设备信息（用于推送）
#[derive(Clone, Serialize, Deserialize)]
pub struct UserDevice {
    pub id: i64,
    pub user_id: u64,
    pub device_id: String,
    pub platform: String,
    pub vendor: PushVendor,
    pub push_token: Option<String>,
    pub apns_armed: bool, // ✨ Phase 3.5: 是否需要推送
    pub connected: bool,  // ✨ Phase 3.5: 是否已连接
    /// 设备语言（BCP-47）。None = 老客户端没上报，按简体中文兜底。
    pub locale: Option<String>,
    /// 这台设备的远程通知是否带提示音。
    pub push_sound: bool,
}
pub fn resolve_vendor(
    vendor: Option<&str>,
    platform: &str,
    push_token: Option<&str>,
) -> Result<PushVendor> {
    if let Some(raw_vendor) = vendor.map(str::trim).filter(|it| !it.is_empty()) {
        return PushVendor::from_str(raw_vendor)
            .ok_or_else(|| anyhow::anyhow!("unsupported push vendor"));
    }

    match platform.to_ascii_lowercase().as_str() {
        "ios" | "macos" => return Ok(PushVendor::Apns),
        "android" => return Ok(PushVendor::Fcm),
        _ => {}
    }

    if let Some(token) = push_token.map(str::trim).filter(|it| !it.is_empty()) {
        if let Some(guessed) = guess_vendor_from_token(token) {
            return Ok(guessed);
        }
    }

    // 既没有平台也没有可辨认的 token：只能给一个默认值，但要留下痕迹——
    // 猜错的表现是推送静默失败，日志里没这一行就无从查起。
    tracing::warn!(
        "无法判定推送 vendor（platform={}，token 形态不可辨认），暂按 FCM 处理",
        platform
    );
    Ok(PushVendor::Fcm)
}

/// 从 token 形态猜通道。判不出来返回 None，不硬猜。
fn guess_vendor_from_token(token: &str) -> Option<PushVendor> {
    // FCM registration token 一定有这个分隔符，APNs token 里不可能出现。
    if token.contains(':') {
        return Some(PushVendor::Fcm);
    }
    // APNs：纯 hex 且足够长（标准 64 字符；留一点余量以防格式变化）。
    if token.len() >= 64 && token.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(PushVendor::Apns);
    }
    None
}

const READ: u8 = 142;
const WRITE: u8 = 143;
const PLAN: u8 = 144;
const LIVE: u8 = 145;
const MAX: u64 = 65536;
const RESPONSE: u64 = 3 * 1024 * 1024;
fn codec(max: u64) -> impl Options {
    bincode::DefaultOptions::new()
        .with_big_endian()
        .with_fixint_encoding()
        .with_limit(max)
        .reject_trailing_bytes()
}

#[derive(Serialize, Deserialize)]
pub enum Action {
    List,
    Get,
    Register {
        platform: String,
        vendor: String,
        token: String,
    },
    Update {
        armed: bool,
        token: Option<String>,
        vendor: Option<String>,
        locale: Option<String>,
        sound: Option<bool>,
    },
    Invalidate(String),
    Delete,
    Connected(bool),
}
#[derive(Serialize, Deserialize)]
struct Request {
    nonce: [u8; 16],
    user: i64,
    key: String,
    action: Action,
}
#[derive(Serialize, Deserialize)]
enum Outcome {
    Rows(Vec<UserDevice>),
    Done,
    Unchanged,
    Plan(Option<(i64, i64)>, Option<Device>),
}

/// A registration can redirect notifications. Only the authenticated device may change it.
pub fn parse_update(
    body: serde_json::Value,
    device: Option<&str>,
) -> Result<privchat_protocol::rpc::device::DevicePushUpdateRequest, String> {
    let q: privchat_protocol::rpc::device::DevicePushUpdateRequest = serde_json::from_value(body)
        .map_err(|_| "invalid push registration".to_owned())?;
    if crate::identity::device_id::parse_canonical(&q.device_id).is_none()
        || device != Some(q.device_id.as_str())
    {
        return Err("device_id must match the authenticated device".into());
    }
    if clean(&q.vendor).is_some_and(|v| PushVendor::from_str(v).is_none())
        || clean(&q.locale).is_some_and(|s| s.chars().count() > 16)
    {
        return Err("invalid push vendor or locale".into());
    }
    Ok(q)
}

#[cfg(feature = "directory-link")]
pub(crate) async fn update_bound(
    tx: &mut Transaction<'_, Postgres>,
    binding: &privchat_internal::Binding,
    q: privchat_protocol::rpc::device::DevicePushUpdateRequest,
) -> Result<serde_json::Value> {
    ensure!(binding.device == q.device_id, "wrong push device");
    let user = i64::try_from(binding.user)?;
    let request = Request {
        nonce: [0; 16],
        user,
        key: q.device_id,
        action: Action::Update {
            armed: q.apns_armed,
            token: q.push_token,
            vendor: q.vendor,
            locale: q.locale,
            sound: q.push_sound,
        },
    };
    request.validate(WRITE)?;
    ensure!(request.write(tx).await?, "push registration failed");
    let user_push_enabled = sqlx::query_scalar(super::context::ENABLED)
        .bind(user).fetch_one(&mut **tx).await?;
    Ok(serde_json::to_value(privchat_protocol::rpc::device::DevicePushUpdateResponse {
        device_id: request.key,
        apns_armed: q.apns_armed,
        user_push_enabled,
    })?)
}

impl Request {
    fn validate(&self, kind: u8) -> Result<()> {
        ensure!(
            self.user > 0
                && self.key.chars().count() <= 128
                && self.key.is_empty() == matches!(self.action, Action::List),
            "invalid push identity"
        );
        ensure!(
            match self.action {
                Action::List | Action::Get => kind == READ,
                Action::Connected(_) => matches!(kind, WRITE | LIVE),
                _ => matches!(kind, WRITE | PLAN),
            },
            "invalid device operation"
        );
        match &self.action {
            Action::Register {
                platform,
                vendor,
                token,
            } => ensure!(
                platform.chars().count() <= 32
                    && PushVendor::from_str(vendor).is_some()
                    && !token.trim().is_empty(),
                "invalid registration"
            ),
            Action::Invalidate(token) => ensure!(!token.is_empty(), "missing stale token"),
            Action::Update { vendor, locale, .. } => {
                if let Some(v) = clean(vendor) {
                    ensure!(PushVendor::from_str(v).is_some(), "unknown vendor");
                }
                ensure!(
                    clean(locale).is_none_or(|s| s.chars().count() <= 16),
                    "invalid push locale"
                );
            }
            _ => {}
        }
        Ok(())
    }

    async fn read(&self, tx: &mut Transaction<'_, Postgres>) -> Result<Outcome> {
        #[derive(sqlx::FromRow)]
        struct Row {
            id: i64,
            device_id: String,
            platform: String,
            vendor: String,
            push_token: Option<String>,
            apns_armed: Option<bool>,
            connected: Option<bool>,
            locale: Option<String>,
            push_sound: bool,
        }
        let list = matches!(self.action, Action::List);
        let rows=sqlx::query_as::<_,Row>("SELECT id,device_id,platform,vendor,push_token,apns_armed,connected,locale,push_sound
            FROM privchat_user_devices WHERE user_id=$1 AND
            (($2='' AND apns_armed AND push_token IS NOT NULL AND push_token<>'') OR ($2<>'' AND device_id=$2)) ORDER BY id")
            .bind(self.user).bind(&self.key).fetch_all(&mut **tx).await?;
        let mut result = Vec::new();
        for row in rows {
            let Some(vendor) = PushVendor::from_str(&row.vendor) else {
                ensure!(list, "unknown device vendor");
                continue;
            };
            result.push(UserDevice {
                id: row.id,
                user_id: self.user as u64,
                device_id: row.device_id,
                platform: row.platform,
                vendor,
                push_token: row.push_token,
                apns_armed: row.apns_armed.unwrap_or(false),
                connected: row.connected.unwrap_or(false),
                locale: row.locale,
                push_sound: row.push_sound,
            });
        }
        Ok(Outcome::Rows(result))
    }

    async fn write(&self, tx: &mut Transaction<'_, Postgres>) -> Result<bool> {
        let user = self.user;
        let key = &self.key;
        let result=match &self.action{
            Action::Register{platform,vendor,token}=>sqlx::query(
            "INSERT INTO privchat_user_devices AS p(user_id,device_id,platform,vendor,push_token)
             VALUES ($1,$2,$3,$4,$5) ON CONFLICT(user_id,device_id) DO UPDATE SET
             push_revision=p.push_revision+1,platform=EXCLUDED.platform,vendor=EXCLUDED.vendor,
             push_token=EXCLUDED.push_token,updated_at=NOW()")
             .bind(user).bind(key).bind(platform).bind(vendor).bind(token).execute(&mut **tx).await?,
            Action::Update{armed,token,vendor,locale,sound}=>{
                let platform:String=sqlx::query_scalar("SELECT COALESCE(
                    (SELECT platform FROM privchat_user_devices WHERE user_id=$1 AND device_id=$2),
                    (SELECT device_type FROM privchat_devices WHERE user_id=$1 AND device_id::text=$2),'unknown')")
                    .bind(user).bind(key).fetch_one(&mut **tx).await?;
                let vendor=resolve_vendor(clean(vendor),&platform,clean(token))?;
                sqlx::query("INSERT INTO privchat_user_devices AS p(user_id,device_id,platform,vendor,push_token,apns_armed,locale,push_sound,updated_at)
                    VALUES ($1,$2,$3,$4,$5,$6,$7,COALESCE($8,true),NOW())
                    ON CONFLICT(user_id,device_id) DO UPDATE SET
                    push_revision=p.push_revision+1,platform=EXCLUDED.platform,vendor=EXCLUDED.vendor,
                    push_token=COALESCE(EXCLUDED.push_token,p.push_token),apns_armed=EXCLUDED.apns_armed,
                    locale=COALESCE(EXCLUDED.locale,p.locale),push_sound=COALESCE($8,p.push_sound),updated_at=NOW()")
                    .bind(user).bind(key).bind(platform).bind(vendor.as_str()).bind(clean(token)).bind(armed)
                    .bind(clean(locale)).bind(sound).execute(&mut **tx).await?
            }
            Action::Invalidate(stale)=>sqlx::query("UPDATE privchat_user_devices SET push_revision=push_revision+1,
                push_token=NULL,apns_armed=false,updated_at=NOW() WHERE user_id=$1 AND device_id=$2 AND push_token=$3")
                .bind(user).bind(key).bind(stale).execute(&mut **tx).await?,
            Action::Delete=>sqlx::query("DELETE FROM privchat_user_devices WHERE user_id=$1 AND device_id=$2")
                .bind(user).bind(key).execute(&mut **tx).await?,
            Action::Connected(flag)=>sqlx::query("UPDATE privchat_user_devices SET connected=$3,updated_at=NOW() WHERE user_id=$1 AND device_id=$2")
                .bind(user).bind(key).bind(flag).execute(&mut **tx).await?,
            _=>anyhow::bail!("expected device write"),
        };
        Ok(result.rows_affected() != 0)
    }
}
fn clean(v: &Option<String>) -> Option<&str> {
    v.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

pub(crate) async fn apply(
    tx: &mut Transaction<'_, Postgres>,
    data: &[u8],
    kind: u8,
) -> Result<Vec<u8>> {
    let q: Request = codec(MAX).deserialize(data)?;
    q.validate(kind)?;
    let result = if kind == READ {
        q.read(tx).await?
    } else if kind == PLAN {
        let previous = super::load(tx, q.user, &q.key).await?.map(|d| d.stamp());
        sqlx::query("SAVEPOINT push_device")
            .execute(&mut **tx)
            .await?;
        if q.write(tx).await? {
            let next = super::load(tx, q.user, &q.key).await?;
            sqlx::query("ROLLBACK TO SAVEPOINT push_device")
                .execute(&mut **tx)
                .await?;
            let image = Push::Device {
                user: q.user,
                key: q.key.clone(),
                previous,
                next,
            };
            image.validate()?;
            super::persist(&image, tx).await?;
            let Push::Device { next, .. } = image else {
                unreachable!()
            };
            Outcome::Plan(previous, next)
        } else {
            Outcome::Unchanged
        }
    } else {
        q.write(tx).await?;
        Outcome::Done
    };
    Ok(codec(RESPONSE).serialize(&(q.nonce, q.user, &q.key, result))?)
}

pub(crate) async fn local(pool: &PgPool, data: &[u8], kind: u8) -> Result<Vec<u8>> {
    let mut tx = pool.begin().await?;
    let reply = apply(&mut tx, data, kind).await?;
    if kind == PLAN {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(reply)
}

impl Request {
    fn verify(&self, kind: u8, reply: &[u8]) -> Result<(Vec<UserDevice>, Option<Push>)> {
        let (nonce, user, key, out): ([u8; 16], i64, String, Outcome) =
            codec(RESPONSE).deserialize(reply)?;
        ensure!(
            nonce == self.nonce && user == self.user && key == self.key,
            "wrong device response"
        );
        match out {
            Outcome::Rows(rows) if kind == READ => {
                let list = matches!(self.action, Action::List);
                ensure!(list || rows.len() <= 1, "duplicate device");
                let mut last = 0;
                for row in &rows {
                    ensure!(
                        row.id > last
                            && row.user_id == user as u64
                            && !row.device_id.is_empty()
                            && if list {
                                row.apns_armed && clean(&row.push_token).is_some()
                            } else {
                                row.device_id == key
                            },
                        "wrong device row"
                    );
                    last = row.id;
                }
                Ok((rows, None))
            }
            Outcome::Done if matches!(kind, WRITE | LIVE) => Ok((vec![], None)),
            Outcome::Unchanged
                if kind == PLAN
                    && matches!(self.action, Action::Delete | Action::Invalidate(_)) =>
            {
                Ok((vec![], None))
            }
            Outcome::Plan(previous, next) if kind == PLAN => {
                ensure!(
                    match (&self.action, &next) {
                        (Action::Delete, None) => true,
                        (Action::Invalidate(_), Some(d)) =>
                            previous.is_some()
                                && d.push_token.is_none()
                                && d.apns_armed == Some(false),
                        (
                            Action::Register {
                                platform,
                                vendor,
                                token,
                            },
                            Some(d),
                        ) =>
                            &d.platform == platform
                                && &d.vendor == vendor
                                && d.push_token.as_ref() == Some(token),
                        (
                            Action::Update {
                                armed,
                                token,
                                vendor,
                                locale,
                                sound,
                            },
                            Some(d),
                        ) =>
                            d.apns_armed == Some(*armed)
                                && clean(token).is_none_or(|v| d.push_token.as_deref() == Some(v))
                                && clean(locale).is_none_or(|v| d.locale.as_deref() == Some(v))
                                && sound.is_none_or(|v| v == d.push_sound)
                                && d.vendor
                                    == resolve_vendor(clean(vendor), &d.platform, clean(token))?
                                        .as_str(),
                        _ => false,
                    },
                    "unexpected device image"
                );
                let change = Push::Device {
                    user,
                    key,
                    previous,
                    next,
                };
                change.validate()?;
                Ok((vec![], Some(change)))
            }
            _ => anyhow::bail!("wrong device result"),
        }
    }
}

impl crate::channel::entities::Reads<'_> {
    pub async fn push_devices(&self, user: u64, key: Option<&str>) -> Result<Vec<UserDevice>> {
        let action = if key.is_some() {
            Action::Get
        } else {
            Action::List
        };
        Ok(self
            .push_operation(user, key.unwrap_or_default(), action, READ)
            .await?
            .0)
    }

    pub async fn change_push_device(
        &self,
        user: u64,
        key: &str,
        action: Action,
        regional: bool,
    ) -> Result<Option<Push>> {
        let kind = if !regional {
            WRITE
        } else if matches!(action, Action::Connected(_)) {
            LIVE
        } else {
            PLAN
        };
        Ok(self.push_operation(user, key, action, kind).await?.1)
    }

    async fn push_operation(
        &self,
        user: u64,
        key: &str,
        action: Action,
        kind: u8,
    ) -> Result<(Vec<UserDevice>, Option<Push>)> {
        let q = Request {
            nonce: *uuid::Uuid::new_v4().as_bytes(),
            user: i64::try_from(user)?,
            key: key.to_owned(),
            action,
        };
        q.validate(kind)?;
        let data = codec(MAX).serialize(&q)?;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            return q.verify(kind, &remote.push_device(&data, kind).await?);
        }
        q.verify(kind, &local(self.pool()?, &data, kind).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(action: Action) -> Request {
        Request {
            nonce: [1; 16],
            user: 77,
            key: "phone".to_owned(),
            action,
        }
    }

    #[test]
    fn registration_modes_are_disjoint() {
        for (action, allowed) in [
            (Action::Get, vec![READ]),
            (Action::Connected(true), vec![WRITE, LIVE]),
            (Action::Delete, vec![WRITE, PLAN]),
            (Action::Invalidate("old".into()), vec![WRITE, PLAN]),
        ] {
            let q = request(action);
            for kind in READ..=LIVE {
                assert_eq!(q.validate(kind).is_ok(), allowed.contains(&kind));
            }
        }
        assert!(request(Action::List).validate(READ).is_err());
        assert!(request(Action::Invalidate(String::new()))
            .validate(WRITE)
            .is_err());
    }

    #[test]
    fn reject_cross_device_and_stale_replies() {
        let q = request(Action::Delete);
        let encode = |nonce, user: i64, key: &str, out| {
            codec(RESPONSE).serialize(&(nonce, user, key, out)).unwrap()
        };
        let plan = || Outcome::Plan(Some((4_i64, 2_i64)), None);
        let mut valid = encode(q.nonce, q.user, &q.key, plan());
        assert!(q.verify(PLAN, &valid).is_ok());
        assert!(q.verify(WRITE, &valid).is_err());
        assert!(q
            .verify(PLAN, &encode(q.nonce, 78, &q.key, plan()))
            .is_err());
        assert!(q
            .verify(PLAN, &encode(q.nonce, q.user, "other", plan()))
            .is_err());
        assert!(q
            .verify(PLAN, &encode([0_u8; 16], q.user, &q.key, plan()))
            .is_err());
        assert!(q
            .verify(
                PLAN,
                &encode(q.nonce, q.user, &q.key, Outcome::Plan(None, None))
            )
            .is_err());
        valid.push(0);
        assert!(q.verify(PLAN, &valid).is_err());
    }
}
