//! Shared wire contract. The authenticated transport supplies the subject.
use super::UserPrivacySettings;
use privchat_protocol::rpc::account::privacy::AccountPrivacyGetRequest;
use serde_json::{json, Value};

pub fn validate_get(body: Value) -> Result<(), String> {
    serde_json::from_value::<AccountPrivacyGetRequest>(body)
        .map(|_| ())
        .map_err(|e| format!("请求参数格式错误: {}", e))
}

pub fn response(settings: UserPrivacySettings) -> Value {
    json!({
        "user_id": settings.user_id,
        "allow_add_by_group": settings.allow_add_by_group,
        "allow_add_by_card": settings.allow_add_by_card,
        "allow_search_by_phone": settings.allow_search_by_phone,
        "allow_search_by_username": settings.allow_search_by_username,
        "allow_search_by_email": settings.allow_search_by_email,
        "allow_search_by_qrcode": settings.allow_search_by_qrcode,
        "allow_view_by_non_friend": settings.allow_view_by_non_friend,
        "allow_receive_message_from_non_friend": settings.allow_receive_message_from_non_friend,
        "updated_at": settings.updated_at.timestamp_millis()
    })
}

/// Fence the device and read the settings in a single primary snapshot.
/// A missing row is not permission to return permissive defaults.
#[cfg(feature = "directory-link")]
pub(crate) async fn bound_get(
    pool: &sqlx::PgPool,
    binding: &privchat_internal::Binding,
) -> anyhow::Result<Value> {
    let user = i64::try_from(binding.user)?;
    let version = i64::try_from(binding.epoch)?;
    let device = uuid::Uuid::parse_str(&binding.device)?;
    anyhow::ensure!(
        user > 0 && version > 0 && !device.is_nil() && device.to_string() == binding.device,
        "invalid binding"
    );
    let stored: Option<Value> = sqlx::query_scalar(
        "SELECT u.privacy_settings FROM privchat_users u JOIN privchat_devices d ON d.user_id=u.user_id
         WHERE u.user_id=$1 AND d.device_id=$2 AND d.session_version=$3 AND d.session_state=0"
    ).bind(user).bind(device).bind(version).fetch_one(pool).await?;
    Ok(response(UserPrivacySettings::from_stored(
        binding.user,
        stored,
    )?))
}

/// 维护期停写开关：`PRIVCHAT_PRIVACY_WRITES_FROZEN=1`。
///
/// ⚠️ **对 Redis→DB 那次割接帮不上忙**：线上跑的旧 binary 里没有这个开关。
/// 那次割接按 `PRIVACY_SETTINGS_CUTOVER_SOP` 方案甲执行（完全停掉旧服务）。
/// 它留在这里是为了以后再需要停写窗口时不用改代码。
///
/// 返回**可重试**错误码（`ServiceUnavailable`）。终局错误码会让客户端把这次修改
/// 当作被拒绝而丢弃，窗口期的用户操作就真没了——那跟不做停写一样糟。
///
/// 只读一次：窗口靠重启进出，不做热切换（热切换会造出「一半请求写、一半请求拒」
/// 的中间态，正是这个开关要消灭的东西）。
pub fn privacy_writes_frozen() -> bool {
    static FROZEN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FROZEN.get_or_init(|| {
        matches!(
            std::env::var("PRIVCHAT_PRIVACY_WRITES_FROZEN").as_deref(),
            Ok("1") | Ok("true")
        )
    })
}

pub fn parse_update(body: Value) -> Result<super::PrivacySettingsUpdate, String> {
    let request: privchat_protocol::rpc::account::privacy::AccountPrivacyUpdateRequest =
        serde_json::from_value(body).map_err(|e| format!("请求参数格式错误: {e}"))?;
    Ok(super::PrivacySettingsUpdate {
        allow_add_by_group: request.allow_add_by_group,
        allow_add_by_card: request.allow_add_by_card,
        allow_search_by_phone: request.allow_search_by_phone,
        allow_search_by_username: request.allow_search_by_username,
        allow_search_by_email: request.allow_search_by_email,
        allow_search_by_qrcode: request.allow_search_by_qrcode,
        allow_view_by_non_friend: request.allow_view_by_non_friend,
        allow_receive_message_from_non_friend: request.allow_receive_message_from_non_friend,
    })
}

pub fn update_response(settings: UserPrivacySettings) -> Value {
    let mut value = response(settings);
    value["success"] = json!(true);
    value["message"] = json!("隐私设置更新成功");
    value
}
