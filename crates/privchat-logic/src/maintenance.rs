//! Offline Logic jobs shared by the standalone and split command lines.
use anyhow::{Context, Result};
use sqlx::PgPool;
use std::io::{BufRead, BufReader};

#[derive(Debug, clap::Parser)]
#[command(name = "privchat-logic")]
pub enum Job {
    /// 把只存在于 Redis 里的隐私设置回填进数据库。
    ///
    /// 🔴 上线「DB 为真源」之前**必须先跑**：旧实现只写缓存，线上此刻
    /// 用户改过的隐私设置只存在于 Redis；直接上线会让它们在缓存过期或
    /// 重启后回落成默认值——而默认是允许陌生人发消息。
    ///
    /// 输入是 ops 从 Redis 导出的 JSONL，每行 `{"user_id": 1, "settings": {...}}`：
    ///
    /// ```bash
    /// redis-cli --scan --pattern 'privacy_settings:*' | while read k; do
    ///   printf '{"user_id": %s, "settings": %s}\n' "${k##*:}" "$(redis-cli get "$k")"
    /// done > privacy.jsonl
    /// ```
    BackfillPrivacySettings {
        /// JSONL 文件路径。
        #[arg(long)]
        input: String,
        /// 只统计不写入。
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// 回填消息 → 文件引用表（MEDIA_REFERENCE_AND_FORWARD_SPEC §9）。
    ///
    /// 可断点续跑、可重复执行。**不是 migration**：回填必须走与发送路径同一个
    /// extractor，而 migration runner 只能执行 SQL。
    BackfillMediaRefs {
        /// 一次事务处理多少条消息。
        #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(i64).range(1..))]
        batch_size: i64,
        /// 只回填该毫秒时间戳之后创建的消息（双写上线后的 catch-up 扫描）。
        #[arg(long, default_value_t = 0)]
        since: i64,
        /// 跳过写入，只跑零缺口校验。
        #[arg(long, default_value_t = false)]
        verify_only: bool,
    },
}

impl Job {
    pub async fn run(&self, url: Option<&str>) -> Result<()> {
        let url = url
            .map(str::to_owned)
            .or_else(|| std::env::var("DATABASE_URL").ok())
            .context("需要 DATABASE_URL")?;
        let pool = PgPool::connect(&url).await.context("数据库连接失败")?;
        match self {
            Self::BackfillPrivacySettings { input, dry_run } => {
                privacy(&pool, input, *dry_run).await
            }
            Self::BackfillMediaRefs {
                batch_size,
                since,
                verify_only,
            } => media(&pool, *batch_size, *since, *verify_only).await,
        }
    }
}

async fn media(pool: &PgPool, batch_size: i64, since: i64, verify_only: bool) -> Result<()> {
    if !verify_only {
        println!("▶ 回填引用表（batch={batch_size}, since={since}）...");
        let report = crate::media_ref_backfill::backfill_from(pool, batch_size, since)
            .await
            .context("回填失败")?;
        println!("  扫描消息        {}", report.scanned);
        println!("  含引用消息      {}", report.messages_with_refs);
        println!("  新写入引用行    {}", report.refs_inserted);
        println!(
            "  需人工复核      {}（metadata 解不出 {} / 无引用 {} / 缺主体文件 {}）",
            report.audited(),
            report.audit_undecodable,
            report.audit_no_refs,
            report.audit_missing_original
        );
    }

    println!("▶ 零缺口校验...");
    let report = crate::media_ref_backfill::verify_no_gaps(pool, batch_size)
        .await
        .context("校验失败")?;
    let missing = &report.mismatches;
    // 🔴 审计条数也是判据：解析不出引用的媒体消息「期望集合」本来就空，
    // 表里也空，集合比对当然一致——那条消息的附件却永远下不动。
    // 只报数字不影响退出码，等于把问题埋进成功日志。
    if report.audited > 0 {
        println!(
            "⚠️ 需人工复核 {} 条（metadata 解不出 {} / 无引用 {} / 缺主体文件 {}）",
            report.audited,
            report.audit_undecodable,
            report.audit_no_refs,
            report.audit_missing_original
        );
    }
    if report.is_clean() {
        println!("✅ 引用集合逐条一致，且没有解析审计问题。");
    } else if missing.is_empty() {
        anyhow::bail!(
            "引用集合一致，但有 {} 条消息的媒体解析不出引用；\
             这些消息的附件在切换后会下不动。要么修数据，要么提供一份\
             经过审批的隔离清单，再谈切换 get_url 授权来源",
            report.audited
        );
    } else {
        // 只报「差了几条」会漏掉「数量对但内容错位」，而 ON CONFLICT DO NOTHING
        // 恰恰会把写错的那条原样留着。所以这里逐条打出 missing / unexpected。
        println!("❌ 引用不一致 {} 条，前 20 条：", missing.len());
        for mismatch in missing.iter().take(20) {
            println!(
                "   message_id={} missing={:?} unexpected={:?}",
                mismatch.message_id, mismatch.missing, mismatch.unexpected
            );
        }
        anyhow::bail!("引用表与 metadata 不一致，不得切换 get_url 授权来源");
    }
    Ok(())
}

async fn privacy(pool: &PgPool, input: &str, dry_run: bool) -> Result<()> {
    let file = std::fs::File::open(input).with_context(|| format!("打不开 {input}"))?;
    let mut entries = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line.context("读行失败")?;
        if line.trim().is_empty() {
            continue;
        }
        let row: serde_json::Value = serde_json::from_str(&line).context("导出行不是 JSON")?;
        let user_id = row
            .get("user_id")
            .and_then(|v| v.as_u64())
            .context("缺 user_id")?;
        let settings = row.get("settings").cloned().context("缺 settings")?;
        entries.push((user_id, settings));
    }

    let report = crate::privacy_backfill::backfill_from_entries(pool, entries, dry_run)
        .await
        .context("回填失败")?;
    println!("  扫描        {}", report.scanned);
    println!(
        "  写入        {}{}",
        report.written,
        if dry_run {
            "（dry-run，未写）"
        } else {
            ""
        }
    );
    println!(
        "  未变更      {}（DB 已是目标值，未写、未 bump sync_version）",
        report.unchanged
    );
    println!("  解析不出    {}", report.undecodable);
    println!("  用户不存在  {}", report.user_missing);
    if report.undecodable > 0 {
        anyhow::bail!(
            "有 {} 条 Redis 里的隐私设置解析不出来；这些用户的设置会回落默认（允许陌生人消息），\
             必须人工确认后再上线",
            report.undecodable
        );
    }
    Ok(())
}

pub(crate) async fn is_regional(pool: &PgPool) -> Result<bool> {
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT to_regclass('public.privchat_raft_cursor') IS NOT NULL
            OR to_regclass('public.privchat_raft_routes') IS NOT NULL
            OR to_regclass('public.privchat_raft_retired') IS NOT NULL",
    )
    .fetch_one(pool)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn validate_offline_options() {
        assert!(
            Job::try_parse_from(["logic", "backfill-media-refs", "--batch-size", "0"]).is_err()
        );
        assert!(matches!(
            Job::try_parse_from(["logic", "backfill-media-refs", "--verify-only"]).unwrap(),
            Job::BackfillMediaRefs {
                batch_size: 1000,
                since: 0,
                verify_only: true
            }
        ));
        assert!(Job::try_parse_from(["logic", "backfill-privacy-settings", "--dry-run"]).is_err());
    }
}
