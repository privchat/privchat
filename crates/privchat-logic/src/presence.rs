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

//! Durable last activity. Flushes, reconnects and disconnects may arrive out
//! of order. PostgreSQL retains the newest observation across all writers.
use sqlx::{PgPool, Result};
use std::collections::HashMap;

pub struct PresenceRepository {
    pool: PgPool,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct PresenceStats {
    pub total_records: u64,
    pub unique_users: u64,
    pub oldest_record: Option<i64>,
    pub newest_record: Option<i64>,
}

impl PresenceRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn get_last_seen(&self, user_id: u64) -> Result<Option<i64>> {
        sqlx::query_scalar("SELECT last_seen_at FROM privchat_user_last_seen WHERE user_id=$1")
            .bind(user_id as i64)
            .fetch_optional(&self.pool)
            .await
    }

    pub async fn batch_get_last_seen(&self, users: &[u64]) -> Result<HashMap<u64, i64>> {
        let mut result = HashMap::new();
        for chunk in users.chunks(1000) {
            let rows: Vec<(i64, i64)> = sqlx::query_as(
                "SELECT user_id,last_seen_at FROM privchat_user_last_seen WHERE user_id=ANY($1::bigint[])")
                .bind(chunk.iter().map(|&id| id as i64).collect::<Vec<_>>())
                .fetch_all(&self.pool).await?;
            result.extend(rows.into_iter().map(|(id, at)| (id as u64, at)));
        }
        Ok(result)
    }

    pub async fn update_last_seen(&self, user_id: u64, at: i64) -> Result<()> {
        sqlx::query(
            "INSERT INTO privchat_user_last_seen AS p(user_id,last_seen_at) VALUES($1,$2)
             ON CONFLICT(user_id) DO UPDATE SET last_seen_at=EXCLUDED.last_seen_at
             WHERE p.last_seen_at < EXCLUDED.last_seen_at",
        )
        .bind(user_id as i64)
        .bind(at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn batch_update_last_seen(&self, updates: &[(u64, i64)]) -> Result<()> {
        // Fixed SQL shape, one update per user, same lock order across flushers.
        for chunk in updates.chunks(1000) {
            update_chunk(&self.pool, chunk).await?;
        }
        Ok(())
    }

    pub async fn cleanup_expired(&self, days: u32, limit: u32) -> Result<u64> {
        cleanup(&self.pool, days, limit).await
    }

    pub async fn get_stats(&self) -> Result<PresenceStats> {
        let (count, oldest_record, newest_record): (i64, Option<i64>, Option<i64>) =
            sqlx::query_as(
                "SELECT count(*),min(last_seen_at),max(last_seen_at) FROM privchat_user_last_seen",
            )
            .fetch_one(&self.pool)
            .await?;
        // user_id is the primary key.
        Ok(PresenceStats {
            total_records: count as u64,
            unique_users: count as u64,
            oldest_record,
            newest_record,
        })
    }
}

/// Visibility requires a direct channel in either orientation. A shared
/// group alone does not qualify. Only return requested peers.
pub async fn visible_peers(
    pool: &PgPool,
    viewer: u64,
    targets: &[u64],
) -> Result<std::collections::HashSet<u64>> {
    let peers: Vec<i64> = targets
        .iter()
        .copied()
        .filter(|&target| target != 0 && target != viewer)
        .map(|target| target as i64)
        .collect();
    if peers.is_empty() {
        return Ok(Default::default());
    }
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT direct_user2_id FROM privchat_channels
         WHERE channel_type=0 AND direct_user1_id=$1 AND direct_user2_id=ANY($2::bigint[])
         UNION ALL
         SELECT direct_user1_id FROM privchat_channels
         WHERE channel_type=0 AND direct_user2_id=$1 AND direct_user1_id=ANY($2::bigint[])",
    )
    .bind(viewer as i64)
    .bind(peers)
    .fetch_all(pool)
    .await?;
    Ok(ids.into_iter().map(|id| id as u64).collect())
}

pub async fn direct_channels(pool: &PgPool, user: u64) -> Result<Vec<u64>> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT channel_id FROM privchat_channels WHERE channel_type=0
         AND (direct_user1_id=$1 OR direct_user2_id=$1)",
    )
    .bind(user as i64)
    .fetch_all(pool)
    .await?;
    Ok(ids.into_iter().map(|id| id as u64).collect())
}

#[cfg(feature = "directory-link")]
pub mod link;

async fn update_chunk<'a>(
    db: impl sqlx::Executor<'a, Database = sqlx::Postgres>,
    chunk: &[(u64, i64)],
) -> Result<()> {
    let (ids, times): (Vec<i64>, Vec<i64>) = chunk.iter().map(|&(id, at)| (id as i64, at)).unzip();
    sqlx::query(
        "INSERT INTO privchat_user_last_seen AS p(user_id,last_seen_at)
                 SELECT uid, max(ts) FROM unnest($1::bigint[],$2::bigint[]) AS u(uid,ts)
                 GROUP BY uid ORDER BY uid
                 ON CONFLICT(user_id) DO UPDATE SET last_seen_at=EXCLUDED.last_seen_at
                 WHERE p.last_seen_at < EXCLUDED.last_seen_at",
    )
    .bind(ids)
    .bind(times)
    .execute(db)
    .await?;
    Ok(())
}

async fn cleanup<'a>(
    db: impl sqlx::Executor<'a, Database = sqlx::Postgres>,
    days: u32,
    limit: u32,
) -> Result<u64> {
    let threshold = chrono::Utc::now().timestamp() - i64::from(days) * 86400;
    Ok(sqlx::query(
        "DELETE FROM privchat_user_last_seen WHERE last_seen_at < $1 AND user_id IN
             (SELECT user_id FROM privchat_user_last_seen WHERE last_seen_at < $1
              ORDER BY user_id LIMIT $2 FOR UPDATE SKIP LOCKED)",
    )
    .bind(threshold)
    .bind(i64::from(limit))
    .execute(db)
    .await?
    .rows_affected())
}
