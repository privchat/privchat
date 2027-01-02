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

use privchat_logic::{channel::entities::Reads, difference::Read};
use privchat_protocol::rpc::sync::GetDifferenceRequest;

async fn fixture() -> anyhow::Result<sqlx::PgPool> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?)
        .await?;
    sqlx::raw_sql("CREATE TEMP TABLE privchat_commit_log AS SELECT * FROM public.privchat_commit_log WITH NO DATA;
        CREATE TEMP TABLE privchat_channels AS SELECT * FROM public.privchat_channels WITH NO DATA;
        CREATE TEMP TABLE privchat_channel_pts AS SELECT * FROM public.privchat_channel_pts WITH NO DATA;
        INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id,direct_user2_id)
            VALUES(7,0,2,3),(8,0,2,3);
        INSERT INTO privchat_channel_pts(channel_id,current_pts) VALUES(7,103),(8,104);")
        .execute(&pool).await?;
    Ok(pool)
}

#[tokio::test]
#[ignore = "requires a disposable, migrated PRIVCHAT_TEST_DATABASE_URL"]
async fn regional_difference_overlap_in_postgres() -> anyhow::Result<()> {
    let pool = fixture().await?;
    let dao = Reads {
        pool: &pool,
        remote: None,
    };
    let query = |channel_id, last_pts, limit, tail: Vec<serde_json::Value>, target| {
        let dao = &dao;
        async move {
            let req = GetDifferenceRequest {
                channel_id,
                channel_type: 1,
                last_pts,
                limit: Some(limit),
            };
            let Read::Page(page) = dao.difference(2, &req, Some((target, &tail))).await? else {
                anyhow::bail!("authorized page missing");
            };
            assert_eq!(page.current_pts, target);
            Ok(page.commits)
        }
    };
    sqlx::query("INSERT INTO privchat_commit_log(id,pts,server_msg_id,channel_id,channel_type,message_type,content,server_timestamp,sender_id,canonical_event)
        SELECT i,i,i,7,1,'text','{}',100,2,decode('deadbeef','hex') FROM generate_series(99,102) i")
        .execute(&pool).await?;
    let row: serde_json::Value =
        sqlx::query_scalar("SELECT to_jsonb(c) FROM privchat_commit_log c WHERE pts=100")
            .fetch_one(&pool)
            .await?;

    let commits = query(7, 98, 10, vec![row.clone()], 101).await?;
    assert_eq!(
        commits.iter().map(|c| c.pts).collect::<Vec<_>>(),
        [99, 100, 101]
    );
    assert_eq!(
        commits[1].canonical_event.as_deref(),
        Some(&[0xde, 0xad, 0xbe, 0xef][..])
    );
    let mut conflict = row;
    conflict["content"] = serde_json::json!({"content":"different"});
    let error = query(7, 98, 10, vec![conflict], 101).await.unwrap_err();
    assert!(error.to_string().contains("conflicting timeline records"));
    // Pin a read view at 96 while the projector advances between loading
    // each journal page and reading PostgreSQL. The final SQL prefix runs
    // past the pinned view. Never expose that newer suffix.
    sqlx::query("CREATE TEMP TABLE hot_events AS SELECT * FROM privchat_commit_log WITH NO DATA")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO hot_events(id,pts,server_msg_id,channel_id,channel_type,message_type,content,server_timestamp,sender_id,canonical_event)
        SELECT i,i,i,8,1,'text',jsonb_build_object('payload',repeat('x',49152)),100,2,decode('deadbeef','hex')
        FROM generate_series(1,104) i").execute(&pool).await?;
    let mut cursor = 0u64;
    let mut projected = 0i64;
    for next in [16i64, 48, 64, 80, 104] {
        let tail: Vec<serde_json::Value> = sqlx::query_scalar(
            "SELECT to_jsonb(h) FROM hot_events h WHERE pts>$1 AND pts<=96 ORDER BY pts LIMIT 32",
        )
        .bind(projected.max(cursor as i64))
        .fetch_all(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO privchat_commit_log SELECT * FROM hot_events WHERE pts>$1 AND pts<=$2",
        )
        .bind(projected)
        .bind(next)
        .execute(&pool)
        .await?;
        projected = next;
        let page = query(8, cursor, 24, tail, 96).await?;
        assert_eq!(page.len(), (96 - cursor).min(24) as usize);
        for commit in page.into_iter().take(23) {
            cursor += 1;
            assert_eq!((commit.pts, commit.server_msg_id), (cursor, cursor));
            assert_eq!(commit.content["payload"].as_str().unwrap().len(), 49152);
        }
    }
    assert_eq!(cursor, 96);
    assert!(query(8, 96, 24, vec![], 96).await?.is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn difference_recovers_a_missing_cached_revoke_from_postgres() -> anyhow::Result<()> {
    let pool = fixture().await?;
    let redis = crate::infra::redis::RedisClient::new(&crate::config::RedisConfig {
        url: std::env::var("PRIVCHAT_TEST_REDIS_URL")?,
        pool_size: 2,
        min_idle: 1,
        connection_timeout_secs: 3,
        command_timeout_ms: 3000,
        idle_timeout_secs: 30,
    })
    .await?;
    sqlx::query(r#"INSERT INTO privchat_commit_log(id,pts,server_msg_id,channel_id,channel_type,message_type,content,server_timestamp,sender_id)
        SELECT i,i,i,7,1,CASE WHEN i=102 THEN 'message.revoke' ELSE 'text' END,
            CASE WHEN i=102 THEN '{"message_id":101,"revoked_by":2,"revoke":true}'::jsonb
                 ELSE '{"content":"message"}'::jsonb END,1000,2 FROM generate_series(101,103) i"#)
        .execute(&pool).await?;
    let dao = Reads {
        pool: &pool,
        remote: None,
    };
    let mut req = GetDifferenceRequest {
        channel_id: 7,
        channel_type: 1,
        last_pts: 100,
        limit: Some(200),
    };
    let Read::Page(initial) = dao.difference(2, &req, None).await? else {
        anyhow::bail!("missing fixture")
    };
    let key = "commit_log:7";
    redis.del(key).await?;
    for c in initial.commits.iter().filter(|c| c.pts != 102) {
        redis
            .zadd(key, c.pts as f64, &serde_json::to_string(c)?)
            .await?;
    }
    redis.set("pts:7", "101").await?;
    assert_eq!(redis.zrangebyscore(key, 101., 103., None).await?.len(), 2);
    assert!(matches!(
        dao.difference(4, &req, None).await?,
        Read::Missing
    ));
    let Read::Page(page) = dao.difference(2, &req, None).await? else {
        anyhow::bail!("missing page")
    };
    assert_eq!(
        page.commits.iter().map(|c| c.pts).collect::<Vec<_>>(),
        [101, 102, 103]
    );
    assert!(matches!(
        page.commits[1].resolve_canonical_event().event,
        Some(privchat_protocol::CanonicalTimelineEvent::Revoke(_))
    ));
    assert!(!page.has_more);
    let mut future = page.commits[2].clone();
    future.pts = 104;
    future.server_msg_id = 104;
    redis
        .zadd(key, 104., &serde_json::to_string(&future)?)
        .await?;
    redis.set("pts:7", "104").await?;
    let Read::Page(restored) = dao.difference(2, &req, None).await? else {
        anyhow::bail!("missing restored page")
    };
    assert_eq!(restored.current_pts, 103);
    assert_eq!(restored.commits.last().unwrap().pts, 103);
    // Even a complete Redis page cannot hide a durable gap.
    redis
        .zadd(key, 102., &serde_json::to_string(&page.commits[1])?)
        .await?;
    sqlx::query("DELETE FROM privchat_commit_log WHERE pts=102")
        .execute(&pool)
        .await?;
    assert!(dao
        .difference(2, &req, None)
        .await
        .unwrap_err()
        .to_string()
        .contains("invalid difference prefix"));
    req.last_pts = 101;
    assert!(dao
        .difference(2, &req, None)
        .await
        .unwrap_err()
        .to_string()
        .contains("gap in retained timeline"));
    redis.del(key).await?;
    redis.del("pts:7").await?;
    Ok(())
}
