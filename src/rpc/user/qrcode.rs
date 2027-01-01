// Copyright 2024 Shanghai Boyu Information Technology Co., Ltd.
// https://privchat.dev
//
// Author: zoujiaqing <zoujiaqing@gmail.com>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.

//! 个人名片二维码 RPC handler（QR_CODE_SPEC v1.3）。
//!
//! 三个 handler：
//! - `user/qrcode/get` — 读自己的 qr_key + URL
//! - `user/qrcode/refresh` — 旋转自己的 qr_key
//! - `user/qrcode/resolve` — 用对端的 qrkey 拉最小用户卡片
//!
//! 历史 `user/qrcode/generate` 已停用：qr_key 在注册时自动产生，
//! 不需要"生成"动作；"刷新"由 `refresh` 提供。

use crate::rpc::error::{RpcError, RpcResult};
use crate::rpc::qr::{
    build_qr_url, generate_qr_key, QrAction, QrEntity, QR_KEY_MAX_GENERATION_RETRIES,
};
use crate::rpc::RpcServiceContext;
use privchat_logic::channel::user_qr::{valid_key, Reply, Request};
use privchat_protocol::rpc::user_qrcode::{
    UserQRCodeGetResponse, UserQRCodeRefreshResponse, UserQRCodeResolveRequest,
    UserQRCodeResolveResponse,
};
use serde_json::{json, Value};

fn unavailable() -> RpcError {
    RpcError::internal("名片码服务暂不可用")
}
async fn read(services: &RpcServiceContext, q: Request) -> RpcResult<Reply> {
    let _view = if crate::regional::enabled() {
        Some(
            crate::regional::projected_view()
                .await
                .map_err(|_| unavailable())?,
        )
    } else {
        None
    };
    services
        .channel_service
        .entity_reads()
        .user_qr(q)
        .await
        .map_err(|_| unavailable())
}

/// `user/qrcode/get` — 读自己的 qr_key。
pub async fn get(
    _body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    let user_id = crate::rpc::get_current_user_id(&ctx)?;

    let qr_key = match read(&services, Request::Get(user_id)).await? {
        Reply::Key(k) => k,
        Reply::Missing => return Err(RpcError::not_found("用户不存在")),
        _ => return Err(unavailable()),
    };
    let qr_code = build_qr_url(
        &services.config.qr_base_url,
        QrEntity::User,
        QrAction::Get,
        &qr_key,
    );

    let resp = UserQRCodeGetResponse {
        qr_key,
        qr_code,
        user_id,
    };
    Ok(json!(resp))
}

/// `user/qrcode/refresh` — 旋转自己的 qr_key（用户主动应对骚扰）。
pub async fn refresh(
    _body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    let user_id = crate::rpc::get_current_user_id(&ctx)?;

    let mut rotated = None;
    let reads = services.channel_service.entity_reads();
    for _ in 0..QR_KEY_MAX_GENERATION_RETRIES {
        let candidate = generate_qr_key();
        match crate::regional::account::rotate_qr(&reads, user_id, &candidate)
            .await
            .map_err(|_| unavailable())?
        {
            Reply::Rotated(old) => {
                rotated = Some((old, candidate));
                break;
            }
            Reply::Conflict => continue,
            Reply::Missing => return Err(RpcError::not_found("用户不存在")),
            _ => return Err(unavailable()),
        }
    }
    let (old_qr_key, new_qr_key) = rotated.ok_or_else(unavailable)?;
    let qr_code = build_qr_url(
        &services.config.qr_base_url,
        QrEntity::User,
        QrAction::Get,
        &new_qr_key,
    );

    let resp = UserQRCodeRefreshResponse {
        old_qr_key,
        new_qr_key,
        qr_code,
        user_id,
    };
    Ok(json!(resp))
}

/// `user/qrcode/resolve` — 把对端 qrkey 翻译成最小用户卡片。
///
/// **不返回 qr_key**（避免二次扩散）；返回最少够 UI 展示 + add-friend 用的字段。
pub async fn resolve(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    let req: UserQRCodeResolveRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("Invalid request: {}", e)))?;

    let operator_id = crate::rpc::get_current_user_id(&ctx)?;

    if req.qr_key.is_empty() {
        return Err(RpcError::validation("qr_key is required".to_string()));
    }

    let missing = || RpcError::not_found("名片码无效或已被旋转");
    if !valid_key(&req.qr_key) {
        return Err(missing());
    }
    let (target_user_id, username, display_name, avatar_url, user_type) =
        match read(&services, Request::Resolve(operator_id, req.qr_key)).await? {
            Reply::Card(id, name, display, avatar, kind) => (id, name, display, avatar, kind),
            Reply::Missing => return Err(missing()),
            _ => return Err(unavailable()),
        };
    let is_self = target_user_id == operator_id;
    if !is_self && crate::rpc::helpers::is_unreachable_user_type(user_type) {
        return Err(missing());
    }
    // 调用方与目标是否已经是好友 —— is_friend 本身是 best-effort，无 Result。
    let is_friend = if is_self {
        true
    } else {
        services
            .friend_service
            .is_friend(operator_id, target_user_id)
            .await
    };

    let resp = UserQRCodeResolveResponse {
        user_id: target_user_id,
        username,
        display_name,
        avatar_url,
        user_type,
        is_friend,
        is_self,
    };
    Ok(json!(resp))
}
