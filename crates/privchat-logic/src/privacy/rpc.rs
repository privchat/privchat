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
