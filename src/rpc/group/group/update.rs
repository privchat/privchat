use crate::regional::SubmitImage as _;
use crate::rpc::{
    error::{RpcError, RpcResult},
    RpcServiceContext,
};
use privchat_protocol::rpc::group::group::{GroupUpdateRequest, GroupUpdateResponse};
use serde_json::Value;

/// Authorization and mutation share a transaction; never trust cached roles.
pub async fn update_profile(
    pool: &sqlx::PgPool,
    operator: u64,
    request: GroupUpdateRequest,
) -> RpcResult<(GroupUpdateResponse, bool)> {
    let (response, changed, _) = update_profile_with_rename(pool, operator, request).await?;
    Ok((response, changed))
}

async fn update_profile_with_rename(
    pool: &sqlx::PgPool,
    operator: u64,
    request: GroupUpdateRequest,
) -> RpcResult<(GroupUpdateResponse, bool, bool)> {
    update_via(
        &privchat_logic::channel::entities::Reads { pool, remote: None },
        operator,
        request,
    )
    .await
}

#[cfg(test)]
use privchat_logic::channel::profile::rename_system_payload;

async fn update_via(
    reads: &privchat_logic::channel::entities::Reads<'_>,
    operator: u64,
    mut request: GroupUpdateRequest,
) -> RpcResult<(GroupUpdateResponse, bool, bool)> {
    use privchat_logic::channel::profile::{Outcome, Request};
    request
        .profile
        .validate()
        .map_err(|e| RpcError::validation(e.to_string()))?;
    let q = Request::new(operator, request, crate::infra::next_message_id())
        .map_err(|_| RpcError::validation("无效的群资料请求"))?;
    let error = |e: anyhow::Error| RpcError::internal(format!("群资料操作失败: {e}"));
    let guard = crate::regional::order().await.map_err(error)?;
    match reads
        .group_profile(q, guard.is_some())
        .await
        .map_err(error)?
    {
        Outcome::Missing => Err(RpcError::not_found("群组不存在")),
        Outcome::Forbidden => Err(RpcError::forbidden("只有群主和管理员可以修改群资料")),
        Outcome::Updated(response, changed, renamed, image) => {
            if let Some(image) = image {
                image.submit_projected().await.map_err(error)?;
            }
            Ok((response, changed, renamed))
        }
    }
}

pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    let request: GroupUpdateRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("请求参数格式错误: {e}")))?;
    let operator = crate::rpc::get_current_user_id(&ctx)?;
    let (response, changed, _) =
        update_via(&services.channel_service.entity_reads(), operator, request).await?;
    if changed {
        services
            .channel_service
            .invalidate_group_profile_cache(response.group_id)
            .await;
        super::notify::publish_changed(&services, response.group_id, "group_profile_changed").await;
        let recipients = services
            .channel_service
            .entity_reads()
            .group_profile_recipients(response.group_id)
            .await;
        match recipients {
            Ok(users) => {
                let publisher = crate::service::EntityInvalidationPublisher::new(
                    services.connection_manager.clone(),
                );
                if let Err(error) = publisher
                    .publish_to_users(
                        users.into_iter(),
                        vec![privchat_protocol::EntityInvalidation {
                            entity_type: "group".into(),
                            entity_id: Some(response.group_id.to_string()),
                            scope: None,
                            target_version: response.sync_version,
                            mutation_hint: privchat_protocol::EntityMutationHint::Upsert,
                        }],
                    )
                    .await
                {
                    tracing::warn!(%error, "group profile committed; invalidation failed");
                }
            }
            Err(error) => {
                tracing::warn!(%error, "group profile committed; recipient lookup failed")
            }
        }
    }
    serde_json::to_value(response).map_err(|e| RpcError::internal(e.to_string()))
}

#[cfg(test)]
#[path = "update_tests.rs"]
mod tests;
