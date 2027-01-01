// Copyright 2024 Shanghai Boyu Information Technology Co., Ltd.
// https://privchat.dev
//
// Author: zoujiaqing <zoujiaqing@gmail.com>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.

//! `group/qrcode/get` handler — QR_CODE_SPEC v1.3。
//!
//! 读出群当前的 `qr_key`（直接来自 `privchat_groups.qr_key` 列），
//! 不再"生成"——qr_key 在群创建时已自动产生，后续靠 `refresh` 旋转。

use crate::rpc::error::{RpcError, RpcResult};
use crate::rpc::qr::{build_qr_url, QrAction, QrEntity};
use crate::rpc::RpcServiceContext;
use privchat_protocol::rpc::group::qrcode::{GroupQRCodeGetRequest, GroupQRCodeGetResponse};
use serde_json::{json, Value};

pub async fn handle(
    body: Value,
    services: RpcServiceContext,
    ctx: crate::rpc::RpcContext,
) -> RpcResult<Value> {
    tracing::debug!("🔧 处理 读取群二维码 请求: {:?}", body);

    let request: GroupQRCodeGetRequest = serde_json::from_value(body)
        .map_err(|e| RpcError::validation(format!("Invalid request: {}", e)))?;

    let operator_id = crate::rpc::get_current_user_id(&ctx)?;
    let group_id = request.group_id;

    let super::Reply::Key(qr_key) =
        super::query(&services, super::Request::Get(group_id, operator_id)).await?
    else {
        return Err(RpcError::internal("群二维码响应错误"));
    };

    let qr_code = build_qr_url(
        &services.config.qr_base_url,
        QrEntity::Group,
        QrAction::Join,
        &qr_key,
    );

    let resp = GroupQRCodeGetResponse {
        qr_key,
        qr_code,
        group_id,
    };
    Ok(json!(resp))
}
