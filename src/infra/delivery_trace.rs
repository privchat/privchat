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

//! 消息投递追踪（DeliveryTrace）
//!
//! 以 server_msg_id 为关联键，记录消息在投递管道中经过的每个节点和终态。
//! 内存存储，按登记顺序淘汰，仅用于可观测性和调试，不参与业务逻辑。
//!
//! 6 个追踪节点：
//! 1. committed  — sync/submit 写入 commit_log 成功
//! 2. fanout     — 在线用户扇出（Redis PUBLISH）
//! 3. push_sent  — 推送通知发送成功
//! 4. push_failed — 推送通知发送失败
//! 5. offline_enqueued — 消息入离线队列
//! 6. catchup_delivered — 离线补推送达

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::debug;

const MAX_NODES: usize = 32;
const MAX_DETAIL_BYTES: usize = 256;

/// 投递终态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceTerminalState {
    /// 已投递（至少一个接收端确认）
    Delivered,
    /// 投递失败（所有尝试均失败）
    Failed,
    /// 已取消（消息撤销导致）
    Cancelled,
    /// 超时（超过 TTL 未投递）
    TimedOut,
}

/// 单个追踪节点
#[derive(Debug, Clone)]
pub struct TraceNode {
    /// 节点名称
    pub stage: &'static str,
    /// 时间戳（毫秒）
    pub timestamp_ms: i64,
    /// 附加信息
    pub detail: String,
}

/// 单条消息的投递追踪记录
#[derive(Debug, Clone)]
pub struct DeliveryTrace {
    /// 消息 ID（Snowflake）
    pub server_msg_id: u64,
    /// 频道 ID
    pub channel_id: u64,
    /// 发送者 ID
    pub sender_id: u64,
    /// 创建时间
    pub created_at_ms: i64,
    /// 追踪节点列表（按时间顺序）
    pub nodes: Vec<TraceNode>,
    pub omitted_nodes: u64,
    pub truncated_details: u64,
    /// 终态（None 表示仍在投递中）
    pub terminal_state: Option<TraceTerminalState>,
    /// 终态时间
    pub terminal_at_ms: Option<i64>,
}

impl DeliveryTrace {
    /// 创建新的追踪记录
    pub fn new(server_msg_id: u64, channel_id: u64, sender_id: u64) -> Self {
        Self {
            server_msg_id,
            channel_id,
            sender_id,
            created_at_ms: chrono::Utc::now().timestamp_millis(),
            nodes: Vec::with_capacity(4),
            omitted_nodes: 0,
            truncated_details: 0,
            terminal_state: None,
            terminal_at_ms: None,
        }
    }

    /// 添加追踪节点
    fn add_node(&mut self, stage: &'static str, detail: String) {
        if self.nodes.len() >= MAX_NODES {
            self.omitted_nodes = self.omitted_nodes.saturating_add(1);
            return;
        }
        // A short slice can still own an oversized allocation.
        let detail = if detail.capacity() > MAX_DETAIL_BYTES {
            let mut end = detail.len().min(MAX_DETAIL_BYTES);
            while !detail.is_char_boundary(end) {
                end -= 1;
            }
            if end < detail.len() {
                self.truncated_details += 1;
            }
            detail[..end].to_owned()
        } else {
            detail
        };
        self.nodes.push(TraceNode {
            stage,
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
            detail,
        });
    }

    /// 设置终态
    fn set_terminal(&mut self, state: TraceTerminalState) {
        if self.terminal_state.is_none() {
            self.terminal_state = Some(state);
            self.terminal_at_ms = Some(chrono::Utc::now().timestamp_millis());
        }
    }

    /// 从创建到终态的总耗时（毫秒），未完成返回 None
    pub fn total_latency_ms(&self) -> Option<i64> {
        self.terminal_at_ms.map(|t| t - self.created_at_ms)
    }
}

struct Records {
    traces: HashMap<u64, DeliveryTrace>,
    order: VecDeque<u64>,
    capacity: usize,
}

impl Records {
    fn insert(&mut self, id: u64, channel: u64, sender: u64, pts: u64) {
        if self.capacity == 0 || self.traces.contains_key(&id) {
            return;
        }
        if self.traces.len() == self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.traces.remove(&oldest);
            }
        }
        let mut trace = DeliveryTrace::new(id, channel, sender);
        trace.add_node(stages::COMMITTED, format!("pts={pts}"));
        self.traces.insert(id, trace);
        self.order.push_back(id);
    }
}

/// Both indexes and the first node are published under one lock.
pub struct TraceStore {
    records: Mutex<Records>,
}

impl TraceStore {
    pub fn new(max_capacity: usize) -> Self {
        Self {
            records: Mutex::new(Records {
                traces: HashMap::with_capacity(max_capacity),
                order: VecDeque::with_capacity(max_capacity),
                capacity: max_capacity,
            }),
        }
    }

    pub(crate) fn try_commit(&self, id: u64, channel: u64, sender: u64, pts: u64) {
        match self.records.try_lock() {
            Ok(mut records) => records.insert(id, channel, sender, pts),
            Err(_) => crate::infra::metrics::record_trace_skipped(1),
        }
    }

    pub async fn record(&self, server_msg_id: u64, stage: &'static str, detail: String) {
        let mut records = self.records.lock().await;
        if let Some(trace) = records.traces.get_mut(&server_msg_id) {
            trace.add_node(stage, detail);
            drop(records);
            debug!(server_msg_id, stage, "delivery trace node");
        }
    }

    pub async fn set_terminal(&self, server_msg_id: u64, state: TraceTerminalState) {
        let mut records = self.records.lock().await;
        if let Some(trace) = records.traces.get_mut(&server_msg_id) {
            trace.set_terminal(state);
            let latency_ms = trace.total_latency_ms();
            drop(records);
            debug!(
                server_msg_id,
                ?state,
                ?latency_ms,
                "delivery trace terminal"
            );
        }
    }

    pub async fn get(&self, server_msg_id: u64) -> Option<DeliveryTrace> {
        self.records
            .lock()
            .await
            .traces
            .get(&server_msg_id)
            .cloned()
    }

    pub async fn len(&self) -> usize {
        self.records.lock().await.traces.len()
    }

    /// 最近 N 条中已经完成的消息的平均投递延迟。
    pub async fn avg_delivery_latency_ms(&self, limit: usize) -> Option<f64> {
        let records = self.records.lock().await;
        let mut sum = 0.0;
        let mut count = 0usize;
        for id in records.order.iter().rev().take(limit) {
            if let Some(ms) = records
                .traces
                .get(id)
                .and_then(DeliveryTrace::total_latency_ms)
            {
                sum += ms as f64;
                count += 1;
            }
        }
        (count > 0).then(|| sum / count as f64)
    }
}

/// 全局 TraceStore 单例
static GLOBAL_TRACE_STORE: std::sync::OnceLock<Arc<TraceStore>> = std::sync::OnceLock::new();

/// 初始化全局追踪存储
pub fn init_global_trace_store(max_capacity: usize) {
    let _ = GLOBAL_TRACE_STORE.set(Arc::new(TraceStore::new(max_capacity)));
}

/// 获取全局追踪存储
pub fn global_trace_store() -> &'static Arc<TraceStore> {
    GLOBAL_TRACE_STORE.get_or_init(|| Arc::new(TraceStore::new(10_000)))
}

// ============================================================
// 便捷宏：在各节点插入 trace
// ============================================================

/// 追踪节点常量
pub mod stages {
    pub const COMMITTED: &str = "committed";
    pub const FANOUT: &str = "fanout";
    pub const PUSH_SENT: &str = "push_sent";
    pub const PUSH_FAILED: &str = "push_failed";
    pub const OFFLINE_ENQUEUED: &str = "offline_enqueued";
    pub const CATCHUP_DELIVERED: &str = "catchup_delivered";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn commit_never_waits_or_queues_diagnostics() {
        let store = TraceStore::new(2);
        let guard = store.records.lock().await;
        store.try_commit(1, 2, 3, 4);
        drop(guard);
        tokio::task::yield_now().await;
        assert!(store.get(1).await.is_none());
        store.try_commit(2, 5, 6, 7);
        let trace = store.get(2).await.unwrap();
        assert_eq!(trace.nodes[0].stage, stages::COMMITTED);
        assert_eq!(trace.nodes[0].detail, "pts=7");
    }

    #[tokio::test]
    async fn duplicate_registration_and_fanout_are_bounded() {
        let disabled = TraceStore::new(0);
        disabled.try_commit(1, 2, 3, 4);
        assert_eq!(disabled.len().await, 0);
        let store = TraceStore::new(2);
        store.try_commit(1, 2, 3, 4);
        store.try_commit(2, 2, 3, 5);
        for _ in 0..10_000 {
            store.try_commit(1, 8, 9, 10);
            store.record(1, stages::FANOUT, "群".repeat(100)).await;
        }
        store.set_terminal(1, TraceTerminalState::Delivered).await;
        store.try_commit(1, 8, 9, 10);
        store.set_terminal(1, TraceTerminalState::Failed).await;
        assert_eq!(store.records.lock().await.order.len(), 2);
        let trace = store.get(1).await.unwrap();
        assert_eq!((trace.channel_id, trace.sender_id), (2, 3));
        assert_eq!(trace.nodes[0].detail, "pts=4");
        assert_eq!(trace.terminal_state, Some(TraceTerminalState::Delivered));
        assert_eq!(trace.nodes.len(), MAX_NODES);
        assert_eq!(trace.omitted_nodes, 10_001 - MAX_NODES as u64);
        assert_eq!(trace.truncated_details, MAX_NODES as u64 - 1);
        assert_eq!(trace.nodes[1].detail, "群".repeat(MAX_DETAIL_BYTES / 3));
        assert!(store.avg_delivery_latency_ms(1).await.is_none());
        assert!(store.avg_delivery_latency_ms(2).await.is_some());
        store.try_commit(3, 2, 3, 6);
        assert!(store.get(1).await.is_none());
        assert!(store.get(2).await.is_some());
    }

    #[test]
    fn short_detail_does_not_retain_a_large_allocation() {
        let mut trace = DeliveryTrace::new(1, 2, 3);
        let mut detail = String::with_capacity(65536);
        detail.push_str("ok");
        trace.add_node(stages::COMMITTED, detail);
        assert!(trace.nodes[0].detail.capacity() <= MAX_DETAIL_BYTES);
        assert_eq!(trace.truncated_details, 0);
    }

    #[tokio::test]
    async fn test_trace_lifecycle() {
        let store = TraceStore::new(100);

        store.try_commit(1001, 42, 7, 5);
        store
            .record(1001, stages::FANOUT, "online_users=3".to_string())
            .await;
        store
            .record(1001, stages::PUSH_SENT, "device=abc".to_string())
            .await;

        // terminal
        store
            .set_terminal(1001, TraceTerminalState::Delivered)
            .await;

        // verify
        let trace = store.get(1001).await.unwrap();
        assert_eq!(trace.server_msg_id, 1001);
        assert_eq!(trace.channel_id, 42);
        assert_eq!(trace.sender_id, 7);
        assert_eq!(trace.nodes.len(), 3);
        assert_eq!(trace.nodes[0].stage, "committed");
        assert_eq!(trace.nodes[1].stage, "fanout");
        assert_eq!(trace.nodes[2].stage, "push_sent");
        assert_eq!(trace.terminal_state, Some(TraceTerminalState::Delivered));
        assert!(trace.total_latency_ms().is_some());
    }

    #[tokio::test]
    async fn test_trace_fifo_eviction() {
        let store = TraceStore::new(3);

        store.try_commit(1, 1, 1, 1);
        store.try_commit(2, 1, 1, 2);
        store.try_commit(3, 1, 1, 3);

        assert_eq!(store.len().await, 3);

        // 第 4 条应淘汰第 1 条
        store.try_commit(4, 1, 1, 4);
        assert_eq!(store.len().await, 3);
        assert!(store.get(1).await.is_none());
        assert!(store.get(4).await.is_some());
    }

    #[tokio::test]
    async fn test_trace_not_found() {
        let store = TraceStore::new(10);
        // record 对不存在的 msg_id 应无副作用
        store
            .record(9999, stages::COMMITTED, "test".to_string())
            .await;
        assert!(store.get(9999).await.is_none());
    }
}
