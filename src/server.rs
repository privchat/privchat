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

use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, error, info, trace, warn};

mod link;
#[cfg(feature = "projection-link")]
mod msg_application;
use privchat_internal::gate_sessions;
pub use gate_sessions::GateDelivery;

use privchat_protocol::protocol::MessageType;
use serde_json::Value;

use crate::auth::TokenAuth;
use crate::config::ServerConfig;
use crate::dispatcher::MessageDispatcher;
use crate::error::ServerError;
use crate::handler::{
    ConnectMessageHandler, DisconnectMessageHandler, PingMessageHandler, RPCMessageHandler,
    SendMessageHandler, SubscribeMessageHandler,
};
use crate::infra::{database::Database, CacheManager};
use crate::repository::{PgChannelRepository, PgMessageRepository, UserRepository};
// ChannelService 现在从 channel_service 导出
use crate::context::{ErrorResponseBuilder, RequestContext};
use crate::service::message_history_service::MessageHistoryService;

/// 聊天服务器统计信息
#[derive(Debug, Clone)]
pub struct ServerStats {
    pub total_connections: u64,
    pub active_sessions: u64,
    pub messages_sent: u64,
    pub messages_received: u64,
    pub uptime_seconds: u64,
}

impl ServerStats {
    pub fn new() -> Self {
        Self {
            total_connections: 0,
            active_sessions: 0,
            messages_sent: 0,
            messages_received: 0,
            uptime_seconds: 0,
        }
    }
}

#[derive(Default)]
struct MessageCounters {
    sent: std::sync::atomic::AtomicU64,
    received: std::sync::atomic::AtomicU64,
}

impl MessageCounters {
    fn snapshot(&self, stats: &mut ServerStats) {
        stats.messages_sent = self.sent.load(std::sync::atomic::Ordering::Relaxed);
        stats.messages_received = self.received.load(std::sync::atomic::Ordering::Relaxed);
    }
}

const MAX_INBOUND_LOG_PAYLOAD_CHARS: usize = 512;

fn sanitize_inbound_payload_for_log(payload: &str) -> String {
    let sanitized = match serde_json::from_str::<Value>(payload) {
        Ok(mut value) => {
            redact_sensitive_log_fields(&mut value);
            value.to_string()
        }
        Err(_) if looks_like_jwt(payload) => "<redacted jwt-like payload>".to_string(),
        // 🔴 解析不出 JSON 的一律不落原文。
        //
        // 以前这里是 `payload.to_string()`——原样打印。而入站包的主力是 FlatBuffers 帧，
        // 它永远解析不成 JSON，于是每一个包的原始字节都进了 info 日志：消息正文、
        // 推送 token（生产 journald 里能直接读到完整 APNs token）、帧里夹带的一切。
        // 脱敏只在"恰好是 JSON"时生效，等于对真实流量几乎不生效。
        //
        // 帧里嵌着的 JSON body 由 RPC 层解析后自己按需记录（那条路径走 redact），
        // 这里只需要知道"收到了多大的包"。
        Err(_) => format!("<{} bytes non-json payload>", payload.len()),
    };

    truncate_for_log(sanitized, MAX_INBOUND_LOG_PAYLOAD_CHARS)
}

#[cfg(test)]
mod inbound_log_sanitize_tests {
    use super::sanitize_inbound_payload_for_log;

    /// 🔴 解析不出 JSON 的 payload 一个字节都不能落进日志。
    ///
    /// 入站包绝大多数是 FlatBuffers 帧，永远解析不成 JSON。这条兜底以前是"原样打印"，
    /// 于是帧里夹带的消息正文和 APNs push token 全进了 info 日志——生产 journald 里
    /// 能直接读到完整 token。脱敏函数当时是有的，只是对真实流量几乎不生效。
    #[test]
    fn non_json_payload_is_never_echoed() {
        let frame = "\u{0}\u{1}{\"push_token\":\"8073dba2f608\"}\u{0}";
        let logged = sanitize_inbound_payload_for_log(frame);
        assert!(
            !logged.contains("8073dba2f608"),
            "帧里的 token 泄漏进了日志: {logged}"
        );
        assert!(
            logged.contains("bytes non-json payload"),
            "应当只报长度: {logged}"
        );
    }

    /// 是 JSON 的照旧走字段级脱敏，可读性不能一起丢掉。
    #[test]
    fn json_payload_keeps_shape_but_redacts_secrets() {
        let logged = sanitize_inbound_payload_for_log(
            r#"{"route":"device/push/update","push_token":"abc123"}"#,
        );
        assert!(
            logged.contains("device/push/update"),
            "非敏感字段要保留: {logged}"
        );
        assert!(!logged.contains("abc123"), "token 必须被脱敏: {logged}");
    }
}

fn redact_sensitive_log_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if is_sensitive_log_key(key) {
                    *child = Value::String("***".to_string());
                } else {
                    redact_sensitive_log_fields(child);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_sensitive_log_fields(item);
            }
        }
        _ => {}
    }
}

fn is_sensitive_log_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    matches!(
        key.as_str(),
        "param"
            | "token"
            | "access_token"
            | "refresh_token"
            | "qr_token"
            | "confirm_token"
            | "upload_token"
            | "authorization"
            | "password"
            | "secret"
            | "signature"
            | "cek"
            | "thumbnail_cek"
    ) || key.ends_with("_token")
        || key.contains("jwt")
        || key.contains("secret")
        || key.contains("password")
}

fn looks_like_jwt(payload: &str) -> bool {
    let trimmed = payload.trim();
    trimmed.matches('.').count() == 2 && trimmed.starts_with("eyJ")
}

fn truncate_for_log(value: String, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value;
    }

    let cutoff = value
        .char_indices()
        .nth(max_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(value.len());
    let total_chars = value.chars().count();
    format!("{}...<truncated {} chars>", &value[..cutoff], total_chars)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbound_log_payload_redacts_subscribe_param() {
        let safe = sanitize_inbound_payload_for_log(
            r#"{"channel_id":551023129149968384,"param":"eyJsecret.ticket","nested":{"access_token":"secret"}}"#,
        );

        assert!(safe.contains("\"param\":\"***\""));
        assert!(safe.contains("\"access_token\":\"***\""));
        assert!(!safe.contains("eyJsecret.ticket"));
        assert!(!safe.contains("\"secret\""));
    }

    #[test]
    fn inbound_log_payload_truncates_large_payload() {
        // 必须拿**能解析成 JSON** 的大 payload 来验截断。
        //
        // 这里原来喂的是一长串 `x`，解析不成 JSON。当时非 JSON 的兜底是「原样打印」，
        // 所以它照样会走到截断；后来兜底改成只记长度（`<N bytes non-json payload>`，
        // 见 sanitize_inbound_payload_for_log 的注释），产出恒为几十字符，
        // 再也触发不了截断——这个用例从此测的是一条不存在的路径。
        // 取远大于上限的体量：只比上限多几个字符的话，截断省下的还没有
        // `...<truncated N chars>` 这个后缀本身长，"截断后更短"就不成立了。
        let big = "x".repeat(MAX_INBOUND_LOG_PAYLOAD_CHARS * 4);
        let payload = format!(r#"{{"text":"{big}"}}"#);
        let safe = sanitize_inbound_payload_for_log(&payload);

        assert!(
            safe.contains("...<truncated"),
            "超长 JSON payload 没有被截断就进了日志: {}",
            &safe[..safe.len().min(120)]
        );
        assert!(
            safe.chars().count() < payload.chars().count(),
            "截断后反而更长了：safe={} payload={}",
            safe.chars().count(),
            payload.chars().count()
        );
    }

    /// 非 JSON 的入站包只报长度，不落原文，因此**短到不需要截断**。
    ///
    /// 与上一个用例互补：截断走 JSON 这条路，非 JSON 走的是「一个字节都不落」。
    #[test]
    fn inbound_log_payload_reports_only_the_size_of_a_non_json_frame() {
        let payload = "x".repeat(MAX_INBOUND_LOG_PAYLOAD_CHARS + 10);
        let safe = sanitize_inbound_payload_for_log(&payload);

        assert!(
            !safe.contains("xxx"),
            "非 JSON 帧的原始字节进了日志: {safe}"
        );
        assert!(safe.contains(&format!("{} bytes", payload.len())));
    }
}

/// 聊天服务器
pub struct ChatServer {
    msg_listener: Option<Arc<dyn gate_sessions::Listener<PrivchatSessionHandler>>>,
    msg_directory: Option<privchat_internal::directory_agent::View>,
    config: ServerConfig,
    /// Dedicated PostgreSQL session lock required by the single-instance
    /// CODEX-9 dispatch boundary.
    _single_instance_guard: Option<crate::infra::SingleInstanceGuard>,
    token_auth: Arc<TokenAuth>,
    cache_manager: Arc<CacheManager>,
    stats: Arc<tokio::sync::RwLock<ServerStats>>,
    message_counters: Arc<MessageCounters>,
    message_dispatcher: Arc<MessageDispatcher>,
    /// 频道服务（原会话服务）
    channel_service: Arc<crate::service::ChannelService>,
    approval_service: Arc<crate::service::ApprovalService>,
    /// 好友关系服务（管理 API 资料变更的可见用户收件人解析）
    friend_service: Arc<crate::service::FriendService>,
    privacy_service: Arc<crate::service::PrivacyService>,
    /// 文件服务
    file_service: Arc<crate::service::FileService>,
    /// 上传 token 服务
    upload_token_service: Arc<crate::service::UploadTokenService>,
    /// Token 签发服务
    token_issue_service: Arc<crate::auth::TokenIssueService>,
    /// 认证会话管理器（用于 RPC 权限控制）
    auth_session_manager: Arc<crate::infra::SessionManager>,
    /// 数据库连接池
    database: Arc<Database>,
    /// 用户仓库
    user_repository: Arc<UserRepository>,
    /// 会话仓库
    channel_repository: Arc<PgChannelRepository>,
    notice_worker: Arc<crate::service::CommittedTimelineDeliveryService>,
    /// 消息仓库
    message_repository: Arc<PgMessageRepository>,
    /// 安全服务（分层防护）
    security_service: Arc<crate::security::SecurityService>,
    /// 安全中间件
    security_middleware: Arc<crate::middleware::SecurityMiddleware>,
    /// 设备管理器（数据库版，用于会话管理）✨ 新增
    device_manager_db: Arc<crate::auth::DeviceManagerDb>,
    /// 登录日志仓库（用于登录记录和安全审计）✨ 新增
    login_log_repository: Arc<crate::repository::LoginLogRepository>,
    /// 连接管理器（用于管理活跃连接和设备断连）✨ 新增
    connection_manager: Arc<crate::infra::ConnectionManager>,
    /// 通知服务（向客户端推送消息等，未来可扩展更多联系用户的能力）
    notification_service: Arc<crate::service::NotificationService>,
    /// Presence 服务（user_id 聚合 / user_ids 查询 / channelId 投递）
    presence_service: Arc<crate::service::PresenceService>,
    /// P1-11 graceful shutdown：停机时 flush 待批 last_seen
    presence_state_store: Arc<crate::infra::PresenceStateStore>,
    /// 消息路由器（维护 user/device/session 在线状态）
    message_router: Arc<crate::infra::MessageRouter>,
    /// 业务 Handler 并发限流器（STABILITY_SPEC 禁令 2）
    handler_limiter: crate::infra::handler_limiter::HandlerLimiter,
    /// 事件总线（用于 lagged 指标上报）
    event_bus: Arc<crate::infra::EventBus>,
    /// Redis 客户端（用于 pool 指标上报）
    redis_client: Option<Arc<crate::infra::redis::RedisClient>>,
    /// 离线消息 Worker（用于队列指标上报）
    offline_worker: Arc<crate::infra::OfflineMessageWorker>,
    /// Room 管理器（用于发布订阅频道管理）
    subscribe_manager: Arc<crate::infra::SubscribeManager>,
    /// Room 订阅历史（Redis）
    room_history_service: Arc<crate::service::RoomHistoryService>,
    /// Room 持续授权（ROOM_CHANNEL_SPEC §4.8）
    room_access: Arc<crate::service::room_access_service::RoomAccessService>,
    /// 通用服务端发消息服务（供登录通知、Admin API 等复用）
    message_service: Arc<crate::service::MessageService>,
    /// 用户服务（admin / RPC / job 统一入口，见 ADMIN_API_SPEC §1.4）
    user_service: Arc<crate::service::UserService>,
    /// 扫码登录场景服务（spec QR_API §4–§5；admin HTTP + RPC 共享）
    qr_login_service: Arc<crate::service::qr_login_service::QrLoginService>,
    /// 扫码登录的 unauth 推送 publisher（spec QR_API §5）
    qr_login_publisher: Arc<crate::service::QrLoginPublisher>,
    /// Unified token 编排服务（issue / refresh / introspect / revoke）
    unified_token_service: Arc<crate::auth::UnifiedTokenService>,
    /// P1-15：内存消息历史（水位采样 + 有界逐出由 60s 统计循环驱动）
    message_history_service: Arc<MessageHistoryService>,
}

impl ChatServer {
    #[cfg(feature = "projection-link")]
    pub fn projection_source(&self) -> &impl privchat_internal::ports::EmbeddedProjection {
        self.database.projection_source()
    }

    #[cfg(feature="projection-link")]
    pub fn projection_writer(&self) -> anyhow::Result<&impl privchat_internal::remote_projection::WriterSession> {
        self._single_instance_guard.as_ref().ok_or_else(|| anyhow::anyhow!("missing Msg writer session"))
    }

    #[cfg(feature = "projection-link")]
    pub async fn mark_projection_writer(&self, remote:&crate::regional::RemoteProjection, term:u64)->anyhow::Result<()> {
        remote.mark_writer(self.projection_writer()?, term).await
    }

    #[cfg(feature = "projection-link")]
    pub fn with_standalone_message_writer(
        self,
        view: Option<privchat_internal::directory_agent::View>,
    ) -> anyhow::Result<Self> {
        if let Some(view) = view {
            anyhow::ensure!(!crate::regional::enabled() && view.remote_moderation(), "invalid message writer");
            anyhow::ensure!(self.message_repository.commit_view.set(view).is_ok(), "duplicate message writer");
        }
        Ok(self)
    }

    #[cfg(feature = "projection-link")]
    pub async fn with_standalone_channels(
        self,
        channels: Option<(privchat_internal::directory_agent::View, String, String)>,
    ) -> anyhow::Result<Self> {
        if let Some((view, cluster, node)) = channels {
            anyhow::ensure!(!crate::regional::enabled() && view.remote_moderation(),
                "invalid standalone channel writer");
            let guard = self._single_instance_guard.as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing single Msg writer session"))?;
            // Shared by all standalone operations for this Msg boot.
            privchat_logic::directory_link::mark_login_writer(guard, &cluster, &node, view.boot_id()).await?;
            anyhow::ensure!(self.channel_repository.direct_view.set(view.clone()).is_ok(),
                "duplicate standalone Direct writer");
            anyhow::ensure!(self.friend_service.writer.0.set((view.clone(), false)).is_ok(),
                "duplicate standalone relationship writer");
            self.device_manager_db.sessions.configure(view.clone())?;
            if let Some(repo) = &self.presence_state_store.db_repo {
                repo.configure(view.clone(), false)?;
            }
            anyhow::ensure!(self.channel_service.channel_writer.set(view).is_ok(),
                "duplicate standalone channel writer");
        }
        Ok(self)
    }

    /// Login RPCs are independent of regional proposal planning.
    #[cfg(feature = "projection-link")]
    pub async fn with_standalone_login(
        self,
        directory: Option<privchat_internal::directory_agent::View>,
        writer: Option<(String, String)>,
    ) -> anyhow::Result<Self> {
        if let Some((cluster, node)) = writer {
            anyhow::ensure!(!crate::regional::enabled(), "regional login writes require Raft");
            let guard = self._single_instance_guard.as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing single Msg writer session"))?;
            let view = directory.as_ref().ok_or_else(|| anyhow::anyhow!("missing login view"))?;
            privchat_logic::directory_link::mark_login_writer(guard, &cluster, &node, view.boot_id()).await?;
            anyhow::ensure!(self.login_log_repository.writer.set(view.clone()).is_ok(), "duplicate login writer");
        }
        if let Some(view) = directory {
            anyhow::ensure!(self.login_log_repository.history_view.set(view).is_ok(), "duplicate login history configuration");
        }
        Ok(self)
    }

    #[cfg(feature = "projection-link")]
    pub fn with_standalone_admin_reads(
        self,
        view: Option<privchat_internal::directory_agent::View>,
    ) -> anyhow::Result<Self> {
        if let Some(view) = view {
            anyhow::ensure!(!crate::regional::enabled() && view.remote_moderation(),
                "invalid standalone administrative reader");
            anyhow::ensure!(self.channel_service.admin_reads.set(view).is_ok(),
                "duplicate standalone administrative reader");
        }
        Ok(self)
    }

    /// Install discovery admission for the dedicated Msg listener only.
    pub fn with_msg_directory(mut self, directory: Option<privchat_internal::directory_agent::View>) -> Self {
        if let Some(view) = directory.as_ref().filter(|v| v.remote_moderation_plans()) {
            assert!(self.channel_repository.direct_view.set(view.clone()).is_ok(), "duplicate direct planner configuration");
            assert!(self.login_log_repository.planner.set(view.clone()).is_ok(), "duplicate login planner configuration");
            self.device_manager_db.sessions.configure(view.clone()).expect("duplicate session configuration");
            assert!(self.message_repository.receipt_view.set(view.clone()).is_ok(), "duplicate receipt configuration");
            assert!(self.friend_service.writer.0.set((view.clone(), true)).is_ok(), "duplicate relationship planner");
            if let Some(repo) = &self.presence_state_store.db_repo {
                repo.configure(view.clone(), true).expect("duplicate presence configuration");
            }
            assert!(self.channel_service.moderation.set(view.clone()).is_ok(), "duplicate moderation configuration");
        }
        self.msg_directory = directory;
        self
    }

    async fn ensure_system_user(repository: &UserRepository, pool: &sqlx::PgPool) -> Result<(), ServerError> {
        let id = crate::config::SYSTEM_USER_ID;
        // User::from_db_row infers a role for reserved IDs. Check the actual
        // stored type before allowing this account to send system notices.
        let stored = privchat_logic::identity::system_sender::Reads { pool, remote: None }
            .check(id as i64)
            .await
            .map_err(|e| ServerError::Database(e.to_string()))?;
        if let Some(kind) = stored {
            if kind != 1 {
                return Err(ServerError::Internal(
                    "system user ID occupied by a non-system account".into(),
                ));
            }
            return Ok(());
        }
        let definition = crate::config::get_system_user(id)
            .ok_or_else(|| ServerError::Internal("系统用户定义不存在".into()))?;
        let mut user = crate::model::user::User::new(id, "system".into());
        user.display_name = Some(definition.display_name.clone());
        user.user_type = 1;
        user.password_hash = None;
        repository.create_with_id(&user).await.map_err(|e| ServerError::Database(e.to_string()))?;
        Ok(())
    }

    /// 创建新的聊天服务器
    pub async fn new(config: ServerConfig) -> Result<Self, ServerError> {
        Self::initialize(config, false).await
    }

    #[cfg(feature = "projection-link")]
    pub async fn new_coordinator(config: ServerConfig) -> Result<Self, ServerError> {
        if !crate::regional::enabled() {
            return Err(ServerError::Internal("missing regional authority".into()));
        }
        Self::initialize(config, true).await
    }

    async fn initialize(config: ServerConfig, coordinator: bool) -> Result<Self, ServerError> {
        info!("🔧 初始化聊天服务器组件...");

        let cluster_mode = match std::env::var("PRIVCHAT_CLUSTER_MODE")
            .unwrap_or_else(|_| "single".to_string())
            .as_str()
        {
            "single" => false,
            "multi" => true,
            other => {
                return Err(ServerError::Internal(format!(
                    "PRIVCHAT_CLUSTER_MODE must be single|multi, got {other:?}"
                )))
            }
        };
        let single_instance_guard = if coordinator {
            if cluster_mode {
                return Err(ServerError::Internal("coordinator requires a dedicated writer".into()));
            }
            let guard = crate::infra::SingleInstanceGuard::wait_for_writer(&config.database_url).await;
            eprintln!("coordinator startup writer_acquired");
            Some(guard)
        } else if cluster_mode {
            None
        } else {
            let guard = crate::infra::SingleInstanceGuard::acquire(&config.database_url)
                .await
                .map_err(|error| ServerError::Internal(format!("单实例门禁失败: {error}")))?;
            info!("✅ 单实例 PostgreSQL advisory lock 已获取");
            Some(guard)
        };

        // 🤖 初始化系统用户列表（必须在最开始）
        info!("🤖 初始化系统用户列表...");
        crate::config::init_system_users();
        info!("✅ 系统用户列表初始化完成");

        // 📊 初始化消息投递追踪（DeliveryTrace）
        info!("📊 初始化 DeliveryTrace 追踪存储...");
        crate::infra::delivery_trace::init_global_trace_store(10_000);
        info!("✅ DeliveryTrace 追踪存储初始化完成（容量=10000）");

        // 🔌 初始化数据库连接（必须在其他组件之前）
        info!("🔌 初始化数据库连接...");
        let database = Database::open_application(
            &config.database_url,
            &config.database,
            single_instance_guard.as_ref(),
            crate::regional::enabled(),
        )
            .await
            .map_err(|e| ServerError::Internal(format!("数据库连接失败: {}", e)))?;
        let database = Arc::new(database);
        info!("✅ 数据库连接池初始化完成");

        // 📦 初始化 Repository 层
        info!("📦 初始化 Repository 层...");
        let pool = Arc::new(database.pool().clone());
        let user_repository = Arc::new(UserRepository::new(pool.clone()));
        let channel_repository = Arc::new(PgChannelRepository::new(pool.clone()));
        let message_repository = Arc::new(PgMessageRepository::new(pool.clone()));
        info!("✅ Repository 层初始化完成");

        // In regional mode the projector and directory start only after
        // ChatServer::new has acquired the PostgreSQL single-writer lock.
        if config.system_message.enabled && !crate::regional::enabled() {
            if let Err(error) = Self::ensure_system_user(&user_repository, &pool).await {
                warn!("系统用户初始化失败: {error}");
            }
        }

        let token_auth = Arc::new(TokenAuth::new());

        // 创建缓存管理器
        let cache_manager = Arc::new(CacheManager::new(config.cache.clone()).await?);

        // 创建在线状态管理器

        // ChannelService 将在下面创建

        // 创建消息历史服务
        let message_history_service = Arc::new(MessageHistoryService::new(1000));

        let stats = Arc::new(tokio::sync::RwLock::new(ServerStats::new()));

        // 🔧 初始化认证服务
        info!("🔧 初始化认证服务...");

        // 1. 创建统一 Token 服务（HTTP API + IM RPC 共用同一实例）
        let jwt_service = Arc::new(crate::auth::TokenService::from_config(config.jwt.clone())?);
        info!(
            "✅ Token 服务初始化完成 algorithm={:?} kid={} access_ttl={}s refresh_ttl={}s",
            config.jwt.algorithm,
            config.jwt.kid,
            config.jwt.access_ttl_secs,
            config.jwt.refresh_ttl_secs,
        );

        // 2. 创建 Service Key 管理器（使用主密钥模式）
        let service_key_manager = Arc::new(crate::auth::ServiceKeyManager::new_master_key(
            config.service_master_key.clone(),
        ));
        info!("✅ Service Key 管理器初始化完成");

        // 3. 创建设备管理器（内存版，用于兼容性）
        let device_manager = Arc::new(crate::auth::DeviceManager::new());
        info!("✅ 设备管理器（内存版）初始化完成");

        // 3.1 创建数据库版设备管理器（✨ 新增，用于会话管理）
        let sessions = privchat_logic::identity::sessions::Sessions::embedded(pool.clone());
        let device_manager_db = Arc::new(crate::auth::DeviceManagerDb::new(sessions.clone()));
        info!("✅ 设备管理器（数据库版）初始化完成");

        // 3.2 创建登录日志仓库（✨ 新增，用于登录记录和安全审计）
        let login_log_repository =
            Arc::new(crate::repository::LoginLogRepository::new(pool.clone()));
        info!("✅ 登录日志仓库初始化完成");

        // 3.3 创建连接管理器（✨ 新增，用于管理活跃连接和设备断连）
        let node_id = std::env::var("PRIVCHAT_NODE_ID").unwrap_or_else(|_| "local".to_string());
        if cluster_mode && (node_id.trim().is_empty() || node_id == "local") {
            return Err(ServerError::Internal(
                "PRIVCHAT_NODE_ID must be explicit in multi cluster mode".to_string(),
            ));
        }
        let connection_manager =
            Arc::new(crate::infra::ConnectionManager::new_with_node_id(node_id));
        info!("✅ 连接管理器初始化完成");

        // 3.4 创建 Room 管理器（用于发布订阅频道管理）
        let subscribe_manager = Arc::new(crate::infra::SubscribeManager::new_with_limits(
            config.room.max_subscriptions_per_session,
            config.room.max_channel_subscribers_online,
        ));
        info!(
            "✅ Room 管理器初始化完成 (max_subscriptions_per_session={}, max_channel_subscribers_online={})",
            config.room.max_subscriptions_per_session,
            config.room.max_channel_subscribers_online
        );

        // 4. 创建 Token 撤销服务
        let token_revocation_service = Arc::new(crate::auth::TokenRevocationService::new(
            device_manager.clone(),
        ));
        info!("✅ Token 撤销服务初始化完成");

        // 🔐 5. 创建认证会话管理器（用于 RPC 权限控制）
        let auth_session_manager = Arc::new(crate::infra::SessionManager::new(24)); // 24 小时超时
        info!("✅ 认证会话管理器初始化完成");

        // 🔐 6. 创建认证中间件
        let auth_middleware = Arc::new(crate::middleware::AuthMiddleware::new(
            auth_session_manager.clone(),
        ));
        info!("✅ 认证中间件初始化完成");

        // 5. 创建 Token 签发服务
        let token_issue_service = Arc::new(crate::auth::TokenIssueService::new(
            jwt_service.clone(),
            service_key_manager.clone(), // 使用 clone，因为后面还需要用到
            device_manager.clone(),
            Some(device_manager_db.clone()),
        ));
        info!("✅ Token 签发服务初始化完成");
        info!("✅ 认证系统初始化完成");

        // 🔧 初始化消息路由和离线消息系统
        info!("🔧 初始化消息路由系统...");

        // 1. 创建离线消息队列缓存（由 OfflineMessageWorker 使用）
        let offline_queue_cache: Arc<
            dyn crate::infra::TwoLevelCache<
                crate::infra::message_router::UserId,
                Vec<crate::infra::message_router::OfflineMessage>,
            >,
        > = Arc::new(crate::infra::L1L2Cache::local_only(
            10000,
            Duration::from_secs(3600),
        ));
        info!("✅ 离线消息队列缓存创建完成");

        // 2. 创建 MessageRouter —— 投递与离线判定全部走 ConnectionManager
        let message_router_config = crate::infra::message_router::MessageRouterConfig::default();
        let message_router = Arc::new(crate::infra::MessageRouter::new(
            message_router_config,
            connection_manager.clone(),
        ));
        info!("✅ MessageRouter 创建完成");

        // 创建统一 RedisClient（共享连接池 + command timeout）
        let redis_config = config.cache.redis.clone().unwrap_or_else(|| {
            let url = if !config.redis_url.trim().is_empty() {
                config.redis_url.clone()
            } else {
                std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string())
            };
            crate::config::RedisConfig {
                url,
                pool_size: 50,
                min_idle: 10,
                connection_timeout_secs: 5,
                command_timeout_ms: 5000,
                idle_timeout_secs: 300,
            }
        });
        let redis_client = Arc::new(
            crate::infra::redis::RedisClient::new(&redis_config)
                .await
                .map_err(|e| ServerError::Internal(format!("Redis 客户端初始化失败: {}", e)))?,
        );
        info!("✅ RedisClient 创建完成");

        if cluster_mode {
            let node_id = std::env::var("PRIVCHAT_NODE_ID").map_err(|_| {
                ServerError::Internal("PRIVCHAT_NODE_ID is required in multi mode".to_string())
            })?;
            let ownership =
                crate::infra::SessionOwnershipRegistry::claim(redis_client.clone(), node_id)
                    .await
                    .map_err(|error| {
                        ServerError::Internal(format!("cross-node identity lease failed: {error}"))
                    })?;
            connection_manager
                .set_session_ownership_registry(ownership.clone())
                .await;
            ownership.start_maintenance(connection_manager.clone());

            let dispatch_bus = crate::infra::CrossNodeDispatchBus::new(
                redis_client.clone(),
                ownership,
                connection_manager.clone(),
            );
            dispatch_bus.start_worker();
            message_router.set_cross_node_bus(dispatch_bus).await;
            info!("✅ Cross-node session ownership and dispatch bus started");
        }

        // 🔧 初始化 pts 同步系统（需要在 OfflineMessageWorker 之前创建）
        info!("🔧 初始化 pts 同步系统...");

        // 1. 创建 PtsGenerator
        let pts_generator = Arc::new(crate::model::pts::PtsGenerator::new());
        info!("✅ PtsGenerator 创建完成");

        // 1.5. 创建 UserMessageIndex（用于 pts -> message_id 映射）
        let user_message_index = Arc::new(crate::model::pts::UserMessageIndex::new());
        info!("✅ UserMessageIndex 创建完成");

        // 2. 创建 OfflineQueueService（复用统一 Redis 连接池）
        let offline_queue_service = Arc::new(crate::service::OfflineQueueService::new(
            redis_client.clone(),
        ));
        info!("✅ OfflineQueueService 创建完成（共享 Redis 连接池）");

        let committed_delivery_service =
            Arc::new(crate::service::CommittedTimelineDeliveryService::new(
                pool.clone(),
                message_router.clone(),
                message_repository.clone(),
                offline_queue_service.clone(),
                Arc::new(tokio::sync::Semaphore::new(2_000)),
                format!("dispatch-{}", std::process::id()),
            ));
        let dispatch_worker = committed_delivery_service.clone();
        tokio::spawn(async move {
            if let Err(error) = dispatch_worker.start().await {
                error!(%error, "dispatch outbox worker stopped");
            }
        });
        info!("✅ CommittedTimelineDeliveryService 后台任务已启动");

        // 2.5 创建 DeliveryTracker（送达水位追踪）
        let delivery_tracker = Arc::new(crate::service::DeliveryTracker::new(&config.redis_url)?);
        info!("✅ DeliveryTracker 创建完成");

        // 3. 创建 OfflineMessageWorker
        let offline_worker_config = crate::infra::OfflineWorkerConfig::default();
        let offline_worker_inner = crate::infra::OfflineMessageWorker::new(
            offline_worker_config,
            message_router.clone(),
            offline_queue_cache.clone(),
            auth_session_manager.clone(),  // ✨ 用于获取 local_pts
            user_message_index.clone(),    // ✨ 用于 pts -> message_id 映射
            offline_queue_service.clone(), // ✨ 用于从 Redis 获取消息
            connection_manager.clone(),    // ✨ Step 2：在线态唯一真源
        );
        let offline_worker = Arc::new(offline_worker_inner);
        info!("✅ OfflineMessageWorker 创建完成");

        // 4. 启动 OfflineWorker 后台任务
        let offline_worker_clone = offline_worker.clone();
        tokio::spawn(async move {
            if let Err(e) = offline_worker_clone.start().await {
                error!("❌ OfflineWorker 启动失败: {}", e);
            }
        });
        info!("✅ OfflineWorker 后台任务已启动");
        info!("✅ 消息路由系统初始化完成");

        // 3. 创建 UnreadCountService（使用新的 cache::CacheManager）⭐
        let cache_for_unread = Arc::new(crate::infra::cache::CacheManager::new());
        let unread_count_service = Arc::new(crate::service::UnreadCountService::new_with_redis(
            cache_for_unread,
            redis_client.clone(),
        ));
        info!("✅ UnreadCountService 创建完成（Redis HINCRBY 原子计数）");
        info!("✅ pts 同步系统初始化完成");

        // 🎯 创建消息分发器，并注册处理器
        info!("🏗️ 构建消息分发器...");
        let mut message_dispatcher = MessageDispatcher::new();

        // 创建好友服务
        let friend_service = Arc::new(crate::service::FriendService::new(pool.clone()));

        // 创建黑名单服务
        let mut blacklist_service = crate::service::BlacklistService::new(pool.clone(), cache_manager.clone());
        blacklist_service.writer = friend_service.writer.clone();
        let blacklist_service = Arc::new(blacklist_service);
        info!("✅ 黑名单服务初始化完成");

        // 创建二维码服务
        let qrcode_service = Arc::new(crate::service::QRCodeService::new());
        info!("✅ 二维码服务初始化完成");

        // 创建审批服务（#72A：pending 申请持久化到 DB，重启不丢）
        let approval_repo = Arc::new(crate::repository::ApprovalRepository::new(pool.clone()));
        let moderation = approval_repo.moderation.clone();
        let approval_writer = approval_repo.writer.clone();
        let approval_service = Arc::new(crate::service::ApprovalService::new(approval_repo));
        // 创建会话服务（需要在其他服务之前创建，因为其他服务可能依赖它）
        info!("🔧 初始化会话服务...");
        let mut channels = crate::service::ChannelService::new_with_repository(channel_repository.clone());
        channels.moderation = moderation;
        channels.channel_writer = approval_writer;
        let channel_service = Arc::new(channels);
        // 新建 DM 的 channel 失效由 ChannelService 统一发（五个创建入口共用一条出口）。
        channel_service
            .set_entity_invalidation_transport(connection_manager.clone())
            .await;
        info!("✅ 会话服务初始化完成");

        // 创建通知服务（欢迎消息等推送，未来可扩展更多联系用户能力）
        let notification_service = Arc::new(crate::service::NotificationService::new());
        info!("✅ NotificationService 创建完成");

        // 创建隐私服务
        let privacy_service = Arc::new(crate::service::PrivacyService::new(
            cache_manager.clone(),
            channel_service.clone(),
            friend_service.clone(),
            qrcode_service.clone(),
        ));

        // 创建已读回执服务
        let read_receipt_service = Arc::new(crate::service::ReadReceiptService::new());
        let mut read_state_inner = crate::service::ReadStateService::new(
            channel_service.clone(),
            unread_count_service.clone(),
            message_router.clone(),
            pool.clone(),
        );
        read_state_inner.set_delivery_tracker(delivery_tracker.clone());
        let read_state_service = Arc::new(read_state_inner);

        // 创建文件服务（多数据中心：按 current_region 或 default_storage_source_id 选择存储源）
        info!("🔧 初始化文件服务...");
        let file_storage_sources = config.effective_file_storage_sources();
        if file_storage_sources.is_empty() {
            return Err(ServerError::Internal(
                "至少需配置一个 [[file.storage_sources]]；或仅保留 [file] 下的 storage_root 与 base_url（兼容旧配置）".to_string(),
            ));
        }
        let file_service = Arc::new(crate::service::FileService::new(
            file_storage_sources,
            config.file_default_storage_source_id,
            privchat_logic::file_upload::FileUploadRepository::new(pool.clone()),
        ));
        file_service
            .init()
            .await
            .map_err(|e| ServerError::Internal(format!("文件服务初始化失败: {}", e)))?;
        info!(
            "✅ 文件服务初始化完成（存储源数: {}，默认 id: {}）",
            file_service.source_count(),
            config.file_default_storage_source_id
        );

        // 创建 @提及服务
        info!("🔧 初始化 @提及服务...");
        let mention_service = Arc::new(crate::service::MentionService::new());
        info!("✅ @提及服务初始化完成");

        // ✨ Phase 3.5: 提前创建用户设备 Repository（供 SendMessageHandler 使用）
        let user_device_repo = Arc::new(crate::repository::UserDeviceRepository::new(
            (*pool).clone(),
        ));
        info!("✅ UserDeviceRepository 创建完成（提前创建）");

        // server-event/dispatch 出站 client（spec SERVER_EVENT_DISPATCH_SPEC §3）；
        // 统一所有 server→downstream emit（含 transfer.requested + bot.followed +
        // system_user.message_received + ...）。未配 [server_event] = server 内部
        // emit 全部跳过；wire `TransferRequest` 也无法投递，handler 不注册。
        //
        // 提前到这里创建是为了能注入到 SendMessageHandler（system_user.message_received
        // 需要在 SendMessage 持久化成功后 fire-and-forget emit）；保持 Channel
        // Transfer wire ingress 在原有顺序消费。
        let server_event_client = match &config.server_event {
            Some(cfg) => match crate::server_event::ServerEventClient::new(cfg) {
                Ok(client) => {
                    info!("✅ ServerEventClient 已启用 → {}", client.endpoint());
                    Some(Arc::new(client))
                }
                Err(e) => {
                    warn!(
                        "⚠️ ServerEventClient 配置无效，将跳过 server event 通知: {}",
                        e
                    );
                    None
                }
            },
            None => {
                info!("ℹ️ 未配 [server_event]，server 内部 emit 的事件不会通知下游");
                None
            }
        };

        // 创建 SendMessageHandler（需要 FileService、ChannelService 和 MessageRouter）
        let mut send_handler_inner = SendMessageHandler::new(
            message_history_service.clone(),
            channel_service.clone(),
            blacklist_service.clone(),
            pts_generator.clone(),
            privacy_service.clone(),
            friend_service.clone(),
            mention_service.clone(),
            message_repository.clone(),
            auth_session_manager.clone(),
            committed_delivery_service.clone(),
            Some(user_device_repo.clone()), // ✨ Phase 3.5: 传递 user_device_repo
        );
        // Inject ServerEvent emit deps（spec SERVER_EVENT_DISPATCH_SPEC §11.1：
        // system_user.message_received）。`server_event_client` 可能为 None
        // （未配 [server_event]），此时 emit 整体跳过。
        send_handler_inner.set_server_event_client(server_event_client.clone());
        let send_message_handler = Arc::new(send_handler_inner);

        // 创建通用服务端发消息服务（供登录通知、Admin API 等复用）
        let message_service = Arc::new(
            crate::service::MessageService::new(
                channel_service.clone(),
                message_repository.clone(),
                user_message_index.clone(),
                offline_queue_service.clone(),
                unread_count_service.clone(),
                message_history_service.clone(),
                committed_delivery_service.clone(),
            )
            .with_recall_time_limit_secs(config.message.recall_time_limit_secs),
        );
        info!(
            "✅ MessageService 创建完成（撤回时效: {}）",
            if config.message.recall_time_limit_secs > 0 {
                format!("{}s", config.message.recall_time_limit_secs)
            } else {
                "不限制".to_string()
            }
        );

        // 群已读明细保留期：发送路径要用它固定每条消息的截止时间，而 handler
        // 拿不到 ServerConfig，所以在这里装一次全局值（config::read_detail_retention_days_global）。
        crate::config::init_read_detail_retention_days(config.message.read_detail_retention_days);
        info!(
            "✅ 群已读明细保留期: {} 天",
            config.message.read_detail_retention_days
        );

        // 用户服务：admin / RPC / job 对 User 领域对象的唯一入口
        let user_service = Arc::new(crate::service::UserService::new(user_repository.clone()));
        info!("✅ UserService 创建完成");

        // 扫码登录（spec QR_API §4–§5）：service 持有内存状态机，publisher 维护
        // scene_id ↔ session_id 双向映射，让 scan/reject/expired 自动回推 unauth 连接。
        let qr_login_publisher = Arc::new(crate::service::QrLoginPublisher::new());
        // P2-06：Redis 后端，scene 状态跨实例共享（多实例部署不依赖单进程内存态）。
        let qr_login_service = Arc::new(
            crate::service::qr_login_service::QrLoginService::new_with_redis(redis_client.clone())
                .with_publisher(qr_login_publisher.clone(), connection_manager.clone()),
        );
        info!("✅ QrLoginService + Publisher 创建完成（Redis 后端）");

        // Unified token 编排服务（spec TOKEN_UNIFICATION_SPEC v1.3）：
        // 复用前面已经创建的 jwt_service（同一 TokenService 实例既给 IM RPC 用，
        // 也给 HTTP /api/service/auth/* 用）。
        let refresh_token_repository =
            Arc::new(crate::repository::RefreshTokenRepository::new(sessions));
        let unified_token_service: Arc<crate::auth::UnifiedTokenService> =
            Arc::new(crate::auth::UnifiedTokenService::new(
                jwt_service.clone(),
                device_manager_db.clone(),
                refresh_token_repository.clone(),
                config.jwt.default_audience.clone(),
                config.jwt.issuer.clone(),
                config.jwt.access_ttl_secs,
                config.jwt.refresh_ttl_secs,
            ));
        info!("✅ UnifiedTokenService 创建完成（issue/refresh/introspect/revoke 端点已生效）");

        // 5. 将 EventBus 传递给 SendMessageHandler
        // 注意：SendMessageHandler 需要支持设置 event_bus
        // 由于 SendMessageHandler 是 Arc，我们需要使用内部可变性或重新设计
        // MVP 阶段：暂时跳过，在消息发送时直接使用全局 event_bus
        // TODO: 重构 SendMessageHandler 以支持设置 event_bus

        // 创建包装器以支持 Arc
        struct SendMessageHandlerWrapper(Arc<SendMessageHandler>);
        #[async_trait::async_trait]
        impl crate::handler::MessageHandler for SendMessageHandlerWrapper {
            async fn handle(&self, context: RequestContext) -> crate::Result<Option<Vec<u8>>> {
                self.0.handle(context).await
            }
            fn name(&self) -> &'static str {
                self.0.name()
            }
        }
        message_dispatcher.register_handler(
            MessageType::SendMessageRequest,
            Box::new(SendMessageHandlerWrapper(send_message_handler.clone())),
        );

        message_dispatcher.register_handler(
            MessageType::RpcRequest,
            Box::new(RPCMessageHandler::new(
                auth_middleware.clone(),
                connection_manager.clone(),
            )),
        );

        // 上传 token 服务。
        //
        // 验证侧**始终双验**（签名 token + 旧 Redis UUID）；签发格式由
        // `[upload.token].issue_mode` 决定，缺省 `legacy_uuid` = 行为与今天一致。
        // 配置没有热更，所以回滚是「改配置 + 重启」（RESUMABLE_UPLOAD_SPEC §5.2.4）。
        let upload_token_service = Arc::new(
            crate::service::UploadTokenService::new_with_redis(redis_client.clone())
                .with_signing(config.upload_token.clone()),
        );
        info!(
            "✅ 上传 token 服务初始化完成（签发模式: {}）",
            if upload_token_service.issues_signed() {
                "signed"
            } else {
                "legacy_uuid"
            }
        );

        // 创建表情包服务
        info!("🔧 初始化表情包服务...");
        let sticker_service = Arc::new(crate::service::StickerService::new());
        info!("✅ 表情包服务初始化完成");

        // 创建 Reaction 服务
        info!("🔧 初始化 Reaction 服务...");
        let reaction_service = Arc::new(crate::service::ReactionService::new(pool.clone()));
        info!("✅ Reaction 服务初始化完成");

        // 创建在线状态管理器
        info!("🔧 初始化在线状态管理器...");
        let presence_repository =
            Arc::new(crate::repository::PresenceRepository::new((*pool).clone()));
        let presence_state_store = crate::infra::PresenceStateStore::new(
            crate::infra::PresenceStateStoreConfig::default(),
            Some(presence_repository),
        ); // 注意：PresenceStateStore::new() 返回 Arc<Self>
        info!("✅ 在线状态管理器初始化完成");
        let presence_tracker = Arc::new(crate::infra::PresenceTracker::new(
            presence_state_store.clone(),
        ));
        let presence_service = Arc::new(crate::service::PresenceService::new(
            presence_tracker,
            channel_service.clone(),
            subscribe_manager.clone(),
            connection_manager.clone(),
        ));
        info!("✅ PresenceService 初始化完成");

        // 初始化 SyncService（pts 同步机制）
        info!("🔧 初始化 SyncService...");
        let room_history_service = Arc::new(crate::service::RoomHistoryService::new(
            redis_client.clone(),
            config.room.clone(),
        ));
        info!(
            "✅ RoomHistoryService 创建完成 (subscribe_history={}, subscribe_history_limit={}, history_ttl_seconds={})",
            config.room.subscribe_history,
            config.room.subscribe_history_limit,
            config.room.history_ttl_seconds
        );

        let room_access = Arc::new(crate::service::room_access_service::RoomAccessService::new(
            pool.clone(),
            subscribe_manager.clone(),
            connection_manager.clone(),
        ));
        room_access.spawn_sweeper(std::time::Duration::from_secs(15));
        if config.room_ticket.is_none() {
            warn!(
                "⚠️ [room_ticket] is not configured: every Room subscribe is refused (ROOM_CHANNEL_SPEC §4.6 has no open mode)"
            );
        }
        message_dispatcher.register_handler(
            MessageType::SubscribeRequest,
            Box::new(SubscribeMessageHandler::new(
                subscribe_manager.clone(),
                channel_service.clone(),
                connection_manager.clone(),
                room_history_service.clone(),
                presence_service.clone(),
                config.room_ticket.clone().map(Arc::new),
                room_access.clone(),
            )),
        );

        // server_event_client 已在 SendMessageHandler 创建之前提前实例化（见前面"
        // ServerEventClient 已启用"日志附近），此处直接复用。

        // Channel Transfer wire ingress (spec 02-server/CHANNEL_TRANSFER_SPEC v2.0)。
        // v1.0 起出站走统一 ServerEventClient（event_type=transfer.requested），
        // 不再有独立 /transfer/dispatch endpoint。Gating 改为 server_event_client.is_some()。
        // Server boundary (§1.4): relay only — no service_id, no business
        // dispatch, no idempotency, no audit. Application-side dispatch lives
        // in neton-application-module-privchat (dispatch spec §1.4).
        crate::handler::try_register_channel_transfer_handler(
            &mut message_dispatcher,
            server_event_client.clone(),
            connection_manager.clone(),
            subscribe_manager.clone(),
            auth_session_manager.clone(),
        )?;

        // ✨ 初始化 Push 系统（Phase 2：带 Redis 和设备查询）
        info!("🔧 初始化 Push 系统...");

        // 1. 创建 EventBus 并设置全局引用
        let event_bus = Arc::new(crate::infra::EventBus::new());
        crate::handler::send_message_handler::set_global_event_bus(event_bus.clone());
        info!("✅ EventBus 创建完成");

        // 2. 用户设备 Repository 已在上面创建（提前创建供 SendMessageHandler 使用）

        // 3. 创建 Push Planner 和 Worker 之间的通道
        let (push_tx, push_rx) = tokio::sync::mpsc::channel(1000);

        // 4. 创建共享的 Intent 状态管理器（Phase 3）
        let intent_state = Arc::new(crate::push::IntentStateManager::new());

        // 5. 创建 Push Planner（在线态走 ConnectionManager 真源，不走 Redis KEYS）
        let push_planner = Arc::new(
            crate::push::PushPlanner::with_state_manager_and_connection_manager(
                Some(redis_client.clone()),
                Arc::clone(&intent_state),
                connection_manager.clone(),
            )
            .with_device_repo(Arc::clone(&user_device_repo))
            .with_rate_limit(
                config.push.rate_limit_max,
                config.push.rate_limit_window_secs,
            ),
        );
        let planner_event_bus = Arc::clone(&event_bus);
        let planner_tx = push_tx.clone();
        tokio::spawn(async move {
            if let Err(e) = push_planner.start(planner_event_bus, planner_tx).await {
                error!("❌ PushPlanner 启动失败: {}", e);
            }
        });
        info!("✅ PushPlanner 后台任务已启动（ConnectionManager 在线检查 + 撤销/取消支持）");

        // 6. 根据配置初始化 Push Provider
        let fcm_provider = if config.push.enabled && config.push.fcm.enabled {
            let project_id = config
                .push
                .fcm
                .project_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let access_token = config
                .push
                .fcm
                .access_token
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let service_account_path = config
                .push
                .fcm
                .service_account_path
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            // 出墙代理（墙内服务器连不上 Google，经墙外中转）；只给 FCM 用。
            let fcm_https_proxy = config
                .push
                .fcm
                .https_proxy
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);

            // 服务账号优先：它能自动续期。静态 access_token 只是联调兜底。
            match (service_account_path, project_id, access_token) {
                (Some(path), project_id, _) => {
                    match crate::push::provider::FcmProvider::from_service_account_file(
                        &path,
                        project_id,
                        fcm_https_proxy.as_deref(),
                    ) {
                        Ok(provider) => {
                            info!("✅ FCM Provider 已启用（service account）");
                            Some(Arc::new(provider))
                        }
                        Err(e) => {
                            warn!("⚠️ FCM Provider 初始化失败，已降级为禁用: {}", e);
                            None
                        }
                    }
                }
                (None, Some(project_id), Some(access_token)) => {
                    info!("✅ FCM Provider 已启用（静态 access_token，仅联调）");
                    Some(Arc::new(crate::push::provider::FcmProvider::new(
                        project_id,
                        access_token,
                        fcm_https_proxy.as_deref(),
                    )))
                }
                _ => {
                    warn!("⚠️ FCM Provider 已配置启用但缺少 service_account_path（或 project_id+access_token），已降级为禁用");
                    None
                }
            }
        } else {
            info!("ℹ️ FCM Provider 未启用");
            None
        };

        let apns_provider = if config.push.enabled && config.push.apns.enabled {
            let bundle_id = config
                .push
                .apns
                .bundle_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let team_id = config
                .push
                .apns
                .team_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let key_id = config
                .push
                .apns
                .key_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let private_key_path = config
                .push
                .apns
                .private_key_path
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);

            match (bundle_id, team_id, key_id, private_key_path) {
                (Some(bundle_id), Some(team_id), Some(key_id), Some(private_key_path)) => {
                    match crate::push::provider::ApnsProvider::new(
                        bundle_id,
                        team_id,
                        key_id,
                        &private_key_path,
                        config.push.apns.use_sandbox,
                    ) {
                        Ok(provider) => {
                            info!(
                                "✅ APNs Provider 已启用（sandbox={}）",
                                config.push.apns.use_sandbox
                            );
                            Some(Arc::new(provider))
                        }
                        Err(e) => {
                            warn!("⚠️ APNs Provider 初始化失败，已降级为禁用: {}", e);
                            None
                        }
                    }
                }
                _ => {
                    warn!("⚠️ APNs Provider 已配置启用但缺少 bundle_id/team_id/key_id/private_key_path，已降级为禁用");
                    None
                }
            }
        } else {
            info!("ℹ️ APNs Provider 未启用");
            None
        };

        let hms_provider = if config.push.enabled && config.push.hms.enabled {
            let app_id = config
                .push
                .hms
                .app_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let access_token = config
                .push
                .hms
                .access_token
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let endpoint = config
                .push
                .hms
                .endpoint
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            match (app_id, access_token) {
                (Some(app_id), Some(access_token)) => {
                    info!("✅ HMS Provider 已启用");
                    Some(Arc::new(crate::push::provider::HmsProvider::new(
                        app_id,
                        access_token,
                        endpoint,
                    )))
                }
                _ => {
                    warn!("⚠️ HMS Provider 已配置启用但缺少 app_id/access_token，已降级为禁用");
                    None
                }
            }
        } else {
            info!("ℹ️ HMS Provider 未启用");
            None
        };

        let honor_provider = if config.push.enabled && config.push.honor.enabled {
            let app_id = config
                .push
                .honor
                .app_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let access_token = config
                .push
                .honor
                .access_token
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let endpoint = config
                .push
                .honor
                .endpoint
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            match (app_id, access_token) {
                (Some(app_id), Some(access_token)) => {
                    info!("✅ Honor Provider 已启用（HMS 协议）");
                    Some(Arc::new(crate::push::provider::HmsProvider::new(
                        app_id,
                        access_token,
                        endpoint,
                    )))
                }
                _ => {
                    warn!("⚠️ Honor Provider 已配置启用但缺少 app_id/access_token，已降级为禁用");
                    None
                }
            }
        } else {
            info!("ℹ️ Honor Provider 未启用");
            None
        };

        let xiaomi_provider = if config.push.enabled && config.push.xiaomi.enabled {
            let app_id = config
                .push
                .xiaomi
                .app_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let access_token = config
                .push
                .xiaomi
                .access_token
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let endpoint = config
                .push
                .xiaomi
                .endpoint
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            match (app_id, access_token) {
                (Some(app_id), Some(access_token)) => {
                    info!("✅ Xiaomi Provider 已启用");
                    Some(Arc::new(crate::push::provider::XiaomiProvider::new(
                        app_id,
                        access_token,
                        endpoint,
                    )))
                }
                _ => {
                    warn!("⚠️ Xiaomi Provider 已配置启用但缺少 app_id/access_token，已降级为禁用");
                    None
                }
            }
        } else {
            info!("ℹ️ Xiaomi Provider 未启用");
            None
        };

        let oppo_provider = if config.push.enabled && config.push.oppo.enabled {
            let app_id = config
                .push
                .oppo
                .app_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let access_token = config
                .push
                .oppo
                .access_token
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let endpoint = config
                .push
                .oppo
                .endpoint
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            match (app_id, access_token) {
                (Some(app_id), Some(access_token)) => {
                    info!("✅ OPPO Provider 已启用");
                    Some(Arc::new(crate::push::provider::OppoProvider::new(
                        app_id,
                        access_token,
                        endpoint,
                    )))
                }
                _ => {
                    warn!("⚠️ OPPO Provider 已配置启用但缺少 app_id/access_token，已降级为禁用");
                    None
                }
            }
        } else {
            info!("ℹ️ OPPO Provider 未启用");
            None
        };

        let vivo_provider = if config.push.enabled && config.push.vivo.enabled {
            let app_id = config
                .push
                .vivo
                .app_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let access_token = config
                .push
                .vivo
                .access_token
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let endpoint = config
                .push
                .vivo
                .endpoint
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            match (app_id, access_token) {
                (Some(app_id), Some(access_token)) => {
                    info!("✅ Vivo Provider 已启用");
                    Some(Arc::new(crate::push::provider::VivoProvider::new(
                        app_id,
                        access_token,
                        endpoint,
                    )))
                }
                _ => {
                    warn!("⚠️ Vivo Provider 已配置启用但缺少 app_id/access_token，已降级为禁用");
                    None
                }
            }
        } else {
            info!("ℹ️ Vivo Provider 未启用");
            None
        };

        let lenovo_provider = if config.push.enabled && config.push.lenovo.enabled {
            let app_id = config
                .push
                .lenovo
                .app_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let access_token = config
                .push
                .lenovo
                .access_token
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let endpoint = config
                .push
                .lenovo
                .endpoint
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            match (app_id, access_token) {
                (Some(app_id), Some(access_token)) => {
                    info!("✅ Lenovo Provider 已启用");
                    Some(Arc::new(crate::push::provider::LenovoProvider::new(
                        app_id,
                        access_token,
                        endpoint,
                    )))
                }
                _ => {
                    warn!("⚠️ Lenovo Provider 已配置启用但缺少 app_id/access_token，已降级为禁用");
                    None
                }
            }
        } else {
            info!("ℹ️ Lenovo Provider 未启用");
            None
        };

        let zte_provider = if config.push.enabled && config.push.zte.enabled {
            let app_id = config
                .push
                .zte
                .app_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let access_token = config
                .push
                .zte
                .access_token
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let endpoint = config
                .push
                .zte
                .endpoint
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            match (app_id, access_token) {
                (Some(app_id), Some(access_token)) => {
                    info!("✅ ZTE Provider 已启用");
                    Some(Arc::new(crate::push::provider::ZteProvider::new(
                        app_id,
                        access_token,
                        endpoint,
                    )))
                }
                _ => {
                    warn!("⚠️ ZTE Provider 已配置启用但缺少 app_id/access_token，已降级为禁用");
                    None
                }
            }
        } else {
            info!("ℹ️ ZTE Provider 未启用");
            None
        };

        let meizu_provider = if config.push.enabled && config.push.meizu.enabled {
            let app_id = config
                .push
                .meizu
                .app_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let access_token = config
                .push
                .meizu
                .access_token
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let endpoint = config
                .push
                .meizu
                .endpoint
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            match (app_id, access_token) {
                (Some(app_id), Some(access_token)) => {
                    info!("✅ Meizu Provider 已启用");
                    Some(Arc::new(crate::push::provider::MeizuProvider::new(
                        app_id,
                        access_token,
                        endpoint,
                    )))
                }
                _ => {
                    warn!("⚠️ Meizu Provider 已配置启用但缺少 app_id/access_token，已降级为禁用");
                    None
                }
            }
        } else {
            info!("ℹ️ Meizu Provider 未启用");
            None
        };

        // 7. 创建 Push Worker（带设备 Repository 和状态管理器）
        let mut push_worker = crate::push::PushWorker::with_providers(
            push_rx,
            user_device_repo.clone(), // Clone 一份给 Worker
            intent_state,
            fcm_provider,
            apns_provider,
            hms_provider,
            honor_provider,
            xiaomi_provider,
            oppo_provider,
            vivo_provider,
            lenovo_provider,
            zte_provider,
            meizu_provider,
        )
        // 重试回投口：与 planner 共用同一条 intent 通道（push_tx），
        // 失败时按 10s/30s/120s 退避重投，最多 config.push.max_retry 次。
        .with_retry(push_tx.clone(), config.push.max_retry);
        tokio::spawn(async move {
            if let Err(e) = push_worker.start().await {
                error!("❌ PushWorker 启动失败: {}", e);
            }
        });
        info!("✅ PushWorker 后台任务已启动（带设备查询 + 撤销/取消检查）");
        info!("✅ Push 系统初始化完成（Phase 3）");

        // 创建 SyncCache（使用 redis_client 的 clone）
        let sync_cache = Arc::new(crate::service::sync::SyncCache::new(redis_client.clone()));
        info!("✅ SyncCache 创建完成");

        // 创建 DAO
        let commit_dao = Arc::new(crate::service::sync::CommitLogDao::new(database.clone()));
        let pts_dao = Arc::new(crate::service::sync::ChannelPtsDao::new(database.clone()));
        let registry_dao = Arc::new(crate::service::sync::ClientMsgRegistryDao::new(
            database.clone(),
        ));
        info!("✅ SyncService DAO 创建完成");

        // 创建 SyncService
        let sync_service = Arc::new(crate::service::sync::SyncService::new(
            pts_generator.clone(),
            commit_dao,
            pts_dao,
            registry_dao,
            sync_cache,
            channel_service.clone(),
            unread_count_service.clone(),
            message_repository.clone(),
            committed_delivery_service.clone(),
        ));
        crate::service::sync::set_global_sync_service(sync_service.clone());
        info!("✅ SyncService 创建完成");

        // Typing 限频器
        let typing_rate_limiter = Arc::new(crate::infra::TypingRateLimiter::new());

        message_dispatcher.register_handler(
            MessageType::PingRequest,
            Box::new(PingMessageHandler::new(
                connection_manager.clone(),
                presence_service.clone(),
            )),
        );

        message_dispatcher.register_handler(
            MessageType::AuthorizationRequest,
            Box::new(ConnectMessageHandler::new(
                jwt_service.clone(),
                token_revocation_service.clone(),
                device_manager.clone(),
                device_manager_db.clone(),
                offline_worker.clone(),
                message_router.clone(),
                pts_generator.clone(),
                offline_queue_service.clone(),
                unread_count_service.clone(),
                auth_session_manager.clone(),
                login_log_repository.clone(),
                connection_manager.clone(),
                notification_service.clone(),
                presence_service.clone(),
                channel_service.clone(),
                message_repository.clone(),
                user_message_index.clone(),
                message_service.clone(),
                config.system_message.enabled,
                config.system_message.auto_create_channel,
                config.system_message.welcome_message.clone(),
            )),
        );
        info!("✅ ConnectMessageHandler（含欢迎 PushMessageRequest）已注册");

        message_dispatcher.register_handler(
            MessageType::DisconnectRequest,
            Box::new(DisconnectMessageHandler::new(
                connection_manager.clone(),
                subscribe_manager.clone(),
                presence_service.clone(),
            )),
        );

        // Bot follow 关系仓库（spec SERVICE_ACCOUNT_FOLLOW_SPEC §4）
        let bot_follow_repository =
            Arc::new(crate::repository::BotFollowRepository::new(pool.clone()));

        // 初始化 RPC 系统
        info!("🔧 初始化 RPC 系统...");
        let rpc_services = crate::rpc::RpcServiceContext::new(
            // channel_service 已合并到 channel_service，不再单独传递
            message_history_service.clone(),
            cache_manager.clone(),
            presence_service.clone(),
            friend_service.clone(),
            privacy_service.clone(),
            read_receipt_service.clone(),
            read_state_service.clone(),
            upload_token_service.clone(),
            file_service.clone(),
            sticker_service.clone(),
            channel_service.clone(),
            device_manager.clone(),
            device_manager_db.clone(), // ✨ 新增
            token_revocation_service.clone(),
            Arc::new(config.clone()),
            message_router.clone(),
            blacklist_service.clone(),
            qrcode_service.clone(),
            approval_service.clone(),
            reaction_service.clone(),
            pts_generator.clone(),
            offline_queue_service.clone(),
            user_message_index.clone(),
            jwt_service.clone(),
            user_repository.clone(),
            message_repository.clone(),
            connection_manager.clone(), // ✨ 新增
            subscribe_manager.clone(),
            sync_service.clone(), // ✨ 新增
            auth_session_manager.clone(),
            offline_worker.clone(),
            user_device_repo.clone(), // ✨ Phase 3.5
            unread_count_service.clone(),
            typing_rate_limiter.clone(),
            message_service.clone(),
            user_service.clone(),
            qr_login_service.clone(),
            qr_login_publisher.clone(),
            bot_follow_repository.clone(),
            server_event_client.clone(),
        );
        crate::rpc::init_rpc_system(rpc_services).await?;
        info!("✅ RPC 系统初始化完成");

        // 🔐 初始化安全系统
        info!("🔐 初始化安全系统...");
        let security_config: crate::security::SecurityConfig = config.security.clone().into();
        info!("   - 安全模式: {:?}", security_config.mode);
        info!(
            "   - Shadow Ban: {}",
            if security_config.enable_shadow_ban {
                "启用"
            } else {
                "禁用"
            }
        );
        info!(
            "   - IP 封禁: {}",
            if security_config.enable_ip_ban {
                "启用"
            } else {
                "禁用"
            }
        );

        let security_service = Arc::new(crate::security::SecurityService::new(security_config));
        let security_middleware = Arc::new(crate::middleware::SecurityMiddleware::new(
            security_service.clone(),
        ));
        info!("✅ 安全系统初始化完成");

        // 初始化业务 Handler 限流器
        let handler_limiter =
            crate::infra::handler_limiter::HandlerLimiter::new(config.handler_max_inflight);
        info!(
            "✅ Handler 限流器初始化完成 (max_inflight={})",
            config.handler_max_inflight
        );

        info!("✅ 聊天服务器组件初始化完成");
        info!("📋 已注册 6 个消息处理器");

        Ok(Self {
            msg_listener: None,
            msg_directory: None,
            config,
            _single_instance_guard: single_instance_guard,
            token_auth,
            cache_manager,
            stats,
            message_counters: Default::default(),
            message_dispatcher: Arc::new(message_dispatcher),
            channel_service,
            approval_service,
            friend_service,
            privacy_service,
            file_service,
            upload_token_service,
            token_issue_service,
            auth_session_manager,
            database,
            user_repository,
            channel_repository,
            notice_worker: committed_delivery_service,
            message_repository,
            security_service,
            security_middleware,
            device_manager_db,    // ✨ 新增
            login_log_repository, // ✨ 新增
            connection_manager,   // ✨ 新增
            notification_service,
            presence_service,
            presence_state_store,
            message_router,
            handler_limiter,
            event_bus,
            redis_client: Some(redis_client.clone()),
            offline_worker: offline_worker.clone(),
            subscribe_manager,
            room_history_service,
            room_access,
            message_service,
            user_service,
            qr_login_service,
            qr_login_publisher,
            unified_token_service,
            message_history_service,
        })
    }

    /// 运行服务器主循环
    pub async fn run(&self) -> Result<(), ServerError> {
        self.run_role(None, Vec::new(), 0, Default::default()).await
    }

    pub fn with_msg_listener(
        mut self,
        listener: impl gate_sessions::Listener<PrivchatSessionHandler> + 'static,
    ) -> Self {
        self.msg_listener = Some(Arc::new(listener));
        self
    }

    pub async fn run_msg(
        &self,
        bind: String,
        keys: std::collections::HashMap<String, String>,
    ) -> Result<(), ServerError> {
        self.run_msg_with_endpoints(bind, keys, Vec::new()).await
    }

    /// A Gate may bootstrap from one reachable coordinator and subsequently
    /// discover its peers. The list contains Msg endpoints only, never Raft
    /// addresses or trust material. Operators may override it for NAT.
    pub async fn run_msg_with_endpoints(
        &self,
        bind: String,
        keys: std::collections::HashMap<String, String>,
        endpoints: Vec<String>,
    ) -> Result<(), ServerError> {
        self.run_msg_with_topology(bind, keys, endpoints, 0).await
    }

    pub async fn run_msg_with_topology(
        &self,
        bind: String,
        keys: std::collections::HashMap<String, String>,
        endpoints: Vec<String>,
        topology_term: u64,
    ) -> Result<(), ServerError> {
        self.run_msg_with_routes(bind, keys, endpoints, topology_term, Default::default()).await
    }

    pub async fn run_msg_with_routes(
        &self,
        bind: String,
        keys: std::collections::HashMap<String, String>,
        endpoints: Vec<String>,
        topology_term: u64,
        ingress_keys: crate::regional::ingress_peer::PeerKeys,
    ) -> Result<(), ServerError> {
        if self.msg_listener.is_none() {
            return Err(ServerError::Internal("missing Msg listener".into()));
        }
        if keys.is_empty()
            || keys
                .iter()
                .any(|(id, key)| !(1..=128).contains(&id.len()) || key.len() < 32)
        {
            return Err(ServerError::Internal(
                "require named Gate credentials of at least 32 bytes".into(),
            ));
        }
        // All replay and route initialization is complete here. A missing
        // system sender would permanently block projection of group notices.
        if crate::regional::enabled() {
            Self::ensure_system_user(&self.user_repository, self.database.pool()).await?;
        }
        self.run_role(Some((bind, keys)), endpoints, topology_term, ingress_keys)
            .await
    }

    async fn run_role(
        &self,
        remote: Option<(String, std::collections::HashMap<String, String>)>,
        advertised: Vec<String>,
        topology_term: u64,
        ingress_keys: crate::regional::ingress_peer::PeerKeys,
    ) -> Result<(), ServerError> {
        info!("🚀 启动聊天服务器主循环...");

        if remote.is_none() {
            self.show_config_info();
        }

        // 启动 HTTP 文件服务器（在单独的 tokio task 中）
        self.start_http_server().await?;

        // 创建传输层服务器。msgtrans 2.0 起每条连接由自己的 actor 驱动，
        // 业务侧实现 SessionHandler，不再有全局 event bus（旧的 fan-out 在
        // 消费者跟不上时会静默丢消息）。
        let mut backend = self.build_session_handler();
        backend.remote = remote.is_some();
        let backend = Arc::new(backend);
        // Opt-in aggregate samples for drain checks. Never log peer or user data.
        if std::env::var("PRIVCHAT_DRAIN_STATS").as_deref() == Ok("1") {
            let weak = Arc::downgrade(&backend);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let Some(handler) = weak.upgrade() else { break };
                    eprintln!(
                        "drain backend peers={} handlers={} authenticated={}",
                        handler.peers.len(),
                        handler.handler_limiter.inflight(),
                        handler.auth_session_manager.session_count().await,
                    );
                }
            });
        }
        let (transport, delivery) = if let Some((bind, keys)) = remote {
            let (cert, key) = self.load_server_tls_material()?;
            let listener = self
                .msg_listener
                .as_ref()
                .ok_or_else(|| ServerError::Internal("missing Msg listener".into()))?;
            let settings = gate_sessions::Settings {
                bind,
                certificate: cert,
                key,
                keys,
                advertised,
                term: topology_term,
                ingress_keys,
                directory: self.msg_directory.clone(),
            };
            listener
                .build(backend, settings)
                .await
                .map_err(|e| ServerError::Internal(e.to_string()))?
        } else {
            let server = self.create_transport_server(backend).await?;
            let delivery = GateDelivery::local(&server);
            (server, delivery)
        };
        let delivery = Arc::new(delivery);
        self.notification_service
            .set_transport(delivery.clone())
            .await;
        self.connection_manager.set_delivery(delivery).await;

        // 启动后台任务
        self.start_background_tasks().await;

        // 启动传输层监听器
        info!("🔗 启动传输层监听器...");
        // P1-11 graceful shutdown：serve() 常驻，与 SIGINT/SIGTERM 竞速。
        // 收到信号 → 停 transport（停止 accept 新连接）→ flush presence 待批 →
        // 退出。避免硬停丢掉内存里未落库的活跃时间。
        let serve_transport = transport.clone();
        let serve = async move {
            serve_transport
                .serve()
                .await
                .map_err(|e| ServerError::Internal(format!("传输层启动失败: {}", e)))
        };

        // Only the serving coordinator reaches this point after binding all
        // projection groups and completing the route and recovery barriers.
        // A directory candidate still needs a live authenticated Gate lease.
        struct ReadyGuard<'a>(&'a privchat_internal::directory_agent::View);
        impl Drop for ReadyGuard<'_> {
            fn drop(&mut self) {
                self.0.set_ready(false);
            }
        }
        let ready_guard = self.msg_directory.as_ref().map(|view| {
            view.set_ready(true);
            ReadyGuard(view)
        });
        let serve_result = tokio::select! {
            result = serve => result,
            // Keep the coordinator's nested send/commit future off the
            // transport worker stack. Dropping the select still cancels it.
            result = Box::pin(self.run_login_notices()) => result,
            result = Box::pin(self.run_approval_expiry()) => result,
            result = self.notice_worker.run_notices(self.msg_directory.as_ref()) => result,
            signal = Self::wait_for_shutdown_signal() => {
                info!("Received shutdown signal: {signal}");
                // Remote writes require a serving lease. Bound the final attempt
                // before withdrawal, without delaying failover on serve errors.
                if ready_guard.is_some() {
                    match tokio::time::timeout(Duration::from_secs(2),
                        self.presence_state_store.flush_pending()).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => warn!("pre-drain presence flush failed: {e}"),
                        Err(_) => warn!("pre-drain presence flush timed out"),
                    }
                }
                Ok(())
            }
        };
        drop(ready_guard);
        let report = transport
            .shutdown_with_timeout(Duration::from_secs(30))
            .await;
        // Disconnect callbacks have drained business work and removed online
        // bindings before a clean report; only then flush their presence writes.
        if let Err(e) = self.presence_state_store.flush_pending().await {
            warn!("shutdown presence flush failed: {e}");
        }
        if !report.clean {
            return Err(ServerError::Internal(format!(
                "transport shutdown incomplete: {report:?}"
            )));
        }
        serve_result?;

        Ok(())
    }

    /// 等待 SIGINT（Ctrl-C）或 SIGTERM（容器/systemd 停机），返回触发的信号名。
    async fn wait_for_shutdown_signal() -> &'static str {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            match signal(SignalKind::terminate()) {
                Ok(mut sigterm) => tokio::select! {
                    _ = tokio::signal::ctrl_c() => "SIGINT",
                    _ = sigterm.recv() => "SIGTERM",
                },
                Err(e) => {
                    warn!("无法注册 SIGTERM handler: {}；仅监听 SIGINT", e);
                    let _ = tokio::signal::ctrl_c().await;
                    "SIGINT"
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            "SIGINT"
        }
    }

    /// 显示配置信息
    fn show_config_info(&self) {
        info!("📊 服务器配置信息:");
        info!("  - TCP 监听地址: {}", self.config.tcp_bind_address);
        info!(
            "  - WebSocket 监听地址: {}",
            self.config.websocket_bind_address
        );
        info!("  - QUIC 监听地址: {}", self.config.quic_bind_address);
        info!("  - 最大连接数: {}", self.config.max_connections);
        info!("  - Handler 最大并发: {}", self.config.handler_max_inflight);
        info!("  - 心跳间隔: {}秒", self.config.heartbeat_interval);
        info!("  - L1 缓存内存: {}MB", self.config.cache.l1_max_memory_mb);
        info!("  - L1 缓存 TTL: {}秒", self.config.cache.l1_ttl_secs);
        info!("  - Redis L2 缓存: {}", self.config.cache.has_redis());
        info!(
            "  - 在线状态清理间隔: {}秒",
            self.config.cache.online_status.cleanup_interval_secs
        );
        info!("  - 启用协议: {:?}", self.config.enabled_protocols);
        info!("🔐 安全配置:");
        info!("  - 安全模式: {}", self.config.security.mode);
        info!(
            "  - Shadow Ban: {}",
            if self.config.security.enable_shadow_ban {
                "启用"
            } else {
                "禁用"
            }
        );
        info!(
            "  - IP 封禁: {}",
            if self.config.security.enable_ip_ban {
                "启用"
            } else {
                "禁用"
            }
        );
        info!(
            "  - 用户限流: {} tokens/s (突发: {})",
            self.config.security.rate_limit.user_tokens_per_second,
            self.config.security.rate_limit.user_burst_capacity
        );
        info!(
            "  - 会话消息限流: {} 条/s",
            self.config.security.rate_limit.channel_messages_per_second
        );
    }

    /// 读取长期服务端 TLS 证书与私钥（PEM）。
    ///
    /// 配置来源：网关级 `[gateway.tls]` 的 `cert` / `key`
    /// （见 `config.rs` 里把它们带进 `tls_cert_path` / `tls_key_path` 的那段）。
    /// listener 级的 tls_cert/tls_key 已废止，出现即拒绝启动。
    ///
    /// 任何一项缺失或读取失败都返回错误 → 启动失败。理由见调用处注释。
    fn load_server_tls_material(&self) -> Result<(String, String), ServerError> {
        load_tls_material(
            self.config.tls_cert_path.as_deref(),
            self.config.tls_key_path.as_deref(),
        )
    }

    /// 创建传输层服务器
    async fn create_transport_server(
        &self,
        handler: Arc<dyn msgtrans::SessionHandler>,
    ) -> Result<Arc<msgtrans::TransportServer>, ServerError> {
        info!("🔧 创建传输层服务器...");

        // 长期服务端证书：QUIC 与 TLS/TCP 共用同一套密钥和同一组 SPKI pins
        // （GATEWAY_TRANSPORT_SPEC §1.1）。
        //
        // 🔴 缺配置 / 读不到 / 格式错都必须**拒绝启动**，绝不退回临时自签证书：
        // msgtrans 的 `configure_server_insecure_with_config` 会在每次进程启动现生成
        // 自签证书且只存在内存里，SPKI 每次重启都变——客户端 pin 一个会变的值，
        // 等于一重启就全员断线。宁可起不来，也不能静默退化成不可 pin 的状态。
        let (cert_pem, key_pem) = self.load_server_tls_material()?;

        privchat_gate::Listeners {
            tcp: self.config.tcp_bind_address.to_string(),
            ws: self.config.websocket_bind_address.to_string(),
            quic: self.config.quic_bind_address.to_string(),
            cert: cert_pem,
            key: key_pem,
            limit: self.config.max_connections as usize,
        }
        .build(handler)
        .await
        .map_err(|e| ServerError::Internal(e.to_string()))
    }

    /// 构造 SessionHandler —— msgtrans 2.0 的业务入口。
    ///
    /// 每条连接由自己的 actor 调用它，所以这里的回调天然是 per-session 串行的，
    /// 且邮箱有界：处理慢只会拖慢自己那条连接，而不会像旧的 broadcast bus
    /// 那样在消费者落后时静默丢掉所有人的消息。
    fn build_session_handler(&self) -> PrivchatSessionHandler {
        PrivchatSessionHandler {
            remote: false,
            peers: Default::default(),
            session_tasks: Default::default(),
            stats: self.stats.clone(),
            message_counters: self.message_counters.clone(),
            message_dispatcher: self.message_dispatcher.clone(),
            message_repository: self.message_repository.clone(),
            security_middleware: self.security_middleware.clone(),
            auth_session_manager: self.auth_session_manager.clone(),
            connection_manager: self.connection_manager.clone(),
            handler_limiter: self.handler_limiter.clone(),
            subscribe_manager: self.subscribe_manager.clone(),
            presence_service: self.presence_service.clone(),
            qr_login_publisher: self.qr_login_publisher.clone(),
        }
    }

    // Scoped to the serving coordinator. Dropping the serve loop cancels the
    // scan, and Logic still fences every individual mutation.
    async fn run_approval_expiry(&self) -> Result<(), ServerError> {
        let mut delay = Duration::from_secs(1);
        loop {
            tokio::time::sleep(delay).await;
            if self.msg_directory.as_ref().is_some_and(|v| !v.serving_confirmed()) {
                delay = Duration::from_secs(1);
                continue;
            }
            delay = match self.approval_service.cleanup_expired_requests().await {
                Ok(128) => Duration::from_secs(1),
                Ok(_) => Duration::from_secs(60),
                Err(e) => {
                    warn!("approval expiry scan failed: {e}");
                    Duration::from_secs(30)
                }
            };
        }
    }

    async fn run_login_notices(&self) -> Result<(), ServerError> {
        use crate::handler::connect_message_handler::ConnectMessageHandler;
        use privchat_protocol::protocol::DeviceType;
        if !self.config.system_message.enabled || !self.login_log_repository.queues_notices() {
            return std::future::pending().await;
        }
        let mut failed = false;
        loop {
            let mut delay = Duration::from_secs(1);
            match self.login_log_repository.pending_notices().await {
                Ok(rows) => {
                    failed = false;
                    if rows.len() == 16 {
                        delay = Duration::from_millis(10);
                    }
                    for row in rows {
                        let result = async {
                            let at = Box::pin(ConnectMessageHandler::send_login_notice_message_bg(
                                row.user_id as u64,
                                DeviceType::from_str(&row.device_type),
                                Some(row.log_id),
                                self.channel_service.clone(),
                                self.message_service.clone(),
                            )).await?;
                            self.login_log_repository.mark_notification_sent(row.log_id, "system", at).await
                        }.await;
                        if result.is_err() {
                            warn!(log_id = row.log_id, "login notice pending retry");
                        }
                    }
                }
                Err(_) => {
                    if !failed {
                        warn!("login notice queue unavailable");
                    }
                    failed = true;
                }
            }
            tokio::time::sleep(delay).await;
        }
    }

    /// 启动后台任务
    async fn start_background_tasks(&self) {
        info!("🔄 启动后台任务...");

        // 启动统计更新任务
        self.start_stats_updater().await;

        // 启动在线状态清理任务
        self.start_presence_timeout_sweeper().await;

        // 分片上传会话 24 小时扫描（RESUMABLE_UPLOAD_SPEC §4）：只删过期且能拿到锁的目录。
        {
            let file_service = self.file_service.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
                loop {
                    tick.tick().await;
                    let root = match file_service.upload_session_root() {
                        Ok(r) => r,
                        Err(e) => {
                            warn!("⚠️ 分片上传扫描：取不到会话根目录: {e}");
                            continue;
                        }
                    };
                    let removed = tokio::task::spawn_blocking(move || {
                        crate::service::chunked_upload::sweep_expired(&root)
                    })
                    .await
                    .unwrap_or(0);
                    if removed > 0 {
                        info!("🧹 分片上传扫描：清理过期会话 {removed} 个");
                    }
                    // 🔴 S3 分支（第十五轮评审 P0）：过期 S3 会话必须先完成
                    // abort / HEAD / 归属核验 / 条件删除才能删目录，绝不先丢恢复信息。
                    // 后端/探测取自 FileService 的真实接线（第十六轮评审 P0：默认源
                    // 开启 direct_upload 时是生产实现；未开启时为 None，保留目录记日志）。
                    let root = match file_service.upload_session_root() {
                        Ok(r) => r,
                        Err(e) => {
                            warn!("⚠️ S3 会话扫描：取不到会话根目录: {e}");
                            continue;
                        }
                    };
                    let wiring = file_service.s3_direct();
                    let removed_s3 = crate::service::chunked_upload::sweep_expired_s3(
                        &root,
                        wiring.as_ref().map(|w| &w.backend),
                        wiring.as_ref().map(|w| &w.probe),
                        file_service.as_ref(),
                    )
                    .await;
                    if removed_s3 > 0 {
                        info!("🧹 S3 会话扫描：清理过期会话 {removed_s3} 个");
                    }
                }
            });
        }

        // 启动缓存统计任务
        self.start_cache_stats_reporter().await;

        // 🔐 启动安全系统清理任务
        self.start_security_cleaner().await;

        // 🛡️ 启动未认证连接 watchdog（SESSION_LIFECYCLE_SPEC §5）
        self.start_unauth_session_watchdog().await;

        info!("✅ 后台任务启动完成");
    }

    /// 启动 unauth connecting session watchdog（spec SESSION_LIFECYCLE_SPEC §5）。
    ///
    /// transport 建立后 N 秒内必须完成 Authenticate（state 转 `Authenticated`），
    /// 否则 watchdog 主动 `cleanup_stale_connecting()` 释放 transport + Index B。
    /// `config.unauth_session_timeout_secs == 0` → 不启动该 task（开发调试用）。
    async fn start_unauth_session_watchdog(&self) {
        let timeout_secs = self.config.unauth_session_timeout_secs;
        let interval_secs = self.config.unauth_cleanup_interval_secs;
        if timeout_secs == 0 {
            info!("🛡️ 未认证连接 watchdog: disabled (unauth_session_timeout_secs=0)");
            return;
        }
        if interval_secs == 0 {
            warn!("🛡️ 未认证连接 watchdog: unauth_cleanup_interval_secs=0 不合法，回退到 30s");
        }
        let actual_interval = if interval_secs == 0 {
            30
        } else {
            interval_secs
        };
        info!(
            "🛡️ 启动未认证连接 watchdog: timeout={}s interval={}s",
            timeout_secs, actual_interval
        );
        let connection_manager = self.connection_manager.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(actual_interval));
            // 跳过第一次立即 tick，让 server 完成启动后再开始扫描
            interval.tick().await;
            loop {
                interval.tick().await;
                let _ = connection_manager
                    .cleanup_stale_connecting(timeout_secs)
                    .await;
            }
        });
    }

    /// 启动统计更新任务
    async fn start_stats_updater(&self) {
        let stats = self.stats.clone();
        let message_counters = self.message_counters.clone();
        let auth_session_manager = self.auth_session_manager.clone();
        let handler_limiter = self.handler_limiter.clone();
        let event_bus = self.event_bus.clone();
        let redis_client = self.redis_client.clone();
        let database = self.database.clone();
        let offline_worker = self.offline_worker.clone();
        let connection_manager = self.connection_manager.clone();
        // P1-00：进程内大 map 水位 + room 订阅规模采样源
        let channel_service_metrics = self.channel_service.clone();
        let subscribe_manager_metrics = self.subscribe_manager.clone();
        // P1-15：内存消息历史（水位 + 有界逐出）
        let message_history_metrics = self.message_history_service.clone();

        // 扫码登录 scene 到期扫描（spec QR_API §5）：每 5 秒推一次 expired
        // 给仍然在线的 unauth 连接，并解绑 publisher。比 lazy 检查更及时。
        let qr_login_service_tick = self.qr_login_service.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            loop {
                interval.tick().await;
                qr_login_service_tick.tick_expired().await;
            }
        });

        // P1-18: use the same writer authority as the message path.
        let retention = if crate::regional::enabled() {
            self.channel_service.moderation.get().cloned().map(|view| (view, true))
        } else {
            self.message_repository.commit_view.get().cloned().map(|view| (view, false))
        };
        tokio::spawn(privchat_logic::message_retention::run(
            self.database.pool().clone(), retention,
        ));

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            loop {
                interval.tick().await;

                let active = auth_session_manager.session_count().await as u64;
                let stats_guard = {
                    let mut snapshot = stats.write().await;
                    message_counters.snapshot(&mut snapshot);
                    snapshot.active_sessions = active;
                    snapshot.uptime_seconds += 60;
                    snapshot.clone()
                };

                // Handler 限流指标上报
                let inflight = handler_limiter.inflight();
                let rejected = handler_limiter.rejected_total();
                crate::infra::metrics::record_handler_inflight(inflight);
                crate::infra::metrics::record_handler_rejected(rejected);

                // EventBus lagged 指标上报
                let lagged = event_bus.lagged_total();
                crate::infra::metrics::record_event_bus_lagged(lagged);

                // Redis 连接池指标上报
                if let Some(ref redis) = redis_client {
                    let state = redis.pool_state();
                    let active = state.connections - state.idle_connections;
                    crate::infra::metrics::record_redis_pool(active, state.idle_connections);
                }

                // 数据库连接池指标上报
                let db_pool = database.pool();
                let db_size = db_pool.size();
                let db_idle = db_pool.num_idle() as u32;
                let db_active = db_size - db_idle;
                crate::infra::metrics::record_db_pool(db_active, db_idle);

                // 离线队列指标上报
                let queue_depth = offline_worker.queue_depth();
                let try_send_fail = offline_worker.try_send_fail_total();
                let fallback = offline_worker.fallback_total();
                crate::infra::metrics::record_offline_queue_depth(queue_depth);
                crate::infra::metrics::record_offline_try_send_fail(try_send_fail);
                crate::infra::metrics::record_offline_fallback(fallback);

                // ConnectionManager 在线态 Gauge 上报（spec §1 真源快照）
                let online_users = connection_manager.online_users_count() as u64;
                let online_sessions = connection_manager.online_sessions_count() as u64;
                crate::infra::metrics::record_online_users(online_users);
                crate::infra::metrics::record_online_sessions(online_sessions);

                // P1-00/P1-15：进程内大 map 水位 + room 订阅规模。
                let (ch_map, uch_map, direct_idx, last_msg_cache) =
                    channel_service_metrics.memory_cache_entries().await;
                crate::infra::metrics::record_memory_map_entries("channels", ch_map);
                crate::infra::metrics::record_memory_map_entries("user_channels", uch_map);
                crate::infra::metrics::record_memory_map_entries(
                    "direct_channel_index",
                    direct_idx,
                );
                crate::infra::metrics::record_memory_map_entries(
                    "last_message_cache",
                    last_msg_cache,
                );
                crate::infra::metrics::record_room_subscribers(
                    subscribe_manager_metrics.get_channel_count(),
                    subscribe_manager_metrics.get_total_session_count(),
                );

                // P1-15：内存消息历史 —— 水位 + 有界逐出（cache 语义，读路径回源 DB）。
                let (hist_channels, hist_messages) = message_history_metrics.memory_entries();
                crate::infra::metrics::record_memory_map_entries("history_channels", hist_channels);
                crate::infra::metrics::record_memory_map_entries("history_messages", hist_messages);
                let evicted = message_history_metrics.evict_stale_channels(
                    crate::service::MessageHistoryService::DEFAULT_MAX_CHANNELS,
                );
                if evicted > 0 {
                    info!(
                        "🧹 内存消息历史逐出 {} 个最久未活跃 channel（cap={}）",
                        evicted,
                        crate::service::MessageHistoryService::DEFAULT_MAX_CHANNELS
                    );
                }

                // P1-15：channels / last_message_cache 有界逐出（hydration 已经
                // P1-16 验证完整，被逐出的条目由读路径按需回源重建）。
                const CHANNELS_CACHE_CAP: usize = 50_000;
                const LAST_MSG_CACHE_CAP: usize = 50_000;
                let (ev_ch, ev_prev) = channel_service_metrics
                    .evict_stale_memory(CHANNELS_CACHE_CAP, LAST_MSG_CACHE_CAP)
                    .await;
                if ev_ch + ev_prev > 0 {
                    info!(
                        "🧹 channel 内存 cache 逐出: channels={} previews={}（cap={}/{}）",
                        ev_ch, ev_prev, CHANNELS_CACHE_CAP, LAST_MSG_CACHE_CAP
                    );
                }

                // P1-15 水位 warning：cap 之上的告警线（触发说明逐出失灵或索引类
                // map 异常膨胀；user_channels/direct_index 是小条目索引不逐出）。
                const CHANNELS_MAP_WARN: usize = 100_000;
                const USER_CHANNELS_MAP_WARN: usize = 500_000;
                const DIRECT_INDEX_WARN: usize = 200_000;
                const LAST_MSG_CACHE_WARN: usize = 100_000;
                for (name, size, limit) in [
                    ("channels", ch_map, CHANNELS_MAP_WARN),
                    ("user_channels", uch_map, USER_CHANNELS_MAP_WARN),
                    ("direct_channel_index", direct_idx, DIRECT_INDEX_WARN),
                    ("last_message_cache", last_msg_cache, LAST_MSG_CACHE_WARN),
                ] {
                    if size > limit {
                        warn!(
                            "⚠️ 内存 map {} 条目数 {} 超过水位 {}（未有界，见任务板 P1-15 debt）",
                            name, size, limit
                        );
                    }
                }

                let secs = stats_guard.uptime_seconds;
                let days = secs / 86400;
                let hours = (secs % 86400) / 3600;
                let minutes = (secs % 3600) / 60;
                let seconds = secs % 60;
                let uptime_str = if days > 0 {
                    format!("{}天{}小时{}分{}秒", days, hours, minutes, seconds)
                } else if hours > 0 {
                    format!("{}小时{}分{}秒", hours, minutes, seconds)
                } else if minutes > 0 {
                    format!("{}分{}秒", minutes, seconds)
                } else {
                    format!("{}秒", seconds)
                };

                info!(
                    "📊 服务器统计: 在线会话={}, 总连接={}, handler={}/{}, rejected={}, lagged={}, redis_active={}, db_active={}, offline_q={}, 运行={}",
                    stats_guard.active_sessions, stats_guard.total_connections,
                    inflight, handler_limiter.max_inflight(), rejected,
                    lagged,
                    redis_client.as_ref().map(|r| r.pool_state().connections - r.pool_state().idle_connections).unwrap_or(0),
                    db_active,
                    queue_depth,
                    uptime_str
                );
            }
        });
    }

    /// P1-13：presence 心跳超时兜底巡检。
    ///
    /// 旧实现绑在 OnlineStatusManager 的自维护 session 表上——该表在生产路径
    /// 没有任何写入方（写入全是死掉的演示代码），过期列表恒空，等于没有超时
    /// 兜底。收敛后：候选来自 PresenceStateStore 的真实心跳表，逐个向
    /// ConnectionManager（在线唯一权威）校验后才触发 timeout；仍在线的做心跳
    /// 校准回填。逻辑在 PresenceService::sweep_heartbeat_timeouts。
    async fn start_presence_timeout_sweeper(&self) {
        let presence_service = self.presence_service.clone();
        let interval_secs = self.config.cache.online_status.cleanup_interval_secs;
        let threshold_secs = self.config.cache.online_status.offline_timeout_secs as i64;

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(interval_secs));
            loop {
                interval.tick().await;
                let (timed_out, recalibrated) = presence_service
                    .sweep_heartbeat_timeouts(threshold_secs)
                    .await;
                if timed_out + recalibrated > 0 {
                    info!(
                        "🧹 presence 心跳巡检: 超时下线={} 校准回填={}（阈值 {}s）",
                        timed_out, recalibrated, threshold_secs
                    );
                }
            }
        });
    }

    /// 启动缓存统计报告任务
    async fn start_cache_stats_reporter(&self) {
        let cache_manager = self.cache_manager.clone();

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(300)); // 5分钟
            loop {
                interval.tick().await;

                let stats = cache_manager.get_stats().await;
                info!(
                    "💾 缓存统计: L1命中率={:.2}%, L2命中率={:.2}%, 总请求={}",
                    stats.l1_hit_rate * 100.0,
                    stats.l2_hit_rate * 100.0,
                    stats.total_requests
                );
            }
        });

        // 🔐 9. 启动认证会话清理任务
        let auth_session_manager_clone = self.auth_session_manager.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(3600)); // 每小时
            loop {
                interval.tick().await;

                let cleaned = auth_session_manager_clone.cleanup_expired_sessions().await;
                info!("🔐 认证会话清理完成: 清理了 {} 个过期会话", cleaned);
            }
        });
        info!("✅ 认证会话清理任务已启动");
    }

    /// 启动安全系统清理任务
    async fn start_security_cleaner(&self) {
        let security_service = self.security_service.clone();

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(3600)); // 每小时
            loop {
                interval.tick().await;

                security_service.cleanup_expired_data().await;
                info!("🔐 安全系统清理完成");
            }
        });
        info!("✅ 安全系统清理任务已启动");
    }

    /// 获取服务器统计信息
    pub async fn get_stats(&self) -> ServerStats {
        let mut stats = self.stats.read().await.clone();
        self.message_counters.snapshot(&mut stats);
        stats
    }

    /// 停止服务器
    pub async fn stop(&mut self) -> Result<(), ServerError> {
        info!("🛑 停止聊天服务器...");
        info!("✅ 聊天服务器已停止");
        Ok(())
    }

    /// 启动 HTTP 服务（文件服务 + 管理 API 分端口）
    async fn start_http_server(&self) -> Result<(), ServerError> {
        // 初始化 Prometheus 指标（供 GET /metrics 暴露）
        if crate::infra::metrics::init().is_err() {
            // 已初始化或重复调用，忽略
        } else {
            info!("📊 Prometheus 指标已启用，GET /metrics 可用");
            // G10 soak 需要：每 5s 采一次 tokio 存活 task 数写入 gauge。
            crate::infra::metrics::spawn_tokio_task_sampler(5);

            let redis = self.redis_client.clone();
            let files = self.file_service.clone();
            let messages = self.message_repository.clone();
            tokio::spawn(async move {
                use crate::infra::metrics::{observe_dependency, sample_dispatch_backlog};
                let mut interval = tokio::time::interval(Duration::from_secs(15));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    tokio::join!(
                        async {
                            if let Some(redis) = &redis {
                                observe_dependency("redis", redis.probe()).await;
                            }
                        },
                        async {
                            if files.default_source_is_s3() {
                                observe_dependency("object_storage", files.probe_default_object_store()).await;
                            }
                        },
                        sample_dispatch_backlog(&messages),
                    );
                }
            });
        }

        // ---- 文件服务（对外） ----
        let file_server = crate::http::FileHttpServer::new(
            self.file_service.clone(),
            self.upload_token_service.clone(),
            Some(self.unified_token_service.clone()),
            self.config.http_file_server_port,
            self.config.http_file_server_host.clone(),
            self.config.attachment_keys.clone(),
        );

        // P1-11：bind 在启动路径 fail-fast（端口占用/权限问题阻断启动，不再带着
        // 残废的上传/下载面板“正常”运行）；serve 意外退出由 supervisor 退避重启自愈。
        let file_listener = file_server.bind().await.map_err(|e| {
            crate::error::ServerError::Internal(format!(
                "HTTP 文件服务器 bind 失败（端口 {}）: {}",
                self.config.http_file_server_port, e
            ))
        })?;
        tokio::spawn(async move {
            let mut listener = Some(file_listener);
            loop {
                let l = match listener.take() {
                    Some(l) => l,
                    None => match file_server.bind().await {
                        Ok(l) => l,
                        Err(e) => {
                            error!("❌ HTTP 文件服务器重新 bind 失败: {}，5s 后重试", e);
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                            continue;
                        }
                    },
                };
                match file_server.serve(l).await {
                    Ok(()) => warn!("⚠️ HTTP 文件服务器 serve 返回（异常），5s 后重启"),
                    Err(e) => error!("❌ HTTP 文件服务器意外退出: {}，5s 后重启", e),
                }
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        });

        info!(
            "✅ HTTP 文件服务器已启动（端口 {}，bind fail-fast + supervisor）",
            self.config.http_file_server_port
        );

        // ---- 管理 API（仅内网） ----
        let service_key_manager = Arc::new(crate::auth::ServiceKeyManager::new_master_key(
            self.config.service_master_key.clone(),
        ));

        let admin_server = crate::http::AdminHttpServer::new(
            service_key_manager,
            self.token_issue_service.clone(),
            self.user_repository.clone(),
            self.login_log_repository.clone(),
            self.device_manager_db.clone(),
            self.message_repository.clone(),
            self.channel_service.clone(),
            self.friend_service.clone(),
            self.connection_manager.clone(),
            self.security_service.clone(),
            self.subscribe_manager.clone(),
            self.room_history_service.clone(),
            self.message_service.clone(),
            self.user_service.clone(),
            self.qr_login_service.clone(),
            self.qr_login_publisher.clone(),
            self.unified_token_service.clone(),
            self.config.room_ticket.clone().map(Arc::new),
            self.privacy_service.clone(),
            self.cache_manager.clone(),
            self.config.account.mode,
            self.room_access.clone(),
            self.config.call.clone(),
            self.config.admin_api_host.clone(),
            self.config.admin_api_port,
        );

        // P1-11：同上——bind fail-fast + supervisor 自愈。
        let admin_listener = admin_server.bind().await.map_err(|e| {
            crate::error::ServerError::Internal(format!(
                "管理 API 服务器 bind 失败（端口 {}）: {}",
                self.config.admin_api_port, e
            ))
        })?;
        tokio::spawn(async move {
            let mut listener = Some(admin_listener);
            loop {
                let l = match listener.take() {
                    Some(l) => l,
                    None => match admin_server.bind().await {
                        Ok(l) => l,
                        Err(e) => {
                            error!("❌ 管理 API 服务器重新 bind 失败: {}，5s 后重试", e);
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                            continue;
                        }
                    },
                };
                match admin_server.serve(l).await {
                    Ok(()) => warn!("⚠️ 管理 API 服务器 serve 返回（异常），5s 后重启"),
                    Err(e) => error!("❌ 管理 API 服务器意外退出: {}，5s 后重启", e),
                }
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        });

        info!(
            "✅ 管理 API 服务器已启动（端口 {}，bind fail-fast + supervisor）",
            self.config.admin_api_port
        );

        Ok(())
    }
}

/// 连接会话处理器 —— msgtrans `SessionHandler` 的实现。
///
/// 取代了原先基于 `subscribe_events()` 的全局事件循环。每条连接由自己的
/// actor 驱动这些回调，因此 `on_connected` 一定先于该连接的任何
/// `on_message`，`on_disconnected` 恰好触发一次。
pub struct PrivchatSessionHandler {
    remote: bool,
    peers: dashmap::DashMap<msgtrans::SessionId, msgtrans::ConnectionInfo>,
    session_tasks: crate::infra::session_tasks::SessionTasks,
    stats: Arc<tokio::sync::RwLock<ServerStats>>,
    message_counters: Arc<MessageCounters>,
    message_dispatcher: Arc<MessageDispatcher>,
    message_repository: Arc<PgMessageRepository>,
    security_middleware: Arc<crate::middleware::SecurityMiddleware>,
    auth_session_manager: Arc<crate::infra::SessionManager>,
    connection_manager: Arc<crate::infra::ConnectionManager>,
    handler_limiter: crate::infra::handler_limiter::HandlerLimiter,
    subscribe_manager: Arc<crate::infra::SubscribeManager>,
    presence_service: Arc<crate::service::PresenceService>,
    qr_login_publisher: Arc<crate::service::QrLoginPublisher>,
}

fn binding_from(
    info: &crate::infra::session_manager::SessionInfo,
    id: msgtrans::SessionId,
) -> Option<privchat_internal::Binding> {
    Some(privchat_internal::Binding {
        generation: id.as_u64(),
        user: info.user_id.parse().ok()?,
        device: info.device_id.clone(),
        epoch: info.jwt_claims.session_version.try_into().ok()?,
    })
}
impl PrivchatSessionHandler {
    async fn binding(&self, id: msgtrans::SessionId) -> Option<privchat_internal::Binding> {
        self.auth_session_manager
            .inspect_session(&id, |info| binding_from(info, id))
            .await
            .flatten()
    }
    /// 入站包统一处理：msgtrans 2.0 把请求路由到 on_request(带 Responder 回响应)、
    /// 单向消息路由到 on_message(无响应)；1.x 时都进 on_message。此处合并两条路径，
    /// 保留原有分发/限流/日志/统计行为，仅按是否有 responder 决定回不回响应。
    async fn handle_inbound(
        &self,
        session_id: msgtrans::SessionId,
        biz_type: u8,
        msg_data: bytes::Bytes,
        responder: Option<msgtrans::Responder>,
        preflight: Option<link::Preflight>,
        trace_id: uuid::Uuid,
        response_trace: Option<[u8; 16]>,
    ) {
        let Some(connection) = self.peers.get(&session_id).map(|x| x.clone()) else {
            return;
        };
        let direct = connection.current_peer_addr();
        let client = connection.client_addr();
        let peer = client.addr;
        let Some(source) = privchat_internal::link::source_code(client.source) else {
            return;
        };
        let remote = self.remote;
        let auth = self.auth_session_manager.clone();
        let user_id = self.auth_session_manager.get_user_id(&session_id).await;
        let msg_type = MessageType::from(biz_type);
        // Formatting/redaction is lazy: binary payloads must not be copied or
        // JSON-parsed merely because a disabled log statement references them.
        let msg_text = || {
            // Large/binary bodies are summarized without allocation or UTF-8
            // scanning. Only small JSON-shaped input enters the redactor.
            if msg_data.len() <= 4096
                && matches!(
                    msg_data.iter().find(|b| !b.is_ascii_whitespace()),
                    Some(b'{') | Some(b'[')
                )
            {
                if let Ok(text) = std::str::from_utf8(&msg_data) {
                    return sanitize_inbound_payload_for_log(text);
                }
            }
            format!("<{} bytes payload>", msg_data.len())
        };

        if matches!(msg_type, MessageType::PingRequest) {
            if let Some(user_id) = user_id {
                trace!(
                    "📨 收到消息并分发: {}(uid: {}) -> biz_type: {} -> MessageType: {:?} -> \"{}\"",
                    session_id,
                    user_id,
                    biz_type,
                    msg_type,
                    msg_text()
                );
            } else {
                trace!(
                    "📨 收到消息并分发: {} -> biz_type: {} -> MessageType: {:?} -> \"{}\"",
                    session_id,
                    biz_type,
                    msg_type,
                    msg_text()
                );
            }
        } else if let Some(user_id) = user_id {
            info!(
                "📨 收到消息并分发: {}(uid: {}) -> biz_type: {} -> MessageType: {:?} -> \"{}\"",
                session_id,
                user_id,
                biz_type,
                msg_type,
                msg_text()
            );
        } else {
            info!(
                "📨 收到消息并分发: {} -> biz_type: {} -> MessageType: {:?} -> \"{}\"",
                session_id,
                biz_type,
                msg_type,
                msg_text()
            );
        }

        self.message_counters
            .received
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        // Check scope and project the sender from the same revision. Anonymous
        // requests continue through the existing handler whitelist.
        let identity = self.auth_session_manager.inspect_session(&session_id, |info| {
            crate::middleware::auth_middleware::inbound_allowed(Some(info), &msg_type)
                .then(|| (info.user_id.clone(), info.device_id.clone()))
                .ok_or(())
        }).await.transpose();
        let Ok(dispatch_identity) = identity else {
            warn!(
                traceId = %trace_id.simple(),
                "⛔ inbound {:?} outside the token scope: session={}; dropped",
                msg_type, session_id
            );
            return;
        };
        let message_dispatcher = self.message_dispatcher.clone();

        // try_acquire: 非阻塞获取 permit，不阻塞连接层 read loop
        match self.handler_limiter.try_acquire() {
            Ok(permit) => {
                self.session_tasks.spawn(session_id, crate::context::scope_request(trace_id, biz_type, async move {
                    let _permit = permit;
                    let hop = preflight.as_ref().and_then(|check| check.timed_arrival);
                    let submit_view = if let Some(check) = preflight {
                        match check.check(session_id, matches!(msg_type, MessageType::RpcRequest), &msg_data).await {
                            Ok(view) => view,
                            Err(body) => {
                                if let Some(r) = responder {
                                    if let Err(e) = r.respond_with_options(body,privchat_internal::trace_header::reply_options(response_trace)).await {
                                        debug!(error=%e, "regional refusal response expired");
                                    }
                                } else {
                                    check.close(session_id).await;
                                }
                                return;
                            }
                        }
                    } else {
                        None
                    };
                    let mut request_context = crate::context::RequestContext::new(
                        session_id,
                        msg_data,
                        peer,
                    );
                    request_context = request_context
                        .with_attribute("peer_addr".into(), direct.to_string())
                        .with_attribute("address_source".into(), source.to_string())
                        .with_attribute("transport".into(), connection.protocol);
                    if let Some((user, device)) = dispatch_identity {
                        request_context = request_context
                            .with_user_id(user)
                            .with_device_id(device);
                    }

                    let dispatch = message_dispatcher.dispatch(msg_type, request_context);
                    let dispatch = crate::regional::submit_view::dispatch(submit_view, dispatch);
                    match crate::regional::submit_timing::measure_hop(hop, dispatch).await {
                        Ok(Some(response)) => {
                            if let Some(responder) = responder {
                                // msgtrans 2.0 写入确认语义：respond() 返回后
                                // Ok(Written)=字节已写入，Ok(AlreadyHandled)=请求已被
                                // 应答过（重复/过期），Err=真实写入失败。过去 `let _`
                                // 丢弃了写失败信号，客户端收不到响应也无从观测。
                                let response: bytes::Bytes = response.into();
                                let response = if remote {
                                    let binding = auth.inspect_session(&session_id, |info| binding_from(info, session_id))
                                        .await.flatten();
                                    let Ok(data) = privchat_internal::response(&binding, response) else {
                                        return;
                                    };
                                    data
                                } else {
                                    response
                                };
                                match responder.respond_with_options(response,privchat_internal::trace_header::reply_options(response_trace)).await {
                                    Ok(msgtrans::RespondOutcome::Written) => {}
                                    Ok(msgtrans::RespondOutcome::AlreadyHandled) => {
                                        debug!(
                                            "↩️ 响应被幂等跳过(已应答/过期): {} (biz_type: {}, MessageType: {:?})",
                                            session_id, biz_type, msg_type
                                        );
                                    }
                                    // RespondOutcome 是 #[non_exhaustive]：未来新增
                                    // 的成功语义按「已写入」保守处理，不当作失败。
                                    Ok(_) => {}
                                    Err(e) => {
                                        warn!(
                                            "⚠️ 响应写入失败: {} (biz_type: {}, MessageType: {:?}) - {}",
                                            session_id, biz_type, msg_type, e
                                        );
                                    }
                                }
                            }
                            if matches!(msg_type, MessageType::PingRequest) {
                                trace!(
                                    "✅ 消息分发器响应已发送: {} (biz_type: {}, MessageType: {:?})",
                                    session_id,
                                    biz_type,
                                    msg_type
                                );
                            } else {
                                debug!(
                                    "✅ 消息分发器响应已发送: {} (biz_type: {}, MessageType: {:?})",
                                    session_id, biz_type, msg_type
                                );
                            }
                        }
                        Ok(None) => {
                            debug!(
                                "消息分发器无响应: {} (biz_type: {}, MessageType: {:?})",
                                session_id, biz_type, msg_type
                            );
                        }
                        Err(e) => {
                            error!(traceId = %trace_id.simple(), "❌ 消息分发器处理失败: {:?} - {}", msg_type, e);
                        }
                    }
                }));
            }
            Err(_) => {
                // 限流触发：handler 并发已满。有 responder 才回 SERVER_BUSY。
                if let Some(responder) = responder {
                    let overload_response = ErrorResponseBuilder::build(
                        session_id,
                        "SERVER_BUSY",
                        "server handler is overloaded, please retry later",
                    );
                    let overload_response: bytes::Bytes = overload_response.into();
                    let overload_response = if remote {
                        let Ok(data) = privchat_internal::response(
                            &self.binding(session_id).await,
                            overload_response,
                        ) else {
                            return;
                        };
                        data
                    } else {
                        overload_response
                    };
                    if let Err(e) = responder
                        .respond_with_options(
                            overload_response,
                            privchat_internal::trace_header::reply_options(response_trace),
                        )
                        .await
                    {
                        warn!(
                            "⚠️ SERVER_BUSY 响应写入失败: session={}, biz_type={} - {}",
                            session_id, biz_type, e
                        );
                    }
                }
                warn!(
                    traceId = %trace_id.simple(),
                    "🚫 Handler 限流触发，已返回 SERVER_BUSY: session={}, biz_type={}",
                    session_id, biz_type
                );
            }
        }
    }
}

#[async_trait::async_trait]
impl msgtrans::SessionHandler for PrivchatSessionHandler {
    async fn on_connected(&self, session_id: msgtrans::SessionId, info: msgtrans::ConnectionInfo) {
        // server 侧连接建立处理耗时（G8 归因，不含 transport 握手）：
        // 守卫覆盖安全拒绝与正常结束两条路径。
        let _connect_timer = crate::infra::metrics::DurationRecorder::new(
            crate::infra::metrics::record_connection_established_handling,
        );
        info!("🔗 新连接建立: {} ({})", session_id, info.peer_addr);
        self.peers.insert(session_id, info.clone());
        self.session_tasks.open(session_id);
        self.connection_manager.register_connecting(session_id);

        // 🔐 安全检查：IP 连接层防护
        let peer_ip = info.client_addr().addr.ip()
            .to_string();
        if let Err(e) = self.security_middleware.check_connection(&peer_ip).await {
            warn!("🚫 连接被安全系统拒绝: {} - {:?}", peer_ip, e);
            self.connection_manager
                .force_close_session(session_id)
                .await;
            return;
        }

        // 更新统计信息
        {
            let mut stats = self.stats.write().await;
            stats.total_connections += 1;
            stats.active_sessions += 1;
        }
        // 欢迎消息改为认证成功后以 PushMessageRequest 发送（见 ConnectMessageHandler），保证客户端落库
    }

    async fn on_message(
        &self,
        session_id: msgtrans::SessionId,
        packet: msgtrans::Packet,
        _sender: msgtrans::SessionSender,
    ) {
        // msgtrans also delivers unmatched responses here after cancellation.
        // A late receipt must never be dispatched as a new one-way frame.
        if packet.packet_type() != msgtrans::PacketType::OneWay {
            return;
        }
        // 单向消息(msgtrans 2.0)：客户端 RPC 走 request→on_request，这里只兜真正的
        // one-way 入站，照常分发但没有回响应的通道。
        self.handle_inbound(
            session_id,
            packet.biz_type(),
            packet.payload().clone(),
            None,
            None,
            uuid::Uuid::new_v4(),
            None,
        )
        .await;
    }

    async fn on_request(
        &self,
        session_id: msgtrans::SessionId,
        request: msgtrans::Packet,
        responder: msgtrans::Responder,
    ) {
        // 请求(msgtrans 2.0)：分发后经请求作用域的 Responder 回响应（biz_type/message_id
        // 由 Responder 内部携带，不再手工传）。
        self.handle_inbound(
            session_id,
            request.biz_type(),
            request.payload().clone(),
            Some(responder),
            None,
            uuid::Uuid::new_v4(),
            None,
        )
        .await;
    }

    async fn on_message_sent(&self, session_id: msgtrans::SessionId, message_id: u32) {
        trace!("📤 消息已发送: {} -> {}", session_id, message_id);

        // 更新统计信息
        self.message_counters
            .sent
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    async fn on_disconnected(
        &self,
        session_id: msgtrans::SessionId,
        reason: msgtrans::CloseReason,
    ) {
        self.peers.remove(&session_id);
        self.session_tasks.drain(session_id).await;

        info!("🔌 连接关闭: {} (原因: {:?})", session_id, reason);

        // 更新统计信息
        {
            let mut stats = self.stats.write().await;
            stats.active_sessions = stats.active_sessions.saturating_sub(1);
        }

        // 清理认证会话
        self.auth_session_manager.unbind_session(&session_id).await;

        // 清理 QR 登录 publisher binding（spec QR_API §5）
        if let Some(scene_id) = self.qr_login_publisher.unbind_by_session(&session_id) {
            info!(
                "🪪 QR Login: 连接关闭释放 scene_id={} (session={})",
                scene_id, session_id
            );
        }

        // 清理频道订阅（防止幽灵 session 堆积）
        let left_channels = self.subscribe_manager.on_session_disconnect(&session_id);
        if !left_channels.is_empty() {
            info!(
                "📡 连接关闭: session {} 离开频道 {:?}",
                session_id, left_channels
            );
        }

        // 清理 ConnectionManager —— spec §1 唯一在线态真源
        match self
            .connection_manager
            .unregister_connection(session_id)
            .await
        {
            Ok(Some((user_id, device_id))) => {
                if let Err(e) = self
                    .presence_service
                    .on_device_disconnected(user_id, &device_id)
                    .await
                {
                    warn!(
                        "⚠️ 连接关闭后更新 Presence 下线失败: user_id={}, error={}",
                        user_id, e
                    );
                }
            }
            Ok(None) => {}
            Err(e) => {
                warn!("⚠️ 连接关闭后清理 ConnectionManager 失败: {}", e);
            }
        }
    }

    async fn on_error(&self, session_id: msgtrans::SessionId, error: msgtrans::TransportError) {
        warn!("⚠️ 传输错误: {:?} (会话: {})", error, session_id);
    }
}

/// [`PrivchatServer::load_server_tls_material`] 的实现，抽成自由函数以便单测。
pub(crate) fn load_tls_material(
    cert_path: Option<&str>,
    key_path: Option<&str>,
) -> Result<(String, String), ServerError> {
    let cert_path = cert_path.ok_or_else(|| {
        ServerError::Internal(
            "未配置 [gateway.tls].cert：服务端必须使用落盘的长期证书，\
             否则 SPKI 每次重启都变、客户端无法 pinning。生成方式见 \
             scripts/gen-server-tls.sh"
                .to_string(),
        )
    })?;
    let key_path = key_path.ok_or_else(|| {
        ServerError::Internal("未配置 [gateway.tls].key：证书与私钥必须成对配置".to_string())
    })?;

    let cert_pem = std::fs::read_to_string(cert_path)
        .map_err(|e| ServerError::Internal(format!("读取 TLS 证书失败 ({cert_path}): {e}")))?;
    let key_pem = std::fs::read_to_string(key_path)
        .map_err(|e| ServerError::Internal(format!("读取 TLS 私钥失败 ({key_path}): {e}")))?;

    // 空文件在 msgtrans 里是 "用自签证书" 的历史写法（server_config.rs:363 把空串
    // 过滤成 None），会静默退化成每次重启都变的临时证书——必须挡在这里。
    if cert_pem.trim().is_empty() {
        return Err(ServerError::Internal(format!(
            "TLS 证书文件为空: {cert_path}"
        )));
    }
    if key_pem.trim().is_empty() {
        return Err(ServerError::Internal(format!(
            "TLS 私钥文件为空: {key_path}"
        )));
    }
    // 真解析 + 真配对：字符串里有没有 "BEGIN CERTIFICATE" 证明不了证书能解析、
    // 更证明不了私钥与证书是一对。msgtrans 内部用 rustls 的 with_single_cert 做校验，
    // 私钥不匹配会在这里就报错，而不是等到 listener 绑定时才炸。
    msgtrans::validate_server_tls_material(&cert_pem, &key_pem).map_err(|e| {
        ServerError::Internal(format!(
            "TLS 证书/私钥无效 (cert={cert_path}, key={key_path}): {e}"
        ))
    })?;

    // 私钥权限必须闭环：`chmod 600` 只是脚本里的一次性动作，部署时用 sudo 生成、
    // 或 scp 过去、或改过属主，都可能变成 group/world 可读。同机其他账号能读到
    // 私钥，SPKI pinning 就失去意义——拒绝启动，不要只打 warning。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(key_path)
            .map_err(|e| ServerError::Internal(format!("读取私钥属性失败 ({key_path}): {e}")))?
            .permissions()
            .mode()
            & 0o777;
        if mode & 0o077 != 0 {
            return Err(ServerError::Internal(format!(
                "TLS 私钥权限过宽 ({key_path}: {mode:04o})，group/world 可读。\
                 执行: chown privchat:privchat {key_path} && chmod 600 {key_path}"
            )));
        }
    }

    info!("🔐 服务端 TLS 证书: {}", cert_path);
    Ok((cert_pem, key_pem))
}

#[cfg(test)]
mod tls_material_tests {
    use super::load_tls_material;

    /// 生成一对**真实**的自签证书与私钥。伪 PEM 只能验证字符串检查，
    /// 证明不了能解析、更证明不了私钥与证书配对。
    fn real_pair(cn: &str) -> (String, String) {
        let key = rcgen::KeyPair::generate().expect("keypair");
        let cert = rcgen::CertificateParams::new(vec![cn.to_string()])
            .expect("params")
            .self_signed(&key)
            .expect("self-signed");
        (cert.pem(), key.serialize_pem())
    }

    fn fixture(cert: &str, key: &str, key_mode: u32) -> (tempfile::TempDir, String, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cp = dir.path().join("server.crt");
        let kp = dir.path().join("server.key");
        std::fs::write(&cp, cert).unwrap();
        std::fs::write(&kp, key).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&kp, std::fs::Permissions::from_mode(key_mode)).unwrap();
        }
        let _ = key_mode;
        (
            dir,
            cp.to_string_lossy().into_owned(),
            kp.to_string_lossy().into_owned(),
        )
    }

    #[test]
    fn real_pair_loads() {
        let (c_pem, k_pem) = real_pair("127.0.0.1");
        let (_d, c, k) = fixture(&c_pem, &k_pem, 0o600);
        let (cert, key) = load_tls_material(Some(&c), Some(&k)).expect("valid pair must load");
        assert!(cert.contains("BEGIN CERTIFICATE"));
        assert!(key.contains("PRIVATE KEY"));
    }

    /// 私钥与证书不配对：字符串检查完全看不出来，必须靠真校验挡住。
    #[test]
    fn mismatched_key_is_rejected() {
        let (c_pem, _) = real_pair("127.0.0.1");
        let (_, other_key) = real_pair("127.0.0.1");
        let (_d, c, k) = fixture(&c_pem, &other_key, 0o600);
        let err = load_tls_material(Some(&c), Some(&k)).expect_err("mismatched key must fail");
        assert!(format!("{err:?}").contains("TLS 证书/私钥无效"));
    }

    #[test]
    fn garbage_cert_is_rejected() {
        let (_, k_pem) = real_pair("127.0.0.1");
        let (_d, c, k) = fixture(
            "-----BEGIN CERTIFICATE-----\nnope\n-----END CERTIFICATE-----\n",
            &k_pem,
            0o600,
        );
        assert!(load_tls_material(Some(&c), Some(&k)).is_err());
    }

    #[test]
    fn garbage_key_is_rejected() {
        let (c_pem, _) = real_pair("127.0.0.1");
        let (_d, c, k) = fixture(
            &c_pem,
            "-----BEGIN PRIVATE KEY-----\nnope\n-----END PRIVATE KEY-----\n",
            0o600,
        );
        assert!(load_tls_material(Some(&c), Some(&k)).is_err());
    }

    #[test]
    fn missing_cert_config_is_rejected() {
        let (c_pem, k_pem) = real_pair("127.0.0.1");
        let (_d, _c, k) = fixture(&c_pem, &k_pem, 0o600);
        assert!(load_tls_material(None, Some(&k)).is_err());
    }

    #[test]
    fn missing_key_config_is_rejected() {
        let (c_pem, k_pem) = real_pair("127.0.0.1");
        let (_d, c, _k) = fixture(&c_pem, &k_pem, 0o600);
        assert!(load_tls_material(Some(&c), None).is_err());
    }

    #[test]
    fn nonexistent_file_is_rejected() {
        let (c_pem, k_pem) = real_pair("127.0.0.1");
        let (_d, _c, k) = fixture(&c_pem, &k_pem, 0o600);
        assert!(load_tls_material(Some("/nonexistent/server.crt"), Some(&k)).is_err());
    }

    /// 空文件在 msgtrans 里是「用自签证书」的历史写法，会静默退化成每次重启都变的
    /// 临时证书——必须挡住，否则 pinning 形同虚设。
    #[test]
    fn empty_cert_is_rejected() {
        let (_, k_pem) = real_pair("127.0.0.1");
        let (_d, c, k) = fixture("   \n", &k_pem, 0o600);
        assert!(load_tls_material(Some(&c), Some(&k)).is_err());
    }

    #[test]
    fn empty_key_is_rejected() {
        let (c_pem, _) = real_pair("127.0.0.1");
        let (_d, c, k) = fixture(&c_pem, "", 0o600);
        assert!(load_tls_material(Some(&c), Some(&k)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn group_or_world_readable_key_is_rejected() {
        let (c_pem, k_pem) = real_pair("127.0.0.1");
        for mode in [0o640, 0o644, 0o604, 0o660] {
            let (_d, c, k) = fixture(&c_pem, &k_pem, mode);
            let err = load_tls_material(Some(&c), Some(&k))
                .expect_err(&format!("mode {mode:o} must be rejected"));
            assert!(format!("{err:?}").contains("权限过宽"));
        }
    }

    /// 私钥内容绝不能出现在错误信息里（错误会进日志）。
    #[cfg(unix)]
    #[test]
    fn error_message_never_leaks_key_material() {
        let (c_pem, k_pem) = real_pair("127.0.0.1");
        let secret_line = k_pem.lines().nth(1).unwrap().to_string();
        let (_d, c, k) = fixture(&c_pem, &k_pem, 0o644);
        let rendered = format!("{:?}", load_tls_material(Some(&c), Some(&k)).unwrap_err());
        assert!(!rendered.contains(&secret_line));
        assert!(!rendered.contains("BEGIN PRIVATE KEY"));
    }

    /// 同一份落盘证书重复加载必须得到完全相同的内容——这正是 SPKI 跨重启稳定、
    /// 客户端可以 pin 的前提。（对照：msgtrans 的临时自签路径每次都不同。）
    #[test]
    fn material_is_stable_across_reloads() {
        let (c_pem, k_pem) = real_pair("127.0.0.1");
        let (_d, c, k) = fixture(&c_pem, &k_pem, 0o600);
        let first = load_tls_material(Some(&c), Some(&k)).expect("load 1");
        let second = load_tls_material(Some(&c), Some(&k)).expect("load 2");
        assert_eq!(first.0, second.0);
        assert_eq!(first.1, second.1);
    }
}
