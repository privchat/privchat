// Copyright 2024 Shanghai Boyu Information Technology Co., Ltd.
// https://privchat.dev
//
// Author: zoujiaqing <zoujiaqing@gmail.com>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.

//! `group/join/qrcode` handler — QR_CODE_SPEC v1.3。
//!
//! Logic resolves the active key and checks it again in the admission transaction.

use crate::rpc::error::{RpcError, RpcResult};
use crate::rpc::{helpers, RpcServiceContext};
use privchat_protocol::rpc::group::qrcode::GroupQRCodeJoinRequest;
use serde_json::{json, Value};

/// 处理 扫码加群 请求
///
/// RPC: `group/join/qrcode`
///
/// 请求：
/// ```json
/// { "qr_key": "K7sP3qXfA9eLm2nB", "message": "我想加群" }
/// ```
///
/// 响应（无需审批）：
/// ```json
/// {
///   "status": "joined",
///   "group_id": 12345,
///   "user_id": 100002091,
///   "joined_at": 1715833200000,
///   "message": "已加入群组"
/// }
/// ```
///
/// 响应（需审批）：
/// ```json
/// {
///   "status": "pending",
///   "group_id": 12345,
///   "request_id": "req_456",
///   "message": "申请已提交，等待管理员审批"
/// }
/// ```
pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    tracing::debug!("处理扫码加群请求");

    let request: GroupQRCodeJoinRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("Invalid request: {}", e)))?;

    let user_id = crate::rpc::get_current_user_id(&ctx)?;
    let qr_key = request.qr_key;
    let message = request.message;

    if qr_key.len() != crate::rpc::qr::QR_KEY_LEN
        || !qr_key.bytes().all(|c| c.is_ascii_alphanumeric())
    {
        return Err(RpcError::validation("无效的群二维码"));
    }
    let super::Reply::Resolved(group_id, policy) =
        super::query(&services, super::Request::Resolve(qr_key.clone())).await?
    else {
        return Err(RpcError::internal("群二维码响应错误"));
    };
    let need_approval = match policy {
        1 => true,
        2 => false,
        _ => return Err(RpcError::forbidden("群组不允许扫码加入")),
    };

    tracing::debug!(group_id, "二维码反查成功");

    // 2. 入群资格校验（CHANNEL_SPEC §10.5）：System User 禁入群 → 21001；
    //    私人助理与不存在的用户同一"不存在"回包；同时完成用户存在性校验。
    helpers::ensure_group_joinable(user_id, &services.user_repository, &services.cache_manager)
        .await?;

    let pending = if !crate::regional::enabled() {
        let request = super::Request::Join {
            group: group_id,
            user: user_id,
            key: qr_key,
            approval: need_approval,
            message,
        };
        match super::query(&services, request).await? {
            super::Reply::Joined if !need_approval => {
                services
                    .channel_service
                    .cache_admin_join(group_id, user_id)
                    .await;
                None
            }
            super::Reply::Pending(row) if need_approval => {
                services
                    .approval_service
                    .cache_committed_request(&row)
                    .await;
                Some(row)
            }
            _ => return Err(RpcError::internal("扫码入群响应错误")),
        }
    } else if need_approval {
        Some(
            services
                .approval_service
                .create_join_request(
                    group_id,
                    user_id,
                    crate::service::JoinMethod::QRCode { qr_code_id: qr_key },
                    message,
                    Some(72),
                )
                .await
                .map_err(|_| RpcError::internal("创建审批请求失败"))?,
        )
    } else {
        let committed = services
            .channel_service
            .regional_membership(
                group_id,
                user_id,
                crate::regional::membership::Change::QrJoin { key: qr_key },
            )
            .await
            .map_err(|_| RpcError::internal("加入群组失败"))?;
        if !committed {
            return Err(RpcError::validation("您已经是群成员"));
        }
        None
    };
    if let Some(row) = pending {
        return Ok(json!({
            "status":"pending", "group_id":group_id, "request_id":row.request_id,
            "message":"申请已提交，等待管理员审批",
            "expires_at":row.expires_at.map(|dt|dt.timestamp_millis()),
        }));
    }
    Ok(json!({
        "status":"joined","group_id":group_id,"message":"已加入群组","user_id":user_id,
        "joined_at":chrono::Utc::now().timestamp_millis(),
    }))
}
