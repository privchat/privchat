// Copyright 2024 Shanghai Boyu Information Technology Co., Ltd.
// https://privchat.dev
//
// Author: zoujiaqing <zoujiaqing@gmail.com>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! GET /metrics - Prometheus 抓取端点

use axum::{
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};

use crate::auth::ServiceKeyManager;
use axum::{http::HeaderMap, routing::get, Router};
use std::sync::Arc;

pub(crate) async fn routes(token: Option<String>, admin: &ServiceKeyManager) -> Router {
    let Some(token) = token else {
        tracing::info!("No PRIVCHAT_METRICS_TOKEN; management scrape endpoint disabled");
        return Router::new();
    };
    if token.len() < 32
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        || admin.verify(&token).await
    {
        tracing::warn!("Invalid or reused PRIVCHAT_METRICS_TOKEN; scrape endpoint disabled");
        return Router::new();
    }
    let key = Arc::new(ServiceKeyManager::new_master_key(token));
    Router::new().route(
        "/metrics",
        get(move |headers: HeaderMap| {
            let key = key.clone();
            async move {
                let mut values = headers.get_all(header::AUTHORIZATION).iter();
                let bearer = values
                    .next()
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.strip_prefix("Bearer "));
                if let Some(secret) = bearer {
                    if values.next().is_none() && key.verify(secret).await {
                        return metrics_handler().await;
                    }
                }
                (
                    StatusCode::UNAUTHORIZED,
                    [(header::WWW_AUTHENTICATE, "Bearer")],
                )
                    .into_response()
            }
        }),
    )
}

/// GET /metrics：返回 Prometheus 文本格式指标。
/// 若未初始化指标（init 未调用），返回 503。
async fn metrics_handler() -> Response {
    if let Some(body) = crate::infra::metrics::render_metrics() {
        (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            body,
        )
            .into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "metrics not initialized").into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    async fn status(app: &Router, tokens: &[&str]) -> StatusCode {
        let mut req = Request::get("/metrics");
        for token in tokens {
            req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        app.clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn scrape_credentials_are_separate_and_fail_closed() {
        let master = "a".repeat(64);
        let key = "b".repeat(64);
        let admin = ServiceKeyManager::new_master_key(master.clone());
        for invalid in [
            None,
            Some(String::new()),
            Some("x".repeat(31)),
            Some(" ".repeat(64)),
            Some(master.clone()),
        ] {
            assert_eq!(
                status(&routes(invalid, &admin).await, &[]).await,
                StatusCode::NOT_FOUND
            );
        }
        let app = routes(Some(key.clone()), &admin).await;
        assert_eq!(status(&app, &[]).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(&app, &[&master]).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(&app, &[&key, &key]).await, StatusCode::UNAUTHORIZED);
        assert!(matches!(
            status(&app, &[&key]).await,
            StatusCode::OK | StatusCode::SERVICE_UNAVAILABLE
        ));
    }
}
