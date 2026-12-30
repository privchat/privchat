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

use crate::error::{Result, ServerError};
use crate::infra::MessageRouter;
use crate::model::channel::{ChannelId, UserId};
use crate::service::{ChannelService, UnreadCountService};
use privchat_internal::moderation::{ReadTask, ReadWork};
use privchat_logic::read_cursor::{
    work::{self, Reply},
    UpsertCursorResult,
};
use privchat_protocol::notification::ChannelReadCursorNotification;
use privchat_protocol::protocol::PushMessageRequest;
use sqlx::PgPool;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct ReadPtsUpdateResult {
    pub channel_id: ChannelId,
    pub last_read_pts: u64,
}

#[derive(Debug, Clone)]
pub struct ChannelReadCursorRow {
    pub channel_id: ChannelId,
    pub channel_type: i32,
    pub reader_id: UserId,
    pub last_read_pts: u64,
    pub version: u64,
}

/// 已读状态服务（read_pts 单一路径）
pub struct ReadStateService {
    channel_service: Arc<ChannelService>,
    unread_count_service: Arc<UnreadCountService>,
    message_router: Arc<MessageRouter>,
    pool: Arc<PgPool>,
    delivery_tracker: Option<Arc<crate::service::DeliveryTracker>>,
}

impl ReadStateService {
    pub fn new(
        channel_service: Arc<ChannelService>,
        unread_count_service: Arc<UnreadCountService>,
        message_router: Arc<MessageRouter>,
        pool: Arc<PgPool>,
    ) -> Self {
        Self {
            channel_service,
            unread_count_service,
            message_router,
            pool,
            delivery_tracker: None,
        }
    }

    pub fn set_delivery_tracker(&mut self, tracker: Arc<crate::service::DeliveryTracker>) {
        self.delivery_tracker = Some(tracker);
    }

    /// 获取指定用户在指定频道的连续送达水位
    pub async fn get_server_delivered_pts(&self, user_id: UserId, channel_id: ChannelId) -> u64 {
        match &self.delivery_tracker {
            Some(tracker) => tracker.get_delivered_pts(user_id, channel_id).await,
            None => u64::MAX,
        }
    }

    pub async fn mark_read_pts(
        &self,
        reader_id: UserId,
        channel_id: ChannelId,
        read_pts: u64,
    ) -> Result<ReadPtsUpdateResult> {
        self.mark_read_pts_with_visible(reader_id, channel_id, read_pts, None)
            .await
    }

    /// 先校验请求未超过频道水位，再按 client_visible_pts 裁剪。
    pub async fn mark_read_pts_with_visible(
        &self,
        reader_id: UserId,
        channel_id: ChannelId,
        read_pts: u64,
        client_visible_pts: Option<u64>,
    ) -> Result<ReadPtsUpdateResult> {
        // A newly created channel need not have a PTS row until its first event.
        if read_pts == 0 {
            return Ok(ReadPtsUpdateResult {
                channel_id,
                last_read_pts: 0,
            });
        }
        let guard = crate::regional::order()
            .await
            .map_err(crate::regional::failure)?;
        let invalid = |_| ServerError::Validation("invalid read position or subject".into());
        let channel = i64::try_from(channel_id).map_err(invalid)?;
        let reader = i64::try_from(reader_id).map_err(invalid)?;
        let requested = i64::try_from(read_pts).map_err(invalid)?;
        let beyond = |head: i64| {
            ServerError::Validation(format!(
                "read_pts 超出频道 current_pts: read_pts={}, current_pts={}",
                read_pts, head
            ))
        };
        if guard.is_none() {
            let head = privchat_logic::read_cursor::head(&self.pool, channel)
                .await
                .map_err(|e| ServerError::Database(e.to_string()))?;
            if requested > head {
                return Err(beyond(head));
            }
        }

        // 单一水位裁剪：accepted = min(requested, client_visible)
        //
        // 为何不再用 server_delivered 裁剪：delivery_tracker.try_advance 仅在严格连续
        // (pts == current+1) 时推进，任一条消息因 TCP 路由瞬时失败而漏 ack 都会让水位卡死，
        // 导致后续合法 markRead 被误压低到旧水位，私聊 `peer_read_pts_updated` 广播闸门
        // 因 advanced=false 而静默丢弃，最终发送方看不到「已读」。
        // 客户端调用 markRead(N) 在因果上意味着客户端已经看到 pts<=N（无论走 push 还是
        // sync 路径），应以客户端声明为权威。delivery_tracker 退化为本地 telemetry，
        // 由本函数末尾按 effective_read_pts 反向修复对齐。
        let mut effective_read_pts = read_pts;

        if let Some(visible) = client_visible_pts {
            effective_read_pts = effective_read_pts.min(visible);
        }

        if effective_read_pts < read_pts {
            tracing::info!(
                "📏 mark_read_pts 水位裁剪: user={} channel={} requested={} accepted={} client_visible={:?}",
                reader_id, channel_id, read_pts, effective_read_pts, client_visible_pts
            );
        }

        let preview = if guard.is_some() {
            let task = ReadTask::Preview {
                requested,
                accepted: effective_read_pts as i64,
            };
            match self
                .read_work(ReadWork {
                    reader,
                    channel,
                    task,
                })
                .await?
            {
                Reply::BeyondHead(head) => return Err(beyond(head)),
                Reply::Unchanged(old) => Some((old as u64, None)),
                Reply::Advance(change) => Some(
                    crate::regional::read_cursor::advance(change)
                        .await
                        .map_err(crate::regional::failure)?,
                ),
                _ => return Err(ServerError::Internal("unexpected cursor plan".into())),
            }
        } else {
            None
        };
        if effective_read_pts == 0 {
            return Ok(ReadPtsUpdateResult {
                channel_id,
                last_read_pts: 0,
            });
        }

        let upserted = if let Some((previous_pts, unread)) = preview {
            let last_read_pts = previous_pts.max(effective_read_pts);
            self.channel_service
                .mark_read_pts(&reader_id, &channel_id, last_read_pts)
                .await?;
            if let Some(count) = unread {
                self.unread_count_service
                    .set(reader_id, channel_id, count)
                    .await
                    .map_err(|e| {
                        ServerError::Internal(format!("更新 unread_count cache 失败: {e}"))
                    })?;
            }
            UpsertCursorResult {
                previous_pts,
                last_read_pts,
                advanced: unread.is_some(),
            }
        } else {
            let new_last_read_pts = self
                .channel_service
                .mark_read_pts(&reader_id, &channel_id, effective_read_pts)
                .await?
                .ok_or_else(|| ServerError::Validation("用户不在该频道".to_string()))?;
            let upserted = privchat_logic::read_cursor::standalone_upsert(
                self.pool.as_ref(),
                reader_id,
                channel_id,
                new_last_read_pts,
                None,
            )
            .await
            .map_err(|e| {
                ServerError::Database(format!("更新 privchat_channel_read_cursor 失败: {}", e))
            })?;

            self.channel_service
                .clear_user_channel_unread(reader_id, channel_id)
                .await?;
            self.unread_count_service
                .clear_channel(reader_id, channel_id)
                .await
                .map_err(|e| {
                    ServerError::Internal(format!("清理 unread_count cache 失败: {}", e))
                })?;

            upserted
        };
        drop(guard);
        // 因果对齐：客户端已读 effective_read_pts ⇒ 已收到 effective_read_pts。
        // 若 tracker 因 try_advance gap 落后于真实送达，这里强制对齐。
        if let Some(tracker) = &self.delivery_tracker {
            let current_delivered = tracker.get_delivered_pts(reader_id, channel_id).await;
            if effective_read_pts > current_delivered {
                tracker
                    .force_set(reader_id, channel_id, effective_read_pts)
                    .await;
            }
        }

        let advanced = upserted.advanced;
        if advanced {
            self.broadcast_read_cursor(
                reader_id,
                channel_id,
                upserted.previous_pts,
                upserted.last_read_pts,
            )
            .await?;
        }

        Ok(ReadPtsUpdateResult {
            channel_id,
            last_read_pts: upserted.last_read_pts,
        })
    }

    pub async fn sync_channel_read_cursor_page(
        &self,
        user_id: UserId,
        since_version: u64,
        scope_channel_id: Option<ChannelId>,
        limit: u32,
    ) -> Result<(Vec<ChannelReadCursorRow>, u64, bool)> {
        use privchat_logic::channel::cursors;
        let invalid = |_| ServerError::Validation("invalid read cursor".into());
        let user = i64::try_from(user_id).map_err(invalid)?;
        let since = i64::try_from(since_version).map_err(invalid)?;
        let scope = scope_channel_id
            .map(i64::try_from)
            .transpose()
            .map_err(invalid)?;
        let limit = limit.clamp(1, 200) as u8;
        let db_rows = if let Some(view) = self.channel_service.moderation.get() {
            let link = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            cursors::remote(&link, user, since, scope, limit).await
        } else {
            cursors::load(self.pool.as_ref(), user, since, scope, limit).await
        }
        .map_err(|e| {
            tracing::warn!(user_id, error = %e, "read cursor page unavailable");
            ServerError::ServiceUnavailable("read cursor page unavailable".into())
        })?;
        let has_more = db_rows.len() > usize::from(limit);
        let rows: Vec<_> = db_rows
            .into_iter()
            .take(usize::from(limit))
            .map(|row| ChannelReadCursorRow {
                channel_id: row.channel_id as u64,
                channel_type: i32::from(row.kind),
                reader_id: row.reader as u64,
                last_read_pts: row.pts as u64,
                version: row.version as u64,
            })
            .collect();
        let next_version = rows.last().map(|r| r.version).unwrap_or(since_version);
        Ok((rows, next_version, has_more))
    }

    async fn read_work(&self, q: ReadWork) -> Result<Reply> {
        if let Some(view) = self.channel_service.moderation.get() {
            let link = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            work::remote(&link, q).await
        } else {
            work::load(&self.pool, q).await
        }
        .map_err(|e| {
            tracing::warn!(error = %e, "cursor work unavailable");
            ServerError::ServiceUnavailable("cursor work unavailable".into())
        })
    }

    pub async fn read_detail(
        &self,
        request: privchat_internal::moderation::DetailQuery,
    ) -> Result<privchat_logic::channel::detail::Answer> {
        use privchat_logic::channel::detail;
        if let Some(view) = self.channel_service.moderation.get() {
            let link = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            detail::remote(&link, request).await
        } else {
            detail::load(self.pool.as_ref(), request).await
        }
        .map_err(|e| {
            tracing::warn!(error = %e, "receipt query failed");
            ServerError::ServiceUnavailable("receipt query unavailable".into())
        })
    }

    async fn broadcast_read_cursor(
        &self,
        reader_id: UserId,
        channel_id: ChannelId,
        previous_pts: u64,
        last_read_pts: u64,
    ) -> Result<()> {
        let mut after = 0;
        loop {
            let targets = self
                .read_work(ReadWork {
                    reader: reader_id as i64,
                    channel: channel_id as i64,
                    task: ReadTask::Notify {
                        previous: previous_pts as i64,
                        pts: last_read_pts as i64,
                        after,
                    },
                })
                .await?;
            if after == 0 {
                let kind = if matches!(targets, Reply::Direct(_)) {
                    1
                } else {
                    2
                };
                self.send_read_cursor_event(
                    reader_id,
                    "self_read_pts_updated",
                    channel_id,
                    kind,
                    reader_id,
                    last_read_pts,
                )
                .await?;
            }
            match targets {
                Reply::Direct(peer) => {
                    return self
                        .send_read_cursor_event(
                            peer as u64,
                            "peer_read_pts_updated",
                            channel_id,
                            1,
                            reader_id,
                            last_read_pts,
                        )
                        .await;
                }
                Reply::Group(rows) => {
                    let more = rows.len() == work::PAGE;
                    for (author, mark) in rows {
                        self.send_group_read_aggregate_event(
                            author as u64,
                            channel_id,
                            2,
                            mark as u64,
                        )
                        .await?;
                        after = author;
                    }
                    if !more {
                        return Ok(());
                    }
                }
                _ => return Err(ServerError::Internal("unexpected notification plan".into())),
            }
        }
    }

    /// 群聚合已读通知：**不带阅读者身份**。
    ///
    /// `reader_id` 与外层 `from_uid` 都置 0，表示"这是聚合，不指向任何人"。
    async fn send_group_read_aggregate_event(
        &self,
        target_user_id: UserId,
        channel_id: ChannelId,
        channel_type: i32,
        aggregate_read_pts: u64,
    ) -> Result<()> {
        let seq_u32 = u32::try_from(aggregate_read_pts).unwrap_or(u32::MAX).max(1);
        let payload = ChannelReadCursorNotification::new(
            channel_id,
            channel_type,
            0, // 匿名：聚合不指向任何具体阅读者
            aggregate_read_pts,
            "group_read_aggregate_updated",
            chrono::Utc::now().timestamp_millis(),
        );
        let notification = PushMessageRequest {
            setting: Default::default(),
            msg_key: String::new(),
            server_message_id: u64::from(seq_u32),
            message_seq: seq_u32,
            local_message_id: 0,
            stream_no: String::new(),
            stream_seq: 0,
            stream_flag: 0,
            timestamp: chrono::Utc::now().timestamp() as u32,
            channel_id,
            channel_type: channel_type as u8,
            message_type: privchat_protocol::ContentMessageType::System.as_u32(),
            expire: 0,
            topic: String::new(),
            from_uid: 0, // 同上：不暴露阅读者
            payload: serde_json::to_vec(&payload)
                .map_err(|e| ServerError::Serialization(e.to_string()))?,
            deleted: false,
        };
        self.message_router
            .route_message_to_user(&target_user_id, notification)
            .await
            .map_err(|e| ServerError::Network(format!("发送群聚合已读事件失败: {}", e)))?;
        Ok(())
    }

    async fn send_read_cursor_event(
        &self,
        target_user_id: UserId,
        notification_type: &str,
        channel_id: ChannelId,
        channel_type: i32,
        reader_id: UserId,
        last_read_pts: u64,
    ) -> Result<()> {
        // 已读游标事件必须带非零序列，避免客户端把该事件当作无效/旧版本丢弃。
        // 这里使用 read_pts 作为单调序列来源（同频道内只增不减）。
        let seq_u32 = u32::try_from(last_read_pts).unwrap_or(u32::MAX).max(1);
        let server_message_id = u64::from(seq_u32);
        let payload = ChannelReadCursorNotification::new(
            channel_id,
            channel_type,
            reader_id,
            last_read_pts,
            notification_type,
            chrono::Utc::now().timestamp_millis(),
        );
        let notification = PushMessageRequest {
            setting: Default::default(),
            msg_key: String::new(),
            server_message_id,
            message_seq: seq_u32,
            local_message_id: 0,
            stream_no: String::new(),
            stream_seq: 0,
            stream_flag: 0,
            timestamp: chrono::Utc::now().timestamp() as u32,
            channel_id,
            channel_type: channel_type as u8,
            message_type: privchat_protocol::ContentMessageType::System.as_u32(),
            expire: 0,
            topic: String::new(),
            from_uid: reader_id,
            payload: serde_json::to_vec(&payload)
                .map_err(|e| ServerError::Serialization(e.to_string()))?,
            deleted: false,
        };
        self.message_router
            .route_message_to_user(&target_user_id, notification)
            .await
            .map_err(|e| ServerError::Network(format!("发送 read cursor 事件失败: {}", e)))?;
        Ok(())
    }
}
