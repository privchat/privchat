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

use anyhow::{Context, Result};
use privchat::{
    cli::Cli,
    config::{self, ServerConfig},
    logging, ChatServer,
};
use std::process;

#[tokio::main]
async fn main() -> Result<()> {
    // 加载 .env 文件（如果存在）
    let _ = dotenvy::dotenv();

    // 解析命令行参数
    let cli = Cli::parse();

    // 处理子命令
    if let Some(command) = &cli.command {
        match command {
            privchat::cli::Commands::Migrate => {
                return run_migrate(&cli).await;
            }
            privchat::cli::Commands::GenerateConfig { path } => {
                return generate_config(path);
            }
            privchat::cli::Commands::ValidateConfig { path } => {
                return validate_config(path);
            }
            privchat::cli::Commands::ShowConfig => {
                return show_config(&cli);
            }
            privchat::cli::Commands::Maintenance(job) => {
                return job.run(cli.database_url.as_deref()).await;
            }
        }
    }

    // 快速读取 config.toml 的 [logging] 段（不加载完整配置）
    let early_log = config::load_early_logging_config(cli.config_file.as_deref());

    // 合并日志配置（优先级：CLI > config.toml > 默认值）
    let log_level = cli
        .get_log_level()
        .or(early_log.level)
        .unwrap_or_else(|| "info".to_string());
    let log_format = cli.get_log_format().or(early_log.format);
    let log_file = cli.log_file.as_deref().or(early_log.file.as_deref());

    let log_retention_days = early_log
        .retention_days
        .unwrap_or(logging::DEFAULT_LOG_RETENTION_DAYS);

    logging::init_logging(
        &log_level,
        log_format.as_deref(),
        log_file,
        cli.quiet,
        log_retention_days,
    )?;

    tracing::info!("🚀 PrivChat Server starting...");

    // 加载配置（按优先级：命令行 > 环境变量 > 配置文件 > 默认值）
    let config = ServerConfig::load(&cli).context("加载配置失败")?;

    // 如果开发模式，应用开发友好设置
    if cli.dev {
        tracing::info!("🔧 开发模式已启用");
    }

    // 显示配置信息
    tracing::info!("📊 Server Configuration:");
    tracing::info!("  - Host: {}", config.host);
    tracing::info!("  - TCP: {}", config.tcp_bind_address);
    tracing::info!("  - WebSocket: {}", config.websocket_bind_address);
    tracing::info!("  - QUIC: {}", config.quic_bind_address);
    tracing::info!("  - HTTP File Server: {}", config.http_file_server_port);
    tracing::info!("  - Max Connections: {}", config.max_connections);
    tracing::info!("  - L1 Cache Memory: {}MB", config.cache.l1_max_memory_mb);
    tracing::info!("  - L1 Cache TTL: {}s", config.cache.l1_ttl_secs);
    tracing::info!("  - Redis L2 Cache: {}", config.cache.has_redis());
    tracing::info!("  - Log Level: {}", config.log_level);
    tracing::info!(
        "  - Log Format: {:?}",
        log_format.as_deref().unwrap_or("compact")
    );
    if let Some(f) = log_file {
        tracing::info!("  - Log File: {}", f);
    }
    tracing::info!("  - Protocols: {:?}", config.enabled_protocols);
    tracing::info!("  - Account Mode: {:?}", config.account.mode);

    // 创建服务器（如果数据库连接或目录创建等失败，会打印错误并退出）
    let server = match ChatServer::new(config).await {
        Ok(server) => server,
        Err(e) => {
            tracing::error!("❌ 服务器初始化失败: {}", e);
            tracing::error!("💡 请检查配置、数据库连接及文件存储目录等后重试");
            process::exit(1);
        }
    };

    // 运行服务器
    if let Err(e) = server.run().await {
        tracing::error!("❌ 服务器运行失败: {}", e);
        tracing::error!("💡 服务器将退出");
        process::exit(1);
    }

    Ok(())
}

/// 生成默认配置文件及其 TLS 证书（实现在 lib 侧，便于单测真实产物）。
fn generate_config(path: &str) -> Result<()> {
    config::generate_config_with_tls(path)
}

/// 验证配置文件
fn validate_config(path: &str) -> Result<()> {
    let config = ServerConfig::from_toml_file(path)
        .with_context(|| format!("配置文件验证失败: {}", path))?;

    println!("✅ 配置文件有效: {}", path);
    println!("📊 配置摘要:");
    println!("  - Host: {}", config.host);
    println!("  - Port: {}", config.port);
    println!("  - Max Connections: {}", config.max_connections);
    println!("  - Cache Memory: {}MB", config.cache.l1_max_memory_mb);

    Ok(())
}

/// 执行数据库迁移
async fn run_migrate(cli: &Cli) -> Result<()> {
    let _ = dotenvy::dotenv();

    let database_url = cli
        .database_url
        .clone()
        .or_else(|| std::env::var("DATABASE_URL").ok())
        .context("需要 DATABASE_URL，请在 .env 或环境变量中配置")?;

    println!("🔌 连接数据库...");
    let pool = sqlx::PgPool::connect(&database_url)
        .await
        .context("数据库连接失败，请检查 DATABASE_URL")?;

    // 整个序列跑在同一条连接上：基线迁移会改会话级 search_path，
    // 换连接会让后面的迁移变得不确定。
    let mut connection = pool.acquire().await.context("获取迁移连接失败")?;

    let executed = privchat::migrate::apply_pending(&mut connection, |line| println!("{line}")).await?;

    if executed.is_empty() {
        println!("✅ 数据库已是最新，无需迁移");
    } else {
        println!("✅ 成功执行 {} 个迁移", executed.len());
    }

    drop(connection);
    pool.close().await;
    Ok(())
}

/// 显示最终配置（合并后的配置）
fn show_config(cli: &Cli) -> Result<()> {
    // 初始化基本日志（用于显示配置）
    logging::init_logging("info", None, None, false, logging::DEFAULT_LOG_RETENTION_DAYS)?;

    let config = ServerConfig::load(cli).context("加载配置失败")?;

    println!("📊 最终配置（合并后的配置）:");
    println!("{}", serde_json::to_string_pretty(&config)?);

    Ok(())
}
