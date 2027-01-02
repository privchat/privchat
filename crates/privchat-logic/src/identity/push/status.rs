//! Device push registration state, distinct from live connection presence.
use super::registration::PushVendor;
use anyhow::{ensure, Result};
use privchat_internal::{client_rpc::RPCMessageResponse as Reply, Binding};
use privchat_protocol::{
    rpc::device::{DevicePushInfo, DevicePushStatusRequest, DevicePushStatusResponse},
    ErrorCode,
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

pub fn parse(body: Value) -> Result<DevicePushStatusRequest, String> {
    let req: DevicePushStatusRequest =
        serde_json::from_value(body).map_err(|e| format!("请求参数格式错误: {e}"))?;
    if req
        .device_id
        .as_deref()
        .is_some_and(|v| crate::identity::device_id::parse_canonical(v).is_none())
    {
        return Err("device_id must be a lowercase hyphenated UUID v4".into());
    }
    Ok(req)
}

// All registrations contribute to enabled, including rows excluded by the device filter.
const SQL:&str="SELECT /* bound push status */ p.device_id,p.platform,p.vendor,
 COALESCE(p.apns_armed,false),COALESCE(p.connected,false),
 (SELECT count(*)>0 AND count(*)=count(*) FILTER (WHERE apns_armed)
  FROM public.privchat_user_devices WHERE user_id=$1) AS enabled
 FROM public.privchat_devices d LEFT JOIN public.privchat_user_devices p
 ON p.user_id=d.user_id AND (p.device_id=$4 OR ($4 IS NULL AND p.apns_armed AND p.push_token IS NOT NULL AND p.push_token<>''))
 WHERE d.user_id=$1 AND d.device_id=$2 AND d.session_version=$3 AND d.session_state=0
 ORDER BY p.id";
type Row = (
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
    bool,
    bool,
);

pub(crate) async fn verify(pool: &PgPool) -> Result<()> {
    sqlx::query(SQL)
        .bind(0i64)
        .bind(Uuid::nil())
        .bind(0i64)
        .bind(None::<String>)
        .fetch_optional(pool)
        .await?;
    Ok(())
}

pub(crate) async fn bound(pool: &PgPool, b: &Binding, body: Value) -> Result<Vec<u8>> {
    let request = match parse(body) {
        Ok(req) => req,
        Err(msg) => return Reply::error(ErrorCode::InvalidParams.code() as i32, msg).encode(),
    };
    let rows = sqlx::query_as::<_, Row>(SQL)
        .bind(i64::try_from(b.user)?)
        .bind(Uuid::parse_str(&b.device)?)
        .bind(i64::try_from(b.epoch)?)
        .bind(request.device_id.as_deref())
        .fetch_all(pool)
        .await?;
    let user_push_enabled = rows
        .first()
        .ok_or_else(|| anyhow::anyhow!("inactive device"))?
        .5;
    let single = request.device_id.is_some();
    ensure!(!single || rows.len() == 1, "duplicate push device");
    let mut devices = Vec::new();
    for (id, platform, vendor, apns_armed, connected, _) in rows {
        let Some(device_id) = id else { continue };
        let Some(vendor) = vendor.as_deref().and_then(PushVendor::from_str) else {
            ensure!(!single, "unknown device vendor");
            continue;
        };
        devices.push(DevicePushInfo {
            device_id,
            apns_armed,
            connected,
            platform: platform.ok_or_else(|| anyhow::anyhow!("missing platform"))?,
            vendor: vendor.as_str().into(),
        });
    }
    if single && devices.is_empty() {
        return Reply::error(
            ErrorCode::ResourceNotFound.code() as i32,
            "设备不存在".into(),
        )
        .encode();
    }
    let bytes = Reply::success(serde_json::to_value(DevicePushStatusResponse {
        devices,
        user_push_enabled,
    })?)
    .encode()?;
    if bytes.len() > 65536 {
        return Reply::error(
            ErrorCode::PayloadTooLarge.code() as i32,
            "push status response too large".into(),
        )
        .encode();
    }
    Ok(bytes)
}
