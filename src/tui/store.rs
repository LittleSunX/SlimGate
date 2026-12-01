use std::{path::Path, time::Duration};

use anyhow::Result;
use rusqlite::{Connection, OpenFlags, ToSql};

pub(super) struct Dashboard {
    pub totals: Totals,
    pub channels: Vec<Channel>,
    pub recent: Vec<Recent>,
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
    pub p95_ms: Option<u64>,
}

pub(super) struct Recent {
    pub time: String,
    pub provider: String,
    pub model: String,
    pub status: Option<u16>,
    pub failed: bool,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub session_id: Option<String>,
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

    pub(super) fn read(&mut self, session: Option<&str>) -> Result<Option<Dashboard>> {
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
        let result = read_dashboard(self.database.as_mut().unwrap(), session);
        if result.is_err() {
            self.database = None;
        }
        Ok(Some(result?))
    }
}

fn read_dashboard(database: &mut Connection, session: Option<&str>) -> rusqlite::Result<Dashboard> {
    let transaction = database.transaction()?;
    let midnight: i64 = transaction.query_row(
        "SELECT unixepoch('now', 'localtime', 'start of day', 'utc')",
        [],
        |row| row.get(0),
    )?;
    let totals = read_totals(&transaction, midnight, session)?;
    let channels = read_channels(&transaction, midnight)?;
    let recent = read_recent(&transaction, session)?;
    transaction.commit()?;
    Ok(Dashboard {
        totals,
        channels,
        recent,
    })
}

fn read_totals(
    connection: &Connection,
    midnight: i64,
    session: Option<&str>,
) -> rusqlite::Result<Totals> {
    let (filter, parameter): (_, &dyn ToSql) = if session.is_some() {
        ("session_id = ?1", &session)
    } else {
        ("recorded_at >= ?1", &midnight)
    };
    connection.query_row(
        &format!("SELECT COUNT(*), SUM(cost_usd),
                COALESCE(SUM(cost_usd IS NULL AND (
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

fn read_channels(connection: &Connection, midnight: i64) -> rusqlite::Result<Vec<Channel>> {
    let live_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'live_provider_health')",
        [],
        |row| row.get(0),
    )?;
    if !live_table {
        return Ok(Vec::new());
    }
    // Nearest-rank P95 is ceil(n * 0.95), computed as n - floor(n / 20).
    let mut query = connection.prepare_cached(
        "WITH active AS (
             SELECT provider, state,
                    ROW_NUMBER() OVER (PARTITION BY provider ORDER BY expires_at_ms DESC, instance) AS rank
             FROM live_provider_health WHERE expires_at_ms > CAST(unixepoch('subsec') * 1000 AS INTEGER)
         ), ranked AS (
             SELECT requests.provider, requests.failed, requests.latency_ms,
                    ROW_NUMBER() OVER (PARTITION BY requests.provider ORDER BY requests.latency_ms) AS rank,
                    COUNT(*) OVER (PARTITION BY requests.provider) AS samples
             FROM active JOIN requests ON requests.provider = active.provider
             WHERE active.rank = 1 AND requests.recorded_at >= ?1
         ), daily AS (
             SELECT provider, MAX(samples) AS attempts, SUM(failed) AS failures,
                    MAX(CASE WHEN rank = samples - samples / 20 THEN latency_ms END) AS p95_ms
             FROM ranked GROUP BY provider
         )
         SELECT active.provider, active.state,
                COALESCE(daily.attempts, 0), COALESCE(daily.failures, 0), daily.p95_ms
         FROM active LEFT JOIN daily ON active.provider = daily.provider
         WHERE active.rank = 1 ORDER BY active.provider",
    )?;
    query
        .query_map([midnight], |row| {
            Ok(Channel {
                provider: row.get(0)?,
                health: row.get(1)?,
                attempts: row.get(2)?,
                failed: row.get(3)?,
                p95_ms: row.get(4)?,
            })
        })?
        .collect()
}

fn read_recent(connection: &Connection, session: Option<&str>) -> rusqlite::Result<Vec<Recent>> {
    let session_parameter: [&dyn ToSql; 1] = [&session];
    let (filter, parameters) = if session.is_some() {
        ("WHERE session_id = ?1", session_parameter.as_slice())
    } else {
        ("", &[][..])
    };
    let mut query = connection.prepare_cached(&format!(
        "SELECT COALESCE(strftime('%m-%d %H:%M', recorded_at, 'unixepoch', 'localtime'), '—'),
                provider, model, status, failed,
                COALESCE(bytes_before, 0), COALESCE(bytes_after, 0), session_id
         FROM requests {filter} ORDER BY recorded_at DESC, id DESC LIMIT 50",
    ))?;
    query
        .query_map(parameters, |row| {
            Ok(Recent {
                time: row.get(0)?,
                provider: row.get(1)?,
                model: row.get(2)?,
                status: row.get(3)?,
                failed: row.get(4)?,
                bytes_before: row.get(5)?,
                bytes_after: row.get(6)?,
                session_id: row.get(7)?,
            })
        })?
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::Telemetry;
    use rusqlite::{config::DbConfig, params};

    #[test]
    fn reads_live_channels_daily_p95_and_session_from_wal_without_shared_memory() -> Result<()> {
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
                database.execute("INSERT INTO requests (recorded_at,provider,protocol,model,session_id,failed,latency_ms) VALUES (unixepoch(),'live','openai','gpt',?1,?2,?3)", params![session, latency == 20, latency])?;
            }
            database.execute_batch("INSERT INTO requests (recorded_at,provider,protocol,model,failed,latency_ms) VALUES (unixepoch(),'removed','openai','gpt',0,999);
                INSERT INTO live_provider_health VALUES ('alive','live','closed',CAST(unixepoch('subsec') * 1000 AS INTEGER) + 10000), ('dead','removed','open',1);")?;
        }
        if directory.path().join("telemetry.sqlite3-shm").exists() {
            std::fs::remove_file(directory.path().join("telemetry.sqlite3-shm"))?;
        }
        assert!(directory.path().join("telemetry.sqlite3-wal").is_file());
        let mut reader = DashboardReader::new(&path);
        let data = reader.read(Some("target"))?.unwrap();
        assert_eq!(data.totals.attempts, 10);
        assert_eq!(data.recent.len(), 10);
        assert_eq!(data.channels.len(), 1);
        let live = &data.channels[0];
        assert_eq!(live.provider, "live");
        assert_eq!(live.health.as_deref(), Some("closed"));
        assert_eq!((live.attempts, live.failed, live.p95_ms), (20, 1, Some(19)));
        assert_eq!(reader.read(None)?.unwrap().totals.attempts, 21);
        Ok(())
    }
}
