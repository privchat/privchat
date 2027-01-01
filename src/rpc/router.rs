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

use privchat_internal::gate_routes::{Method, Publication, Service};
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::RwLock;

use super::error::RpcResult;
use super::types::{RPCMessageRequest, RPCMessageResponse};

/// RPC 处理函数类型
pub type RpcHandler = Arc<
    dyn Fn(Value, super::RpcContext) -> Pin<Box<dyn Future<Output = RpcResult<Value>> + Send>>
        + Send
        + Sync,
>;

pub type RegistrationResult = Result<(), crate::error::ServerError>;

struct Binding {
    method: Method,
    handler: RpcHandler,
}

/// RPC 路由器
#[derive(Clone)]
pub struct RpcRouter {
    routes: Arc<RwLock<HashMap<&'static str, Binding>>>,
}

impl RpcRouter {
    /// 创建新的路由器
    pub fn new() -> Self {
        Self {
            routes: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// 注册路由
    pub async fn register<F, Fut>(&self, method: Method, handler: F) -> RegistrationResult
    where
        F: Fn(Value, super::RpcContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = RpcResult<Value>> + Send + 'static,
    {
        let handler: RpcHandler = Arc::new(move |body, ctx| Box::pin(handler(body, ctx)));
        use std::collections::hash_map::Entry;
        let mut routes = self.routes.write().await;
        match routes.entry(method.path()) {
            Entry::Vacant(slot) => {
                slot.insert(Binding { method, handler });
                Ok(())
            }
            Entry::Occupied(_) => Err(crate::error::ServerError::Internal(format!(
                "duplicate RPC registration {}",
                method.path()
            ))),
        }
    }

    /// Replace the complete set in one step. Drop retired services outside the lock.
    pub(super) async fn publish(&self, staged: Self) {
        let next = std::mem::take(&mut *staged.routes.write().await);
        let old = std::mem::replace(&mut *self.routes.write().await, next);
        drop(old);
    }

    /// Candidates only. Capability negotiation and the endpoint ACL further restrict them.
    pub async fn candidates(&self, service: Service) -> Vec<Method> {
        let mut methods: Vec<_> = self
            .routes
            .read()
            .await
            .values()
            .map(|b| b.method)
            .filter(|m| m.protocol() && m.service() == service)
            .collect();
        methods.sort_unstable_by_key(|m| m.id());
        methods
    }

    pub async fn publication(&self, role: Service, allow: &[Method]) -> Publication {
        Publication::local(role, &self.candidates(role).await, allow)
    }

    /// Direct ingress only, after transport authentication and session validation.
    /// Supply the current endpoint policy, never the Gate's cached peer list.
    pub async fn handle_direct(
        &self,
        role: Service,
        current: &Publication,
        id: u16,
        request: RPCMessageRequest,
        ctx: super::RpcContext,
    ) -> RPCMessageResponse {
        if current.role() != role || current.check_rpc(id, &request.route).is_err() {
            return RPCMessageResponse::error(
                privchat_protocol::ErrorCode::ResourceNotFound.code() as i32,
                "RPC method unavailable".into(),
            );
        }
        self.handle(request, ctx).await
    }

    /// 处理 RPC 请求
    pub async fn handle(
        &self,
        request: RPCMessageRequest,
        ctx: super::RpcContext,
    ) -> RPCMessageResponse {
        let handler = self
            .routes
            .read()
            .await
            .get(request.route.as_str())
            .map(|binding| binding.handler.clone());
        if let Some(handler) = handler {
            match handler(request.body, ctx).await {
                Ok(data) => RPCMessageResponse::success(data),
                Err(e) => RPCMessageResponse::error(e.code_value() as i32, e.message().to_string()),
            }
        } else {
            RPCMessageResponse::error(
                privchat_protocol::ErrorCode::ResourceNotFound.code() as i32,
                format!("Route '{}' not found", request.route),
            )
        }
    }

    /// 获取所有注册的路由
    pub async fn list_routes(&self) -> Vec<String> {
        self.routes
            .read()
            .await
            .keys()
            .map(|s| (*s).to_owned())
            .collect()
    }
}

impl Default for RpcRouter {
    fn default() -> Self {
        Self::new()
    }
}

lazy_static::lazy_static! {
    pub static ref GLOBAL_RPC_ROUTER: RpcRouter = RpcRouter::new();
}

#[cfg(test)]
mod registration_tests {
    use super::*;
    use privchat_internal::gate_routes::methods::*;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn only_bound_protocol_methods_for_the_owner_are_candidates() {
        let router = RpcRouter::new();
        for method in [SYNC_SUBMIT, FILE_GET_URL, FILE_CLAIM_EXISTING] {
            router
                .register(method, |body, _| async { Ok(body) })
                .await
                .unwrap();
        }
        assert!(router
            .register(SYNC_SUBMIT, |body, _| async { Ok(body) })
            .await
            .is_err());
        assert_eq!(router.candidates(Service::Logic).await, [FILE_GET_URL]);
        assert_eq!(router.candidates(Service::Msg).await, [SYNC_SUBMIT]);
        assert_eq!(FILE_GET_URL.domain(), "file");
        assert_eq!(MESSAGE_HISTORY_GET.domain(), MESSAGE_PIN.domain());
        assert_ne!(MESSAGE_HISTORY_GET.service(), MESSAGE_PIN.service());
        assert_eq!(router.list_routes().await.len(), 3);
    }

    #[tokio::test]
    async fn direct_ingress_rechecks_current_policy_before_invoking_a_handler() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let router = RpcRouter::new();
        let counter = calls.clone();
        router
            .register(SYNC_SUBMIT, move |body, _| {
                counter.fetch_add(1, Ordering::Relaxed);
                async move { Ok(body) }
            })
            .await
            .unwrap();
        let live = router
            .publication(Service::Msg, &[SYNC_SUBMIT, SYNC_GET_DIFFERENCE])
            .await;
        assert_eq!(live.ids(), &[SYNC_SUBMIT.id()]);
        let withdrawn = router.publication(Service::Msg, &[]).await;
        let request = || RPCMessageRequest {
            route: SYNC_SUBMIT.path().into(),
            body: Value::Null,
        };
        for (role, policy, id) in [
            (Service::Logic, &live, SYNC_SUBMIT.id()),
            (Service::Msg, &withdrawn, SYNC_SUBMIT.id()),
            (Service::Msg, &live, SYNC_GET_DIFFERENCE.id()),
        ] {
            let result = router
                .handle_direct(role, policy, id, request(), crate::rpc::RpcContext::new())
                .await;
            assert_ne!(result.code, 0);
        }
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let result = router
            .handle_direct(
                Service::Msg,
                &live,
                SYNC_SUBMIT.id(),
                request(),
                crate::rpc::RpcContext::new(),
            )
            .await;
        assert_eq!(result.code, 0);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn slow_handler_does_not_block_replacement_or_change_its_inflight_result() {
        let live = RpcRouter::new();
        let started = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let (entered, release) = (started.clone(), resume.clone());
        live.register(SYNC_SUBMIT, move |_, _| {
            let (entered, release) = (entered.clone(), release.clone());
            async move {
                entered.notify_one();
                release.notified().await;
                Ok(Value::from("old"))
            }
        })
        .await
        .unwrap();
        let request = || RPCMessageRequest {
            route: SYNC_SUBMIT.path().into(),
            body: Value::Null,
        };
        let in_flight = live.handle(request(), crate::rpc::RpcContext::new());
        let swap = async {
            started.notified().await;
            let staged = RpcRouter::new();
            staged
                .register(SYNC_SUBMIT, |_, _| async { Ok(Value::from("new")) })
                .await
                .unwrap();
            live.publish(staged).await;
            assert_eq!(
                live.handle(request(), crate::rpc::RpcContext::new())
                    .await
                    .data,
                Some(Value::from("new"))
            );
            resume.notify_one();
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let (response, ()) = tokio::join!(in_flight, swap);
            assert_eq!(response.data, Some(Value::from("old")));
        })
        .await
        .unwrap();
    }
}
