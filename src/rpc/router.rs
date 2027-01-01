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

use parking_lot::RwLock;
use privchat_internal::gate_routes::{
    slot_by_id, slot_by_path, Method, Publication, Service, HANDLER_METHODS,
};
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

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
    direct: bool,
}

/// RPC 路由器
#[derive(Clone)]
pub struct RpcRouter {
    routes: Arc<RwLock<Box<[Option<Binding>]>>>,
}

impl RpcRouter {
    fn empty_slots() -> Box<[Option<Binding>]> {
        HANDLER_METHODS.iter().map(|_| None).collect()
    }

    /// 创建新的路由器
    pub fn new() -> Self {
        Self {
            routes: Arc::new(RwLock::new(Self::empty_slots())),
        }
    }

    /// 注册路由
    pub async fn register<F, Fut>(&self, method: Method, handler: F) -> RegistrationResult
    where
        F: Fn(Value, super::RpcContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = RpcResult<Value>> + Send + 'static,
    {
        let handler: RpcHandler = Arc::new(move |body, ctx| Box::pin(handler(body, ctx)));
        let index = slot_by_id(method.id()).expect("generated method has a slot");
        let mut routes = self.routes.write();
        if routes[index].is_some() {
            return Err(crate::error::ServerError::Internal(format!(
                "duplicate RPC registration {}",
                method.path()
            )));
        }
        routes[index] = Some(Binding {
            method,
            handler,
            direct: false,
        });
        Ok(())
    }

    /// Replace the complete set in one step. Drop retired services outside the lock.
    pub(super) async fn publish(&self, staged: Self) {
        self.publish_endpoint(staged, None).await;
    }

    /// Compute admission off the live lock. Only trusted startup/reload supplies policy.
    pub(super) async fn publish_endpoint(
        &self,
        staged: Self,
        policy: Option<(Service, &[Method])>,
    ) {
        assert!(
            !Arc::ptr_eq(&self.routes, &staged.routes),
            "cannot stage the live RPC registry"
        );
        let empty = Self::empty_slots();
        let mut next = std::mem::replace(&mut *staged.routes.write(), empty);
        for binding in next.iter_mut().flatten() {
            let method = binding.method;
            binding.direct = policy.is_some_and(|(role, allow)| {
                method.protocol() && method.service() == role && allow.contains(&method)
            });
        }
        let old = std::mem::replace(&mut *self.routes.write(), next);
        drop(old);
    }

    /// Candidates only. Capability negotiation and the endpoint ACL further restrict them.
    pub async fn candidates(&self, service: Service) -> Vec<Method> {
        let mut methods: Vec<_> = self
            .routes
            .read()
            .iter()
            .flatten()
            .map(|b| b.method)
            .filter(|m| m.protocol() && m.service() == service)
            .collect();
        methods.sort_unstable_by_key(|m| m.id());
        methods
    }

    /// A read-only discovery snapshot, never an input to dispatch.
    pub async fn publication(&self, role: Service) -> Publication {
        let bound: Vec<_> = self
            .routes
            .read()
            .iter()
            .flatten()
            .filter(|b| b.direct)
            .map(|b| b.method)
            .collect();
        Publication::local(role, &bound, &bound)
    }

    /// Direct ingress only, after transport authentication and session validation.
    pub async fn handle_direct(
        &self,
        role: Service,
        id: u16,
        request: RPCMessageRequest,
        ctx: super::RpcContext,
    ) -> RPCMessageResponse {
        let handler = slot_by_id(id).and_then(|slot| {
            self.routes.read()[slot]
                .as_ref()
                .filter(|b| {
                    b.direct && b.method.service() == role && b.method.path() == request.route
                })
                .map(|b| b.handler.clone())
        });
        match handler {
            Some(handler) => Self::invoke(handler, request.body, ctx).await,
            None => RPCMessageResponse::error(
                privchat_protocol::ErrorCode::ResourceNotFound.code() as i32,
                "RPC method unavailable".into(),
            ),
        }
    }

    async fn invoke(
        handler: RpcHandler,
        body: Value,
        ctx: super::RpcContext,
    ) -> RPCMessageResponse {
        match handler(body, ctx).await {
            Ok(data) => RPCMessageResponse::success(data),
            Err(e) => RPCMessageResponse::error(e.code_value() as i32, e.message().to_string()),
        }
    }

    /// 处理 RPC 请求
    pub async fn handle(
        &self,
        request: RPCMessageRequest,
        ctx: super::RpcContext,
    ) -> RPCMessageResponse {
        self.handle_parts(&request.route, request.body, ctx).await
    }

    pub(crate) async fn handle_parts(
        &self,
        route: &str,
        body: Value,
        ctx: super::RpcContext,
    ) -> RPCMessageResponse {
        let handler = slot_by_path(route).and_then(|slot| {
            self.routes.read()[slot]
                .as_ref()
                .map(|binding| binding.handler.clone())
        });
        if let Some(handler) = handler {
            Self::invoke(handler, body, ctx).await
        } else {
            RPCMessageResponse::error(
                privchat_protocol::ErrorCode::ResourceNotFound.code() as i32,
                format!("Route '{}' not found", route),
            )
        }
    }

    /// 获取所有注册的路由
    pub async fn list_routes(&self) -> Vec<String> {
        self.routes
            .read()
            .iter()
            .flatten()
            .map(|b| b.method.path().to_owned())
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
        let stage = || {
            let counter = calls.clone();
            async move {
                let staged = RpcRouter::new();
                for method in [SYNC_SUBMIT, FILE_GET_URL, FILE_CLAIM_EXISTING] {
                    let counter = counter.clone();
                    staged
                        .register(method, move |body, _| {
                            counter.fetch_add(1, Ordering::Relaxed);
                            async move { Ok(body) }
                        })
                        .await
                        .unwrap();
                }
                staged
            }
        };
        router
            .publish_endpoint(
                stage().await,
                Some((
                    Service::Msg,
                    &[SYNC_SUBMIT, SYNC_GET_DIFFERENCE, FILE_GET_URL],
                )),
            )
            .await;
        let live = router.publication(Service::Msg).await;
        assert_eq!(live.ids(), &[SYNC_SUBMIT.id()]);
        assert!(router.publication(Service::Logic).await.ids().is_empty());
        let invoke = |role, id, method: Method| {
            router.handle_direct(
                role,
                id,
                RPCMessageRequest {
                    route: method.path().into(),
                    body: Value::Null,
                },
                crate::rpc::RpcContext::new(),
            )
        };
        for (role, id, method) in [
            (Service::Logic, SYNC_SUBMIT.id(), SYNC_SUBMIT),
            (Service::Msg, SYNC_GET_DIFFERENCE.id(), SYNC_SUBMIT),
            (Service::Msg, SYNC_SUBMIT.id(), FILE_GET_URL),
            (Service::Logic, FILE_GET_URL.id(), FILE_GET_URL),
        ] {
            assert_ne!(invoke(role, id, method).await.code, 0);
        }
        router
            .register(SYNC_GET_DIFFERENCE, |body, _| async { Ok(body) })
            .await
            .unwrap();
        assert_ne!(
            invoke(Service::Msg, SYNC_GET_DIFFERENCE.id(), SYNC_GET_DIFFERENCE)
                .await
                .code,
            0
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(
            invoke(Service::Msg, SYNC_SUBMIT.id(), SYNC_SUBMIT)
                .await
                .code,
            0
        );
        router.publish(stage().await).await;
        assert!(live.check_rpc(SYNC_SUBMIT.id(), SYNC_SUBMIT.path()).is_ok());
        assert!(router.publication(Service::Msg).await.ids().is_empty());
        assert_ne!(
            invoke(Service::Msg, SYNC_SUBMIT.id(), SYNC_SUBMIT)
                .await
                .code,
            0
        );
        router
            .publish_endpoint(
                stage().await,
                Some((Service::Logic, &[FILE_CLAIM_EXISTING, FILE_GET_URL])),
            )
            .await;
        assert_eq!(
            router.publication(Service::Logic).await.ids(),
            &[FILE_GET_URL.id()]
        );
        assert_ne!(
            invoke(
                Service::Logic,
                FILE_CLAIM_EXISTING.id(),
                FILE_CLAIM_EXISTING
            )
            .await
            .code,
            0
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_reload_never_authorizes_the_replacement_with_the_previous_policy() {
        let router = RpcRouter::new();
        let start = Arc::new(tokio::sync::Barrier::new(9));
        let mut readers = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let reader = router.clone();
            let barrier = start.clone();
            readers.spawn(async move {
                barrier.wait().await;
                for _ in 0..1024 {
                    let response = reader
                        .handle_direct(
                            Service::Msg,
                            SYNC_SUBMIT.id(),
                            RPCMessageRequest {
                                route: SYNC_SUBMIT.path().into(),
                                body: Value::Null,
                            },
                            crate::rpc::RpcContext::new(),
                        )
                        .await;
                    if response.code == 0 {
                        assert_eq!(response.data, Some(Value::Bool(true)));
                    } else {
                        assert_eq!(
                            response.code,
                            privchat_protocol::ErrorCode::ResourceNotFound.code() as i32
                        );
                    }
                    tokio::task::yield_now().await;
                }
            });
        }
        start.wait().await;
        for i in 0..256 {
            let staged = RpcRouter::new();
            let enabled = i % 2 == 0;
            staged
                .register(
                    SYNC_SUBMIT,
                    move |_, _| async move { Ok(Value::Bool(enabled)) },
                )
                .await
                .unwrap();
            if enabled {
                router
                    .publish_endpoint(staged, Some((Service::Msg, &[SYNC_SUBMIT])))
                    .await;
            } else {
                router.publish(staged).await;
            }
            tokio::task::yield_now().await;
        }
        while let Some(result) = readers.join_next().await {
            result.unwrap();
        }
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
        let active = RpcRouter::new();
        active
            .publish_endpoint(live, Some((Service::Msg, &[SYNC_SUBMIT])))
            .await;
        let live = active;
        let in_flight = live.handle_direct(
            Service::Msg,
            SYNC_SUBMIT.id(),
            request(),
            crate::rpc::RpcContext::new(),
        );
        let swap = async {
            started.notified().await;
            let staged = RpcRouter::new();
            staged
                .register(SYNC_SUBMIT, |_, _| async { Ok(Value::from("new")) })
                .await
                .unwrap();
            live.publish(staged).await;
            assert_ne!(
                live.handle_direct(
                    Service::Msg,
                    SYNC_SUBMIT.id(),
                    request(),
                    crate::rpc::RpcContext::new()
                )
                .await
                .code,
                0
            );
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
