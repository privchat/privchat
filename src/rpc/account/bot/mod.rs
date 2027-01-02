// Copyright 2024 Shanghai Boyu Information Technology Co., Ltd.
// https://privchat.dev
//
// Author: zoujiaqing <zoujiaqing@gmail.com>
//
// Licensed under the Apache License, Version 2.0.

//! `account/bot/*` RPC routes (spec `02-server/SERVICE_ACCOUNT_FOLLOW_SPEC`).

pub mod follow;
pub mod unfollow;

use super::super::RpcServiceContext;

/// 注册 Bot 关注 / 取消关注路由。
pub async fn register_routes(
    router: &crate::rpc::RpcRouter,
    services: RpcServiceContext,
) -> crate::rpc::router::RegistrationResult {
    use privchat_internal::gate_routes::methods;

    router
        .register(methods::ACCOUNT_BOT_FOLLOW, {
            let services = services.clone();
            Box::new(move |body, ctx| {
                let services = services.clone();
                Box::pin(async move { follow::handle(body, services, ctx).await })
            })
        })
        .await?;

    router
        .register(methods::ACCOUNT_BOT_UNFOLLOW, {
            let services = services.clone();
            Box::new(move |body, ctx| {
                let services = services.clone();
                Box::pin(async move { unfollow::handle(body, services, ctx).await })
            })
        })
        .await?;

    tracing::debug!("📋 Bot follow 路由注册完成 (account/bot/follow + unfollow)");
    Ok(())
}

async fn change(
    services: &RpcServiceContext,
    user: u64,
    bot: u64,
    follow: bool,
) -> crate::rpc::error::RpcResult<(u64, bool, i64)> {
    use crate::regional::{self, SubmitImage};
    use crate::rpc::error::RpcError;
    use privchat_internal::channel_record::BotDirect;
    use privchat_logic::channel::bot::{Outcome, Request};
    use privchat_protocol::error_code::ErrorCode;

    let invalid = || RpcError::validation("invalid bot pair");
    if user == 0 || user == bot {
        return Err(invalid());
    }
    let request = Request {
        user: user.try_into().map_err(|_| invalid())?,
        bot: bot.try_into().map_err(|_| invalid())?,
        follow,
    };
    let order = regional::order().await.map_err(regional::failure)?;
    let outcome = services
        .channel_service
        .entity_reads()
        .bot_follow(request, order.is_some())
        .await
        .map_err(regional::failure)?;
    let (channel, changed, at, created) = match outcome {
        Outcome::Missing => {
            return Err(RpcError::from_code(
                ErrorCode::BotNotFound,
                format!("bot {bot} not found"),
            ))
        }
        Outcome::NotBot => {
            return Err(RpcError::from_code(
                ErrorCode::NotABot,
                format!("user {bot} is not a bot"),
            ))
        }
        Outcome::Disabled => {
            return Err(RpcError::from_code(
                ErrorCode::BotDisabled,
                format!("bot {bot} is disabled"),
            ))
        }
        Outcome::NotFollowing => return Ok((0, false, 0)),
        Outcome::Already { channel, at } => (channel as u64, false, at, false),
        Outcome::Apply(c) => {
            let receipt = (
                c.channel as u64,
                c.changed(),
                c.at,
                matches!(c.direct, BotDirect::New(_)),
            );
            if order.is_some() {
                regional::Image::BotFollow(Box::new(c))
                    .submit_projected()
                    .await
                    .map_err(regional::failure)?;
            }
            receipt
        }
    };
    drop(order);
    if follow {
        services
            .channel_service
            .publish_bot_direct(user, bot, channel, created)
            .await;
    }
    Ok((channel, changed, at))
}
