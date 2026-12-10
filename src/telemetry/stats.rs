use std::{path::Path, time::Duration};

use anyhow::Result;
use rusqlite::{Connection, OpenFlags, ToSql};
use serde::Serialize;

use crate::locale::Language;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StatsScope {
    Days(u32),
    Session(String),
}

#[derive(Clone, Debug, Serialize)]
pub struct StatsSummary {
    pub attempts: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub cost_usd: Option<f64>,
    pub unpriced: u64,
    pub estimated_savings_usd: Option<f64>,
    pub estimated_tokens_saved: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub compression_reduction_pct: Option<f64>,
    pub prompt_tokens: u64,
    pub cache_read: u64,
    pub cache_hit_ratio_pct: Option<f64>,
    pub channels: Vec<ChannelStats>,
    pub models: Vec<ModelStats>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ChannelStats {
    pub provider: String,
    pub attempts: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub p95_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ModelStats {
    pub model: String,
    pub attempts: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read: u64,
    pub cost_usd: Option<f64>,
    pub estimated_savings_usd: Option<f64>,
}

pub fn read_stats(db_path: &Path, scope: &StatsScope) -> Result<Option<StatsSummary>> {
    if !db_path.try_exists()? {
        return Ok(None);
    }
    let mut database = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .or_else(|_| Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY))?;
    database.busy_timeout(Duration::from_millis(200))?;
    database.pragma_update(None, "query_only", true)?;

    let transaction = database.transaction()?;
    let has_requests: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'requests')",
        [],
        |row| row.get(0),
    )?;
    if !has_requests {
        transaction.commit()?;
        return Ok(None);
    }
    let cancelled = if super::has_cancelled_column(&transaction)? {
        "cancelled"
    } else {
        "0"
    };
    let since = match scope {
        StatsScope::Days(days) => {
            let offset = format!("-{} days", days.saturating_sub(1));
            Some(transaction.query_row(
                "SELECT unixepoch('now', 'localtime', 'start of day', ?1, 'utc')",
                [offset],
                |row| row.get::<_, i64>(0),
            )?)
        }
        StatsScope::Session(_) => None,
    };
    let (filter, parameter): (&str, &dyn ToSql) = match (scope, &since) {
        (StatsScope::Session(id), _) => ("session_id = ?1", id),
        (StatsScope::Days(_), Some(cutoff)) => ("recorded_at >= ?1", cutoff),
        (StatsScope::Days(_), None) => unreachable!(),
    };

    struct TotalsRow {
        attempts: u64,
        failed: u64,
        cancelled: u64,
        cost_usd: Option<f64>,
        unpriced: u64,
        estimated_savings_usd: Option<f64>,
        estimated_tokens_saved: u64,
        bytes_before: u64,
        bytes_after: u64,
        prompt_tokens: u64,
        cache_read: u64,
    }

    let totals = transaction.query_row(
        &format!(
            "SELECT COUNT(*),
                    COALESCE(SUM(failed), 0),
                    COALESCE(SUM({cancelled}), 0),
                    SUM(cost_usd),
                    COALESCE(SUM(cost_usd IS NULL AND failed = 0 AND NOT {cancelled} AND (
                        input_tokens IS NOT NULL OR output_tokens IS NOT NULL
                        OR cache_read_input_tokens IS NOT NULL OR cache_creation_input_tokens IS NOT NULL
                    )), 0),
                    SUM(estimated_savings_usd),
                    COALESCE(SUM(estimated_tokens_saved), 0),
                    COALESCE(SUM(bytes_before), 0),
                    COALESCE(SUM(bytes_after), 0),
                    COALESCE(SUM(COALESCE(input_tokens, 0) + CASE WHEN protocol = 'anthropic' THEN
                        COALESCE(cache_read_input_tokens, 0) + COALESCE(cache_creation_input_tokens, 0)
                        ELSE 0 END), 0),
                    COALESCE(SUM(cache_read_input_tokens), 0)
             FROM requests WHERE {filter}"
        ),
        [parameter],
        |row| {
            Ok(TotalsRow {
                attempts: row.get(0)?,
                failed: row.get(1)?,
                cancelled: row.get(2)?,
                cost_usd: row.get(3)?,
                unpriced: row.get(4)?,
                estimated_savings_usd: row.get(5)?,
                estimated_tokens_saved: row.get(6)?,
                bytes_before: row.get(7)?,
                bytes_after: row.get(8)?,
                prompt_tokens: row.get(9)?,
                cache_read: row.get(10)?,
            })
        },
    )?;

    let mut channel_query = transaction.prepare(&format!(
        "WITH ranked AS (
             SELECT provider, failed, {cancelled} AS was_cancelled, latency_ms,
                    ROW_NUMBER() OVER (
                        PARTITION BY provider
                        ORDER BY CASE WHEN {cancelled} THEN 1 ELSE 0 END, latency_ms
                    ) AS rank,
                    COUNT(*) FILTER (WHERE NOT {cancelled}) OVER (PARTITION BY provider) AS measured,
                    COUNT(*) OVER (PARTITION BY provider) AS samples
             FROM requests WHERE {filter}
         )
         SELECT provider, MAX(samples), SUM(failed), SUM(was_cancelled),
                MAX(CASE WHEN rank = measured - measured / 20 THEN latency_ms END)
         FROM ranked GROUP BY provider ORDER BY provider"
    ))?;
    let channels = channel_query
        .query_map([parameter], |row| {
            Ok(ChannelStats {
                provider: row.get(0)?,
                attempts: row.get(1)?,
                failed: row.get(2)?,
                cancelled: row.get(3)?,
                p95_ms: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(channel_query);

    let mut model_query = transaction.prepare(&format!(
        "SELECT model, COUNT(*),
                COALESCE(SUM(input_tokens), 0),
                COALESCE(SUM(output_tokens), 0),
                COALESCE(SUM(cache_read_input_tokens), 0),
                SUM(cost_usd),
                SUM(estimated_savings_usd)
         FROM requests WHERE {filter}
         GROUP BY model
         ORDER BY COALESCE(SUM(cost_usd), -1.0) DESC, COUNT(*) DESC, model ASC
         LIMIT 30"
    ))?;
    let models = model_query
        .query_map([parameter], |row| {
            Ok(ModelStats {
                model: row.get(0)?,
                attempts: row.get(1)?,
                input_tokens: row.get(2)?,
                output_tokens: row.get(3)?,
                cache_read: row.get(4)?,
                cost_usd: row.get(5)?,
                estimated_savings_usd: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(model_query);
    transaction.commit()?;

    let compression_reduction_pct = (totals.bytes_before > 0).then(|| {
        totals.bytes_before.saturating_sub(totals.bytes_after) as f64 * 100.0
            / totals.bytes_before as f64
    });
    let cache_hit_ratio_pct = (totals.prompt_tokens > 0)
        .then(|| totals.cache_read as f64 * 100.0 / totals.prompt_tokens as f64);

    Ok(Some(StatsSummary {
        attempts: totals.attempts,
        failed: totals.failed,
        cancelled: totals.cancelled,
        cost_usd: totals.cost_usd,
        unpriced: totals.unpriced,
        estimated_savings_usd: totals.estimated_savings_usd,
        estimated_tokens_saved: totals.estimated_tokens_saved,
        bytes_before: totals.bytes_before,
        bytes_after: totals.bytes_after,
        compression_reduction_pct,
        prompt_tokens: totals.prompt_tokens,
        cache_read: totals.cache_read,
        cache_hit_ratio_pct,
        channels,
        models,
    }))
}

pub fn format_one_line_summary(summary: &StatsSummary, language: Language) -> String {
    let tokens = format_u64(summary.estimated_tokens_saved);
    let compression = match summary.compression_reduction_pct {
        Some(pct) => format!("{tokens} tokens ({pct:.1}%)"),
        None => format!("{tokens} tokens"),
    };
    let mut parts = Vec::new();
    match language {
        Language::SimplifiedChinese => {
            parts.push(format!("本次会话 {} 次请求", summary.attempts));
            parts.push(format!("压缩节省 {compression}"));
            if let Some(cache) = summary.cache_hit_ratio_pct {
                parts.push(format!("缓存命中 {cache:.1}%"));
            }
            if let Some(cost) = summary.cost_usd {
                let mut spend = format!("预计花费 {}", format_usd(cost));
                if let Some(saved) = summary.estimated_savings_usd.filter(|&v| v > 0.0) {
                    spend.push_str(&format!("（省 {}）", format_usd(saved)));
                }
                parts.push(spend);
            }
        }
        Language::English => {
            parts.push(format!("Session: {} requests", summary.attempts));
            parts.push(format!("saved {compression}"));
            if let Some(cache) = summary.cache_hit_ratio_pct {
                parts.push(format!("cache {cache:.1}%"));
            }
            if let Some(cost) = summary.cost_usd {
                let mut spend = format!("spend {}", format_usd(cost));
                if let Some(saved) = summary.estimated_savings_usd.filter(|&v| v > 0.0) {
                    spend.push_str(&format!(" (saved {})", format_usd(saved)));
                }
                parts.push(spend);
            }
        }
    }
    format!("[Slim] {}", parts.join(" · "))
}

pub fn format_stats_report(
    summary: &StatsSummary,
    scope: &StatsScope,
    language: Language,
) -> String {
    let header = match (scope, language) {
        (StatsScope::Days(1), Language::SimplifiedChinese) => "Slim · 今日统计（本地时间）".into(),
        (StatsScope::Days(1), Language::English) => "Slim · Today (local)".into(),
        (StatsScope::Days(days), Language::SimplifiedChinese) => {
            format!("Slim · 近 {days} 天统计（本地时间）")
        }
        (StatsScope::Days(days), Language::English) => {
            format!("Slim · Last {days} days (local)")
        }
        (StatsScope::Session(id), Language::SimplifiedChinese) => {
            format!("Slim · 会话统计 {id}")
        }
        (StatsScope::Session(id), Language::English) => format!("Slim · Session {id}"),
    };
    let mut lines = vec![header];
    let spend = summary.cost_usd.map_or_else(|| "—".into(), format_usd);
    let saved_usd = summary
        .estimated_savings_usd
        .map_or_else(|| "—".into(), format_usd);
    let tokens = format_u64(summary.estimated_tokens_saved);
    let reduction = summary
        .compression_reduction_pct
        .map_or_else(|| "—".into(), |pct| format!("{pct:.1}%"));
    let cache = summary
        .cache_hit_ratio_pct
        .map_or_else(|| "—".into(), |pct| format!("{pct:.1}%"));

    match language {
        Language::SimplifiedChinese => {
            let mut req_line = format!(
                "请求：{} 次（失败 {}，取消 {}）",
                summary.attempts, summary.failed, summary.cancelled
            );
            if summary.unpriced > 0 {
                req_line.push_str(&format!(" · {} 条用量暂无定价", summary.unpriced));
            }
            lines.push(req_line);
            lines.push(format!(
                "压缩：节省约 {tokens} tokens · 字节缩减 {reduction}（{} -> {} B）",
                format_u64(summary.bytes_before),
                format_u64(summary.bytes_after)
            ));
            lines.push(format!(
                "费用：预计花费 {spend} · 预计节省 {saved_usd} · 缓存命中 {cache}"
            ));
        }
        Language::English => {
            let mut req_line = format!(
                "Requests: {} ({} failed, {} cancelled)",
                summary.attempts, summary.failed, summary.cancelled
            );
            if summary.unpriced > 0 {
                req_line.push_str(&format!(" · {} unpriced", summary.unpriced));
            }
            lines.push(req_line);
            lines.push(format!(
                "Compression: ~{tokens} tokens saved · {reduction} fewer bytes ({} -> {} B)",
                format_u64(summary.bytes_before),
                format_u64(summary.bytes_after)
            ));
            lines.push(format!(
                "Cost: spend {spend} · est. savings {saved_usd} · cache hit {cache}"
            ));
        }
    }

    if !summary.channels.is_empty() {
        lines.push(String::new());
        lines.push(language.text("Channels:", "渠道明细：").to_owned());
        for channel in &summary.channels {
            let measured = channel.attempts.saturating_sub(channel.cancelled);
            let error_rate = if measured == 0 {
                "—".into()
            } else {
                format!("{:.1}%", channel.failed as f64 * 100.0 / measured as f64)
            };
            let p95 = channel
                .p95_ms
                .map_or_else(|| "—".into(), |ms| format!("{ms}ms"));
            match language {
                Language::SimplifiedChinese => lines.push(format!(
                    "  - {}：{} 次请求 · 错误率 {} · P95 {}",
                    channel.provider, channel.attempts, error_rate, p95
                )),
                Language::English => lines.push(format!(
                    "  - {}: {} attempts · error {} · P95 {}",
                    channel.provider, channel.attempts, error_rate, p95
                )),
            }
        }
    }
    if !summary.models.is_empty() {
        lines.push(String::new());
        lines.push(language.text("Models:", "模型明细：").to_owned());
        for model in &summary.models {
            let cost = model.cost_usd.map_or_else(|| "—".into(), format_usd);
            match language {
                Language::SimplifiedChinese => lines.push(format!(
                    "  - {}：{} 次请求 · 花费 {} · 输入 {} / 输出 {}",
                    model.model,
                    model.attempts,
                    cost,
                    format_u64(model.input_tokens),
                    format_u64(model.output_tokens)
                )),
                Language::English => lines.push(format!(
                    "  - {}: {} attempts · spend {} · in {} / out {}",
                    model.model,
                    model.attempts,
                    cost,
                    format_u64(model.input_tokens),
                    format_u64(model.output_tokens)
                )),
            }
        }
    }
    lines.join("\n")
}

fn format_usd(amount: f64) -> String {
    if amount > 0.0 && amount < 0.01 {
        format!("${amount:.4}")
    } else {
        format!("${amount:.2}")
    }
}

fn format_u64(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::SCHEMA;

    #[test]
    fn reads_days_and_session_stats_and_formats_summaries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("telemetry.sqlite3");
        {
            let conn = Connection::open(&db)?;
            conn.execute_batch(SCHEMA)?;
            conn.execute(
                "INSERT INTO requests (
                    recorded_at, provider, protocol, model, session_id, status, failed, cancelled,
                    latency_ms, bytes_before, bytes_after, estimated_tokens_saved, estimated_savings_usd,
                    input_tokens, output_tokens, cache_read_input_tokens, cost_usd
                ) VALUES
                    (unixepoch(), 'deepseek', 'anthropic', 'deepseek-v4-pro', 's1', 200, 0, 0, 500, 10000, 2000, 2000, 0.00264, 500, 100, 1500, 0.012),
                    (unixepoch() - 2 * 86400, 'deepseek', 'anthropic', 'deepseek-v4-pro', 's2', 200, 0, 0, 900, 4000, 1000, 750, 0.001, 1000, 50, 0, 0.005),
                    (unixepoch(), 'deepseek', 'anthropic', 'deepseek-v4-pro', 's1', 200, 0, 1, 9999, NULL, NULL, NULL, NULL, 400, NULL, NULL, NULL)",
                [],
            )?;
        }

        let today = read_stats(&db, &StatsScope::Days(1))?.unwrap();
        assert_eq!(today.attempts, 2);
        assert_eq!(today.cancelled, 1);
        assert_eq!(today.unpriced, 0);
        assert_eq!(today.estimated_tokens_saved, 2000);
        assert_eq!(today.channels.len(), 1);
        assert_eq!(today.channels[0].p95_ms, Some(500));
        assert_eq!(today.models.len(), 1);
        assert_eq!(today.models[0].model, "deepseek-v4-pro");
        assert!((today.models[0].cost_usd.unwrap() - 0.012).abs() < 1e-12);

        let week = read_stats(&db, &StatsScope::Days(7))?.unwrap();
        assert_eq!(week.attempts, 3);
        assert_eq!(week.estimated_tokens_saved, 2750);

        let session = read_stats(&db, &StatsScope::Session("s1".into()))?.unwrap();
        assert_eq!(session.attempts, 2);
        let one_line = format_one_line_summary(&session, Language::SimplifiedChinese);
        assert!(one_line.contains("2,000 tokens (80.0%)"), "{one_line}");
        assert!(one_line.contains("$0.01"), "{one_line}");

        let report = format_stats_report(&week, &StatsScope::Days(7), Language::English);
        assert!(report.contains("Last 7 days"), "{report}");
        assert!(report.contains("2,750 tokens"), "{report}");
        Ok(())
    }
}
