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

use msgtrans::SessionId;
use std::collections::HashMap;
use std::net::SocketAddr;

tokio::task_local! {
    static REQUEST_TRACE: uuid::Uuid;
}

/// Capture explicitly before handing work to a separate task. A connection
/// can carry many concurrent requests and never owns a trace ID.
pub fn current_trace_id() -> Option<uuid::Uuid> {
    REQUEST_TRACE.try_with(|id| *id).ok()
}

pub(crate) async fn scope_request<T>(
    id: uuid::Uuid,
    biz_type: u8,
    request: impl std::future::Future<Output = T>,
) -> T {
    use tracing::Instrument;
    let span = tracing::debug_span!("msg_dispatch", traceId = %id.simple(), biz_type);
    REQUEST_TRACE.scope(id, request).instrument(span).await
}

/// 请求上下文
#[derive(Debug, Clone)]
pub struct RequestContext {
    /// 会话ID
    pub session_id: SessionId,
    /// 消息数据
    pub data: bytes::Bytes,
    /// 客户端地址
    pub remote_addr: SocketAddr,
    /// 用户ID (可选)
    pub user_id: Option<String>,
    /// 设备ID (可选)
    pub device_id: Option<String>,
    /// 请求时间戳
    pub timestamp: chrono::DateTime<chrono::Utc>,
    /// 扩展属性
    pub attributes: HashMap<String, String>,
}

impl RequestContext {
    /// 创建新的请求上下文
    pub fn new(
        session_id: SessionId,
        data: impl Into<bytes::Bytes>,
        remote_addr: SocketAddr,
    ) -> Self {
        Self {
            session_id,
            data: data.into(),
            remote_addr,
            user_id: None,
            device_id: None,
            timestamp: chrono::Utc::now(),
            attributes: HashMap::new(),
        }
    }

    /// 设置用户ID
    pub fn with_user_id(mut self, user_id: String) -> Self {
        self.user_id = Some(user_id);
        self
    }

    /// 设置设备ID
    pub fn with_device_id(mut self, device_id: String) -> Self {
        self.device_id = Some(device_id);
        self
    }

    /// 添加属性
    pub fn with_attribute(mut self, key: String, value: String) -> Self {
        self.attributes.insert(key, value);
        self
    }

    /// 获取属性
    pub fn get_attribute(&self, key: &str) -> Option<&String> {
        self.attributes.get(key)
    }

    /// 是否已认证
    pub fn is_authenticated(&self) -> bool {
        self.user_id.is_some()
    }

    /// 获取数据的 JSON 表示
    pub fn data_as_json(&self) -> Result<serde_json::Value, serde_json::Error> {
        let json_str = String::from_utf8_lossy(&self.data);
        serde_json::from_str(&json_str)
    }

    /// 获取数据为字符串
    pub fn data_as_string(&self) -> String {
        String::from_utf8_lossy(&self.data).to_string()
    }
}

/// 响应构建器
#[derive(Debug, Clone)]
pub struct ResponseBuilder {
    data: Vec<u8>,
    session_id: SessionId,
}

impl ResponseBuilder {
    /// 创建新的响应构建器
    pub fn new(session_id: SessionId) -> Self {
        Self {
            data: Vec::new(),
            session_id,
        }
    }

    /// 从 JSON 构建响应
    pub fn from_json(
        session_id: SessionId,
        json: serde_json::Value,
    ) -> Result<Self, serde_json::Error> {
        let data = serde_json::to_vec(&json)?;
        Ok(Self { data, session_id })
    }

    /// 从字符串构建响应
    pub fn from_string(session_id: SessionId, s: String) -> Self {
        Self {
            data: s.into_bytes(),
            session_id,
        }
    }

    /// 构建响应数据
    pub fn build(self) -> Vec<u8> {
        self.data
    }
}

/// 错误响应构建器
pub struct ErrorResponseBuilder;

impl ErrorResponseBuilder {
    /// 创建错误响应
    pub fn build(session_id: SessionId, error_code: &str, error_message: &str) -> Vec<u8> {
        let response = serde_json::json!({
            "type": "error",
            "session_id": session_id.to_string(),
            "error": {
                "code": error_code,
                "message": error_message
            },
            "timestamp": chrono::Utc::now().to_rfc3339()
        });

        serde_json::to_vec(&response).unwrap_or_default()
    }

    /// 创建协议错误响应
    pub fn protocol_error(session_id: SessionId, message: &str) -> Vec<u8> {
        Self::build(session_id, "PROTOCOL_ERROR", message)
    }

    /// 创建认证错误响应
    pub fn auth_error(session_id: SessionId, message: &str) -> Vec<u8> {
        Self::build(session_id, "AUTH_ERROR", message)
    }

    /// 创建服务器错误响应
    pub fn server_error(session_id: SessionId, message: &str) -> Vec<u8> {
        Self::build(session_id, "SERVER_ERROR", message)
    }
}

#[cfg(test)]
mod shared_payload_tests {
    use super::*;
    #[test]
    fn request_context_preserves_the_received_buffer() {
        let data = bytes::Bytes::from(vec![42; 4096]);
        let address = data.as_ptr();
        let context = RequestContext::new(SessionId::new(1), data, "127.0.0.1:1".parse().unwrap());
        assert_eq!(context.data.as_ptr(), address);
        assert_eq!(context.clone().data.as_ptr(), address);
    }
}

#[cfg(test)]
mod request_trace_tests {
    use super::*;
    use crate::server_event::ServerEvent;
    use uuid::Uuid;

    #[tokio::test]
    async fn concurrent_requests_keep_distinct_traces_across_yields_and_events() {
        assert_eq!(current_trace_id(), None);
        let run = |id| {
            scope_request(id, 1, async move {
                tokio::task::yield_now().await;
                assert_eq!(current_trace_id(), Some(id));
                let first = ServerEvent::new("test.first", &(), 1).unwrap();
                let second = ServerEvent::new("test.second", &(), 2).unwrap();
                assert_ne!(first.trace_id, format!("trace_{}", id.simple()));
                assert_ne!(first.trace_id, second.trace_id);
                assert_ne!(first.internal_event_id, second.internal_event_id);
                assert_eq!(
                    tokio::spawn(async { current_trace_id() }).await.unwrap(),
                    None
                );
                let (tx, rx) = tokio::sync::oneshot::channel();
                spawn_traced(async move {
                    spawn_traced(async move {
                        tx.send(current_trace_id()).unwrap();
                    });
                });
                assert_eq!(rx.await.unwrap(), Some(id));
                assert_eq!(current_trace_id(), Some(id));
            })
        };
        tokio::join!(run(Uuid::from_u128(1)), run(Uuid::from_u128(2)));
        assert_eq!(current_trace_id(), None);
    }

    #[tokio::test]
    async fn cancellation_restores_the_outer_trace() {
        let outer = Uuid::new_v4();
        scope_request(outer, 1, async {
            let inner = Uuid::new_v4();
            tokio::select! {
                biased;
                _ = scope_request(inner, 2, async {
                    assert_eq!(current_trace_id(), Some(inner));
                    std::future::pending::<()>().await
                }) => unreachable!(),
                _ = std::future::ready(()) => {}
            }
            assert_eq!(current_trace_id(), Some(outer));
        })
        .await;
        assert_eq!(current_trace_id(), None);
    }
}

/// Tokio task locals do not propagate across spawn, including nested projection jobs.
pub(crate) fn spawn_traced(task: impl std::future::Future<Output = ()> + Send + 'static) {
    if let Some(id) = current_trace_id() {
        tokio::spawn(REQUEST_TRACE.scope(id, task));
    } else {
        tokio::spawn(task);
    }
}
