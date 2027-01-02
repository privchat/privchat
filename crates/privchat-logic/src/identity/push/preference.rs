//! Account-level notification settings. The wire patch never accepts an arbitrary setting key.
use super::{Push, PUSH_PREFERENCE_KEY};
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use sqlx::{PgPool, Postgres, Transaction};

/// 账号级推送偏好。跨设备一致，所以存用户设置而不是设备表。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PushPreference {
    /// 通知里是否显示消息内容。false = 只显示"你收到一条新消息"。
    pub show_preview: bool,
    /// 全局免打扰：所有会话都不推。
    pub global_mute: bool,
}

impl Default for PushPreference {
    fn default() -> Self {
        // 默认显示预览、不全局静音——与客户端本地通知设置的默认值一致，
        // 两边不一致的话用户会看到"App 内不显示预览、锁屏却显示"。
        Self {
            show_preview: true,
            global_mute: false,
        }
    }
}

impl PushPreference {
    /// 从 `value_json` 解析。缺字段/解析失败一律回默认值——没设置过就是默认。
    pub fn from_json(value: Option<&serde_json::Value>) -> Self {
        let default = Self::default();
        let Some(value) = value else { return default };
        Self {
            show_preview: value
                .get("showPreview")
                .and_then(|v| v.as_bool())
                .unwrap_or(default.show_preview),
            global_mute: value
                .get("globalMute")
                .and_then(|v| v.as_bool())
                .unwrap_or(default.global_mute),
        }
    }
}

/// Preserve omitted fields until the transactional merge. An explicit false is a write.
pub fn parse_update(
    body: Value,
) -> Result<privchat_protocol::rpc::device::DevicePushPreferenceUpdateRequest, String> {
    let patch: privchat_protocol::rpc::device::DevicePushPreferenceUpdateRequest =
        serde_json::from_value(body).map_err(|e| format!("请求参数格式错误: {e}"))?;
    if patch.show_preview.is_none() && patch.global_mute.is_none() {
        return Err("show_preview 与 global_mute 至少要提供一个".into());
    }
    Ok(patch)
}

impl PushPreference {
    pub fn rpc_response(self) -> Value {
        json!(
            privchat_protocol::rpc::device::DevicePushPreferenceResponse {
                show_preview: self.show_preview,
                global_mute: self.global_mute,
            }
        )
    }
}

#[test]
fn rpc_patch_preserves_omissions() {
    for invalid in [
        json!({}),
        json!({"show_preview":null}),
        json!({"global_mute":1}),
    ] {
        assert!(parse_update(invalid).is_err());
    }
    let patch = parse_update(json!({"show_preview":false,"user_id":123})).unwrap();
    assert_eq!((patch.show_preview, patch.global_mute), (Some(false), None));
    assert_eq!(
        PushPreference::default().rpc_response(),
        json!({"show_preview":true,"global_mute":false})
    );
}

/// Missing settings use the product defaults. Missing active sessions must never do so.
#[cfg(feature = "directory-link")]
pub(crate) async fn bound_get(
    pool: &PgPool,
    binding: &privchat_internal::Binding,
) -> Result<Value> {
    let user = i64::try_from(binding.user)?;
    let version = i64::try_from(binding.epoch)?;
    let device = uuid::Uuid::parse_str(&binding.device)?;
    ensure!(
        user > 0 && version > 0 && !device.is_nil() && device.to_string() == binding.device,
        "invalid binding"
    );
    let stored: Option<Value> = sqlx::query_scalar(
        "SELECT s.value_json FROM privchat_devices d
         LEFT JOIN privchat_user_settings s ON s.user_id=d.user_id AND s.setting_key=$4
         WHERE d.user_id=$1 AND d.device_id=$2 AND d.session_version=$3 AND d.session_state=0",
    )
    .bind(user)
    .bind(device)
    .bind(version)
    .bind(PUSH_PREFERENCE_KEY)
    .fetch_one(pool)
    .await?;
    Ok(PushPreference::from_json(stored.as_ref()).rpc_response())
}

const READ: u8 = 137;
const WRITE: u8 = 138;
const PLAN: u8 = 139;

fn request(user: u64, preview: Option<bool>, mute: Option<bool>) -> Result<[u8; 9]> {
    ensure!(user > 0, "invalid preference owner");
    let mut q = [0; 9];
    q[..8].copy_from_slice(&i64::try_from(user)?.to_be_bytes());
    let field = |v: Option<bool>| v.map_or(0, |b| 1 + u8::from(b));
    q[8] = field(preview) | field(mute) << 2;
    Ok(q)
}

fn fields(q: &[u8], kind: u8) -> Result<(i64, Value)> {
    ensure!(
        q.len() == 9 && matches!(kind, READ | WRITE | PLAN),
        "invalid preference request"
    );
    let user = i64::from_be_bytes(q[..8].try_into()?);
    ensure!(
        user > 0 && q[8] < 16 && (q[8] == 0) == (kind == READ),
        "invalid preference patch"
    );
    let mut patch = json!({});
    for (key, field) in [("showPreview", q[8] & 3), ("globalMute", q[8] >> 2)] {
        ensure!(field != 3, "reserved preference field");
        if field != 0 {
            patch[key] = Value::Bool(field == 2);
        }
    }
    Ok((user, patch))
}

pub(crate) async fn apply(
    tx: &mut Transaction<'_, Postgres>,
    q: &[u8],
    kind: u8,
) -> Result<Vec<u8>> {
    let (user, patch) = fields(q, kind)?;
    let (value, version, updated): (Value, i64, i64) = if kind == READ {
        let value = sqlx::query_scalar(
            "SELECT value_json FROM privchat_user_settings WHERE user_id=$1 AND setting_key=$2",
        )
        .bind(user)
        .bind(PUSH_PREFERENCE_KEY)
        .fetch_optional(&mut **tx)
        .await?;
        (value.unwrap_or_else(|| json!({})), 0, 0)
    } else {
        // Merge against the locked row, preserving other devices' settings.
        let defaults = PushPreference::default();
        sqlx::query_as("INSERT INTO privchat_user_settings AS s (user_id,setting_key,value_json,version,updated_at)
            VALUES ($1,$2,$3::jsonb || $4::jsonb,1,(EXTRACT(epoch FROM now())*1000)::bigint)
            ON CONFLICT (user_id,setting_key) DO UPDATE SET
            value_json=s.value_json || $4::jsonb,version=s.version+1,updated_at=EXCLUDED.updated_at
            RETURNING value_json,version,updated_at")
            .bind(user).bind(PUSH_PREFERENCE_KEY)
            .bind(json!({"showPreview":defaults.show_preview,"globalMute":defaults.global_mute}))
            .bind(&patch).fetch_one(&mut **tx).await?
    };
    let pref = PushPreference::from_json(Some(&value));
    let mut reply = q.to_vec();
    reply.push(u8::from(pref.show_preview) | u8::from(pref.global_mute) << 1);
    if kind != READ {
        ensure!(
            value.is_object()
                && version > 0
                && updated > 0
                && patch
                    .as_object()
                    .unwrap()
                    .iter()
                    .all(|(k, v)| value.get(k) == Some(v)),
            "unexpected preference write"
        );
    }
    if kind == PLAN {
        reply.extend(version.to_be_bytes());
        reply.extend(updated.to_be_bytes());
        serde_json::to_writer(&mut reply, &value)?;
        ensure!(reply.len() <= 65536, "oversized preference plan");
    }
    Ok(reply)
}

#[cfg(feature = "directory-link")]
pub(crate) async fn merge_bound(
    tx: &mut Transaction<'_, Postgres>,
    binding: &privchat_internal::Binding,
    patch: privchat_protocol::rpc::device::DevicePushPreferenceUpdateRequest,
) -> Result<Value> {
    let q = request(binding.user, patch.show_preview, patch.global_mute)?;
    // Hold the exact device through commit so a revoke cannot race authorization.
    sqlx::query(
        "SELECT user_id FROM public.privchat_devices
        WHERE user_id=$1 AND device_id=$2 AND session_version=$3 AND session_state=0 FOR SHARE",
    )
    .bind(i64::try_from(binding.user)?)
    .bind(uuid::Uuid::parse_str(&binding.device)?)
    .bind(i64::try_from(binding.epoch)?)
    .fetch_one(&mut **tx)
    .await?;
    let reply = apply(tx, &q, WRITE).await?;
    Ok(decode(&q, WRITE, &reply)?.0.rpc_response())
}

pub(crate) async fn local(pool: &PgPool, q: &[u8], kind: u8) -> Result<Vec<u8>> {
    let mut tx = pool.begin().await?;
    let reply = apply(&mut tx, q, kind).await?;
    if kind == PLAN {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(reply)
}

fn decode(q: &[u8], kind: u8, r: &[u8]) -> Result<(PushPreference, Option<Push>)> {
    let (user, patch) = fields(q, kind)?;
    ensure!(
        r.starts_with(q) && (10..=65536).contains(&r.len()) && r[9] < 4,
        "invalid preference reply"
    );
    let p = PushPreference {
        show_preview: r[9] & 1 != 0,
        global_mute: r[9] & 2 != 0,
    };
    for (key, expected) in [
        ("showPreview", p.show_preview),
        ("globalMute", p.global_mute),
    ] {
        ensure!(
            patch.get(key).is_none_or(|v| v.as_bool() == Some(expected)),
            "preference mismatch"
        );
    }
    if kind != PLAN {
        ensure!(r.len() == 10, "unexpected plan");
        return Ok((p, None));
    }
    ensure!(r.len() > 26, "missing preference plan");
    let version = i64::from_be_bytes(r[10..18].try_into()?);
    let updated = i64::from_be_bytes(r[18..26].try_into()?);
    let value: Value = serde_json::from_slice(&r[26..])?;
    ensure!(
        version > 0
            && updated > 0
            && value.is_object()
            && PushPreference::from_json(Some(&value)) == p
            && patch
                .as_object()
                .unwrap()
                .iter()
                .all(|(k, v)| value.get(k) == Some(v)),
        "invalid preference plan"
    );
    Ok((
        p,
        Some(Push::Preference {
            user,
            value,
            version,
            updated,
        }),
    ))
}

impl crate::channel::entities::Reads<'_> {
    async fn preference_call(
        &self,
        q: [u8; 9],
        kind: u8,
    ) -> Result<(PushPreference, Option<Push>)> {
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            return decode(&q, kind, &remote.push_preference(&q, kind).await?);
        }
        decode(&q, kind, &local(self.pool()?, &q, kind).await?)
    }
    pub async fn push_preference(&self, user: u64) -> Result<PushPreference> {
        Ok(self
            .preference_call(request(user, None, None)?, READ)
            .await?
            .0)
    }
    pub async fn merge_push_preference(
        &self,
        user: u64,
        preview: Option<bool>,
        mute: Option<bool>,
        plan: bool,
    ) -> Result<(PushPreference, Option<Push>)> {
        ensure!(
            preview.is_some() || mute.is_some(),
            "empty preference patch"
        );
        self.preference_call(
            request(user, preview, mute)?,
            if plan { PLAN } else { WRITE },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_encoding_is_canonical() {
        let mut q = request(7, None, None).unwrap();
        for mask in 0..=255 {
            q[8] = mask;
            assert_eq!(fields(&q, READ).is_ok(), mask == 0);
            let valid = matches!(mask, 1 | 2 | 4 | 5 | 6 | 8 | 9 | 10);
            assert_eq!(fields(&q, WRITE).is_ok(), valid);
            assert_eq!(fields(&q, PLAN).is_ok(), valid);
        }
        assert!(request(0, None, None).is_err());
        assert!(request(u64::MAX, None, None).is_err());
        assert!(fields(&q[..8], READ).is_err());
    }

    #[test]
    fn preference_reply_is_bound_to_request_and_plan() {
        let q = request(7, Some(false), None).unwrap();
        let mut reply = q.to_vec();
        reply.push(0);
        assert!(decode(&q, WRITE, &reply).is_ok());
        assert!(decode(&q, PLAN, &reply).is_err());
        reply.extend(1_i64.to_be_bytes());
        reply.extend(42_i64.to_be_bytes());
        reply.extend(br#"{"showPreview":false}"#);
        assert!(decode(&q, PLAN, &reply).is_ok());
        assert!(decode(&q, WRITE, &reply).is_err());
        for index in [7, 8, 9, 17] {
            reply[index] ^= 1;
            assert!(decode(&q, PLAN, &reply).is_err());
            reply[index] ^= 1;
        }
        reply.truncate(26);
        reply.extend(br#"{"showPreview":true}"#);
        assert!(decode(&q, PLAN, &reply).is_err());
    }
}
