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

use super::SyncService;
use crate::repository::PgMessageRepository;
use std::sync::Arc;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL from scripts/raft-marker-recovery.sh"]
async fn projected_receipt_retains_canonical_timestamp() -> anyhow::Result<()> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?)
        .await?;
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
    "#).execute(&pool).await?;
    let repo = PgMessageRepository::new(Arc::new(pool.clone()));
    let check = async |sender, device: &str, local| -> crate::error::Result<_> {
        Ok(repo
            .standalone_receipt(sender, device, local)
            .await?
            .map(|row| SyncService::replay_response(row, local)))
    };
    assert!(check(55, "tablet", 11).await?.is_none());
    assert!(check(56, "phone", 11).await?.is_none());
    for expected in [1000, 1000, 1004] {
        let receipt = check(55, "phone", 11).await?.unwrap();
        assert_eq!(receipt.server_timestamp, expected);
        assert_eq!((receipt.server_msg_id, receipt.pts), (Some(22), Some(33)));
        if sqlx::query("DELETE FROM pg_temp.privchat_commit_log WHERE channel_id=44")
            .execute(&pool)
            .await?
            .rows_affected()
            == 0
        {
            sqlx::query("DELETE FROM pg_temp.privchat_messages")
                .execute(&pool)
                .await?;
        }
    }
    // A retained standalone ACK must never satisfy a Raft projection read.
    assert!(
        privchat_logic::projected_receipt::lookup(&pool, 55, "phone", 11)
            .await
            .is_err()
    );
    sqlx::query("UPDATE pg_temp.privchat_client_msg_registry SET decision='unknown'")
        .execute(&pool)
        .await?;
    assert!(check(55, "phone", 11).await.is_err());
    assert!(check(55, "phone", 0).await?.is_none());
    Ok(())
}
