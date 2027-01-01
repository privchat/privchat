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

// Preserve the monolith import path while Logic owns all PostgreSQL access.
use privchat_internal::directory_agent::View;
use privchat_logic::presence::link::Client;
pub use privchat_logic::presence::PresenceStats;
pub struct PresenceRepository {
    local: privchat_logic::presence::PresenceRepository,
    remote: std::sync::OnceLock<(View, bool)>,
}
impl PresenceRepository {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self {
            local: privchat_logic::presence::PresenceRepository::new(pool),
            remote: Default::default(),
        }
    }
    pub(crate) fn configure(&self, view: View, regional: bool) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.remote.set((view, regional)).is_ok(),
            "duplicate presence writer"
        );
        Ok(())
    }
    fn remote(&self) -> Option<Client<'_>> {
        self.remote.get().map(|(view, regional)| Client {
            regional: *regional,
            link: privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            },
        })
    }
    pub async fn get_last_seen(&self, id: u64) -> anyhow::Result<Option<i64>> {
        match self.remote() {
            Some(c) => c.seen(&[id]).await.map(|mut m| m.remove(&id)),
            None => self.local.get_last_seen(id).await.map_err(Into::into),
        }
    }
    pub async fn batch_get_last_seen(
        &self,
        ids: &[u64],
    ) -> anyhow::Result<std::collections::HashMap<u64, i64>> {
        match self.remote() {
            Some(c) => c.seen(ids).await,
            None => self
                .local
                .batch_get_last_seen(ids)
                .await
                .map_err(Into::into),
        }
    }
    pub async fn update_last_seen(&self, id: u64, at: i64) -> anyhow::Result<()> {
        match self.remote() {
            Some(c) => c.observe(&[(id, at)]).await,
            None => self
                .local
                .update_last_seen(id, at)
                .await
                .map_err(Into::into),
        }
    }
    pub async fn batch_update_last_seen(&self, rows: &[(u64, i64)]) -> anyhow::Result<()> {
        match self.remote() {
            Some(c) => c.observe(rows).await,
            None => self
                .local
                .batch_update_last_seen(rows)
                .await
                .map_err(Into::into),
        }
    }
    pub async fn cleanup_expired(&self, days: u32, limit: u32) -> anyhow::Result<u64> {
        match self.remote() {
            Some(c) => c.cleanup(days, limit).await,
            None => self
                .local
                .cleanup_expired(days, limit)
                .await
                .map_err(Into::into),
        }
    }
    pub async fn get_stats(&self) -> anyhow::Result<PresenceStats> {
        match self.remote() {
            Some(c) => c.stats().await,
            None => self.local.get_stats().await.map_err(Into::into),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires isolated PostgreSQL"]
    async fn presence_visibility_filters_both_directions_and_groups() -> anyhow::Result<()> {
        use privchat_logic::presence::{direct_channels, visible_peers};
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?)
            .await?;
        sqlx::query("CREATE TEMP TABLE privchat_channels
            (channel_id bigint,channel_type smallint,direct_user1_id bigint,direct_user2_id bigint)")
            .execute(&pool).await?;
        sqlx::query(
            "INSERT INTO privchat_channels VALUES
            (1,0,7,8),(2,0,9,7),(3,1,7,10),(4,0,7,11),(5,0,9,10)",
        )
        .execute(&pool)
        .await?;
        let peers = visible_peers(&pool, 7, &[0, 7, 9, 8, 9, 10]).await?;
        assert_eq!(peers, [8, 9].into());
        let mut ids = direct_channels(&pool, 7).await?;
        ids.sort_unstable();
        assert_eq!(ids, [1, 2, 4]);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires isolated PostgreSQL"]
    async fn test_update_and_get_last_seen() -> anyhow::Result<()> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?)
            .await?;
        sqlx::query(
            "CREATE TEMP TABLE privchat_user_last_seen
            (user_id bigint PRIMARY KEY, last_seen_at bigint NOT NULL)",
        )
        .execute(&pool)
        .await?;
        let repo = PresenceRepository::new(pool);
        assert_eq!(repo.get_last_seen(7).await?, None);
        repo.update_last_seen(7, 20).await?;
        let mut batch = vec![(7, 10); 1001];
        batch[1] = (7, 30);
        batch[999] = (8, 40);
        repo.batch_update_last_seen(&batch).await?;
        repo.update_last_seen(8, 5).await?;
        assert_eq!(repo.get_last_seen(7).await?, Some(30));
        let rows = repo.batch_get_last_seen(&[7, 8, 8, 9]).await?;
        assert_eq!(rows, [(7, 30), (8, 40)].into());
        assert!(repo.batch_get_last_seen(&[]).await?.is_empty());
        let stats = repo.get_stats().await?;
        assert_eq!((stats.total_records, stats.unique_users), (2, 2));
        assert_eq!(
            (stats.oldest_record, stats.newest_record),
            (Some(30), Some(40))
        );
        assert_eq!(repo.cleanup_expired(1, 1).await?, 1);
        assert_eq!(repo.get_last_seen(7).await?, None);
        assert_eq!(repo.get_last_seen(8).await?, Some(40));
        Ok(())
    }
}
