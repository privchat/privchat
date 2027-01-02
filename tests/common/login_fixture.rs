use super::devices::USER;
use anyhow::Result;
use privchat::repository::CreateLoginLogRequest;
use sqlx::PgPool;

pub async fn rows(pool: &PgPool) -> Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT to_jsonb(l)::text FROM privchat_login_logs l ORDER BY log_id")
            .fetch_all(pool)
            .await?,
    )
}

pub fn login_request(device_id: uuid::Uuid) -> CreateLoginLogRequest {
    CreateLoginLogRequest {
        user_id: USER as i64,
        device_id,
        token_jti: "audit-id-1".into(),
        token_created_at: 123,
        device_type: "linux".into(),
        device_name: Some("fixture".into()),
        device_model: None,
        os_version: None,
        app_id: "fixture".into(),
        app_version: None,
        ip_address: "192.0.2.1".into(),
        user_agent: None,
        login_method: "connect".into(),
        auth_source: None,
        status: 0,
        risk_score: 5,
        is_new_device: false,
        is_new_location: false,
        risk_factors: None,
        metadata: None,
    }
}
