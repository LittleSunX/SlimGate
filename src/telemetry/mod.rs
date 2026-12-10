pub mod pricing;
pub mod stats;
mod usage;

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use rusqlite::{Connection, TransactionBehavior, params};
use tokio::sync::mpsc;

use crate::config::{Budget, BudgetAction, Config, ModelPrice, Protocol, Storage};
pub use pricing::BuiltinPlatform;
pub use usage::{Usage, UsageObserver};

const QUEUE_CAPACITY: usize = 1_024;
const MAX_BATCH_SIZE: usize = 64;
const HEALTH_LEASE_MS: i64 = 10_000;

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS requests (
        id INTEGER PRIMARY KEY,
        recorded_at INTEGER NOT NULL,
        provider TEXT NOT NULL,
        protocol TEXT NOT NULL,
        model TEXT NOT NULL,
        session_id TEXT,
        status INTEGER,
        failed INTEGER NOT NULL,
        cancelled INTEGER NOT NULL DEFAULT 0,
        latency_ms INTEGER NOT NULL,
        bytes_before INTEGER,
        bytes_after INTEGER,
        estimated_tokens_saved INTEGER,
        estimated_savings_usd REAL,
        input_tokens INTEGER,
        output_tokens INTEGER,
        cache_read_input_tokens INTEGER,
        cache_creation_input_tokens INTEGER,
        cost_usd REAL,
        provider_health TEXT,
        blob_paths TEXT
    );
    CREATE INDEX IF NOT EXISTS requests_recorded_at ON requests(recorded_at);
    CREATE INDEX IF NOT EXISTS requests_provider_recorded_at ON requests(provider, recorded_at);
    CREATE INDEX IF NOT EXISTS requests_session_recorded_at ON requests(session_id, recorded_at)
        WHERE session_id IS NOT NULL;
    CREATE TABLE IF NOT EXISTS live_provider_health (
        instance TEXT NOT NULL,
        provider TEXT NOT NULL,
        state TEXT NOT NULL,
        expires_at_ms INTEGER NOT NULL,
        PRIMARY KEY (instance, provider)
    );
    CREATE INDEX IF NOT EXISTS live_provider_health_expires ON live_provider_health(expires_at_ms);
";

pub fn default_db_path() -> Result<PathBuf> {
    Ok(Config::default_dir()?.join("telemetry.sqlite3"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestOutcome {
    Completed,
    Failed,
    Cancelled,
}

pub(crate) fn has_cancelled_column(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('requests') WHERE name='cancelled')",
        [],
        |r| r.get(0),
    )
}

pub(crate) fn has_blob_paths_column(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('requests') WHERE name='blob_paths')",
        [],
        |r| r.get(0),
    )
}

pub struct RequestMetrics {
    pub provider: String,
    pub protocol: Protocol,
    pub model: String,
    pub session_id: Option<String>,
    pub status: Option<u16>,
    pub outcome: RequestOutcome,
    pub latency: Duration,
    pub compression: Option<(usize, usize)>,
    pub usage: Option<Usage>,
    pub provider_health: Option<String>,
    pub official_provider: bool,
    pub builtin_platform: Option<BuiltinPlatform>,
    pub pricing: Arc<std::collections::BTreeMap<String, ModelPrice>>,
    pub blob_paths: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BudgetScope {
    Daily,
    Session,
}

impl BudgetScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Session => "session",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BudgetViolation {
    pub scope: BudgetScope,
    pub spent_usd: f64,
    pub limit_usd: f64,
    pub action: BudgetAction,
    pub fallback_min_tier: u32,
}

#[derive(Default)]
struct SpendState {
    daily_usd: f64,
    next_midnight_unix: i64,
    sessions: HashMap<String, f64>,
}

struct SpendTracker {
    state: Mutex<SpendState>,
}

impl SpendTracker {
    fn from_database(connection: &Connection) -> Self {
        let (today_start, next_midnight): (i64, i64) = connection
            .query_row(
                "SELECT unixepoch('now', 'localtime', 'start of day', 'utc'),
                        unixepoch('now', 'localtime', 'start of day', '+1 day', 'utc')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap_or_else(|_| {
                let now = unix_millis() / 1000;
                (now - (now % 86_400), now - (now % 86_400) + 86_400)
            });

        let daily_usd: f64 = connection
            .query_row(
                "SELECT COALESCE(SUM(cost_usd), 0.0) FROM requests WHERE recorded_at >= ?1",
                [today_start],
                |row| row.get(0),
            )
            .unwrap_or(0.0);

        let mut sessions = HashMap::new();
        if let Ok(mut stmt) = connection.prepare(
            "SELECT session_id, COALESCE(SUM(cost_usd), 0.0)
             FROM requests
             WHERE session_id IS NOT NULL AND cost_usd IS NOT NULL
             GROUP BY session_id",
        ) && let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
        }) {
            for row in rows.flatten() {
                sessions.insert(row.0, row.1);
            }
        }

        Self {
            state: Mutex::new(SpendState {
                daily_usd,
                next_midnight_unix: next_midnight,
                sessions,
            }),
        }
    }

    fn record(&self, now_unix: i64, session_id: Option<&str>, cost_usd: f64) {
        if !cost_usd.is_finite() || cost_usd <= 0.0 {
            return;
        }
        let mut state = self.state.lock();
        if now_unix >= state.next_midnight_unix && state.next_midnight_unix > 0 {
            state.daily_usd = 0.0;
            while state.next_midnight_unix <= now_unix {
                state.next_midnight_unix += 86_400;
            }
        }
        state.daily_usd += cost_usd;
        if let Some(session) = session_id {
            *state.sessions.entry(session.to_owned()).or_insert(0.0) += cost_usd;
        }
    }

    fn daily_spend(&self, now_unix: i64) -> f64 {
        let mut state = self.state.lock();
        if now_unix >= state.next_midnight_unix && state.next_midnight_unix > 0 {
            state.daily_usd = 0.0;
            while state.next_midnight_unix <= now_unix {
                state.next_midnight_unix += 86_400;
            }
        }
        state.daily_usd
    }

    fn session_spend(&self, session_id: &str) -> f64 {
        self.state
            .lock()
            .sessions
            .get(session_id)
            .copied()
            .unwrap_or(0.0)
    }

    fn refresh_midnight(&self, connection: &Connection) {
        if let Ok(next_midnight) = connection.query_row(
            "SELECT unixepoch('now', 'localtime', 'start of day', '+1 day', 'utc')",
            [],
            |row| row.get::<_, i64>(0),
        ) {
            self.state.lock().next_midnight_unix = next_midnight;
        }
    }
}

#[derive(Clone)]
pub struct Telemetry {
    sender: mpsc::Sender<Message>,
    dropped: Arc<AtomicU64>,
    stopping: Arc<AtomicBool>,
    spend: Arc<SpendTracker>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct ProviderHealth {
    pub provider: String,
    pub state: &'static str,
}

enum Message {
    Request(Box<TimedRequest>),
    Health {
        instance: String,
        snapshot: Vec<ProviderHealth>,
        expires_at_ms: i64,
    },
    RemoveHealth(String),
    Storage(Storage),
    Shutdown,
}

struct TimedRequest {
    recorded_at: i64,
    metrics: RequestMetrics,
}

impl Telemetry {
    pub fn start(path: &Path) -> Result<(Self, JoinHandle<()>)> {
        Self::start_with_storage(path, &Storage::default())
    }

    pub fn start_with_storage(path: &Path, storage: &Storage) -> Result<(Self, JoinHandle<()>)> {
        if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .with_context(|| format!("Could not create {}", parent.display()))?;
        }
        let mut connection = Connection::open(path)
            .with_context(|| format!("Could not open telemetry database {}", path.display()))?;
        connection.busy_timeout(Duration::from_secs(3))?;
        let auto_vacuum: u64 =
            connection.pragma_query_value(None, "auto_vacuum", |row| row.get(0))?;
        if auto_vacuum != 2 {
            connection.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        }
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        connection.pragma_update(None, "journal_size_limit", 4 * 1024 * 1024)?;
        connection.execute_batch(SCHEMA)?;
        let migration = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !has_cancelled_column(&migration)? {
            migration.execute_batch(
                "ALTER TABLE requests ADD COLUMN cancelled INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        if !has_blob_paths_column(&migration)? {
            migration.execute_batch("ALTER TABLE requests ADD COLUMN blob_paths TEXT")?;
        }
        migration.commit()?;

        let spend = Arc::new(SpendTracker::from_database(&connection));
        let spend_for_writer = Arc::clone(&spend);
        let (sender, mut receiver) = mpsc::channel(QUEUE_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        let dropped_for_writer = Arc::clone(&dropped);
        let mut storage = storage.clone();
        let writer = thread::Builder::new().name("slim-telemetry".into()).spawn(move || {
            maintain_database(&mut connection, &storage);
            let mut batch = Vec::with_capacity(MAX_BATCH_SIZE);
            let mut last_maintenance = std::time::Instant::now();
            while let Some(message) = receiver.blocking_recv() {
                let mut messages = Some(message);
                for _ in 0..MAX_BATCH_SIZE {
                    let Some(message) = messages.take().or_else(|| receiver.try_recv().ok()) else { break };
                    let result = match message {
                        Message::Request(entry) => { batch.push(*entry); Ok(()) }
                        Message::Health { instance, snapshot, expires_at_ms } => write_health(&mut connection, &instance, &snapshot, expires_at_ms),
                        Message::RemoveHealth(instance) => connection.execute("DELETE FROM live_provider_health WHERE instance = ?1", [instance]).map(|_| ()),
                        Message::Storage(settings) => { storage = settings; maintain_database(&mut connection, &storage); last_maintenance = std::time::Instant::now(); Ok(()) }
                        Message::Shutdown => { receiver.close(); Ok(()) }
                    };
                    if let Err(error) = result {
                        tracing::warn!(%error, "Could not update telemetry");
                    }
                }
                if !batch.is_empty() && let Err(error) = write_batch(&mut connection, &batch, &storage) {
                    tracing::warn!(%error, records = batch.len(), "Could not write telemetry batch");
                }
                batch.clear();
                if last_maintenance.elapsed() >= Duration::from_secs(60) {
                    maintain_database(&mut connection, &storage);
                    spend_for_writer.refresh_midnight(&connection);
                    last_maintenance = std::time::Instant::now();
                }
                let dropped = dropped_for_writer.swap(0, Ordering::Relaxed);
                if dropped > 0 {
                    tracing::warn!(records = dropped, "Telemetry queue reached capacity");
                }
            }
            if let Err(error) = connection.execute_batch("PRAGMA wal_checkpoint(PASSIVE)") {
                tracing::debug!(%error, "Could not checkpoint the telemetry database");
            }
        })?;
        Ok((
            Self {
                sender,
                dropped,
                stopping: Arc::new(AtomicBool::new(false)),
                spend,
            },
            writer,
        ))
    }

    pub fn record(&self, metrics: RequestMetrics) {
        let now_unix = unix_millis() / 1000;
        if let (Some(cost), _) = pricing::amounts(&metrics) {
            self.spend
                .record(now_unix, metrics.session_id.as_deref(), cost);
        }
        if !self.stopping.load(Ordering::Acquire)
            && self
                .sender
                .try_send(Message::Request(Box::new(TimedRequest {
                    recorded_at: now_unix,
                    metrics,
                })))
                .is_err()
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn daily_spend_usd(&self) -> f64 {
        self.spend.daily_spend(unix_millis() / 1000)
    }

    pub fn session_spend_usd(&self, session_id: &str) -> f64 {
        self.spend.session_spend(session_id)
    }

    pub fn check_budget(
        &self,
        budget: &Budget,
        session_id: Option<&str>,
    ) -> Option<BudgetViolation> {
        if !budget.is_enabled() {
            return None;
        }
        if let Some(limit) = budget.daily_usd {
            let spent = self.daily_spend_usd();
            if spent >= limit {
                return Some(BudgetViolation {
                    scope: BudgetScope::Daily,
                    spent_usd: spent,
                    limit_usd: limit,
                    action: budget.action,
                    fallback_min_tier: budget.fallback_min_tier,
                });
            }
        }
        if let (Some(limit), Some(session)) = (budget.session_usd, session_id) {
            let spent = self.session_spend_usd(session);
            if spent >= limit {
                return Some(BudgetViolation {
                    scope: BudgetScope::Session,
                    spent_usd: spent,
                    limit_usd: limit,
                    action: budget.action,
                    fallback_min_tier: budget.fallback_min_tier,
                });
            }
        }
        None
    }

    pub fn publish_health(&self, instance: &str, snapshot: Vec<ProviderHealth>) {
        let _ = self.sender.try_send(Message::Health {
            instance: instance.into(),
            snapshot,
            expires_at_ms: unix_millis().saturating_add(HEALTH_LEASE_MS),
        });
    }

    pub async fn update_storage(&self, storage: &Storage) {
        let _ = self.sender.send(Message::Storage(storage.clone())).await;
    }

    pub async fn remove_health(&self, instance: &str) {
        let _ = self
            .sender
            .send(Message::RemoveHealth(instance.into()))
            .await;
    }

    /// Close the queue and flush accepted records even if cloned senders still exist.
    pub async fn shutdown(&self) {
        if !self.stopping.load(Ordering::Acquire)
            && let Ok(permit) = self.sender.reserve().await
            && !self.stopping.swap(true, Ordering::AcqRel)
        {
            permit.send(Message::Shutdown);
        }
    }
}

fn unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| as_i64(elapsed.as_millis()))
        .unwrap_or(0)
}

fn write_health(
    connection: &mut Connection,
    instance: &str,
    snapshot: &[ProviderHealth],
    expires_at_ms: i64,
) -> rusqlite::Result<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "DELETE FROM live_provider_health WHERE instance = ?1",
        [instance],
    )?;
    {
        let mut insert = transaction
            .prepare_cached("INSERT INTO live_provider_health VALUES (?1, ?2, ?3, ?4)")?;
        for entry in snapshot {
            insert.execute(params![
                instance,
                entry.provider,
                entry.state,
                expires_at_ms
            ])?;
        }
    }
    transaction.commit()
}

fn enforce_row_limit(connection: &Connection, storage: &Storage) -> rusqlite::Result<()> {
    connection.execute(
        "DELETE FROM requests WHERE id <= (SELECT MAX(id) FROM requests) - ?1",
        [as_i64(storage.telemetry_max_rows)],
    )?;
    Ok(())
}

fn maintain_database(connection: &mut Connection, storage: &Storage) {
    let now = unix_millis();
    let cutoff = (now / 1000).saturating_sub(as_i64(
        storage.telemetry_retention_days.saturating_mul(86400),
    ));
    let maintenance = || -> rusqlite::Result<()> {
        connection.execute("DELETE FROM requests WHERE recorded_at < ?1", [cutoff])?;
        enforce_row_limit(connection, storage)?;
        connection.execute(
            "DELETE FROM live_provider_health WHERE expires_at_ms < ?1",
            [now],
        )?;
        let pages: u64 = connection.pragma_query_value(None, "freelist_count", |row| row.get(0))?;
        if pages > 0 {
            let mode: u64 = connection.pragma_query_value(None, "auto_vacuum", |row| row.get(0))?;
            if mode == 2 {
                connection.execute_batch("PRAGMA incremental_vacuum(256)")?;
            } else if pages > 256 {
                // Existing databases need one full vacuum to enable incremental reclamation.
                connection.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
                connection.execute_batch("VACUUM")?;
            }
        }
        Ok(())
    };
    if let Err(error) = maintenance() {
        tracing::warn!(%error, "Could not maintain telemetry storage");
    }
}

fn write_batch(
    connection: &mut Connection,
    batch: &[TimedRequest],
    storage: &Storage,
) -> rusqlite::Result<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    {
        let mut insert = transaction.prepare_cached(
            "INSERT INTO requests (
            recorded_at, provider, protocol, model, session_id, status, failed, latency_ms,
            bytes_before, bytes_after, estimated_tokens_saved, estimated_savings_usd,
            input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens,
            cost_usd, provider_health, cancelled, blob_paths
        ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)",
        )?;
        for entry in batch {
            let metrics = &entry.metrics;
            let (cost, savings) = pricing::amounts(metrics);
            let usage = metrics.usage.as_ref();
            let model = usage
                .and_then(|usage| usage.model.as_deref())
                .unwrap_or(&metrics.model);
            let (before, after, tokens) =
                metrics
                    .compression
                    .map_or((None, None, None), |(before, after)| {
                        (
                            Some(as_i64(before)),
                            Some(as_i64(after)),
                            Some(as_i64(estimated_tokens_saved(before, after))),
                        )
                    });
            let blob_paths = (!metrics.blob_paths.is_empty())
                .then(|| serde_json::to_string(&metrics.blob_paths).ok())
                .flatten();
            insert.execute(params![
                entry.recorded_at,
                metrics.provider,
                match metrics.protocol {
                    Protocol::Anthropic => "anthropic",
                    Protocol::OpenAi => "openai",
                    Protocol::Gemini => "gemini",
                },
                model,
                metrics.session_id,
                metrics.status,
                metrics.outcome == RequestOutcome::Failed,
                as_i64(metrics.latency.as_millis()),
                before,
                after,
                tokens,
                savings,
                usage.and_then(|usage| usage.input_tokens).map(as_i64),
                usage.and_then(|usage| usage.output_tokens).map(as_i64),
                usage
                    .and_then(|usage| usage.cache_read_input_tokens)
                    .map(as_i64),
                usage
                    .and_then(|usage| usage.cache_creation_input_tokens)
                    .map(as_i64),
                cost,
                metrics.provider_health,
                metrics.outcome == RequestOutcome::Cancelled,
                blob_paths,
            ])?;
        }
    }
    enforce_row_limit(&transaction, storage)?;
    transaction.commit()
}

fn as_i64(value: impl TryInto<i64>) -> i64 {
    value.try_into().unwrap_or(i64::MAX)
}

fn estimated_tokens_saved(before: usize, after: usize) -> usize {
    before.saturating_sub(after) / 4
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_drains_accepted_records_and_enforces_both_retention_limits() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("metrics.sqlite3");
        {
            let database = Connection::open(&path)?;
            database.execute_batch(SCHEMA)?;
            database.execute("INSERT INTO requests (recorded_at,provider,protocol,model,failed,latency_ms) VALUES (0,'old','openai','gpt',0,1)", [])?;
        }
        let storage = Storage {
            telemetry_retention_days: 1,
            telemetry_max_rows: 2,
            ..Storage::default()
        };
        let (telemetry, writer) = Telemetry::start_with_storage(&path, &storage)?;
        let escaped_sender = telemetry.clone();
        for index in 0..4 {
            telemetry.record(RequestMetrics {
                provider: "current".into(),
                protocol: Protocol::OpenAi,
                model: format!("gpt-{index}"),
                session_id: None,
                status: Some(200),
                outcome: RequestOutcome::Completed,
                pricing: Default::default(),
                latency: Duration::ZERO,
                compression: None,
                usage: None,
                provider_health: None,
                official_provider: false,
                builtin_platform: None,
                blob_paths: Vec::new(),
            });
        }
        telemetry.publish_health(
            "instance",
            vec![ProviderHealth {
                provider: "current".into(),
                state: "closed",
            }],
        );
        telemetry.remove_health("instance").await;
        telemetry.shutdown().await;
        tokio::task::spawn_blocking(move || writer.join().unwrap()).await?;
        drop(escaped_sender);
        let database = Connection::open(path)?;
        let models = database
            .prepare("SELECT model FROM requests ORDER BY id")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(models, ["gpt-2", "gpt-3"]);
        assert_eq!(
            database.query_row("SELECT COUNT(*) FROM live_provider_health", [], |row| row
                .get::<_, i64>(
                0
            ))?,
            0
        );
        Ok(())
    }

    #[test]
    fn stores_cost_and_session_without_recording_request_body() -> Result<()> {
        let mut connection = Connection::open_in_memory()?;
        connection.execute_batch(SCHEMA)?;
        let mut observer = UsageObserver::new(Protocol::Anthropic, false);
        observer.push(
            br#"{"model":"claude-sonnet-4-6","usage":{"input_tokens":10,"output_tokens":2}}"#,
        );
        write_batch(
            &mut connection,
            &[TimedRequest {
                recorded_at: 100,
                metrics: RequestMetrics {
                    provider: "main".into(),
                    protocol: Protocol::Anthropic,
                    model: "claude-sonnet-4-6".into(),
                    session_id: Some("local-session".into()),
                    status: Some(200),
                    outcome: RequestOutcome::Completed,
                    pricing: Default::default(),
                    latency: Duration::from_millis(65),
                    compression: Some((80, 20)),
                    usage: observer.finish(),
                    provider_health: Some("Closed".into()),
                    official_provider: true,
                    builtin_platform: None,
                    blob_paths: vec!["/tmp/blobs/abc.txt".into()],
                },
            }],
            &Storage::default(),
        )?;
        let (id, latency, tokens, cost, blobs): (String, i64, i64, f64, Option<String>) =
            connection.query_row(
                "SELECT session_id, latency_ms, estimated_tokens_saved, cost_usd, blob_paths FROM requests",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )?;
        assert_eq!((id.as_str(), latency, tokens), ("local-session", 65, 15));
        assert!((cost - 0.00006).abs() < 1e-12);
        assert_eq!(blobs.as_deref(), Some("[\"/tmp/blobs/abc.txt\"]"));
        Ok(())
    }
}
