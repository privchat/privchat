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

//! 连接管理器
//!
//! 实现 `spec/02-server/CONNECTION_LIFECYCLE_SPEC.md` 定义的双索引模型：
//! - Index A：`user_id → device_id → session_id`（业务投递路由表）
//! - Index B：`session_id → SessionEntry`（连接生命周期权威态）
//!
//! **单一真源**：其它在线态管理器禁止参与投递判定。

use anyhow::Result;
use dashmap::DashMap;
use futures::{stream, StreamExt};
use privchat_internal::gate_sessions::GateDelivery;
use msgtrans::SessionId;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tracing::{debug, error, info, trace, warn};

const ROUTE_TIMEOUT: Duration = Duration::from_secs(5);

/// 会话状态（spec §3）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// 已建立 transport，但未完成认证
    Connecting,
    /// 已绑定 user/device，当前可投递
    Authenticated,
    /// 被同设备新连接接管，失去权威资格（不可投递）
    Replaced,
    /// 已发起关闭，等待 transport 回执
    Closing,
    /// 终态，短 TTL 后从索引 B 移除
    Closed,
}

impl SessionState {
    /// 是否具备投递资格（Index A 准入条件 + 投递热路径二次校验）
    #[inline]
    pub fn is_deliverable(self) -> bool {
        matches!(self, SessionState::Authenticated)
    }
}

/// Index B 承载的完整会话条目
#[derive(Debug, Clone)]
pub struct SessionEntry {
    pub session_id: SessionId,
    pub state: SessionState,
    pub user_id: Option<u64>,
    pub device_id: Option<String>,
    /// CODEX-11 seam: transport session owner.
    pub owner_node_id: String,
    /// 被哪个新 session 取代；在 Replaced 状态下非空
    pub superseded_by: Option<SessionId>,
    pub connected_at: i64,
    pub authenticated_at: Option<i64>,
    /// Verified token scopes, bound before this entry becomes deliverable.
    pub scopes: Vec<String>,
}

/// 设备连接信息（对外快照；只由 Authenticated 的条目投影而来）
#[derive(Debug, Clone)]
pub struct DeviceConnection {
    pub user_id: u64,
    pub device_id: String,
    pub session_id: SessionId,
    pub owner_node_id: String,
    pub connected_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeliveryFailureClassification {
    RouteTimeout,
    DeadConnection,
    SlowConsumer,
    RetryableTransport,
    PermanentTransport,
    TransportUnavailable,
    RemoteOwnerUnsupported,
    ProtocolAckRejected,
    ProtocolAckMalformed,
}

impl DeliveryFailureClassification {
    fn metric_label(self) -> &'static str {
        match self {
            Self::RouteTimeout => "route_timeout",
            Self::DeadConnection => "dead_connection",
            Self::SlowConsumer => "slow_consumer",
            Self::RetryableTransport => "retryable_transport",
            Self::PermanentTransport => "permanent_transport",
            Self::TransportUnavailable => "transport_unavailable",
            Self::RemoteOwnerUnsupported => "remote_owner_unsupported",
            Self::ProtocolAckRejected => "protocol_ack_rejected",
            Self::ProtocolAckMalformed => "protocol_ack_malformed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct FailedSessionDelivery {
    pub session_id: SessionId,
    pub owner_node_id: String,
    pub classification: DeliveryFailureClassification,
    pub detail: String,
    pub cleaned_up: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DeliveryReport {
    pub attempted: usize,
    /// Sessions for which the route completed successfully. For receipt-required
    /// pushes this means the protocol ACK was also received within the deadline.
    pub successful_sessions: Vec<SessionId>,
    /// Strict subset of `successful_sessions` that returned a positive
    /// `PushMessageResponse`; never inferred from a transport write.
    pub acknowledged_sessions: Vec<SessionId>,
    pub failed_sessions: Vec<FailedSessionDelivery>,
    pub failure_classification: BTreeMap<DeliveryFailureClassification, usize>,
}

impl DeliveryReport {
    pub fn successful_count(&self) -> usize {
        self.successful_sessions.len()
    }

    pub fn failed_count(&self) -> usize {
        self.failed_sessions.len()
    }

    pub fn acknowledged_count(&self) -> usize {
        self.acknowledged_sessions.len()
    }

    fn push_failure(&mut self, failure: FailedSessionDelivery) {
        *self
            .failure_classification
            .entry(failure.classification)
            .or_default() += 1;
        self.failed_sessions.push(failure);
    }
}

#[derive(Debug)]
enum SessionAttemptOutcome {
    Success {
        acknowledged: bool,
    },
    Failure {
        classification: DeliveryFailureClassification,
        detail: String,
    },
}

#[derive(Debug)]
enum SessionSendFailure {
    Transport(msgtrans::TransportError),
    Classified {
        classification: DeliveryFailureClassification,
        detail: String,
    },
}

fn classify_transport_error(error: &msgtrans::TransportError) -> DeliveryFailureClassification {
    use msgtrans::TransportError;
    match error {
        TransportError::Connection {
            retryable: false, ..
        } => DeliveryFailureClassification::DeadConnection,
        TransportError::Resource { resource, .. } if resource.contains("outbound_queue") => {
            DeliveryFailureClassification::SlowConsumer
        }
        TransportError::Configuration { .. } => DeliveryFailureClassification::PermanentTransport,
        // Connection / Protocol / Resource / Timeout, plus any variant a future
        // msgtrans adds (`TransportError` is `#[non_exhaustive]`). Retrying is
        // the safe default for an unknown transport failure: the delivery layer
        // re-attempts with backoff rather than dropping the message.
        TransportError::Connection { .. }
        | TransportError::Protocol { .. }
        | TransportError::Resource { .. }
        | TransportError::Timeout { .. } => DeliveryFailureClassification::RetryableTransport,
        _ => DeliveryFailureClassification::RetryableTransport,
    }
}

// Only the immutable application payload is shared. Each session still
// gets its own transport metadata, request ID, deadline and ACK tracker.
pub(crate) struct FanoutPush {
    message: privchat_protocol::PushMessageRequest,
    encoded: std::sync::OnceLock<Result<bytes::Bytes, String>>,
}

impl FanoutPush {
    pub(crate) fn new(message: privchat_protocol::PushMessageRequest) -> Self {
        Self { message, encoded: Default::default() }
    }

    pub(crate) fn message(&self) -> &privchat_protocol::PushMessageRequest {
        &self.message
    }

    fn payload(&self) -> Result<bytes::Bytes> {
        self.encoded
            .get_or_init(|| encode_push(&self.message))
            .clone()
            .map_err(anyhow::Error::msg)
    }
}

fn encode_push(message: &privchat_protocol::PushMessageRequest) -> Result<bytes::Bytes, String> {
    privchat_protocol::encode_message(message)
        .map(bytes::Bytes::from)
        .map_err(|e| format!("encode PushMessageRequest failed: {e}"))
}

async fn deliver_sessions_concurrently<F, Fut>(
    sessions: Vec<SessionId>,
    route_timeout: Duration,
    payload: impl Into<bytes::Bytes>,
    send: F,
) -> Vec<(SessionId, SessionAttemptOutcome)>
where
    F: Fn(SessionId, bytes::Bytes) -> Fut,
    Fut: Future<Output = std::result::Result<bool, SessionSendFailure>>,
{
    let payload = payload.into();
    let attempt = |session_id, payload| {
        let send = &send;
        async move {
            let pending = send(session_id, payload);
            let outcome = match tokio::time::timeout(route_timeout, pending).await {
                Ok(Ok(acknowledged)) => SessionAttemptOutcome::Success { acknowledged },
                Ok(Err(SessionSendFailure::Transport(error))) => {
                    SessionAttemptOutcome::Failure {
                        classification: classify_transport_error(&error),
                        detail: error.to_string(),
                    }
                }
                Ok(Err(SessionSendFailure::Classified {
                    classification,
                    detail,
                })) => SessionAttemptOutcome::Failure {
                    classification,
                    detail,
                },
                Err(_) => SessionAttemptOutcome::Failure {
                    classification: DeliveryFailureClassification::RouteTimeout,
                    detail: format!("route timeout after {}ms", route_timeout.as_millis()),
                },
            };
            (session_id, outcome)
        }
    };
    if let [id] = sessions.as_slice() {
        return vec![attempt(*id, payload).await];
    }
    let concurrency = sessions.len().max(1);
    stream::iter(sessions)
        .map(|session_id| attempt(session_id, payload.clone()))
        .buffer_unordered(concurrency)
        .collect()
        .await
}

/// 一致性自检报告（spec §9）
#[derive(Debug, Default, Clone)]
pub struct ConsistencyReport {
    /// C-1 孤儿路由：Index A 指向的 session_id 在 Index B 中不存在
    pub orphan_routes: Vec<(u64, String, SessionId)>,
    /// C-2 非法状态路由：Index A 指向的 session 在 Index B 中 state 非 Authenticated 或已被替换
    pub illegal_state_routes: Vec<(u64, String, SessionId, SessionState)>,
    /// C-3 遗失路由：Index B Authenticated 的 session 但 Index A 不指向它
    pub missing_routes: Vec<(u64, String, SessionId)>,
}

impl ConsistencyReport {
    pub fn is_clean(&self) -> bool {
        self.orphan_routes.is_empty()
            && self.illegal_state_routes.is_empty()
            && self.missing_routes.is_empty()
    }
}

/// 认证结果：若发生同设备替换，返回被替换的旧 session_id，供调用方异步 close
#[derive(Debug, Clone)]
pub struct AuthenticateOutcome {
    pub replaced_session_id: Option<SessionId>,
}

/// 连接管理器：spec §1 声明的**唯一**在线态真源
pub struct ConnectionManager {
    /// Index A：user_id → device_id → session_id（仅含 Authenticated）
    index_a: DashMap<u64, HashMap<String, SessionId>>,

    /// Index B：session_id → SessionEntry（完整生命周期）
    index_b: DashMap<SessionId, SessionEntry>,

    /// Authenticated 条目计数（热路径统计，避免扫 Index B）
    total_authenticated: AtomicUsize,

    /// Current single-instance owner. Cross-node routing plugs into this seam in CODEX-11.
    local_node_id: String,

    /// Cluster-mode session ownership mirror. Local indexes remain authoritative.
    ownership_registry: Arc<RwLock<Option<Arc<crate::infra::SessionOwnershipRegistry>>>>,

    /// TransportServer 引用（用于主动关闭连接）
    pub transport_server: Arc<RwLock<Option<Arc<GateDelivery>>>>,
}

impl Default for ConnectionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ConnectionManager {
    pub fn new() -> Self {
        let node_id = std::env::var("PRIVCHAT_NODE_ID").unwrap_or_else(|_| "local".to_string());
        Self::new_with_node_id(node_id)
    }

    pub fn new_with_node_id(node_id: impl Into<String>) -> Self {
        Self {
            index_a: DashMap::new(),
            index_b: DashMap::new(),
            total_authenticated: AtomicUsize::new(0),
            local_node_id: node_id.into(),
            ownership_registry: Arc::new(RwLock::new(None)),
            transport_server: Arc::new(RwLock::new(None)),
        }
    }

    pub async fn set_session_ownership_registry(
        &self,
        registry: Arc<crate::infra::SessionOwnershipRegistry>,
    ) {
        *self.ownership_registry.write().await = Some(registry);
    }

    pub async fn set_transport_server(&self, server: Arc<msgtrans::TransportServer>) {
        self.set_delivery(Arc::new(GateDelivery::local(&server)))
            .await;
    }

    pub(crate) async fn set_delivery(&self, server: Arc<GateDelivery>) {
        let mut transport = self.transport_server.write().await;
        *transport = Some(server);
        info!("✅ ConnectionManager: TransportServer 已设置");
    }

    // ---------------------------------------------------------------------
    // spec §4.1：Connecting 入口
    // ---------------------------------------------------------------------

    /// 连接建立但尚未认证。transport 的 `ConnectionEstablished` 事件应调用此入口。
    ///
    /// 此阶段只写 Index B，不碰 Index A；该 session 不可投递。
    pub fn register_connecting(&self, session_id: SessionId) {
        let now = chrono::Utc::now().timestamp_millis();
        let entry = SessionEntry {
            session_id,
            state: SessionState::Connecting,
            user_id: None,
            device_id: None,
            owner_node_id: self.local_node_id.clone(),
            superseded_by: None,
            connected_at: now,
            authenticated_at: None,
            scopes: vec!["unbound".into()],
        };
        // 若已存在（例如重复事件），保留原条目
        self.index_b.entry(session_id).or_insert(entry);
        debug!(
            "🌱 ConnectionManager: session {} 进入 Connecting",
            session_id
        );
    }

    // ---------------------------------------------------------------------
    // spec §4.2：Authenticate 原子替换流程
    // ---------------------------------------------------------------------

    /// 认证完成时调用。按 spec §4.2 步骤 1→2→3→4 顺序执行，返回被替换的旧 session_id（若有）。
    ///
    /// 调用方负责异步 close 被替换的旧连接（fire-and-forget）。
    pub fn authenticate(
        &self,
        session_id: SessionId,
        user_id: u64,
        device_id: String,
    ) -> AuthenticateOutcome {
        self.authenticate_with_scopes(session_id, user_id, device_id, Vec::new())
    }

    pub fn authenticate_with_scopes(
        &self,
        session_id: SessionId,
        user_id: u64,
        device_id: String,
        scopes: Vec<String>,
    ) -> AuthenticateOutcome {
        let now = chrono::Utc::now().timestamp_millis();

        // Step 1: Index B 完成绑定（若 session 不存在 Index B，先补 Connecting 再转 Authenticated）
        {
            let mut b_entry = self
                .index_b
                .entry(session_id)
                .or_insert_with(|| SessionEntry {
                    session_id,
                    state: SessionState::Connecting,
                    user_id: None,
                    device_id: None,
                    owner_node_id: self.local_node_id.clone(),
                    superseded_by: None,
                    connected_at: now,
                    authenticated_at: None,
                    scopes: vec!["unbound".into()],
                });
            b_entry.user_id = Some(user_id);
            b_entry.device_id = Some(device_id.clone());
            b_entry.owner_node_id = self.local_node_id.clone();
            b_entry.scopes = scopes;
            b_entry.state = SessionState::Authenticated;
            b_entry.authenticated_at = Some(now);
        }

        // Step 2 + 3：在 Index A 的 user 分片锁下串行化：先标旧 Replaced，再原子切 A
        //
        // 要点：读侧 `.get(&user_id)` 取的是同一分片的 shared lock，写侧 `.entry()` 取 exclusive，
        // 两者互斥，保证读 A → 读 B 之间不会穿插本次替换的中间态（§6.1 二次校验安全性来源）。
        let replaced_session_id: Option<SessionId> = {
            let mut a_entry = self.index_a.entry(user_id).or_default();
            let map = a_entry.value_mut();

            let old_sid = map.get(&device_id).copied();

            if let Some(old) = old_sid {
                if old != session_id {
                    // Step 2：先把旧条目在 Index B 标为 Replaced（失去投递资格）
                    if let Some(mut b_old) = self.index_b.get_mut(&old) {
                        if b_old.state == SessionState::Authenticated {
                            b_old.state = SessionState::Replaced;
                            b_old.superseded_by = Some(session_id);
                            self.total_authenticated.fetch_sub(1, Ordering::Relaxed);
                        } else {
                            // 竞态保护：若旧条目已 Replaced/Closing/Closed，也只更新 superseded_by
                            b_old.superseded_by = Some(session_id);
                        }
                    }
                }
            }

            // Step 3：原子切换 Index A → 新 session_id
            map.insert(device_id.clone(), session_id);

            if old_sid.map(|o| o != session_id).unwrap_or(true) {
                self.total_authenticated.fetch_add(1, Ordering::Relaxed);
            }

            // 返回需要异步 close 的旧 session（Step 4 由调用方处理）
            old_sid.filter(|old| *old != session_id)
        };

        crate::infra::metrics::record_connection_count(
            self.total_authenticated.load(Ordering::Relaxed) as u64,
        );

        if let Some(old) = replaced_session_id {
            crate::infra::metrics::increment_connection_replaced(1);
            info!(
                target: "connection.authenticate.replace",
                user_id = user_id,
                device_id = %device_id,
                old_session_id = %old,
                new_session_id = %session_id,
                "same-device supersedes older session"
            );
            debug!(
                "♻️ ConnectionManager: 替换 user={} device={} old_sid={} new_sid={}",
                user_id, device_id, old, session_id
            );
        } else {
            debug!(
                "✅ ConnectionManager: 首次认证 user={} device={} sid={}",
                user_id, device_id, session_id
            );
        }

        AuthenticateOutcome {
            replaced_session_id,
        }
    }

    // ---------------------------------------------------------------------
    // 兼容入口：保留旧 register_connection，内部走 register_connecting + authenticate
    // 迁移后（Step 3）可删除
    // ---------------------------------------------------------------------

    /// 兼容旧签名：register_connecting + authenticate 的组合调用。
    ///
    /// **新代码不应使用此 API**，而应分别调用 `register_connecting` 和 `authenticate`。
    pub async fn register_connection(
        &self,
        user_id: u64,
        device_id: String,
        session_id: SessionId,
    ) -> Result<()> {
        self.register_connection_with_scopes(user_id, device_id, session_id, Vec::new())
            .await
    }

    pub async fn register_connection_with_scopes(
        &self,
        user_id: u64,
        device_id: String,
        session_id: SessionId,
        scopes: Vec<String>,
    ) -> Result<()> {
        self.register_connecting(session_id);
        let outcome = self.authenticate_with_scopes(session_id, user_id, device_id.clone(), scopes);

        if let Some(registry) = self.ownership_registry.read().await.clone() {
            registry.register(user_id, &device_id, session_id).await?;
        }
        // [DIAG: SESSION_REGISTER] 关键诊断：device_id 是否稳定。若同一物理设备每次重连
        // 携带不同 device_id，则旧 session 不会被 supersede（按 device_id 去重），会以
        // 「活的」状态残留 → push 分裂到死会话 → success 虚高、客户端收不到。
        trace!(
            target: "diag.session_lifecycle",
            user_id = user_id,
            device_id = %device_id,
            session_id = %session_id,
            replaced_session_id = ?outcome.replaced_session_id,
            "[SESSION_REGISTER] device_id 应跨重连稳定；replaced=None 且该 user 已有其它 device 条目即为 stale 泄漏"
        );
        if let Some(old_sid) = outcome.replaced_session_id {
            // 异步关闭旧连接（§4.2 Step 4），不阻塞本路径
            let transport = self.transport_server.clone();
            tokio::spawn(async move {
                let guard = transport.read().await.clone();
                if let Some(server) = guard.as_ref() {
                    if let Err(e) = server.close_session(old_sid).await {
                        warn!(
                            "⚠️ ConnectionManager: 异步关闭被替换的旧 session 失败 sid={} err={}",
                            old_sid, e
                        );
                    }
                }
            });
        }
        Ok(())
    }

    // ---------------------------------------------------------------------
    // spec §4.3：Disconnect（ConnectionClosed 事件）
    // ---------------------------------------------------------------------

    /// 注销连接（由 transport `ConnectionClosed` 事件触发）。
    ///
    /// 关键行为：**按 session_id 精确匹配清理 Index A**（I-3, I-4）。
    /// 若 Index A 已指向其它 session，说明旧连接是迟到事件，忽略对 A 的清理。
    pub async fn unregister_connection(
        &self,
        session_id: SessionId,
    ) -> Result<Option<(u64, String)>> {
        // 从 Index B 取出条目，记录 user_id / device_id / state，然后移除。
        let removed_entry = self.index_b.remove(&session_id).map(|(_, v)| v);
        let entry = match removed_entry {
            Some(e) => e,
            None => return Ok(None),
        };

        let was_authenticated = entry.state == SessionState::Authenticated;

        let Some(user_id) = entry.user_id else {
            // 未认证的连接（Connecting 状态）直接关闭，无 Index A 条目
            return Ok(None);
        };
        let Some(device_id) = entry.device_id.clone() else {
            return Ok(None);
        };
        if let Some(registry) = self.ownership_registry.read().await.clone() {
            if let Err(error) = registry.unregister(user_id, &device_id, session_id).await {
                warn!(%error, user_id, %device_id, %session_id, "session owner unregister failed");
            }
        }

        // 条件清理 Index A：仅当映射仍指向本 session_id 时才删除
        let mut cleaned_a = false;
        let mut current_in_a: Option<SessionId> = None;
        if let Some(mut a_entry) = self.index_a.get_mut(&user_id) {
            let map = a_entry.value_mut();
            current_in_a = map.get(&device_id).copied();
            if current_in_a == Some(session_id) {
                map.remove(&device_id);
                cleaned_a = true;
            }
            // 如果该 user 在 Index A 已空，稍后在 get_mut guard drop 后处理
        }
        if cleaned_a {
            // 若该 user 下已无任何设备，移除外层条目（谓词再次判空防止并发 authenticate 误删）
            self.index_a.remove_if(&user_id, |_, map| map.is_empty());
        }

        if was_authenticated && cleaned_a {
            self.total_authenticated.fetch_sub(1, Ordering::Relaxed);
            crate::infra::metrics::record_connection_count(
                self.total_authenticated.load(Ordering::Relaxed) as u64,
            );
        }

        // 迟到 close：Index A 已指向新 session（§4.2 Step 2 已把本条目标记为 Replaced），
        // 此处不应再清 A。打一条结构化日志便于观测替换路径的正确性。
        if !cleaned_a && matches!(entry.state, SessionState::Replaced) {
            info!(
                target: "connection.unregister.skip_replaced",
                user_id = user_id,
                device_id = %device_id,
                closed_session_id = %session_id,
                current_session_id = ?current_in_a,
                superseded_by = ?entry.superseded_by,
                "late close for replaced session; Index A untouched"
            );
        }

        debug!(
            "🔌 ConnectionManager: 注销 sid={} user={} device={} state={:?} cleaned_a={}",
            session_id, user_id, device_id, entry.state, cleaned_a
        );

        Ok(Some((user_id, device_id)))
    }

    // ---------------------------------------------------------------------
    // spec §4.4：Kick
    // ---------------------------------------------------------------------

    /// 断开指定设备（踢设备）
    pub async fn disconnect_device(&self, user_id: u64, device_id: &str) -> Result<()> {
        let session_id = self
            .index_a
            .get(&user_id)
            .and_then(|entry| entry.value().get(device_id).copied());

        let Some(session_id) = session_id else {
            debug!(
                "📝 ConnectionManager: 设备未连接 user={} device={}",
                user_id, device_id
            );
            return Ok(());
        };

        info!(
            "🔌 ConnectionManager: 断开设备 user={} device={} sid={}",
            user_id, device_id, session_id
        );

        // 先翻转 Index B 状态到 Closing（投递即刻不可达）
        if let Some(mut b_entry) = self.index_b.get_mut(&session_id) {
            if b_entry.state == SessionState::Authenticated {
                b_entry.state = SessionState::Closing;
            }
        }

        // 清理 Index A（按 session_id 精确匹配）
        let mut cleaned_a = false;
        if let Some(mut a_entry) = self.index_a.get_mut(&user_id) {
            let map = a_entry.value_mut();
            if map.get(device_id).copied() == Some(session_id) {
                map.remove(device_id);
                cleaned_a = true;
            }
        }
        if cleaned_a {
            self.index_a.remove_if(&user_id, |_, map| map.is_empty());
            self.total_authenticated.fetch_sub(1, Ordering::Relaxed);
            crate::infra::metrics::record_connection_count(
                self.total_authenticated.load(Ordering::Relaxed) as u64,
            );
        }

        // 物理断开
        // 🔴 不能持 transport_server 读锁跨 close_session().await：close_session 内部若因
        // 传输层背压挂起，读 guard 存活期间所有需要 write() 该锁的路径（transport
        // 注入/替换）被阻塞。与同文件 :1130 同口径——clone 出 Arc 后立即释放 guard
        // 再 await（RwLock 读 guard 在 clone 后的临时值上 drop，不跨 await）。
        let transport = self.transport_server.read().await.clone();
        if let Some(server) = transport.as_ref() {
            if let Err(e) = server.close_session(session_id).await {
                warn!(
                    "⚠️ ConnectionManager: close_session 失败 sid={} err={}",
                    session_id, e
                );
            }
        } else {
            warn!("⚠️ ConnectionManager: TransportServer 未设置，无法断开连接");
        }

        Ok(())
    }

    /// 断开用户所有其它设备（保留当前设备）
    pub async fn disconnect_other_devices(
        &self,
        user_id: u64,
        current_device_id: &str,
    ) -> Result<Vec<String>> {
        let devices_to_disconnect: Vec<String> = self
            .index_a
            .get(&user_id)
            .map(|entry| {
                entry
                    .value()
                    .keys()
                    .filter(|d| d.as_str() != current_device_id)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        info!(
            "🔌 ConnectionManager: 踢其它设备 user={} count={} current={}",
            user_id,
            devices_to_disconnect.len(),
            current_device_id
        );

        for device_id in &devices_to_disconnect {
            if let Err(e) = self.disconnect_device(user_id, device_id).await {
                warn!(
                    "⚠️ ConnectionManager: 断开设备失败 user={} device={} err={}",
                    user_id, device_id, e
                );
            }
        }

        Ok(devices_to_disconnect)
    }

    // ---------------------------------------------------------------------
    // spec §4.6：Unauth Watchdog（SESSION_LIFECYCLE_SPEC §5）
    //
    // transport 建立后若 N 秒内未完成 Authenticate（state 留在 Connecting），
    // 后台 watchdog 主动 force close transport + 让 ConnectionClosed 事件清 Index B。
    // ---------------------------------------------------------------------

    /// 扫描所有 `state == Connecting` 且超 `timeout_secs` 未完成认证的条目，
    /// 主动断 transport。Authenticated / Replaced / Closing / Closed 一律跳过。
    ///
    /// 返回本次实际关闭的 session 数量。
    ///
    /// **`timeout_secs == 0` → 立即返回 0（watchdog disabled）。**
    ///
    /// race protection：每个候选会在 `index_b.get_mut` guard 内做 atomic 二次校验
    /// （仍是 Connecting 才 mark Closing 并继续 close），避免与并发 `authenticate()`
    /// 撞到 — 已 authenticate 的连接绝不会被本方法误踢。
    pub async fn cleanup_stale_connecting(&self, timeout_secs: u64) -> usize {
        if timeout_secs == 0 {
            return 0;
        }
        let timeout_ms = (timeout_secs * 1000) as i64;
        let cutoff = chrono::Utc::now().timestamp_millis() - timeout_ms;

        // Step 1：收集候选（短锁，不持锁 await）。
        // 用 connected_at 作为 watchdog 起点 —— spec §4.1 `register_connecting`
        // 已经在此字段写入 transport 建立时间。
        let candidates: Vec<SessionId> = self
            .index_b
            .iter()
            .filter_map(|entry| {
                let e = entry.value();
                if e.state == SessionState::Connecting && e.connected_at < cutoff {
                    Some(e.session_id)
                } else {
                    None
                }
            })
            .collect();

        if candidates.is_empty() {
            return 0;
        }

        // Step 2：逐个原子 "state==Connecting → Closing"，命中才真断 transport。
        // 若 entry 在 collect 与 get_mut 之间已经被 authenticate()（state 转
        // Authenticated）或被 unregister（条目被删），都跳过。
        let mut closed = 0usize;
        for sid in candidates {
            let should_close = {
                if let Some(mut entry) = self.index_b.get_mut(&sid) {
                    if entry.state == SessionState::Connecting {
                        entry.state = SessionState::Closing;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if !should_close {
                continue;
            }
            // 真断 transport：ConnectionClosed 事件触发 unregister_connection() 清 Index B。
            // 这里调 transport.close_session 而不复用 force_close_session()，
            // 因为后者会再做一次 state mutation（Authenticated → Closing），
            // 而我们已经在 guard 内完成状态切换；保持单一职责更清晰。
            let transport = self.transport_server.read().await.clone();
            if let Some(server) = transport.as_ref() {
                match server.close_session(sid).await {
                    Ok(_) => {
                        closed += 1;
                        info!(
                            target: "connection.watchdog.close",
                            session_id = %sid,
                            timeout_secs = timeout_secs,
                            "unauth connecting session timed out; transport closed"
                        );
                    }
                    Err(e) => {
                        warn!(
                            "⚠️ ConnectionManager: watchdog close_session 失败 sid={} err={}",
                            sid, e
                        );
                    }
                }
            } else {
                warn!(
                    "⚠️ ConnectionManager: TransportServer 未设置，watchdog 无法关闭 sid={}",
                    sid
                );
            }
        }
        if closed > 0 {
            info!(
                "🧹 ConnectionManager: unauth watchdog 清理 {} 个超时连接 (timeout={}s)",
                closed, timeout_secs
            );
        }
        closed
    }

    /// 强制关闭指定 session（按 session_id 精确断开）。
    ///
    /// 与 `disconnect_device` 的区别：此方法不需要 user_id/device_id，
    /// 用于「会话未完成鉴权却尝试访问受保护资源」等安全场景 —— 这类 session
    /// 根本不在 index_a 里，所以不做用户级清理，直接调 transport.close_session
    /// 让对端收到 TCP 断开、重连时重新走完整 ConnAuth。
    pub async fn force_close_session(&self, session_id: SessionId) {
        // 如果该 session 在 index_b 里仍被视为 Authenticated（不该发生，但保险），
        // 标为 Closing 让其它调用链路提前放弃使用。
        if let Some(mut b_entry) = self.index_b.get_mut(&session_id) {
            if b_entry.state == SessionState::Authenticated {
                b_entry.state = SessionState::Closing;
            }
        }

        let transport = self.transport_server.read().await.clone();
        if let Some(server) = transport.as_ref() {
            if let Err(e) = server.force_close_session(session_id).await {
                warn!(
                    "⚠️ ConnectionManager: force_close_session 失败 sid={} err={}",
                    session_id, e
                );
            } else {
                info!(
                    "🔌 ConnectionManager: 强制断开未认证 session sid={}",
                    session_id
                );
            }
        } else {
            warn!(
                "⚠️ ConnectionManager: TransportServer 未设置，无法强制断开 sid={}",
                session_id
            );
        }
    }

    // ---------------------------------------------------------------------
    // 查询接口（只读快照）
    // ---------------------------------------------------------------------

    /// 获取用户的所有 Authenticated 连接快照
    pub async fn get_user_connections(&self, user_id: u64) -> Vec<DeviceConnection> {
        let Some(a_entry) = self.index_a.get(&user_id) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(a_entry.value().len());
        for (device_id, sid) in a_entry.value().iter() {
            if let Some(b_entry) = self.index_b.get(sid) {
                if b_entry.state == SessionState::Authenticated {
                    out.push(DeviceConnection {
                        user_id,
                        device_id: device_id.clone(),
                        session_id: *sid,
                        owner_node_id: b_entry.owner_node_id.clone(),
                        connected_at: b_entry.connected_at,
                    });
                }
            }
        }
        out
    }

    /// 通过 session_id 查询当前连接信息（只返回 Authenticated）
    pub async fn get_connection_by_session(
        &self,
        session_id: &SessionId,
    ) -> Option<DeviceConnection> {
        let b_entry = self.index_b.get(session_id)?;
        if b_entry.state != SessionState::Authenticated {
            return None;
        }
        Some(DeviceConnection {
            user_id: b_entry.user_id?,
            device_id: b_entry.device_id.clone()?,
            session_id: *session_id,
            owner_node_id: b_entry.owner_node_id.clone(),
            connected_at: b_entry.connected_at,
        })
    }

    /// 当前 Authenticated 连接总数
    pub async fn get_connection_count(&self) -> usize {
        self.total_authenticated.load(Ordering::Relaxed)
    }

    /// 当前有 Authenticated 条目的用户数（Index A 外层长度）
    pub fn online_users_count(&self) -> usize {
        self.index_a.len()
    }

    /// 当前 Authenticated session 数（热路径计数器）
    pub fn online_sessions_count(&self) -> usize {
        self.total_authenticated.load(Ordering::Relaxed)
    }

    /// 所有 Authenticated 连接快照
    pub async fn get_all_connections(&self) -> Vec<DeviceConnection> {
        let mut out = Vec::with_capacity(self.total_authenticated.load(Ordering::Relaxed));
        for a_entry in self.index_a.iter() {
            let user_id = *a_entry.key();
            for (device_id, sid) in a_entry.value().iter() {
                if let Some(b_entry) = self.index_b.get(sid) {
                    if b_entry.state == SessionState::Authenticated {
                        out.push(DeviceConnection {
                            user_id,
                            device_id: device_id.clone(),
                            session_id: *sid,
                            owner_node_id: b_entry.owner_node_id.clone(),
                            connected_at: b_entry.connected_at,
                        });
                    }
                }
            }
        }
        out
    }

    /// 检查设备是否在线（Index A + Index B 二次校验）
    pub async fn is_device_online(&self, user_id: u64, device_id: &str) -> bool {
        let Some(a_entry) = self.index_a.get(&user_id) else {
            return false;
        };
        let Some(sid) = a_entry.value().get(device_id).copied() else {
            return false;
        };
        drop(a_entry);
        self.index_b
            .get(&sid)
            .map(|b| b.state == SessionState::Authenticated)
            .unwrap_or(false)
    }

    // ---------------------------------------------------------------------
    // spec §6：消息投递热路径
    // ---------------------------------------------------------------------

    async fn apply_local_delivery_attempts(
        &self,
        user_id: u64,
        server_message_id: u64,
        attempts: Vec<(SessionId, SessionAttemptOutcome)>,
        report: &mut DeliveryReport,
    ) {
        for (session_id, outcome) in attempts {
            match outcome {
                SessionAttemptOutcome::Success { acknowledged } => {
                    report.successful_sessions.push(session_id);
                    if acknowledged {
                        report.acknowledged_sessions.push(session_id);
                    }
                    trace!(
                        target: "diag.push_route",
                        user_id = user_id,
                        sid = %session_id,
                        server_message_id = server_message_id,
                        acknowledged = acknowledged,
                        "[PUSH_ROUTE_WRITE] route_ok"
                    );
                }
                SessionAttemptOutcome::Failure {
                    classification,
                    detail,
                } => {
                    crate::infra::metrics::increment_delivery_failure_sessions(
                        classification.metric_label(),
                        1,
                    );
                    // Queue overflow is positive evidence of a slow consumer. Keeping that
                    // socket alive only accumulates more data, so fail closed and let the
                    // durable offline/PTS paths recover the client after reconnect.
                    //
                    // 🔴 写超时同样按"连接已死"处理，不能留着。
                    //
                    // 留着的代价不是多占一个 socket，而是**服务端对外谎报这个用户在线**：
                    // 推送决策只在消息提交那一刻做一次，依据就是 ConnectionManager。
                    // iOS 把 App 挂起之后 socket 不再被消费，写必然超时，而连接还挂在
                    // 索引里——于是后续每一条消息都继续走直投、继续超时，一条推送都不发。
                    // 实测用户按下 Home 之后的几十秒里，消息既没送达也没有通知。
                    //
                    // 超时的语义本来就是"对面在合理时间内没有收"，与 DeadConnection 无异；
                    // 真正只是网络抖动的话，客户端重连后走 PTS 补齐，代价是可恢复的。
                    let cleaned_up = if matches!(
                        classification,
                        DeliveryFailureClassification::DeadConnection
                            | DeliveryFailureClassification::SlowConsumer
                            | DeliveryFailureClassification::RouteTimeout
                    ) {
                        self.force_close_session(session_id).await;
                        self.unregister_connection(session_id)
                            .await
                            .ok()
                            .flatten()
                            .is_some()
                    } else {
                        false
                    };
                    warn!(
                        target: "diag.push_route",
                        user_id = user_id,
                        sid = %session_id,
                        server_message_id = server_message_id,
                        classification = ?classification,
                        cleaned_up = cleaned_up,
                        "[PUSH_ROUTE_WRITE] write_FAILED err={}",
                        detail
                    );
                    report.push_failure(FailedSessionDelivery {
                        session_id,
                        owner_node_id: self.local_node_id.clone(),
                        classification,
                        detail,
                        cleaned_up,
                    });
                }
            }
        }
    }

    /// 实时推送到用户所有 Authenticated 设备。
    ///
    /// spec §6.1 硬路径：
    /// 1. 取 Index A 当前快照
    /// 2. 到 Index B 二次校验 `state == Authenticated && superseded_by.is_none()`
    /// 3. 并发投递，收集 session-level result
    ///
    /// 调用方按 §6.3 决定是否写离线队列（successful_sessions 为空时写）。
    pub async fn send_push_to_user(
        &self,
        user_id: u64,
        message: &privchat_protocol::protocol::PushMessageRequest,
    ) -> Result<DeliveryReport> {
        self.deliver_to_user(user_id, message, || encode_push(message).map_err(anyhow::Error::msg)).await
    }

    pub(crate) async fn send_fanout_to_user(&self, user_id: u64, push: &FanoutPush) -> Result<DeliveryReport> {
        self.deliver_to_user(user_id, push.message(), || push.payload()).await
    }

    async fn deliver_to_user(
        &self,
        user_id: u64,
        message: &privchat_protocol::PushMessageRequest,
        payload: impl FnOnce() -> Result<bytes::Bytes> + Send,
    ) -> Result<DeliveryReport> {
        crate::infra::metrics::increment_delivery_attempt(1);

        // Step 1 + 2：A 快照 + B 二次过滤
        let mut filtered_not_auth = 0u64;
        let mut filtered_superseded = 0u64;
        let mut filtered_missing_b = 0u64;
        let mut remote_sessions = Vec::new();
        let local_sessions: Vec<SessionId> = {
            let Some(a_entry) = self.index_a.get(&user_id) else {
                crate::infra::metrics::increment_delivery_zero_success(1);
                return Ok(DeliveryReport::default());
            };
            a_entry
                .value()
                .values()
                .filter_map(|sid| match self.index_b.get(sid) {
                    None => {
                        filtered_missing_b += 1;
                        None
                    }
                    Some(b) => {
                        if b.state != SessionState::Authenticated {
                            filtered_not_auth += 1;
                            None
                        } else if !crate::auth::token_capability::allows_chat_push(
                            &b.scopes, message,
                        ) {
                            None
                        } else if b.superseded_by.is_some() {
                            filtered_superseded += 1;
                            None
                        } else {
                            if b.owner_node_id == self.local_node_id {
                                Some(*sid)
                            } else {
                                remote_sessions.push((*sid, b.owner_node_id.clone()));
                                None
                            }
                        }
                    }
                })
                .collect()
        };

        if filtered_not_auth > 0 {
            crate::infra::metrics::increment_delivery_filtered(
                "not_authenticated",
                filtered_not_auth,
            );
        }
        if filtered_superseded > 0 {
            crate::infra::metrics::increment_delivery_filtered("superseded", filtered_superseded);
        }
        if filtered_missing_b > 0 {
            crate::infra::metrics::increment_delivery_filtered("missing_in_b", filtered_missing_b);
        }

        // [DIAG: PUSH_ROUTE_TARGET] 逐 session 投递诊断（排查 stale session / 收不到消息）。
        // 打印该 user 在 Index A 的全部设备条目（含被过滤的）+ 本次实际投递目标集合。
        let attempted = local_sessions.len() + remote_sessions.len();
        if tracing::enabled!(target: "diag.push_route", tracing::Level::TRACE) {
            let snapshot: Vec<String> = match self.index_a.get(&user_id) {
                Some(a) => a
                    .value()
                    .iter()
                    .map(|(dev, sid)| {
                        let (state, superseded) = match self.index_b.get(sid) {
                            Some(b) => (format!("{:?}", b.state), format!("{:?}", b.superseded_by)),
                            None => ("MISSING_B".to_string(), "-".to_string()),
                        };
                        format!(
                            "dev={} sid={} state={} superseded_by={}",
                            dev, sid, state, superseded
                        )
                    })
                    .collect(),
                None => vec![],
            };
            trace!(
                target: "diag.push_route",
                user_id = user_id,
                server_message_id = message.server_message_id,
                index_a_entries = snapshot.len(),
                live_targets = attempted,
                filtered_not_auth = filtered_not_auth,
                filtered_superseded = filtered_superseded,
                filtered_missing_b = filtered_missing_b,
                "[PUSH_ROUTE_TARGET] index_a=[{}] live_targets={:?}",
                snapshot.join(" | "),
                local_sessions.iter().chain(remote_sessions.iter().map(|(s, _)| s)).map(|s| s.to_string()).collect::<Vec<_>>().join(",")
            );
        }

        if attempted == 0 {
            crate::infra::metrics::increment_delivery_zero_success(1);
            return Ok(DeliveryReport::default());
        }

        let mut report = DeliveryReport {
            attempted,
            ..DeliveryReport::default()
        };
        for (session_id, owner_node_id) in remote_sessions {
            report.push_failure(FailedSessionDelivery {
                session_id,
                owner_node_id,
                classification: DeliveryFailureClassification::RemoteOwnerUnsupported,
                detail: "cross-node dispatch is reserved for CODEX-11".to_string(),
                cleaned_up: false,
            });
        }

        if local_sessions.is_empty() {
            crate::infra::metrics::increment_delivery_zero_success(1);
            return Ok(report);
        }
        let server = self.transport_server.read().await.clone();
        let Some(server) = server else {
            warn!("⚠️ ConnectionManager: TransportServer 未设置，无法投递");
            for session_id in local_sessions {
                report.push_failure(FailedSessionDelivery {
                    session_id,
                    owner_node_id: self.local_node_id.clone(),
                    classification: DeliveryFailureClassification::TransportUnavailable,
                    detail: "TransportServer is not configured".to_string(),
                    cleaned_up: false,
                });
            }
            crate::infra::metrics::increment_delivery_zero_success(1);
            return Ok(report);
        };

        // An offline or fully filtered batch never needs a wire encoding.
        let payload = payload()?;
        let receipt_required = message.setting.need_receipt;
        let attempts = deliver_sessions_concurrently(
            local_sessions,
            ROUTE_TIMEOUT,
            payload,
            move |session_id, payload| {
                let server = server.clone();
                async move {
                    let biz_type =
                        privchat_protocol::protocol::MessageType::PushMessageRequest as u8;
                    if !receipt_required {
                        return server
                            .send_with_options(session_id, payload, biz_type)
                            .await
                            .map(|_| false)
                            .map_err(SessionSendFailure::Transport);
                    }
                    // msgtrans 2.0.0-alpha.4: request ids are allocated by the
                    // transport (per session, strictly monotonic, never reused),
                    // so requests are built through options rather than by
                    // handing in a pre-numbered Packet.
                    let options = biz_type;

                    // msgtrans owns request-tracker cleanup on its 10s timeout. Run
                    // it in a detached task so our stricter 5s route deadline can
                    // expire without cancelling and leaking the tracker entry.
                    let request = tokio::spawn(async move {
                        server
                            .request_with_options(session_id, payload, options)
                            .await
                    });
                    let response = request
                        .await
                        .map_err(|e| SessionSendFailure::Classified {
                            classification: DeliveryFailureClassification::RetryableTransport,
                            detail: format!("protocol ACK task failed: {e}"),
                        })?
                        .map_err(SessionSendFailure::Transport)?;
                    let ack = privchat_protocol::decode_message::<
                        privchat_protocol::protocol::PushMessageResponse,
                    >(&response)
                    .map_err(|e| SessionSendFailure::Classified {
                        classification: DeliveryFailureClassification::ProtocolAckMalformed,
                        detail: format!("invalid PushMessageResponse: {e}"),
                    })?;
                    if !ack.succeed {
                        return Err(SessionSendFailure::Classified {
                            classification: DeliveryFailureClassification::ProtocolAckRejected,
                            detail: ack
                                .message
                                .unwrap_or_else(|| "receiver rejected delivery ACK".to_string()),
                        });
                    }
                    Ok(true)
                }
            },
        )
        .await;

        self.apply_local_delivery_attempts(
            user_id,
            message.server_message_id,
            attempts,
            &mut report,
        )
        .await;

        if report.successful_count() > 0 {
            crate::infra::metrics::increment_delivery_success_sessions(
                report.successful_count() as u64
            );
        } else {
            crate::infra::metrics::increment_delivery_zero_success(1);
        }

        Ok(report)
    }

    /// 推送到指定设备（§6.1 A→B 过滤，设备级）。
    ///
    /// 语义：存在 (user_id, device_id) 在 Index A，且 Index B 对应 session 是
    /// `Authenticated && superseded_by.is_none()`，则尝试投递；成功返回 1，其它情况返回 0。
    pub async fn send_push_to_device(
        &self,
        user_id: u64,
        device_id: &str,
        message: &privchat_protocol::protocol::PushMessageRequest,
    ) -> Result<usize> {
        crate::infra::metrics::increment_delivery_attempt(1);
        let session_id = {
            let Some(a_entry) = self.index_a.get(&user_id) else {
                crate::infra::metrics::increment_delivery_zero_success(1);
                return Ok(0);
            };
            let Some(sid) = a_entry.value().get(device_id).copied() else {
                crate::infra::metrics::increment_delivery_zero_success(1);
                return Ok(0);
            };
            let Some(b) = self.index_b.get(&sid) else {
                crate::infra::metrics::increment_delivery_filtered("missing_in_b", 1);
                crate::infra::metrics::increment_delivery_zero_success(1);
                return Ok(0);
            };
            if b.state != SessionState::Authenticated {
                crate::infra::metrics::increment_delivery_filtered("not_authenticated", 1);
                crate::infra::metrics::increment_delivery_zero_success(1);
                return Ok(0);
            }
            if b.superseded_by.is_some() {
                crate::infra::metrics::increment_delivery_filtered("superseded", 1);
                crate::infra::metrics::increment_delivery_zero_success(1);
                return Ok(0);
            }
            sid
        };

        let sent = self.send_push_on_session(session_id, message).await?;
        if sent > 0 {
            crate::infra::metrics::increment_delivery_success_sessions(sent as u64);
        } else {
            crate::infra::metrics::increment_delivery_zero_success(1);
        }
        Ok(sent)
    }

    /// 直接按 `session_id` 推送（§6.1 B 单点过滤）。
    ///
    /// 语义：Index B 存在且 `Authenticated && superseded_by.is_none()` 才投递。
    pub async fn send_push_to_session(
        &self,
        session_id: SessionId,
        message: &privchat_protocol::protocol::PushMessageRequest,
    ) -> Result<usize> {
        crate::infra::metrics::increment_delivery_attempt(1);
        {
            let Some(b) = self.index_b.get(&session_id) else {
                crate::infra::metrics::increment_delivery_filtered("missing_in_b", 1);
                crate::infra::metrics::increment_delivery_zero_success(1);
                return Ok(0);
            };
            if b.state != SessionState::Authenticated {
                crate::infra::metrics::increment_delivery_filtered("not_authenticated", 1);
                crate::infra::metrics::increment_delivery_zero_success(1);
                return Ok(0);
            }
            if b.superseded_by.is_some() {
                crate::infra::metrics::increment_delivery_filtered("superseded", 1);
                crate::infra::metrics::increment_delivery_zero_success(1);
                return Ok(0);
            }
        }
        let sent = self.send_push_on_session(session_id, message).await?;
        if sent > 0 {
            crate::infra::metrics::increment_delivery_success_sessions(sent as u64);
        } else {
            crate::infra::metrics::increment_delivery_zero_success(1);
        }
        Ok(sent)
    }

    async fn send_push_on_session(
        &self,
        session_id: SessionId,
        message: &privchat_protocol::protocol::PushMessageRequest,
    ) -> Result<usize> {
        {
            let Some(entry) = self.index_b.get(&session_id) else {
                return Ok(0);
            };
            if entry.state != SessionState::Authenticated
                || entry.superseded_by.is_some()
                || !crate::auth::token_capability::allows_chat_push(&entry.scopes, message)
            {
                return Ok(0);
            }
        }
        self.send_push_transport(session_id, message).await
    }

    async fn send_push_transport(
        &self,
        session_id: SessionId,
        message: &privchat_protocol::protocol::PushMessageRequest,
    ) -> Result<usize> {
        let transport = self.transport_server.read().await.clone();
        let Some(server) = transport.as_ref() else {
            warn!("⚠️ ConnectionManager: TransportServer 未设置，无法投递");
            return Ok(0);
        };
        let payload = privchat_protocol::encode_message(message)
            .map_err(|e| anyhow::anyhow!("encode PushMessageRequest failed: {}", e))?;
        let options = privchat_protocol::protocol::MessageType::PushMessageRequest as u8;
        match server
            .send_with_options(session_id, payload.into(), options)
            .await
        {
            Ok(_) => Ok(1),
            Err(e) => {
                warn!(
                    "⚠️ ConnectionManager: 单点推送失败 sid={} server_message_id={} err={}",
                    session_id, message.server_message_id, e
                );
                Ok(0)
            }
        }
    }

    /// 向尚未鉴权的 QR 登录连接投递可信扫码事件，不接受普通聊天或已鉴权会话。
    ///
    /// 用途：扫码登录的 unauth 连接（spec QR_API §5）。这条 session 刻意未鉴权，
    /// 通常也没有进入 `index_a/index_b`（注册口仅 `register_connecting`/`authenticate`
    /// 调用时写入），但 transport 层仍持有它，所以直接走 transport 的 `send_to_session`。
    /// 走 [`Self::send_push_to_session`] 会被 Authenticated 闸门挡掉。
    ///
    /// 非 QR、已鉴权/失效目标或断开的 transport 返回 `Ok(0)`，调用方按 `NoSubscriber`
    /// 处理即可，**不要**当作错误。
    pub async fn send_unauth_event_to_session(
        &self,
        session_id: SessionId,
        message: &privchat_protocol::protocol::PushMessageRequest,
    ) -> Result<usize> {
        if message.channel_id != 0
            || message.channel_type != 0
            || message.from_uid != 0
            || message.server_message_id != 0
        {
            return Ok(0);
        }
        let Ok(event) = serde_json::from_slice::<privchat_protocol::rpc::qr_login::QrLoginPushEvent>(
            &message.payload,
        ) else {
            return Ok(0);
        };
        if !matches!(
            event.event.as_str(),
            "qr_login.scanned" | "qr_login.authorized" | "qr_login.rejected" | "qr_login.expired"
        ) || event.event != message.topic
            || event.scene_id.is_empty()
            || event.event.strip_prefix("qr_login.") != Some(event.state.as_str())
        {
            return Ok(0);
        }
        {
            // QR transports may not yet have an Index B entry. Once bound to an
            // authenticated identity, this path must never bypass its scopes.
            if let Some(entry) = self.index_b.get(&session_id) {
                if entry.state != SessionState::Connecting
                    || entry.user_id.is_some()
                    || entry.device_id.is_some()
                    || entry.superseded_by.is_some()
                {
                    return Ok(0);
                }
            }
        }
        self.send_push_transport(session_id, message).await
    }

    /// 用户是否至少有一个 Authenticated 连接（离线判定用）。
    pub fn has_authenticated_connection(&self, user_id: u64) -> bool {
        let Some(a_entry) = self.index_a.get(&user_id) else {
            return false;
        };
        a_entry.value().values().any(|sid| {
            self.index_b
                .get(sid)
                .map(|b| b.state == SessionState::Authenticated && b.superseded_by.is_none())
                .unwrap_or(false)
        })
    }

    // ---------------------------------------------------------------------
    // spec §9：索引一致性自检（基础版，Step 1 随双索引落地）
    // ---------------------------------------------------------------------

    /// 扫描 Index A / Index B，返回所有不一致点。**不参与热路径判定**。
    pub fn self_check(&self) -> ConsistencyReport {
        let mut report = ConsistencyReport::default();

        // 先扫 Index A：检测 C-1 / C-2
        for a_entry in self.index_a.iter() {
            let user_id = *a_entry.key();
            for (device_id, sid) in a_entry.value().iter() {
                match self.index_b.get(sid) {
                    None => {
                        report
                            .orphan_routes
                            .push((user_id, device_id.clone(), *sid));
                        error!(
                            "🚨 Consistency C-1 orphan route: user={} device={} sid={} missing in Index B",
                            user_id, device_id, sid
                        );
                    }
                    Some(b) => {
                        if b.state != SessionState::Authenticated || b.superseded_by.is_some() {
                            report.illegal_state_routes.push((
                                user_id,
                                device_id.clone(),
                                *sid,
                                b.state,
                            ));
                            error!(
                                "🚨 Consistency C-2 illegal-state route: user={} device={} sid={} state={:?} superseded_by={:?}",
                                user_id, device_id, sid, b.state, b.superseded_by
                            );
                        }
                    }
                }
            }
        }

        // 扫 Index B：检测 C-3（只 warn，不自动修复）
        for b_entry in self.index_b.iter() {
            let b = b_entry.value();
            if b.state != SessionState::Authenticated {
                continue;
            }
            let Some(user_id) = b.user_id else { continue };
            let Some(ref device_id) = b.device_id else {
                continue;
            };
            let in_a = self
                .index_a
                .get(&user_id)
                .map(|e| e.value().get(device_id).copied() == Some(b.session_id))
                .unwrap_or(false);
            if !in_a {
                report
                    .missing_routes
                    .push((user_id, device_id.clone(), b.session_id));
                warn!(
                    "⚠️ Consistency C-3 missing route: user={} device={} sid={} Authenticated in B but not in A",
                    user_id, device_id, b.session_id
                );
            }
        }

        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use privchat_protocol::protocol::PushMessageRequest;

    fn push_fixture() -> PushMessageRequest {
        PushMessageRequest::new()
    }

    #[tokio::test]
    async fn fanout_encodes_only_for_online_delivery_and_reuses_one_buffer() {
        let manager = ConnectionManager::new();
        let mut message = push_fixture();
        message.payload = vec![7; 65536];
        let expected = privchat_protocol::encode_message(&message).unwrap();
        let push = FanoutPush::new(message);
        assert_eq!(manager.send_fanout_to_user(99, &push).await.unwrap().attempted, 0);
        assert!(push.encoded.get().is_none());

        let packets = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8).map(|_| scope.spawn(|| push.payload().unwrap())).collect();
            workers.into_iter().map(|w| w.join().unwrap()).collect::<Vec<_>>()
        });
        assert_eq!(packets[0].as_ref(), expected.as_slice());
        assert!(packets.iter().all(|p| p.as_ptr() == packets[0].as_ptr()));
        let other = FanoutPush::new(push_fixture());
        assert_ne!(other.payload().unwrap(), packets[0]);
    }

    // ---- 基础路径 ----

    #[tokio::test]
    async fn test_register_and_unregister() {
        let manager = ConnectionManager::new();
        let sid = SessionId::new(123);

        manager
            .register_connection(1, "device-001".to_string(), sid)
            .await
            .unwrap();

        assert!(manager.is_device_online(1, "device-001").await);
        assert_eq!(manager.get_connection_count().await, 1);

        manager.unregister_connection(sid).await.unwrap();

        assert!(!manager.is_device_online(1, "device-001").await);
        assert_eq!(manager.get_connection_count().await, 0);
        assert!(manager.self_check().is_clean());
    }

    #[tokio::test]
    async fn test_multiple_devices() {
        let manager = ConnectionManager::new();

        manager
            .register_connection(1, "A".to_string(), SessionId::new(101))
            .await
            .unwrap();
        manager
            .register_connection(1, "B".to_string(), SessionId::new(102))
            .await
            .unwrap();
        manager
            .register_connection(1, "C".to_string(), SessionId::new(103))
            .await
            .unwrap();

        assert_eq!(manager.get_connection_count().await, 3);
        assert_eq!(manager.get_user_connections(1).await.len(), 3);
        assert!(manager.self_check().is_clean());
    }

    // ---- spec §8 测试 ----

    /// §8 #1 / #7：重连替换 + 旧 close 晚于新 authenticate（点名最危险并发）
    #[tokio::test]
    async fn test_old_close_late_after_new_authenticate() {
        let manager = ConnectionManager::new();
        let old_sid = SessionId::new(1);
        let new_sid = SessionId::new(2);

        // T0: 旧 session 已认证
        manager.register_connecting(old_sid);
        let r1 = manager.authenticate(old_sid, 1, "device-A".to_string());
        assert!(r1.replaced_session_id.is_none());

        // T1: 新 session 同 device 认证，触发替换
        manager.register_connecting(new_sid);
        let r2 = manager.authenticate(new_sid, 1, "device-A".to_string());
        assert_eq!(r2.replaced_session_id, Some(old_sid));

        // I-2 / I-4：Index A 指向 new；Index B 中 old 已 Replaced
        assert!(manager.is_device_online(1, "device-A").await);
        let all = manager.get_user_connections(1).await;
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].session_id, new_sid);
        assert_eq!(manager.get_connection_count().await, 1);

        // T2: 旧 session 的 ConnectionClosed 迟到
        manager.unregister_connection(old_sid).await.unwrap();

        // I-3 / I-4：Index A 仍指向 new，未被误删
        assert!(manager.is_device_online(1, "device-A").await);
        let all_after = manager.get_user_connections(1).await;
        assert_eq!(all_after.len(), 1);
        assert_eq!(all_after[0].session_id, new_sid);
        assert_eq!(manager.get_connection_count().await, 1);
        assert!(manager.self_check().is_clean());
    }

    /// §8 #5：并发认证 —— 同 (user, device) 两条 TCP 同时认证
    #[tokio::test]
    async fn test_concurrent_auth_same_device() {
        let manager = Arc::new(ConnectionManager::new());
        let sid_a = SessionId::new(100);
        let sid_b = SessionId::new(200);

        manager.register_connecting(sid_a);
        manager.register_connecting(sid_b);

        let m1 = manager.clone();
        let m2 = manager.clone();
        let j1 = tokio::spawn(async move { m1.authenticate(sid_a, 42, "same-device".to_string()) });
        let j2 = tokio::spawn(async move { m2.authenticate(sid_b, 42, "same-device".to_string()) });
        let (_r1, _r2) = tokio::join!(j1, j2);

        // I-6：Index A 最终只有一个条目
        let conns = manager.get_user_connections(42).await;
        assert_eq!(conns.len(), 1, "Index A must have exactly one session");
        assert_eq!(manager.get_connection_count().await, 1);

        // Index B：winner 是 Authenticated，loser 是 Replaced
        let winner_sid = conns[0].session_id;
        let loser_sid = if winner_sid == sid_a { sid_b } else { sid_a };
        let winner_b = manager.index_b.get(&winner_sid).unwrap();
        let loser_b = manager.index_b.get(&loser_sid).unwrap();
        assert_eq!(winner_b.state, SessionState::Authenticated);
        assert_eq!(loser_b.state, SessionState::Replaced);
        assert_eq!(loser_b.superseded_by, Some(winner_sid));

        assert!(manager.self_check().is_clean());
    }

    /// §8 #6：多设备下只清自己那条
    #[tokio::test]
    async fn test_unregister_only_removes_matching_session() {
        let manager = ConnectionManager::new();
        manager
            .register_connection(1, "A".to_string(), SessionId::new(10))
            .await
            .unwrap();
        manager
            .register_connection(1, "B".to_string(), SessionId::new(20))
            .await
            .unwrap();

        manager
            .unregister_connection(SessionId::new(10))
            .await
            .unwrap();

        assert!(!manager.is_device_online(1, "A").await);
        assert!(manager.is_device_online(1, "B").await);
        assert_eq!(manager.get_connection_count().await, 1);
        assert!(manager.self_check().is_clean());
    }

    #[tokio::test]
    async fn test_user_entry_cleaned_up_after_last_device() {
        let manager = ConnectionManager::new();
        manager
            .register_connection(42, "d".to_string(), SessionId::new(1))
            .await
            .unwrap();
        manager
            .unregister_connection(SessionId::new(1))
            .await
            .unwrap();

        assert_eq!(manager.get_user_connections(42).await.len(), 0);
        assert_eq!(manager.get_connection_count().await, 0);
        assert!(manager.self_check().is_clean());
    }

    /// spec §3.1：Connecting 状态不得进入 Index A
    #[tokio::test]
    async fn test_connecting_session_not_in_index_a() {
        let manager = ConnectionManager::new();
        manager.register_connecting(SessionId::new(7));
        assert_eq!(manager.get_connection_count().await, 0);
        assert!(manager.get_all_connections().await.is_empty());
        assert!(manager.self_check().is_clean());
    }

    // ---- 回归场景（Step 5 自动化部分）---------------------------------------
    // 覆盖 CONNECTION_LIFECYCLE_SPEC 四个核心场景：
    //   #1 同设备重连替换 — 新 session 接管、旧失效
    //   #4 Replaced session 被投递热路径过滤
    //   #5 Connecting 不可投递
    //   #6 旧 close 晚到不影响新连接投递资格
    //
    // 没有真实 transport 的情况下，`send_push_to_*` 成功路径与 transport=None 分支
    // 都返回 Ok(0)；因此这些用例同时断言 API 返回值 + Index A/B 快照，确保
    // "被 filter 拦截 vs 放行后到 transport" 的两种 0 是可区分的。

    /// §8 #1：同设备重连替换——投递视角完整断言
    #[tokio::test]
    async fn test_reconnect_replace_new_session_deliverable_old_not() {
        let manager = ConnectionManager::new();
        let old_sid = SessionId::new(1001);
        let new_sid = SessionId::new(1002);

        manager.register_connecting(old_sid);
        let r1 = manager.authenticate(old_sid, 7, "iphone".to_string());
        assert!(r1.replaced_session_id.is_none());

        manager.register_connecting(new_sid);
        let r2 = manager.authenticate(new_sid, 7, "iphone".to_string());
        assert_eq!(r2.replaced_session_id, Some(old_sid));

        // Index A 指向新 session
        let conns = manager.get_user_connections(7).await;
        assert_eq!(conns.len(), 1);
        assert_eq!(conns[0].session_id, new_sid);
        assert!(manager.is_device_online(7, "iphone").await);

        // Index B：旧 Replaced + superseded_by，新 Authenticated
        let b_old = manager.index_b.get(&old_sid).unwrap();
        assert_eq!(b_old.state, SessionState::Replaced);
        assert_eq!(b_old.superseded_by, Some(new_sid));
        assert!(!b_old.state.is_deliverable());
        drop(b_old);

        let b_new = manager.index_b.get(&new_sid).unwrap();
        assert_eq!(b_new.state, SessionState::Authenticated);
        assert_eq!(b_new.superseded_by, None);
        assert!(b_new.state.is_deliverable());
        drop(b_new);

        // send_push_to_session 直接打旧 sid：被 filter 拦截（state != Authenticated）
        let msg = push_fixture();
        assert_eq!(
            manager.send_push_to_session(old_sid, &msg).await.unwrap(),
            0
        );

        // 用户仍可达（通过新 session）
        assert!(manager.has_authenticated_connection(7));

        // 计数：只认新的一条
        assert_eq!(manager.get_connection_count().await, 1);
        assert_eq!(manager.online_users_count(), 1);
        assert_eq!(manager.online_sessions_count(), 1);

        assert!(manager.self_check().is_clean());
    }

    /// §6.1 #4：Replaced session 必须被热路径过滤掉
    #[tokio::test]
    async fn test_send_push_to_replaced_session_returns_zero() {
        let manager = ConnectionManager::new();
        let old_sid = SessionId::new(2001);
        let new_sid = SessionId::new(2002);

        manager.register_connecting(old_sid);
        manager.authenticate(old_sid, 11, "pad".to_string());
        manager.register_connecting(new_sid);
        manager.authenticate(new_sid, 11, "pad".to_string());

        let msg = push_fixture();

        // 直接对旧 sid 投递：B 中 state==Replaced 且 superseded_by 非空 → 被 filter 挡
        assert_eq!(
            manager.send_push_to_session(old_sid, &msg).await.unwrap(),
            0
        );

        // send_push_to_device 也应走同一 filter（A 里 device→new，打旧 device 应走到 new）
        // 这里用 send_push_to_user 间接验证 live_sessions 正确挑选（独立于 transport）
        let live_sessions: Vec<SessionId> = {
            let a = manager.index_a.get(&11).unwrap();
            a.value()
                .values()
                .filter_map(|sid| {
                    let b = manager.index_b.get(sid)?;
                    if b.state == SessionState::Authenticated && b.superseded_by.is_none() {
                        Some(*sid)
                    } else {
                        None
                    }
                })
                .collect()
        };
        assert_eq!(
            live_sessions,
            vec![new_sid],
            "filter must pick only new_sid"
        );

        assert!(manager.self_check().is_clean());
    }

    /// §3.1 #5：Connecting 状态不可投递（Index A 不含；B 中即便有，也被 filter 拦）
    #[tokio::test]
    async fn test_send_push_to_connecting_session_returns_zero() {
        let manager = ConnectionManager::new();
        let sid = SessionId::new(3001);

        manager.register_connecting(sid);

        // B 中有 Connecting 条目
        let b = manager.index_b.get(&sid).unwrap();
        assert_eq!(b.state, SessionState::Connecting);
        assert!(!b.state.is_deliverable());
        assert!(b.user_id.is_none());
        drop(b);

        // A 中没有条目，全局计数 0
        assert_eq!(manager.get_connection_count().await, 0);
        assert_eq!(manager.online_users_count(), 0);
        assert_eq!(manager.online_sessions_count(), 0);
        assert!(manager.get_all_connections().await.is_empty());

        // 直接打这个 sid：B 存在但 state != Authenticated → filter 拦截
        let msg = push_fixture();
        assert_eq!(manager.send_push_to_session(sid, &msg).await.unwrap(), 0);

        // 从 user/device 视角也查不到
        assert!(!manager.has_authenticated_connection(999));
        assert!(!manager.is_device_online(999, "whatever").await);

        assert!(manager.self_check().is_clean());
    }

    /// §4.3 #6：旧 close 晚到——新连接投递资格保持（I-3/I-4）
    #[tokio::test]
    async fn test_send_push_unaffected_by_late_old_close() {
        let manager = ConnectionManager::new();
        let old_sid = SessionId::new(4001);
        let new_sid = SessionId::new(4002);

        manager.register_connecting(old_sid);
        manager.authenticate(old_sid, 42, "laptop".to_string());
        manager.register_connecting(new_sid);
        let outcome = manager.authenticate(new_sid, 42, "laptop".to_string());
        assert_eq!(outcome.replaced_session_id, Some(old_sid));

        // 旧 close 迟到：返回 (user, device) 但不清 A（Index A 已指向 new_sid）
        let out = manager.unregister_connection(old_sid).await.unwrap();
        assert_eq!(out, Some((42, "laptop".to_string())));

        // Index A 未被误删
        assert!(manager.is_device_online(42, "laptop").await);
        let conns = manager.get_user_connections(42).await;
        assert_eq!(conns.len(), 1);
        assert_eq!(conns[0].session_id, new_sid);
        assert_eq!(manager.get_connection_count().await, 1);

        // 旧 B 已移除；打旧 sid 走 missing_in_b 分支返回 0
        assert!(manager.index_b.get(&old_sid).is_none());
        let msg = push_fixture();
        assert_eq!(
            manager.send_push_to_session(old_sid, &msg).await.unwrap(),
            0
        );

        // 新 session 仍是 Authenticated && superseded_by.is_none()——filter 允许放行
        let b_new = manager.index_b.get(&new_sid).unwrap();
        assert_eq!(b_new.state, SessionState::Authenticated);
        assert!(b_new.state.is_deliverable());
        assert_eq!(b_new.superseded_by, None);
        drop(b_new);
        assert!(manager.has_authenticated_connection(42));

        assert!(manager.self_check().is_clean());
    }

    /// spec §6：Replaced 状态的 session 不可投递
    #[tokio::test]
    async fn test_replaced_session_is_not_deliverable() {
        let manager = ConnectionManager::new();
        let old_sid = SessionId::new(10);
        let new_sid = SessionId::new(20);

        manager
            .register_connection(1, "D".to_string(), old_sid)
            .await
            .unwrap();
        manager
            .register_connection(1, "D".to_string(), new_sid)
            .await
            .unwrap();

        // 旧 session 在 Index B 必须是 Replaced
        let b_old = manager.index_b.get(&old_sid).unwrap();
        assert_eq!(b_old.state, SessionState::Replaced);
        assert_eq!(b_old.superseded_by, Some(new_sid));
        assert!(!b_old.state.is_deliverable());

        // 新 session 必须是 Authenticated
        let b_new = manager.index_b.get(&new_sid).unwrap();
        assert_eq!(b_new.state, SessionState::Authenticated);

        // 计数不重复
        assert_eq!(manager.get_connection_count().await, 1);
        assert!(manager.self_check().is_clean());
    }

    #[tokio::test]
    async fn delivery_attempts_run_concurrently() {
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let data = vec![7u8; 65536];
        let address = data.as_ptr() as usize;
        let attempts = deliver_sessions_concurrently(
            vec![
                SessionId::new(8101),
                SessionId::new(8102),
                SessionId::new(8103),
            ],
            Duration::from_secs(1),
            data,
            {
                let active = active.clone();
                let max_active = max_active.clone();
                move |_, payload| {
                    let active = active.clone();
                    let max_active = max_active.clone();
                    async move {
                        assert_eq!(payload.as_ptr() as usize, address);
                        let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                        max_active.fetch_max(current, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        Ok(false)
                    }
                }
            },
        )
        .await;

        assert_eq!(attempts.len(), 3);
        assert!(attempts.iter().all(|(_, outcome)| matches!(
            outcome,
            SessionAttemptOutcome::Success {
                acknowledged: false
            }
        )));
        assert!(max_active.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn shared_payload_preserves_device_ack_when_a_peer_times_out() {
        let fast = SessionId::new(8151);
        let stalled = SessionId::new(8152);
        let attempts = deliver_sessions_concurrently(
            vec![stalled, fast],
            Duration::from_millis(10),
            vec![7; 128],
            |id, bytes| async move {
                if id == stalled {
                    std::future::pending::<()>().await;
                }
                Ok(bytes.len() == 128)
            },
        )
        .await;
        assert_eq!(attempts.len(), 2);
        assert!(attempts.iter().any(|(id, result)| {
            *id == fast && matches!(result, SessionAttemptOutcome::Success { acknowledged: true })
        }));
        assert!(attempts.iter().any(|(id, result)| {
            *id == stalled && matches!(result, SessionAttemptOutcome::Failure {
                classification: DeliveryFailureClassification::RouteTimeout, ..
            })
        }));
    }

    #[tokio::test]
    async fn route_timeout_is_classified_without_dead_cleanup() {
        let attempts = deliver_sessions_concurrently(
            vec![SessionId::new(8201)],
            Duration::from_millis(5),
            Vec::new(),
            |_, _| async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok(false)
            },
        )
        .await;

        assert!(matches!(
            attempts.as_slice(),
            [(
                _,
                SessionAttemptOutcome::Failure {
                    classification: DeliveryFailureClassification::RouteTimeout,
                    ..
                }
            )]
        ));
    }

    #[test]
    fn outbound_queue_overflow_is_classified_as_slow_consumer() {
        let error = msgtrans::TransportError::resource_error("tcp_outbound_queue", 512, 512);
        assert_eq!(
            classify_transport_error(&error),
            DeliveryFailureClassification::SlowConsumer
        );
    }

    #[tokio::test]
    async fn slow_consumer_attempt_removes_session_from_routing() {
        let manager = ConnectionManager::new_with_node_id("node-a");
        let session_id = SessionId::new(8251);
        manager
            .register_connection(82, "slow-device".to_string(), session_id)
            .await
            .unwrap();
        let attempts = vec![(
            session_id,
            SessionAttemptOutcome::Failure {
                classification: DeliveryFailureClassification::SlowConsumer,
                detail: "outbound queue full".to_string(),
            },
        )];
        let mut report = DeliveryReport {
            attempted: 1,
            ..DeliveryReport::default()
        };

        manager
            .apply_local_delivery_attempts(82, 456, attempts, &mut report)
            .await;

        assert!(report.failed_sessions[0].cleaned_up);
        assert!(!manager.is_device_online(82, "slow-device").await);
    }

    #[tokio::test]
    async fn confirmed_dead_attempt_cleans_exact_session() {
        let manager = ConnectionManager::new_with_node_id("node-a");
        let session_id = SessionId::new(8301);
        manager
            .register_connection(83, "device-a".to_string(), session_id)
            .await
            .unwrap();

        let attempts = vec![(
            session_id,
            SessionAttemptOutcome::Failure {
                classification: DeliveryFailureClassification::DeadConnection,
                detail: "connection closed".to_string(),
            },
        )];
        let mut report = DeliveryReport {
            attempted: 1,
            ..DeliveryReport::default()
        };
        manager
            .apply_local_delivery_attempts(83, 123, attempts, &mut report)
            .await;

        assert_eq!(report.failed_count(), 1);
        assert!(report.failed_sessions[0].cleaned_up);
        assert!(!manager.is_device_online(83, "device-a").await);
        assert!(manager.index_b.get(&session_id).is_none());
        assert!(manager.self_check().is_clean());
    }

    #[tokio::test]
    async fn protocol_ack_is_distinct_from_transport_acceptance() {
        let manager = ConnectionManager::new_with_node_id("node-a");
        let session_id = SessionId::new(8351);
        manager
            .register_connection(835, "device-a".to_string(), session_id)
            .await
            .unwrap();

        let attempts = vec![(
            session_id,
            SessionAttemptOutcome::Success { acknowledged: true },
        )];
        let mut report = DeliveryReport {
            attempted: 1,
            ..DeliveryReport::default()
        };
        manager
            .apply_local_delivery_attempts(835, 456, attempts, &mut report)
            .await;

        assert_eq!(report.successful_sessions, vec![session_id]);
        assert_eq!(report.acknowledged_sessions, vec![session_id]);
        assert_eq!(report.acknowledged_count(), 1);
    }

    #[tokio::test]
    async fn one_successful_device_prevents_false_offline_classification() {
        let manager = ConnectionManager::new_with_node_id("node-a");
        let successful = SessionId::new(8371);
        let half_open = SessionId::new(8372);
        manager
            .register_connection(837, "device-a".to_string(), successful)
            .await
            .unwrap();
        manager
            .register_connection(837, "device-b".to_string(), half_open)
            .await
            .unwrap();

        let attempts = vec![
            (
                successful,
                SessionAttemptOutcome::Success {
                    acknowledged: false,
                },
            ),
            (
                half_open,
                SessionAttemptOutcome::Failure {
                    classification: DeliveryFailureClassification::RouteTimeout,
                    detail: "injected half-open timeout".to_string(),
                },
            ),
        ];
        let mut report = DeliveryReport {
            attempted: 2,
            ..DeliveryReport::default()
        };
        manager
            .apply_local_delivery_attempts(837, 789, attempts, &mut report)
            .await;

        assert_eq!(report.successful_sessions, vec![successful]);
        assert_eq!(report.failed_count(), 1);
        assert_eq!(
            report.failed_sessions[0].classification,
            DeliveryFailureClassification::RouteTimeout
        );
        assert_eq!(
            report.successful_count(),
            1,
            "一台设备成功就不算用户离线——这是本用例的主张"
        );
        // 🔴 超时的那台要被摘掉，而不是留在索引里。
        //
        // 这条断言以前是反的（要求 device-b 仍然在线）。留着它的代价在 iOS 上暴露过：
        // App 被挂起后 socket 还在索引里，服务端据此判定用户在线并跳过推送，
        // 然后每条消息都走直投、每次都超时——用户在几十秒里既收不到消息也收不到通知。
        // 写超时的语义就是"对面没在收"，与 DeadConnection 无异；真的只是网络抖动的话，
        // 客户端重连后按 PTS 补齐，代价是可恢复的。
        assert!(
            !manager.is_device_online(837, "device-b").await,
            "写超时的会话必须被清理，否则服务端会继续对外谎报它在线"
        );
        assert!(report.failed_sessions[0].cleaned_up);
        assert!(
            manager.is_device_online(837, "device-a").await,
            "成功的那台不受影响"
        );
    }

    #[tokio::test]
    async fn remote_owner_is_classified_for_codex11_router_seam() {
        let manager = ConnectionManager::new_with_node_id("node-a");
        let session_id = SessionId::new(8381);
        manager
            .register_connection(838, "device-remote".to_string(), session_id)
            .await
            .unwrap();
        manager
            .index_b
            .get_mut(&session_id)
            .expect("session exists")
            .owner_node_id = "node-b".to_string();

        let report = manager
            .send_push_to_user(838, &push_fixture())
            .await
            .unwrap();
        assert_eq!(report.attempted, 1);
        assert_eq!(report.successful_count(), 0);
        assert_eq!(report.failed_count(), 1);
        assert_eq!(
            report.failed_sessions[0].classification,
            DeliveryFailureClassification::RemoteOwnerUnsupported
        );
        assert_eq!(report.failed_sessions[0].owner_node_id, "node-b");
        assert!(!report.failed_sessions[0].cleaned_up);
    }

    #[tokio::test]
    async fn no_transport_returns_classified_report_with_owner_node() {
        let manager = ConnectionManager::new_with_node_id("node-a");
        let session_id = SessionId::new(8401);
        manager
            .register_connection(84, "device-a".to_string(), session_id)
            .await
            .unwrap();

        let report = manager
            .send_push_to_user(84, &push_fixture())
            .await
            .unwrap();
        assert_eq!(report.attempted, 1);
        assert_eq!(report.successful_count(), 0);
        assert_eq!(report.failed_count(), 1);
        assert_eq!(
            report.failed_sessions[0].classification,
            DeliveryFailureClassification::TransportUnavailable
        );
        assert_eq!(report.failed_sessions[0].owner_node_id, "node-a");
        assert!(manager.is_device_online(84, "device-a").await);
    }

    // ---- spec SESSION_LIFECYCLE_SPEC §5：unauth watchdog ----
    //
    // 测试方法学：cleanup_stale_connecting 依赖 connected_at 时间戳。这里直接
    // 通过 dashmap.get_mut 把 connected_at 改成"很久以前"模拟超时，不依赖 sleep。
    // 没有真实 transport_server 时，cleanup 不会 increment closed count（warn log
    // 后跳过），但已经把命中 entry 的 state 切到 Closing —— 测试以 state 转 Closing
    // 作为"watchdog 命中"信号。

    fn force_connected_at(manager: &ConnectionManager, sid: SessionId, ts_ms: i64) {
        let mut entry = manager.index_b.get_mut(&sid).expect("entry must exist");
        entry.connected_at = ts_ms;
    }

    /// case 1：connecting_not_expired_is_kept
    /// connected_at 在 timeout 窗口内 → cleanup 跳过，state 不变。
    #[tokio::test]
    async fn test_watchdog_connecting_not_expired_is_kept() {
        let manager = ConnectionManager::new();
        let sid = SessionId::new(9001);
        manager.register_connecting(sid);
        // connected_at 默认 = now，远在 timeout=90s 窗口内
        let closed = manager.cleanup_stale_connecting(90).await;
        assert_eq!(closed, 0);
        let entry = manager.index_b.get(&sid).expect("entry kept");
        assert_eq!(entry.state, SessionState::Connecting);
    }

    /// case 2：connecting_expired_is_closed_and_removed
    /// connected_at 超 timeout → cleanup 命中 → state 转 Closing（race guard 完成）。
    /// 真实环境后续 ConnectionClosed 事件会 unregister_connection 清 Index B。
    /// 单测无 transport，断言到 state==Closing 即证明 watchdog 命中。
    #[tokio::test]
    async fn test_watchdog_connecting_expired_is_marked_closing() {
        let manager = ConnectionManager::new();
        let sid = SessionId::new(9002);
        manager.register_connecting(sid);
        // 强制 connected_at = 200s 前；timeout=90s → 命中
        let now = chrono::Utc::now().timestamp_millis();
        force_connected_at(&manager, sid, now - 200_000);
        let _ = manager.cleanup_stale_connecting(90).await;
        let entry = manager.index_b.get(&sid).expect("entry still in index_b");
        // state 必须已被 watchdog 切到 Closing（race protection 第一步）
        assert_eq!(entry.state, SessionState::Closing);
    }

    /// case 3：authenticated_session_is_not_cleaned_even_if_old
    /// connected_at 老但 state 已 Authenticated → cleanup 必须跳过，不踢已认证连接。
    #[tokio::test]
    async fn test_watchdog_does_not_touch_authenticated_sessions() {
        let manager = ConnectionManager::new();
        let sid = SessionId::new(9003);
        manager.register_connecting(sid);
        let _ = manager.authenticate(sid, 42, "device-X".to_string());
        // 强制 connected_at = 1 小时前；state 是 Authenticated
        let now = chrono::Utc::now().timestamp_millis();
        force_connected_at(&manager, sid, now - 3_600_000);
        let closed = manager.cleanup_stale_connecting(90).await;
        assert_eq!(closed, 0);
        let entry = manager.index_b.get(&sid).expect("entry kept");
        assert_eq!(entry.state, SessionState::Authenticated);
        // Index A 仍指向该 session
        assert!(manager.is_device_online(42, "device-X").await);
    }

    /// case 4：auth_retry_success_before_timeout_survives
    /// Connecting → authenticate 成功（state 转 Authenticated）→ watchdog 跑也不踢。
    #[tokio::test]
    async fn test_watchdog_auth_retry_before_timeout_survives() {
        let manager = ConnectionManager::new();
        let sid = SessionId::new(9004);
        manager.register_connecting(sid);
        // 模拟 client auth 成功 retry：state 转 Authenticated
        let _ = manager.authenticate(sid, 7, "device-Y".to_string());
        // 此后即使 connected_at 已经"老"，也不应被踢
        let now = chrono::Utc::now().timestamp_millis();
        force_connected_at(&manager, sid, now - 200_000);
        let closed = manager.cleanup_stale_connecting(90).await;
        assert_eq!(closed, 0);
        let entry = manager.index_b.get(&sid).expect("entry kept");
        assert_eq!(entry.state, SessionState::Authenticated);
    }

    /// case 5：timeout_secs == 0 → disabled，无论多老都不踢
    #[tokio::test]
    async fn test_watchdog_timeout_zero_disables_cleanup() {
        let manager = ConnectionManager::new();
        let sid = SessionId::new(9005);
        manager.register_connecting(sid);
        let now = chrono::Utc::now().timestamp_millis();
        force_connected_at(&manager, sid, now - 86_400_000); // 24h ago
        let closed = manager.cleanup_stale_connecting(0).await;
        assert_eq!(closed, 0);
        let entry = manager.index_b.get(&sid).expect("entry kept");
        assert_eq!(entry.state, SessionState::Connecting);
    }
}
