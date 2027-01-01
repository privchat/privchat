// Copyright 2024 Shanghai Boyu Information Technology Co., Ltd.
// https://privchat.dev
//
// Author: zoujiaqing <zoujiaqing@gmail.com>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.

//! 群二维码 RPC 模块（QR_CODE_SPEC v1.3）。

pub mod get;
pub mod join;
pub mod refresh;

use super::super::RpcServiceContext;

/// 注册群二维码模块的所有路由
pub async fn register_routes(
    router: &crate::rpc::RpcRouter,
    services: RpcServiceContext,
) -> crate::rpc::router::RegistrationResult {
    use privchat_internal::gate_routes::methods;

    router
        .register(methods::GROUP_QRCODE_GET, {
            let services = services.clone();
            Box::new(move |body, ctx| {
                let services = services.clone();
                Box::pin(async move { get::handle(body, services, ctx).await })
            })
        })
        .await?;

    router
        .register(methods::GROUP_QRCODE_REFRESH, {
            let services = services.clone();
            Box::new(move |body, ctx| {
                let services = services.clone();
                Box::pin(async move { refresh::handle(body, services, ctx).await })
            })
        })
        .await?;

    router
        .register(methods::GROUP_JOIN_QRCODE, {
            let services = services.clone();
            Box::new(move |body, ctx| {
                let services = services.clone();
                Box::pin(async move { join::handle(body, services, ctx).await })
            })
        })
        .await?;

    tracing::debug!("📋 Group QRCode 路由注册完成 (get / refresh / group/join/qrcode)");
    Ok(())
}

use crate::rpc::error::{RpcError, RpcResult};
use privchat_logic::channel::qr::{Reply, Request};

async fn query(services: &RpcServiceContext, request: Request) -> RpcResult<Reply> {
    let _view = if crate::regional::enabled() {
        Some(
            crate::regional::projected_view()
                .await
                .map_err(|_| RpcError::internal("群二维码读取未就绪"))?,
        )
    } else {
        None
    };
    let reply = services
        .channel_service
        .entity_reads()
        .group_qr(request)
        .await
        .map_err(|_| RpcError::internal("群二维码服务暂不可用"))?;
    match reply {
        Reply::Forbidden => Err(RpcError::forbidden("当前身份或群策略不允许此操作")),
        Reply::Missing => Err(RpcError::not_found("群组不存在或二维码已失效")),
        Reply::Full => Err(RpcError::validation("群组人数已满")),
        Reply::AlreadyMember => Err(RpcError::validation("您已经是群成员")),
        _ => Ok(reply),
    }
}
