// Copyright 2024 Shanghai Boyu Information Technology Co., Ltd.
// https://privchat.dev
//
// Author: zoujiaqing <zoujiaqing@gmail.com>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.

//! `group/qrcode/refresh` handler — QR_CODE_SPEC v1.3。
//!
//! Owner / Admin 主动旋转群二维码：`UPDATE privchat_groups
//! SET qr_key=$new WHERE group_id=?`，老 qr_key 立即作废。
//! UNIQUE 约束碰撞 → 重试，最多 5 次。

use crate::rpc::error::{RpcError, RpcResult};
use crate::rpc::qr::{
    build_qr_url, generate_qr_key, QrAction, QrEntity, QR_KEY_MAX_GENERATION_RETRIES,
};
use crate::rpc::RpcServiceContext;
use privchat_protocol::rpc::group::qrcode::{
    GroupQRCodeRefreshRequest, GroupQRCodeRefreshResponse,
};
use serde_json::{json, Value};

pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    tracing::debug!("🔧 处理 刷新群二维码 请求: {:?}", body);

    let request: GroupQRCodeRefreshRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("Invalid request: {}", e)))?;

    let operator_id = crate::rpc::get_current_user_id(&ctx)?;
    let group_id = request.group_id;

    let regional = crate::regional::enabled();
    let mut rotation = None;
    for _ in 0..QR_KEY_MAX_GENERATION_RETRIES {
        let next = generate_qr_key();
        let request = if regional {
            super::Request::Candidate(group_id, operator_id, next.clone())
        } else {
            super::Request::Rotate(group_id, operator_id, next.clone())
        };
        let previous = match super::query(&services, request).await? {
            super::Reply::Conflict => continue,
            super::Reply::Key(key) => key,
            _ => return Err(RpcError::internal("群二维码响应错误")),
        };
        if regional {
            let committed = services
                .channel_service
                .regional_membership(
                    group_id,
                    operator_id,
                    crate::regional::membership::Change::RotateQr {
                        previous: previous.clone(),
                        next: next.clone(),
                    },
                )
                .await
                .map_err(|_| RpcError::internal("群二维码更新未确认，请重新读取"))?;
            if !committed {
                return Err(RpcError::internal("群二维码更新未确认，请重新读取"));
            }
        }
        rotation = Some((previous, next));
        break;
    }
    let (old_qr_key, new_qr_key) =
        rotation.ok_or_else(|| RpcError::internal("群二维码生成失败"))?;

    tracing::debug!(group_id, "群二维码已旋转");

    let qr_code = build_qr_url(
        &services.config.qr_base_url,
        QrEntity::Group,
        QrAction::Join,
        &new_qr_key,
    );

    let resp = GroupQRCodeRefreshResponse {
        old_qr_key,
        new_qr_key,
        qr_code,
        group_id,
    };
    Ok(json!(resp))
}
