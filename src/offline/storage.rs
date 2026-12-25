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

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tracing::{debug, info};

use super::message::OfflineMessage;
use crate::error::ServerError;

/// 存储后端 Trait
#[async_trait]
pub trait StorageBackend: Send + Sync {
    /// 存储离线消息
    async fn store_message(&self, message: &OfflineMessage) -> Result<(), ServerError>;

    /// 批量存储离线消息
    async fn store_messages(&self, messages: &[OfflineMessage]) -> Result<(), ServerError> {
        for message in messages {
            self.store_message(message).await?;
        }
        Ok(())
    }

    /// 获取用户的所有离线消息
    async fn get_messages(&self, user_id: u64) -> Result<Vec<OfflineMessage>, ServerError>;

    /// 获取指定数量的用户离线消息
    async fn get_messages_limit(
        &self,
        user_id: u64,
        limit: usize,
    ) -> Result<Vec<OfflineMessage>, ServerError>;

    /// 删除指定消息
    async fn delete_message(&self, user_id: u64, message_id: u64) -> Result<bool, ServerError>;

    /// 批量删除消息
    async fn delete_messages(
        &self,
        user_id: u64,
        message_ids: &[u64],
    ) -> Result<usize, ServerError>;

    /// 删除用户的所有离线消息
    async fn delete_all_messages(&self, user_id: u64) -> Result<usize, ServerError>;

    /// 清理过期消息
    async fn cleanup_expired_messages(&self) -> Result<usize, ServerError>;

    /// 获取存储统计信息
    async fn get_stats(&self) -> Result<StorageStats, ServerError>;

    /// 健康检查
    async fn health_check(&self) -> Result<(), ServerError>;
}

/// 存储统计信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageStats {
    /// 总消息数
    pub total_messages: u64,
    /// 待投递消息数
    pub pending_messages: u64,
    /// 已投递消息数
    pub delivered_messages: u64,
    /// 失败消息数
    pub failed_messages: u64,
    /// 过期消息数
    pub expired_messages: u64,
    /// 存储大小（字节）
    pub storage_size_bytes: u64,
    /// 用户数量
    pub user_count: u64,
}

/// 内存存储后端（用于测试和开发）
pub struct MemoryStorage {
    /// 用户消息映射
    messages: tokio::sync::RwLock<HashMap<u64, Vec<OfflineMessage>>>,
}

impl MemoryStorage {
    pub fn new() -> Self {
        Self {
            messages: tokio::sync::RwLock::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl StorageBackend for MemoryStorage {
    async fn store_message(&self, message: &OfflineMessage) -> Result<(), ServerError> {
        let mut messages = self.messages.write().await;
        let user_id = message.user_id.parse::<u64>().unwrap_or(0);
        messages
            .entry(user_id)
            .or_insert_with(Vec::new)
            .push(message.clone());

        debug!(
            "Stored message {} for user {}",
            message.message_id, message.user_id
        );
        Ok(())
    }

    async fn get_messages(&self, user_id: u64) -> Result<Vec<OfflineMessage>, ServerError> {
        let messages = self.messages.read().await;
        let mut user_messages = messages.get(&user_id).cloned().unwrap_or_default();

        // 按优先级和时间排序
        user_messages.sort();

        debug!(
            "Retrieved {} messages for user {}",
            user_messages.len(),
            user_id
        );
        Ok(user_messages)
    }

    async fn get_messages_limit(
        &self,
        user_id: u64,
        limit: usize,
    ) -> Result<Vec<OfflineMessage>, ServerError> {
        let mut messages = self.get_messages(user_id).await?;
        messages.truncate(limit);
        Ok(messages)
    }

    async fn delete_message(&self, user_id: u64, message_id: u64) -> Result<bool, ServerError> {
        let mut messages = self.messages.write().await;
        if let Some(user_messages) = messages.get_mut(&user_id) {
            let original_len = user_messages.len();
            user_messages.retain(|msg| msg.message_id != message_id);
            let deleted = user_messages.len() < original_len;

            if deleted {
                debug!("Deleted message {} for user {}", message_id, user_id);
            }

            Ok(deleted)
        } else {
            Ok(false)
        }
    }

    async fn delete_messages(
        &self,
        user_id: u64,
        message_ids: &[u64],
    ) -> Result<usize, ServerError> {
        let mut deleted_count = 0;
        for &message_id in message_ids {
            if self.delete_message(user_id, message_id).await? {
                deleted_count += 1;
            }
        }
        Ok(deleted_count)
    }

    async fn delete_all_messages(&self, user_id: u64) -> Result<usize, ServerError> {
        let mut messages = self.messages.write().await;
        if let Some(user_messages) = messages.remove(&user_id) {
            let count = user_messages.len();
            debug!("Deleted all {} messages for user {}", count, user_id);
            Ok(count)
        } else {
            Ok(0)
        }
    }

    async fn cleanup_expired_messages(&self) -> Result<usize, ServerError> {
        let mut messages = self.messages.write().await;
        let mut total_removed = 0;

        for (user_id, user_messages) in messages.iter_mut() {
            let original_len = user_messages.len();
            user_messages.retain(|msg| !msg.is_expired());
            let removed = original_len - user_messages.len();
            total_removed += removed;

            if removed > 0 {
                debug!(
                    "Cleaned up {} expired messages for user {}",
                    removed, user_id
                );
            }
        }

        // 移除空的用户条目
        messages.retain(|_, msgs| !msgs.is_empty());

        info!(
            "Cleanup completed: removed {} expired messages",
            total_removed
        );
        Ok(total_removed)
    }

    async fn get_stats(&self) -> Result<StorageStats, ServerError> {
        let messages = self.messages.read().await;
        let mut stats = StorageStats {
            total_messages: 0,
            pending_messages: 0,
            delivered_messages: 0,
            failed_messages: 0,
            expired_messages: 0,
            storage_size_bytes: 0,
            user_count: messages.len() as u64,
        };

        for user_messages in messages.values() {
            for message in user_messages {
                stats.total_messages += 1;
                stats.storage_size_bytes += message.size_bytes() as u64;

                match message.status {
                    super::message::DeliveryStatus::Pending => stats.pending_messages += 1,
                    super::message::DeliveryStatus::Delivering => stats.pending_messages += 1,
                    super::message::DeliveryStatus::Delivered => stats.delivered_messages += 1,
                    super::message::DeliveryStatus::Failed => stats.failed_messages += 1,
                    super::message::DeliveryStatus::Expired => stats.expired_messages += 1,
                }
            }
        }

        Ok(stats)
    }

    async fn health_check(&self) -> Result<(), ServerError> {
        // 内存存储总是健康的
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    async fn create_test_message(id: u64, user_id: u64) -> OfflineMessage {
        OfflineMessage::new(
            id,
            user_id.to_string(),
            "sender".to_string(),
            "conv".to_string(),
            Bytes::from("test message"),
            "text".to_string(),
        )
    }

    #[tokio::test]
    async fn test_memory_storage() {
        let storage = MemoryStorage::new();
        let message = create_test_message(1, 1001).await;

        // 测试存储
        storage.store_message(&message).await.unwrap();

        // 测试获取
        let messages = storage.get_messages(1001).await.unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message_id, 1);

        // 测试删除
        let deleted = storage.delete_message(1001, 1).await.unwrap();
        assert!(deleted);

        let messages = storage.get_messages(1001).await.unwrap();
        assert_eq!(messages.len(), 0);
    }
}
