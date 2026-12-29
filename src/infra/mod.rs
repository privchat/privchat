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

// Infrastructure layer - 基础设施层
// 负责各种基础服务：缓存、消息路由、离线投递、会话管理等

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU32, Ordering};

static PACKET_ID_COUNTER: AtomicU32 = AtomicU32::new(100_000);

pub fn next_packet_id() -> u32 {
    PACKET_ID_COUNTER.fetch_add(1, Ordering::Relaxed)
}

// TODO: cache 模块依赖 message_router，需要一起集成
// pub mod cache;
pub mod auth_whitelist;
pub mod cache;
pub mod cache_manager;
pub mod cache_manager_simple;
pub mod connection_manager; // ✨ 新增
pub mod cross_node_dispatch;
pub use privchat_logic::database;
pub mod delivery_trace;
pub mod event_bus;
pub mod handler_limiter;
pub mod logger;
pub mod message_router;
pub mod metrics;
pub mod offline_worker;
pub mod presence_manager_with_db;
pub mod presence_tracker;
pub mod redis;
pub mod session_manager;
pub(crate) mod session_tasks;
pub use privchat_logic::single_instance_guard;
pub mod snowflake;
pub mod subscribe_manager; // 频道事件订阅管理
pub mod typing_rate_limiter; // typing 限频器 // ✨ 新增：事件总线
                             // pub mod redis_cache;
                             // pub mod service_protocol;
                             // pub mod service_registry;

// 重新导出主要类型
pub use auth_whitelist::{
    is_anonymous_message_type, is_anonymous_rpc_route, list_anonymous_message_types,
    list_anonymous_rpc_routes,
};
pub use cache::{
    CacheManager as NewCacheManager, L1L2Cache, TwoLevelCache, UserStatusCacheAdapter,
};
pub use cache_manager::{
    CacheManager, CacheStats, CachedChannel, CachedChatMessage, CachedOfflineMessage,
    CachedUserProfile, CachedUserSessions, RedisPool,
};
pub use cache_manager_simple::{
    SimpleBusinessCacheManager, SimpleCache, SimpleCacheConfig, SimpleCacheStore,
    SimpleOfflineMessage, SimpleUserOnlineStatus, SimpleUserSessions,
};
pub use connection_manager::{
    ConnectionManager, DeliveryFailureClassification, DeliveryReport, DeviceConnection,
    FailedSessionDelivery,
}; // ✨ 新增
pub use cross_node_dispatch::{
    CrossNodeDispatchBus, RemoteDispatchOutcome, SessionOwnershipRegistry,
};
pub use event_bus::EventBus;
pub use message_router::{MessageRouter, MessageRouterConfig, RouteResult};
pub use offline_worker::{DeliveryStats, OfflineMessageWorker, OfflineWorkerConfig};
pub use presence_manager_with_db::{
    PresenceConfig as PresenceStateStoreConfig, PresenceManagerWithDb as PresenceStateStore,
    PresenceStats as PresenceStateStoreStats,
};
pub use presence_tracker::PresenceTracker;
pub use session_manager::{SessionInfo, SessionManager}; // ✨ 新增
pub use single_instance_guard::{SingleInstanceGuard, SingleInstanceGuardError};
pub use subscribe_manager::{
    SubscribeManager, MAX_CHANNEL_SUBSCRIBERS_ONLINE, MAX_SUBSCRIPTIONS_PER_SESSION,
};
pub use typing_rate_limiter::TypingRateLimiter;

// 数据库连接管理
pub use database::Database;

// Snowflake ID生成器
pub use snowflake::{next_channel_id, next_message_id};
// pub use logger::setup_logger;
// pub use metrics::Metrics;
// pub use redis::RedisManager;

// 基础类型定义
pub type SessionId = String;
pub type UserId = u64;
pub type DeviceId = String; // 保留UUID字符串

/// 设备状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceStatus {
    Online,
    Offline,
    Away,
    Busy,
}

/// 用户在线状态
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserOnlineStatus {
    pub user_id: u64,
    pub devices: Vec<DeviceSession>,
    pub last_activity_at: u64,
}

impl Default for UserOnlineStatus {
    fn default() -> Self {
        Self {
            user_id: 0,
            devices: Vec::new(),
            last_activity_at: 0,
        }
    }
}

/// 设备会话信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceSession {
    pub session_id: String,
    pub user_id: u64,
    pub device_id: String,
    pub device_type: privchat_protocol::DeviceType,
    pub device_name: String,
    pub client_version: String,
    pub platform: String,
    pub status: DeviceStatus,
    pub connected_at: u64,
    pub last_activity_at: u64,
    pub push_token: Option<String>,
    pub push_enabled: bool,
    pub device_metadata: Option<serde_json::Value>,
    pub connection_properties: Option<serde_json::Value>,
}

/// 离线消息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfflineMessage {
    pub message_id: u64,
    pub user_id: u64,
    pub channel_id: u64,
    pub sender_id: u64,
    pub content: String,
    pub message_type: String,
    pub priority: MessagePriority,
    pub created_at: u64,
    pub retry_count: u32,
    pub max_retry_count: u32,
    pub next_retry_at: u64,
    pub expires_at: u64,
}

/// 消息优先级
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessagePriority {
    Low = 0,
    Normal = 1,
    High = 2,
    Urgent = 3,
}

impl Default for MessagePriority {
    fn default() -> Self {
        Self::Normal
    }
}

/// 用户状态（简化版本）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserStatus {
    Active,
    Inactive,
    Suspended,
    Deleted,
}
