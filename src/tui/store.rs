use std::{path::Path, time::Duration};

use anyhow::Result;
use rusqlite::{Connection, OpenFlags, ToSql};

pub(super) struct Dashboard {
    pub totals: Totals,
    pub today_cost_usd: f64,
    pub channels: Vec<Channel>,
    pub models: Vec<ModelCost>,
    pub recent: Vec<Recent>,
    pub sessions: Vec<SessionSummary>,
}

pub(super) struct Totals {
    pub attempts: u64,
    pub cost_usd: Option<f64>,
    pub unpriced: u64,
    pub estimated_savings_usd: Option<f64>,
    pub estimated_tokens_saved: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub prompt_tokens: u64,
    pub cache_read: u64,
}

pub(super) struct Channel {
    pub provider: String,
    pub health: Option<String>,
    pub attempts: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub p95_ms: Option<u64>,
}

pub(super) struct ModelCost {
    pub model: String,
    pub attempts: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read: u64,
    pub cost_usd: Option<f64>,
    pub estimated_savings_usd: Option<f64>,
}

pub(super) struct Recent {
    pub id: i64,
    pub time: String,
    pub provider: String,
    pub protocol: String,
    pub model: String,
    pub status: Option<u16>,
    pub failed: bool,
    pub cancelled: bool,
    pub latency_ms: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub estimated_tokens_saved: u64,
    pub estimated_savings_usd: Option<f64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub session_id: Option<String>,
    pub blob_paths: Vec<String>,
}

pub(super) struct SessionSummary {
    pub session_id: String,
    pub attempts: u64,
    pub cost_usd: Option<f64>,
    pub last_seen: String,
}

pub(super) struct DashboardReader<'a> {
    path: &'a Path,
    database: Option<Connection>,
}

impl<'a> DashboardReader<'a> {
    pub(super) fn new(path: &'a Path) -> Self {
        Self {
            path,
            database: None,
        }
    }

    pub(super) fn read(&mut self, session: Option<&str>, days: u32) -> Result<Option<Dashboard>> {
        if self.database.is_none() {
            if !self.path.try_exists()? {
                return Ok(None);
            }
            // A writable SQLite handle can rebuild missing WAL shared memory.
            let database =
                Connection::open_with_flags(self.path, OpenFlags::SQLITE_OPEN_READ_WRITE).or_else(
                    |_| Connection::open_with_flags(self.path, OpenFlags::SQLITE_OPEN_READ_ONLY),
                )?;
            database.busy_timeout(Duration::from_millis(100))?;
            database.pragma_update(None, "query_only", true)?;
            self.database = Some(database);
        }
        let result = read_dashboard(self.database.as_mut().unwrap(), session, days.max(1));
        if result.is_err() {
            self.database = None;
        }
        Ok(Some(result?))
    }
}

fn read_dashboard(
    database: &mut Connection,
    session: Option<&str>,
    days: u32,
) -> rusqlite::Result<Dashboard> {
    let transaction = database.transaction()?;
    let today_cutoff: i64 = transaction.query_row(
        "SELECT unixepoch('now', 'localtime', 'start of day', 'utc')",
        [],
        |row| row.get(0),
    )?;
    let window_cutoff = if days <= 1 {
        today_cutoff
    } else {
        let offset = format!("-{} days", days.saturating_sub(1));
        transaction.query_row(
            "SELECT unixepoch('now', 'localtime', 'start of day', ?1, 'utc')",
            [offset],
            |row| row.get(0),
        )?
    };
    // A standalone dashboard may open a database written by an older proxy.
    let cancelled = if crate::telemetry::has_cancelled_column(&transaction)? {
        "cancelled"
    } else {
        "0"
    };
    let blob_paths = if crate::telemetry::has_blob_paths_column(&transaction)? {
        "blob_paths"
    } else {
        "NULL"
    };
    let totals = read_totals(&transaction, window_cutoff, session, cancelled)?;
    let today_cost_usd = if session.is_none() && days <= 1 {
        totals.cost_usd.unwrap_or(0.0)
    } else {
        transaction.query_row(
            "SELECT COALESCE(SUM(cost_usd), 0.0) FROM requests WHERE recorded_at >= ?1",
            [today_cutoff],
            |row| row.get(0),
        )?
    };
    let channels = read_channels(&transaction, window_cutoff, cancelled)?;
    let models = read_models(&transaction, window_cutoff, session)?;
    let recent = read_recent(&transaction, session, cancelled, blob_paths)?;
    let sessions = read_sessions(&transaction)?;
    transaction.commit()?;
    Ok(Dashboard {
        totals,
        today_cost_usd,
        channels,
        models,
        recent,
        sessions,
    })
}

fn read_totals(
    connection: &Connection,
    midnight: i64,
    session: Option<&str>,
    cancelled: &str,
) -> rusqlite::Result<Totals> {
    let (filter, parameter): (_, &dyn ToSql) = if session.is_some() {
        ("session_id = ?1", &session)
    } else {
        ("recorded_at >= ?1", &midnight)
    };
    connection.query_row(
        &format!("SELECT COUNT(*), SUM(cost_usd),
                COALESCE(SUM(cost_usd IS NULL AND failed = 0 AND NOT {cancelled} AND (
                    input_tokens IS NOT NULL OR output_tokens IS NOT NULL
                    OR cache_read_input_tokens IS NOT NULL OR cache_creation_input_tokens IS NOT NULL
                )), 0),
                SUM(estimated_savings_usd), COALESCE(SUM(estimated_tokens_saved), 0),
                COALESCE(SUM(bytes_before), 0), COALESCE(SUM(bytes_after), 0),
                COALESCE(SUM(COALESCE(input_tokens, 0) + CASE WHEN protocol = 'anthropic' THEN
                    COALESCE(cache_read_input_tokens, 0) + COALESCE(cache_creation_input_tokens, 0)
                    ELSE 0 END), 0),
                COALESCE(SUM(cache_read_input_tokens), 0)
         FROM requests WHERE {filter}"),
        [parameter],
        |row| {
            Ok(Totals {
                attempts: row.get(0)?,
                cost_usd: row.get(1)?,
                unpriced: row.get(2)?,
                estimated_savings_usd: row.get(3)?,
                estimated_tokens_saved: row.get(4)?,
                bytes_before: row.get(5)?,
                bytes_after: row.get(6)?,
                prompt_tokens: row.get(7)?,
                cache_read: row.get(8)?,
            })
        },
    )
}

fn read_channels(
    connection: &Connection,
    midnight: i64,
    cancelled: &str,
) -> rusqlite::Result<Vec<Channel>> {
    let live_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'live_provider_health')",
        [],
        |row| row.get(0),
    )?;
    let live_channels = if live_table {
        "SELECT provider, state FROM (
             SELECT provider, state,
                    ROW_NUMBER() OVER (PARTITION BY provider ORDER BY expires_at_ms DESC, instance) AS rank
             FROM live_provider_health WHERE expires_at_ms > CAST(unixepoch('subsec') * 1000 AS INTEGER)
         ) WHERE rank = 1"
    } else {
        "SELECT NULL AS provider, NULL AS state WHERE 0"
    };
    // Nearest-rank P95 is ceil(n * 0.95), computed as n - floor(n / 20).
    let mut query = connection.prepare_cached(&format!(
        "WITH active AS ({live_channels}), ranked AS (
             SELECT provider, failed, {cancelled} AS was_cancelled, latency_ms,
                    ROW_NUMBER() OVER (PARTITION BY provider ORDER BY CASE WHEN {cancelled} THEN 1 ELSE 0 END, latency_ms) AS rank,
                    COUNT(*) FILTER (WHERE NOT {cancelled}) OVER (PARTITION BY provider) AS measured,
                    COUNT(*) OVER (PARTITION BY provider) AS samples
             FROM requests WHERE recorded_at >= ?1
         ), daily AS (
             SELECT provider, MAX(samples) AS attempts, SUM(failed) AS failures, SUM(was_cancelled) AS cancellations,
                    MAX(CASE WHEN rank = measured - measured / 20 THEN latency_ms END) AS p95_ms
             FROM ranked GROUP BY provider
         ), channels AS (
             SELECT provider FROM active UNION SELECT provider FROM daily
         )
         SELECT channels.provider, active.state,
                COALESCE(daily.attempts, 0), COALESCE(daily.failures, 0), daily.p95_ms, COALESCE(daily.cancellations, 0)
         FROM channels LEFT JOIN active ON channels.provider = active.provider
         LEFT JOIN daily ON channels.provider = daily.provider
         ORDER BY channels.provider",
    ))?;
    query
        .query_map([midnight], |row| {
            Ok(Channel {
                provider: row.get(0)?,
                health: row.get(1)?,
                attempts: row.get(2)?,
                failed: row.get(3)?,
                p95_ms: row.get(4)?,
                cancelled: row.get(5)?,
            })
        })?
        .collect()
}

fn read_models(
    connection: &Connection,
    midnight: i64,
    session: Option<&str>,
) -> rusqlite::Result<Vec<ModelCost>> {
    let (filter, parameter): (_, &dyn ToSql) = if session.is_some() {
        ("session_id = ?1", &session)
    } else {
        ("recorded_at >= ?1", &midnight)
    };
    let mut query = connection.prepare_cached(&format!(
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
    query
        .query_map([parameter], |row| {
            Ok(ModelCost {
                model: row.get(0)?,
                attempts: row.get(1)?,
                input_tokens: row.get(2)?,
                output_tokens: row.get(3)?,
                cache_read: row.get(4)?,
                cost_usd: row.get(5)?,
                estimated_savings_usd: row.get(6)?,
            })
        })?
        .collect()
}

fn read_recent(
    connection: &Connection,
    session: Option<&str>,
    cancelled: &str,
    blob_paths: &str,
) -> rusqlite::Result<Vec<Recent>> {
    let session_parameter: [&dyn ToSql; 1] = [&session];
    let (filter, parameters) = if session.is_some() {
        ("WHERE session_id = ?1", session_parameter.as_slice())
    } else {
        ("", &[][..])
    };
    let mut query = connection.prepare_cached(&format!(
        "SELECT id,
                COALESCE(strftime('%m-%d %H:%M', recorded_at, 'unixepoch', 'localtime'), '—'),
                provider, protocol, model, status, failed, latency_ms,
                COALESCE(bytes_before, 0), COALESCE(bytes_after, 0),
                COALESCE(estimated_tokens_saved, 0), estimated_savings_usd,
                input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens,
                cost_usd, session_id, {cancelled}, {blob_paths}
         FROM requests {filter} ORDER BY recorded_at DESC, id DESC LIMIT 50",
    ))?;
    query
        .query_map(parameters, |row| {
            let raw_blobs: Option<String> = row.get(19)?;
            Ok(Recent {
                id: row.get(0)?,
                time: row.get(1)?,
                provider: row.get(2)?,
                protocol: row.get(3)?,
                model: row.get(4)?,
                status: row.get(5)?,
                failed: row.get(6)?,
                latency_ms: row.get(7)?,
                bytes_before: row.get(8)?,
                bytes_after: row.get(9)?,
                estimated_tokens_saved: row.get(10)?,
                estimated_savings_usd: row.get(11)?,
                input_tokens: row.get(12)?,
                output_tokens: row.get(13)?,
                cache_read_input_tokens: row.get(14)?,
                cache_creation_input_tokens: row.get(15)?,
                cost_usd: row.get(16)?,
                session_id: row.get(17)?,
                cancelled: row.get(18)?,
                blob_paths: parse_blob_paths(raw_blobs.as_deref()),
            })
        })?
        .collect()
}

fn read_sessions(connection: &Connection) -> rusqlite::Result<Vec<SessionSummary>> {
    let mut query = connection.prepare_cached(
        "SELECT session_id, COUNT(*), SUM(cost_usd),
                COALESCE(strftime('%m-%d %H:%M', MAX(recorded_at), 'unixepoch', 'localtime'), '—')
         FROM requests
         WHERE session_id IS NOT NULL AND session_id != ''
         GROUP BY session_id
         ORDER BY MAX(recorded_at) DESC, MAX(id) DESC
         LIMIT 30",
    )?;
    query
        .query_map([], |row| {
            Ok(SessionSummary {
                session_id: row.get(0)?,
                attempts: row.get(1)?,
                cost_usd: row.get(2)?,
                last_seen: row.get(3)?,
            })
        })?
        .collect()
}

fn parse_blob_paths(raw: Option<&str>) -> Vec<String> {
    let Some(text) = raw else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<String>>(text).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::Telemetry;
    use rusqlite::{config::DbConfig, params};

    #[test]
    fn reads_live_channels_models_sessions_blobs_and_handles_legacy_schema() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("telemetry.sqlite3");
        let (telemetry, writer) = Telemetry::start(&path)?;
        drop(telemetry);
        writer.join().unwrap();
        {
            let database = Connection::open(&path)?;
            database.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
            for latency in 1..=20 {
                let session = if latency % 2 == 0 { "target" } else { "other" };
                let blobs = if latency == 2 {
                    Some(r#"["/tmp/.slim/blobs/a1b2.txt"]"#)
                } else {
                    None
                };
                database.execute(
                    "INSERT INTO requests (
                        recorded_at, provider, protocol, model, session_id, failed, latency_ms,
                        input_tokens, output_tokens, cost_usd, blob_paths
                    ) VALUES (unixepoch(), 'live', 'openai', 'gpt', ?1, ?2, ?3, 100, 20, 0.005, ?4)",
                    params![session, latency == 20, latency, blobs],
                )?;
            }
            database.execute_batch(
                "INSERT INTO requests (recorded_at,provider,protocol,model,failed,latency_ms,cost_usd) VALUES
                    (unixepoch(),'offline','openai','gpt-mini',1,70,NULL),
                    (unixepoch(),'offline','openai','gpt-mini',0,20,0.001),
                    (unixepoch() - 172800,'removed','openai','gpt',0,999,0.02);
                INSERT INTO live_provider_health VALUES
                    ('alive','live','closed',CAST(unixepoch('subsec') * 1000 AS INTEGER) + 60000),
                    ('older','live','open',CAST(unixepoch('subsec') * 1000 AS INTEGER) + 30000),
                    ('alive','idle','half-open',CAST(unixepoch('subsec') * 1000 AS INTEGER) + 60000),
                    ('dead','offline','open',1), ('dead','removed','open',1);",
            )?;
            database.execute(
                "INSERT INTO requests (recorded_at,provider,protocol,model,failed,cancelled,latency_ms,input_tokens)
                 VALUES (unixepoch(),'live','openai','interrupted',0,1,9999,500)",
                [],
            )?;
            database.execute(
                "INSERT INTO requests (recorded_at,provider,protocol,model,failed,cancelled,latency_ms,input_tokens)
                 VALUES (unixepoch(),'offline','openai','mid-error',1,0,15,500)",
                [],
            )?;
        }
        if directory.path().join("telemetry.sqlite3-shm").exists() {
            std::fs::remove_file(directory.path().join("telemetry.sqlite3-shm"))?;
        }
        assert!(directory.path().join("telemetry.sqlite3-wal").is_file());
        let mut reader = DashboardReader::new(&path);
        let data = reader.read(Some("target"), 1)?.unwrap();
        assert_eq!(data.totals.attempts, 10);
        assert_eq!(data.recent.len(), 10);
        assert_eq!(data.channels.len(), 3);
        assert_eq!(data.models.len(), 1);
        assert_eq!(data.models[0].model, "gpt");
        assert!((data.models[0].cost_usd.unwrap() - 0.05).abs() < 1e-12);
        assert_eq!(data.sessions.len(), 2);
        assert!(
            data.recent
                .iter()
                .any(|request| request.blob_paths == ["/tmp/.slim/blobs/a1b2.txt"])
        );
        let idle = &data.channels[0];
        assert_eq!(idle.provider, "idle");
        assert_eq!(idle.health.as_deref(), Some("half-open"));
        assert_eq!((idle.attempts, idle.failed, idle.p95_ms), (0, 0, None));
        let live = &data.channels[1];
        assert_eq!(live.provider, "live");
        assert_eq!(live.health.as_deref(), Some("closed"));
        assert_eq!(
            (live.attempts, live.failed, live.cancelled, live.p95_ms),
            (21, 1, 1, Some(19))
        );
        let offline = &data.channels[2];
        assert_eq!(offline.provider, "offline");
        assert_eq!(offline.health, None);
        assert_eq!(
            (offline.attempts, offline.failed, offline.p95_ms),
            (3, 2, Some(70))
        );
        let today = reader.read(None, 1)?.unwrap();
        assert_eq!(today.totals.attempts, 24);
        assert_eq!(today.totals.unpriced, 0);
        assert!(today.models.len() >= 2);
        assert_eq!(today.models[0].model, "gpt");
        assert!(
            today
                .recent
                .iter()
                .any(|request| request.model == "interrupted"
                    && request.cancelled
                    && !request.failed)
        );
        let week = reader.read(None, 7)?.unwrap();
        assert_eq!(week.totals.attempts, 25);
        assert!(week.totals.cost_usd.unwrap() > today.totals.cost_usd.unwrap());
        assert!((week.today_cost_usd - today.totals.cost_usd.unwrap()).abs() < 1e-12);
        assert!(week.channels.iter().any(|ch| ch.provider == "removed"));
        Connection::open(&path)?.execute_batch(
            "DROP TABLE live_provider_health;
             ALTER TABLE requests DROP COLUMN cancelled;
             ALTER TABLE requests DROP COLUMN blob_paths;",
        )?;
        let history = reader.read(None, 1)?.unwrap();
        assert_eq!(history.channels.len(), 2);
        assert!(
            history
                .channels
                .iter()
                .all(|channel| channel.health.is_none())
        );
        assert!(
            history
                .recent
                .iter()
                .all(|request| request.blob_paths.is_empty())
        );
        let (telemetry, writer) = Telemetry::start(&path)?;
        drop(telemetry);
        writer.join().unwrap();
        let reopened = Connection::open(&path)?;
        assert!(crate::telemetry::has_cancelled_column(&reopened)?);
        assert!(crate::telemetry::has_blob_paths_column(&reopened)?);
        Ok(())
    }
}
