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

//! 数据库连接管理

use serde::{Deserialize, Serialize};

/// 数据库连接池与查询保护配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseConfig {
    /// 连接池最大连接数
    pub max_connections: u32,
    /// 连接池最小连接数
    pub min_connections: u32,
    /// 从连接池获取连接的超时时间（秒）
    pub acquire_timeout_seconds: u64,
    /// 空闲连接回收时间（秒）
    pub idle_timeout_seconds: u64,
    /// 单连接最大生命周期（秒）
    pub max_lifetime_seconds: u64,
    /// PostgreSQL statement_timeout（毫秒）；0 表示禁用。
    pub statement_timeout_ms: u64,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            max_connections: 20,
            min_connections: 5,
            acquire_timeout_seconds: 10,
            idle_timeout_seconds: 600,
            max_lifetime_seconds: 1800,
            statement_timeout_ms: 5000,
        }
    }
}

use crate::single_instance_guard::{SingleInstanceGuard, SINGLE_INSTANCE_ADVISORY_LOCK_KEY};
use sqlx::{postgres::PgPoolOptions, PgPool};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tracing::{error, info};

pub(crate) async fn verify_primary_connection(
    conn: &mut sqlx::PgConnection,
    identity: &OnceLock<uuid::Uuid>,
    expect_read_only: bool,
) -> sqlx::Result<()> {
    if expect_read_only {
        sqlx::query("SET default_transaction_read_only = on")
            .execute(&mut *conn)
            .await?;
    }
    let (standby, read_only, database_id): (bool, bool, uuid::Uuid) = sqlx::query_as(
        "SELECT pg_catalog.pg_is_in_recovery(), current_setting('transaction_read_only')::boolean,
                database_id FROM public.privchat_database_identity",
    )
    .fetch_one(conn)
    .await?;
    if standby || read_only != expect_read_only {
        return Err(sqlx::Error::Protocol(
            "PrivChat requires a primary with the configured transaction mode".into(),
        ));
    }
    if identity.get_or_init(|| database_id) != &database_id {
        return Err(sqlx::Error::Protocol(
            "PrivChat database identity changed".into(),
        ));
    }
    Ok(())
}

async fn verify_application_connection(
    conn: &mut sqlx::PgConnection,
    identity: &OnceLock<uuid::Uuid>,
    marker: Option<i64>,
) -> sqlx::Result<()> {
    // An incorrectly routed first attempt must not pin the wrong identity.
    if let Some(key) = marker {
        verify_writer(conn, key).await?;
    }
    verify_primary_connection(conn, identity, false).await
}

// A physical clone retains the identity row. A fresh random session lock
// proves this backend can also see the exact current writer on this database.
async fn verify_writer(conn: &mut sqlx::PgConnection, marker: i64) -> sqlx::Result<()> {
    let found: bool = sqlx::query_scalar(
        "SELECT EXISTS (
          SELECT FROM pg_catalog.pg_locks
          WHERE locktype='advisory' AND granted AND mode='ExclusiveLock' AND objsubid=1
            AND database=(SELECT oid FROM pg_catalog.pg_database
                          WHERE datname=pg_catalog.current_database())
            AND (classid::bigint,objid::bigint) IN (($1,$2),($3,$4))
          GROUP BY pid HAVING count(*)=2)",
    )
    .bind((marker as u64 >> 32) as i64)
    .bind(marker & 0xffff_ffff)
    .bind(SINGLE_INSTANCE_ADVISORY_LOCK_KEY >> 32)
    .bind(SINGLE_INSTANCE_ADVISORY_LOCK_KEY & 0xffff_ffff)
    .fetch_one(conn)
    .await?;
    if !found {
        return Err(sqlx::Error::Protocol(
            "application pool cannot see its writer session".into(),
        ));
    }
    Ok(())
}

/// 数据库连接池管理器
#[derive(Clone)]
pub struct Database {
    pool: PgPool,
    source: ProjectionSource,
}

/// Private connection material for the local projector. Only Logic can open it.
#[derive(Clone)]
pub struct ProjectionSource {
    options: Arc<sqlx::postgres::PgConnectOptions>,
    identity: Arc<OnceLock<uuid::Uuid>>,
    marker: Option<i64>,
}

impl ProjectionSource {
    pub(crate) async fn connect(&self, groups: usize) -> sqlx::Result<PgPool> {
        let identity = self.identity.clone();
        let marker = self.marker;
        PgPoolOptions::new()
            .max_connections(groups as u32 + 1)
            .after_connect(move |conn, _| {
                let identity = identity.clone();
                Box::pin(
                    async move { verify_application_connection(conn, &identity, marker).await },
                )
            })
            .connect_with((*self.options).clone())
            .await
    }
}

/// Capability for health checks only. HTTP handlers cannot run arbitrary SQL.
#[derive(Clone)]
pub struct ApplicationProbe(Probe);

#[derive(Clone)]
enum Probe {
    Pool(PgPool),
    Writer {
        guard: std::sync::Weak<SingleInstanceGuard>,
        identity: Arc<OnceLock<uuid::Uuid>>,
        regional: bool,
    },
}

impl ApplicationProbe {
    pub fn new(pool: &PgPool) -> Self {
        Self(Probe::Pool(pool.clone()))
    }

    pub async fn writer_only(guard: &Arc<SingleInstanceGuard>, regional: bool) -> anyhow::Result<Self> {
        let identity = Arc::new(OnceLock::new());
        tokio::time::timeout(Duration::from_secs(5), guard.validate_application(&identity, regional)).await??;
        Ok(Self(Probe::Writer { guard: Arc::downgrade(guard), identity, regional }))
    }

    pub async fn ready(&self) -> bool {
        match &self.0 {
            Probe::Pool(pool) => matches!(
                sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(pool).await,
                Ok(1)
            ),
            Probe::Writer { guard, identity, regional } => {
                let Some(guard) = guard.upgrade() else { return false };
                guard.validate_application(identity, *regional).await.is_ok()
            }
        }
    }
}

impl Database {
    pub fn application_probe(&self) -> ApplicationProbe {
        ApplicationProbe::new(&self.pool)
    }

    /// 创建新的数据库连接池
    ///
    /// 如果连接失败，会返回错误，调用方应该直接退出程序
    pub async fn new(database_url: &str) -> Result<Self, sqlx::Error> {
        Self::new_with_config(database_url, &DatabaseConfig::default()).await
    }

    /// 使用显式配置创建新的数据库连接池。
    ///
    /// `statement_timeout_ms > 0` 时，会在每条连接建立后设置 PostgreSQL
    /// `statement_timeout`，给散落在 repository/service 层的 SQL 一个统一超时保护。
    pub async fn new_with_config(
        database_url: &str,
        config: &DatabaseConfig,
    ) -> Result<Self, sqlx::Error> {
        Self::connect(database_url, config, None).await
    }

    /// Bind the application pool to the writer before any business startup work.
    pub async fn open_application(
        database_url: &str,
        config: &DatabaseConfig,
        guard: Option<&SingleInstanceGuard>,
        regional: bool,
    ) -> anyhow::Result<Self> {
        let marker = if let Some(guard) = guard {
            let key = uuid::Uuid::new_v4().as_u128() as i64;
            guard.mark_writer(key).await?;
            Some(key)
        } else {
            None
        };
        let db = Self::connect(database_url, config, marker).await?;
        if !regional
            && sqlx::query_scalar::<_, bool>(crate::startup::HAS_RAFT_METADATA)
                .fetch_one(db.pool())
                .await?
        {
            anyhow::bail!("Raft database requires regional Msg");
        }
        Ok(db)
    }

    async fn connect(
        database_url: &str,
        config: &DatabaseConfig,
        marker: Option<i64>,
    ) -> sqlx::Result<Self> {
        info!(
            "🔌 正在连接 PostgreSQL 数据库: {}, max_connections={}, min_connections={}, acquire_timeout={}s, statement_timeout={}ms",
            mask_database_url(database_url),
            config.max_connections,
            config.min_connections,
            config.acquire_timeout_seconds,
            config.statement_timeout_ms,
        );

        let options = PgPoolOptions::new()
            .max_connections(config.max_connections)
            .min_connections(config.min_connections)
            .acquire_timeout(Duration::from_secs(config.acquire_timeout_seconds))
            .idle_timeout(Duration::from_secs(config.idle_timeout_seconds))
            .max_lifetime(Duration::from_secs(config.max_lifetime_seconds));

        let pinned = Arc::new(OnceLock::new());
        let identity = pinned.clone();
        let statement_timeout_ms = config.statement_timeout_ms;
        let options = options.after_connect(move |conn, _meta| {
            let identity = identity.clone();
            Box::pin(async move {
                if statement_timeout_ms > 0 {
                    sqlx::query("SELECT set_config('statement_timeout', $1, false)")
                        .bind(format!("{statement_timeout_ms}ms"))
                        .execute(&mut *conn)
                        .await?;
                }
                verify_application_connection(conn, &identity, marker).await
            })
        });

        let pool = options.connect(database_url).await.map_err(|e| {
            error!("错误详情: {}", e);
            e
        })?;

        // 测试连接
        sqlx::query("SELECT 1").execute(&pool).await.map_err(|e| {
            error!("错误详情: {}", e);
            e
        })?;

        info!("✅ PostgreSQL 数据库连接成功");

        let source = ProjectionSource {
            options: pool.connect_options(),
            identity: pinned,
            marker,
        };
        Ok(Self { pool, source })
    }

    pub fn projection_source(&self) -> &ProjectionSource {
        &self.source
    }

    /// 获取连接池
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// 检查数据库连接
    pub async fn check_connection(&self) -> Result<(), sqlx::Error> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }
}

/// 隐藏数据库 URL 中的敏感信息（用于日志）
fn mask_database_url(url: &str) -> String {
    // 简单的 URL 掩码：隐藏密码部分
    // postgres://user:password@host:port/dbname -> postgres://user:***@host:port/dbname
    if let Some(at_pos) = url.find('@') {
        if let Some(scheme_end) = url.find("://") {
            let scheme = &url[..scheme_end + 3];
            let rest = &url[scheme_end + 3..];
            if let Some(colon_pos) = rest.find(':') {
                let user = &rest[..colon_pos];
                let after_at = &url[at_pos..];
                return format!("{}{}:***{}", scheme, user, after_at);
            }
        }
    }
    url.to_string()
}
