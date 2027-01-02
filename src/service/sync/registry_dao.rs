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

use crate::error::Result;
use crate::infra::database::Database;
use privchat_protocol::rpc::sync::ClientSubmitResponse;
/// 客户端消息号注册表操作
///
/// 负责 privchat_client_msg_registry 表的操作（幂等性保证）
use std::sync::Arc;
use tracing::{debug, error};

/// 客户端消息号注册表 DAO
pub struct ClientMsgRegistryDao {
    db: Arc<Database>,
}

impl ClientMsgRegistryDao {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    /// 检查是否重复提交
    ///
    /// CODEX-8：幂等命名空间 = (sender_id, device_id, local_message_id)。sender/device 来自认证
    /// 会话（服务端权威）。此前按 local_message_id 单列全局判重 —— 客户端雪花 worker 位空间小，
    /// 跨用户/跨设备碰撞会把后到的消息静默判重成前者（丢消息）。
    #[cfg(test)]
    async fn check_duplicate(
        &self,
        sender_id: u64,
        device_id: &str,
        local_message_id: u64,
    ) -> Result<Option<ClientSubmitResponse>> {
        Ok(self
            .lookup_claim(sender_id, device_id, local_message_id, None)
            .await?
            .map(|(_, _, receipt)| receipt))
    }

    // Keep the timeline and receipt from the same registry read. The kind
    // is a protocol code, not the channels table's storage discriminant.
    pub(super) async fn lookup_claim(
        &self,
        sender_id: u64,
        device_id: &str,
        local_message_id: u64,
        view: Option<&privchat_internal::directory_agent::View>,
    ) -> Result<Option<(i64, i16, ClientSubmitResponse)>> {
        debug!(
            "检查重复提交: sender_id={}, device_id={}, local_message_id={}",
            sender_id, device_id, local_message_id
        );

        if local_message_id == 0 {
            return Ok(None);
        }
        let row = if let Some(view) = view {
            let remote = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            remote.submit_receipt(sender_id as i64, device_id, local_message_id).await
        } else {
            privchat_logic::projected_receipt::standalone(
                self.db.pool(), sender_id as i64, device_id, local_message_id,
            ).await
        }.map_err(|e| {
            error!(sender_id, local_message_id, error = %e, "submit receipt unavailable");
            crate::error::ServerError::ServiceUnavailable("submit receipt unavailable".into())
        })?;
        Ok(row.map(|r| (
            r.channel,
            i16::from(r.kind),
            super::sync_service::SyncService::replay_response(r, local_message_id),
        )))
    }

}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires isolated PostgreSQL from scripts/raft-marker-recovery.sh"]
async fn projected_receipt_retains_canonical_timestamp() -> anyhow::Result<()> {
    let config = crate::config::DatabaseConfig {
        max_connections: 1,
        min_connections: 1,
        ..Default::default()
    };
    let db = Arc::new(Database::new_with_config(
        &std::env::var("PRIVCHAT_TEST_DATABASE_URL")?, &config,
    ).await?);
    // Keep all mutations in this connection's private tables.
    sqlx::raw_sql(r#"
        CREATE TEMP TABLE privchat_client_msg_registry AS TABLE public.privchat_client_msg_registry WITH NO DATA;
        CREATE TEMP TABLE privchat_commit_log AS TABLE public.privchat_commit_log WITH NO DATA;
        CREATE TEMP TABLE privchat_messages AS TABLE public.privchat_messages WITH NO DATA;
        INSERT INTO pg_temp.privchat_client_msg_registry
            (local_message_id,server_msg_id,pts,channel_id,channel_type,sender_id,device_id,decision,created_at)
            VALUES (11,22,33,44,1,55,'phone','accepted',1004);
        INSERT INTO pg_temp.privchat_commit_log
            (server_msg_id,pts,channel_id,sender_id,server_timestamp) VALUES
            (22,33,44,55,1000), (22,33,45,55,2000);
        INSERT INTO pg_temp.privchat_messages
            (message_id,pts,channel_id,sender_id,created_at) VALUES (22,33,44,55,1000);
    "#).execute(db.pool()).await?;
    let dao = ClientMsgRegistryDao::new(db.clone());
    assert!(dao.check_duplicate(55, "tablet", 11).await?.is_none());
    assert!(dao.check_duplicate(56, "phone", 11).await?.is_none());
    for expected in [1000, 1000, 1004] {
        let receipt = dao.check_duplicate(55, "phone", 11).await?.unwrap();
        assert_eq!(receipt.server_timestamp, expected);
        assert_eq!((receipt.server_msg_id, receipt.pts), (Some(22), Some(33)));
        if sqlx::query("DELETE FROM pg_temp.privchat_commit_log WHERE channel_id=44")
            .execute(db.pool()).await?.rows_affected() == 0 {
            sqlx::query("DELETE FROM pg_temp.privchat_messages").execute(db.pool()).await?;
        }
    }
    // A retained standalone ACK must never satisfy a Raft projection read.
    assert!(privchat_logic::projected_receipt::lookup(db.pool(), 55, "phone", 11).await.is_err());
    sqlx::query("UPDATE pg_temp.privchat_client_msg_registry SET decision='unknown'")
        .execute(db.pool()).await?;
    assert!(dao.check_duplicate(55, "phone", 11).await.is_err());
    assert!(dao.check_duplicate(55, "phone", 0).await?.is_none());
    Ok(())
}
