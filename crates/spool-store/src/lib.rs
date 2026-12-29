//! SQLite WAL persistence layer for Spool.

pub mod durable;

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use spool_protocol::{
    AgentAuditEntry, BrowserCookies, Chapter, ClipId, ClipRecord, EventKind, HookId, HookRecord,
    JobId, JobRecord, JobState, MediaId, MediaRecord, MediaSummaryMeta, OutputFormat, Preset,
    SpoolEvent, SubscriptionId, SubscriptionRecord, ToolKind, ToolStatus, TranscriptRecord,
    TranscriptSearchHit, TranscriptSegment, VideoQuality,
};
use thiserror::Error;
use uuid::Uuid;

const SCHEMA_VERSION: i64 = 6;
const USER_SCHEMA_VERSION: i32 = 6;
const EVENTS_BOOT_EPOCH_KEY: &str = "events.boot_epoch";
const EVENTS_PURGED_BEFORE_SEQ_KEY: &str = "events.purged_before_seq";
/// Default age retention bound (in days) for durable events (`0` disables age pruning).
pub const DEFAULT_EVENT_RETENTION_DAYS: u64 = 30;
/// Default row-count retention bound for durable events (`0` disables count pruning).
pub const DEFAULT_EVENT_MAX_ROWS: usize = 50_000;
/// Maximum byte length stored in `events.detail` (UTF-8 boundary safe).
pub const MAX_EVENT_DETAIL_BYTES: usize = 4_096;
/// Maximum byte length stored in `hooks.last_error` (UTF-8 boundary safe).
pub const MAX_HOOK_ERROR_BYTES: usize = 512;
/// `settings` key configuring durable event age retention in days.
pub const EVENTS_RETENTION_DAYS_KEY: &str = "events.retention_days";
/// `settings` key configuring maximum retained durable event rows.
pub const EVENTS_MAX_ROWS_KEY: &str = "events.max_rows";
const EVENT_LAZY_PRUNE_INTERVAL: i64 = 500;
const MILLIS_PER_DAY: u64 = 86_400_000;
const JS_SAFE_INT_MASK: u64 = (1_u64 << 53) - 1;

const PER_CONN_PRAGMAS: &str = "
PRAGMA foreign_keys = ON;
PRAGMA synchronous = NORMAL;
PRAGMA temp_store = MEMORY;
PRAGMA cache_size = -8192;
PRAGMA mmap_size = 33554432;
";

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS schema_version (
    version INTEGER PRIMARY KEY NOT NULL
);

CREATE TABLE IF NOT EXISTS jobs (
    id TEXT PRIMARY KEY,
    url TEXT NOT NULL,
    preset TEXT NOT NULL,
    quality TEXT,
    output_format TEXT,
    cookies TEXT,
    state TEXT NOT NULL,
    source_agent TEXT,
    media_id TEXT,
    output_path TEXT,
    error TEXT,
    title TEXT,
    uploader TEXT,
    duration_seconds INTEGER,
    thumbnail_path TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS media_items (
    id TEXT PRIMARY KEY,
    url TEXT NOT NULL,
    external_id TEXT,
    title TEXT NOT NULL,
    uploader TEXT,
    duration_seconds INTEGER,
    file_path TEXT NOT NULL,
    codec TEXT,
    size_bytes INTEGER NOT NULL,
    thumbnail_path TEXT,
    chapters_json TEXT,
    created_at_ms INTEGER NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS media_fts USING fts5(
    title,
    uploader,
    external_id,
    content='media_items',
    content_rowid='rowid',
    tokenize='unicode61'
);

CREATE TRIGGER IF NOT EXISTS media_ai AFTER INSERT ON media_items BEGIN
    INSERT INTO media_fts(rowid, title, uploader, external_id)
    VALUES (new.rowid, new.title, COALESCE(new.uploader, ''), COALESCE(new.external_id, ''));
END;

CREATE TRIGGER IF NOT EXISTS media_ad AFTER DELETE ON media_items BEGIN
    INSERT INTO media_fts(media_fts, rowid, title, uploader, external_id)
    VALUES ('delete', old.rowid, old.title, COALESCE(old.uploader, ''), COALESCE(old.external_id, ''));
END;

CREATE TRIGGER IF NOT EXISTS media_au AFTER UPDATE ON media_items BEGIN
    INSERT INTO media_fts(media_fts, rowid, title, uploader, external_id)
    VALUES ('delete', old.rowid, old.title, COALESCE(old.uploader, ''), COALESCE(old.external_id, ''));
    INSERT INTO media_fts(rowid, title, uploader, external_id)
    VALUES (new.rowid, new.title, COALESCE(new.uploader, ''), COALESCE(new.external_id, ''));
END;

CREATE TABLE IF NOT EXISTS transcripts (
    rowid INTEGER PRIMARY KEY AUTOINCREMENT,
    media_id TEXT NOT NULL,
    language TEXT NOT NULL,
    plain_text TEXT NOT NULL,
    segments_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    UNIQUE(media_id, language),
    FOREIGN KEY(media_id) REFERENCES media_items(id) ON DELETE CASCADE
);

CREATE VIRTUAL TABLE IF NOT EXISTS transcripts_fts USING fts5(
    plain_text,
    content='transcripts',
    content_rowid='rowid',
    tokenize='unicode61'
);

CREATE TRIGGER IF NOT EXISTS transcripts_ai AFTER INSERT ON transcripts BEGIN
    INSERT INTO transcripts_fts(rowid, plain_text)
    VALUES (new.rowid, new.plain_text);
END;

CREATE TRIGGER IF NOT EXISTS transcripts_ad AFTER DELETE ON transcripts BEGIN
    INSERT INTO transcripts_fts(transcripts_fts, rowid, plain_text)
    VALUES ('delete', old.rowid, old.plain_text);
END;

CREATE TRIGGER IF NOT EXISTS transcripts_au AFTER UPDATE ON transcripts BEGIN
    INSERT INTO transcripts_fts(transcripts_fts, rowid, plain_text)
    VALUES ('delete', old.rowid, old.plain_text);
    INSERT INTO transcripts_fts(rowid, plain_text)
    VALUES (new.rowid, new.plain_text);
END;

CREATE TABLE IF NOT EXISTS clips (
    id TEXT PRIMARY KEY,
    media_id TEXT NOT NULL,
    start_seconds INTEGER NOT NULL,
    end_seconds INTEGER NOT NULL,
    file_path TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    FOREIGN KEY(media_id) REFERENCES media_items(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS presets (
    name TEXT PRIMARY KEY,
    args_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS subscriptions (
    id TEXT PRIMARY KEY,
    url TEXT NOT NULL UNIQUE,
    title TEXT,
    preset TEXT NOT NULL,
    last_checked_ms INTEGER,
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS tool_checks (
    tool TEXT PRIMARY KEY,
    available INTEGER NOT NULL,
    version TEXT,
    path TEXT,
    error TEXT,
    checked_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS agent_audit (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    agent_name TEXT NOT NULL,
    action TEXT NOT NULL,
    target TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    kind TEXT NOT NULL,
    job_id TEXT,
    media_id TEXT,
    clip_id TEXT,
    source TEXT,
    actor_name TEXT,
    detail TEXT
);

CREATE TABLE IF NOT EXISTS hooks (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    event_kind TEXT NOT NULL,
    command TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    last_run_at_ms INTEGER,
    last_status TEXT,
    last_error TEXT,
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_jobs_created ON jobs(created_at_ms);
CREATE INDEX IF NOT EXISTS idx_jobs_state_created ON jobs(state, created_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_jobs_url ON jobs(url);
CREATE INDEX IF NOT EXISTS idx_media_url ON media_items(url);
CREATE INDEX IF NOT EXISTS idx_media_external_id ON media_items(external_id);
CREATE INDEX IF NOT EXISTS idx_media_created ON media_items(created_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_clips_media ON clips(media_id, start_seconds);
CREATE INDEX IF NOT EXISTS idx_transcripts_media_created ON transcripts(media_id, created_at_ms DESC, rowid DESC);
CREATE INDEX IF NOT EXISTS idx_events_kind_seq ON events(kind, seq);
CREATE INDEX IF NOT EXISTS idx_events_media_seq ON events(media_id, seq);
CREATE INDEX IF NOT EXISTS idx_events_at_ms ON events(at_ms);
CREATE INDEX IF NOT EXISTS idx_hooks_kind_enabled ON hooks(event_kind, enabled);
";

/// Filter criteria for querying durable events from [`SpoolStore`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventFilter {
    pub kind: Option<EventKind>,
    pub source: Option<String>,
    pub job_id: Option<JobId>,
    pub media_id: Option<MediaId>,
}

/// Summary returned after pruning expired or excess rows from the durable event log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventPruneOutcome {
    pub deleted: usize,
    pub purged_before_seq: i64,
    pub retention_days: u64,
    pub max_rows: usize,
}

/// Persistence errors returned by `spool-store`.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("job not found: {0}")]
    JobNotFound(JobId),
    #[error("job is currently active and cannot be deleted: {0}")]
    JobInFlight(JobId),
    #[error("invalid job state transition from {from:?} to {to:?}")]
    InvalidTransition { from: JobState, to: JobState },
    #[error("invalid stored value for {column}: {value}")]
    InvalidStoredValue { column: &'static str, value: String },
}

/// Shared local SQLite store configured for concurrent CLI, MCP, and GUI access.
#[derive(Debug)]
pub struct SpoolStore {
    conn: Connection,
}

impl SpoolStore {
    /// Opens an in-memory SQLite database initialised with the Spool schema.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    /// Opens (or creates) a file-backed SQLite database in WAL mode.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(store-open): SpoolStore owns SQLite connection opening"
    )]
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, StoreError> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(PER_CONN_PRAGMAS)?;

        let user_version: i32 = conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
        if user_version < USER_SCHEMA_VERSION {
            // SQLite forbids changing journal_mode inside a transaction.
            conn.execute_batch("PRAGMA journal_mode = WAL;")?;
            let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
            // Add any missing columns on existing tables before running SCHEMA_SQL so
            // indexes and FTS5 triggers referencing new columns succeed on v1..v5 databases.
            if table_exists(&tx, "jobs")? {
                ensure_column(&tx, "jobs", "title", "TEXT")?;
                ensure_column(&tx, "jobs", "uploader", "TEXT")?;
                ensure_column(&tx, "jobs", "duration_seconds", "INTEGER")?;
                ensure_column(&tx, "jobs", "thumbnail_path", "TEXT")?;
                ensure_column(&tx, "jobs", "quality", "TEXT")?;
                ensure_column(&tx, "jobs", "output_format", "TEXT")?;
                ensure_column(&tx, "jobs", "cookies", "TEXT")?;
            }
            if table_exists(&tx, "media_items")? {
                ensure_column(&tx, "media_items", "thumbnail_path", "TEXT")?;
                ensure_column(&tx, "media_items", "external_id", "TEXT")?;
                ensure_column(&tx, "media_items", "chapters_json", "TEXT")?;
            }
            tx.execute_batch(SCHEMA_SQL)?;
            if user_version < 6 {
                tx.execute("INSERT INTO media_fts(media_fts) VALUES('rebuild')", [])?;
            }
            let now_ms = sql_now_ms(&tx)?;
            let boot_epoch = generate_boot_epoch();
            tx.execute(
                "INSERT OR IGNORE INTO settings (key, value, updated_at_ms) VALUES (?1, ?2, ?3)",
                params![EVENTS_BOOT_EPOCH_KEY, boot_epoch.to_string(), now_ms],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO settings (key, value, updated_at_ms) VALUES (?1, '0', ?2)",
                params![EVENTS_PURGED_BEFORE_SEQ_KEY, now_ms],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO schema_version (version) VALUES (?1)",
                [SCHEMA_VERSION],
            )?;
            tx.execute_batch(&format!("PRAGMA user_version = {USER_SCHEMA_VERSION};"))?;
            tx.commit()?;
        }
        Ok(Self { conn })
    }

    /// Returns the active SQLite `journal_mode` pragma value (e.g. `"wal"` or `"memory"`).
    pub fn journal_mode(&self) -> Result<String, StoreError> {
        let mode: String = self
            .conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get(0))?;
        Ok(mode)
    }

    /// Returns the highest recorded schema version in `schema_version`.
    pub fn schema_version(&self) -> Result<i64, StoreError> {
        let version: i64 =
            self.conn
                .query_row("SELECT MAX(version) FROM schema_version;", [], |row| {
                    row.get(0)
                })?;
        Ok(version)
    }

    /// Inserts a new job row and atomically records a [`EventKind::JobQueued`] event.
    pub fn insert_job(&self, job: &JobRecord) -> Result<(), StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO jobs (
                    id, url, preset, quality, output_format, cookies,
                    state, source_agent, media_id, output_path, error,
                    title, uploader, duration_seconds, thumbnail_path,
                    created_at_ms, updated_at_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            )?;
            stmt.execute(params![
                job.id.to_string(),
                job.url,
                job.preset.as_str(),
                job.quality.map(VideoQuality::as_str),
                job.output_format.map(OutputFormat::as_str),
                job.cookies.as_str(),
                job.state.as_str(),
                job.source_agent,
                job.media_id.map(|id| id.to_string()),
                job.output_path,
                job.error,
                job.title,
                job.uploader,
                job.duration_seconds.map(u64_to_i64),
                job.thumbnail_path,
                job.created_at_ms,
                job.updated_at_ms,
            ])?;
            drop(insert_event_tx(
                &tx,
                EventKind::JobQueued,
                Some(job.id),
                job.media_id,
                None,
                None,
                job.source_agent.as_deref(),
                Some(job.url.as_str()),
                job.created_at_ms,
            )?);
        }
        tx.commit()?;
        Ok(())
    }

    /// Updates probed metadata fields on an existing job row.
    ///
    /// Fields passed as `Some` overwrite the stored column; `None` leaves the existing value intact.
    pub fn update_job_metadata(
        &self,
        id: JobId,
        title: Option<&str>,
        uploader: Option<&str>,
        duration_seconds: Option<u64>,
        thumbnail_path: Option<&str>,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "UPDATE jobs
             SET title = COALESCE(?1, title),
                 uploader = COALESCE(?2, uploader),
                 duration_seconds = COALESCE(?3, duration_seconds),
                 thumbnail_path = COALESCE(?4, thumbnail_path),
                 updated_at_ms = ?5
             WHERE id = ?6",
        )?;
        let affected = stmt.execute(params![
            title,
            uploader,
            duration_seconds.map(u64_to_i64),
            thumbnail_path,
            now_ms,
            id.to_string(),
        ])?;
        if affected == 0 {
            return Err(StoreError::JobNotFound(id));
        }
        Ok(())
    }

    /// Fetches a single job by ID, if it exists.
    pub fn get_job(&self, id: JobId) -> Result<Option<JobRecord>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, url, preset, quality, output_format, cookies,
                    state, source_agent, media_id, output_path, error,
                    title, uploader, duration_seconds, thumbnail_path,
                    created_at_ms, updated_at_ms
             FROM jobs
             WHERE id = ?1",
        )?;
        let row = stmt
            .query_row([id.to_string()], read_job_row)
            .optional()?
            .transpose()?;
        Ok(row)
    }

    /// Lists jobs ordered from newest to oldest, optionally filtered by state.
    pub fn list_jobs(
        &self,
        state_filter: Option<JobState>,
        limit: usize,
    ) -> Result<Vec<JobRecord>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = usize_to_i64(limit);
        let mut results = Vec::new();
        if let Some(state) = state_filter {
            let mut stmt = self.conn.prepare_cached(
                "SELECT id, url, preset, quality, output_format, cookies,
                        state, source_agent, media_id, output_path, error,
                        title, uploader, duration_seconds, thumbnail_path,
                        created_at_ms, updated_at_ms
                 FROM jobs
                 WHERE state = ?1
                 ORDER BY created_at_ms DESC, rowid DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![state.as_str(), limit_i64], read_job_row)?;
            for row in rows {
                results.push(row??);
            }
        } else {
            let mut stmt = self.conn.prepare_cached(
                "SELECT id, url, preset, quality, output_format, cookies,
                        state, source_agent, media_id, output_path, error,
                        title, uploader, duration_seconds, thumbnail_path,
                        created_at_ms, updated_at_ms
                 FROM jobs
                 ORDER BY created_at_ms DESC, rowid DESC
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map([limit_i64], read_job_row)?;
            for row in rows {
                results.push(row??);
            }
        }
        Ok(results)
    }

    /// Validates and applies a state transition on an existing job inside a `BEGIN IMMEDIATE`
    /// transaction so concurrent WAL writers honour `busy_timeout`.
    ///
    /// Optional `output_path` and `media_id` values update the stored columns when `Some`
    /// and leave existing values intact when `None`. Transitioning to [`JobState::Queued`]
    /// or [`JobState::Completed`] clears `error` when `error` is `None`.
    pub fn transition_job(
        &self,
        id: JobId,
        next: JobState,
        output_path: Option<&str>,
        media_id: Option<MediaId>,
        error: Option<&str>,
        now_ms: i64,
    ) -> Result<JobRecord, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let updated = {
            let mut select_state = tx.prepare_cached("SELECT state FROM jobs WHERE id = ?1")?;
            let current_state_raw: Option<String> = select_state
                .query_row([id.to_string()], |row| row.get(0))
                .optional()?;
            let current_raw = current_state_raw.ok_or(StoreError::JobNotFound(id))?;
            let current = parse_job_state(&current_raw)?;
            if !current.can_transition_to(next) {
                return Err(StoreError::InvalidTransition {
                    from: current,
                    to: next,
                });
            }

            let clear_error =
                error.is_none() && matches!(next, JobState::Queued | JobState::Completed);
            if clear_error {
                let mut update_stmt = tx.prepare_cached(
                    "UPDATE jobs
                     SET state = ?1,
                         output_path = COALESCE(?2, output_path),
                         media_id = COALESCE(?3, media_id),
                         error = NULL,
                         updated_at_ms = ?4
                     WHERE id = ?5",
                )?;
                update_stmt.execute(params![
                    next.as_str(),
                    output_path,
                    media_id.map(|m| m.to_string()),
                    now_ms,
                    id.to_string(),
                ])?;
            } else {
                let mut update_stmt = tx.prepare_cached(
                    "UPDATE jobs
                     SET state = ?1,
                         output_path = COALESCE(?2, output_path),
                         media_id = COALESCE(?3, media_id),
                         error = COALESCE(?4, error),
                         updated_at_ms = ?5
                     WHERE id = ?6",
                )?;
                update_stmt.execute(params![
                    next.as_str(),
                    output_path,
                    media_id.map(|m| m.to_string()),
                    error,
                    now_ms,
                    id.to_string(),
                ])?;
            }

            let mut fetch_stmt = tx.prepare_cached(
                "SELECT id, url, preset, quality, output_format, cookies,
                        state, source_agent, media_id, output_path, error,
                        title, uploader, duration_seconds, thumbnail_path,
                        created_at_ms, updated_at_ms
                 FROM jobs
                 WHERE id = ?1",
            )?;
            let row = fetch_stmt.query_row([id.to_string()], read_job_row)??;
            drop(insert_event_tx(
                &tx,
                EventKind::JobStateChanged,
                Some(row.id),
                row.media_id,
                None,
                None,
                row.source_agent.as_deref(),
                Some(next.as_str()),
                now_ms,
            )?);
            row
        };
        tx.commit()?;
        Ok(updated)
    }

    /// Transitions any interrupted in-flight or queued jobs to `paused` and clears stale errors.
    ///
    /// Intended for application startup so crashed or killed sessions never leave zombie active jobs.
    pub fn recover_interrupted_jobs(&self, now_ms: i64) -> Result<usize, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "UPDATE jobs
             SET state = 'paused',
                 error = NULL,
                 updated_at_ms = ?1
             WHERE state IN ('probing', 'downloading', 'post_processing', 'queued')",
        )?;
        let affected = stmt.execute([now_ms])?;
        Ok(affected)
    }

    /// Deletes a single non-active job row by ID without deleting any media files on disk.
    ///
    /// Returns [`StoreError::JobInFlight`] if the job is in `probing`, `downloading`, or
    /// `post_processing`. Returns `true` when a row was deleted.
    pub fn delete_job(&self, id: JobId) -> Result<bool, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let affected = {
            let mut select_stmt = tx.prepare_cached("SELECT state FROM jobs WHERE id = ?1")?;
            let current_raw: Option<String> = select_stmt
                .query_row([id.to_string()], |row| row.get(0))
                .optional()?;
            let Some(state_raw) = current_raw else {
                return Ok(false);
            };
            let state = parse_job_state(&state_raw)?;
            if matches!(
                state,
                JobState::Probing | JobState::Downloading | JobState::PostProcessing
            ) {
                return Err(StoreError::JobInFlight(id));
            }
            let mut delete_stmt = tx.prepare_cached("DELETE FROM jobs WHERE id = ?1")?;
            delete_stmt.execute([id.to_string()])?
        };
        tx.commit()?;
        Ok(affected > 0)
    }

    /// Deletes all non-active jobs whose `state` matches any entry in `states`.
    ///
    /// Always skips in-flight jobs (`probing`, `downloading`, `post_processing`) and never
    /// deletes media files on disk. Returns `0` when `states` is empty.
    pub fn clear_jobs(&self, states: &[JobState]) -> Result<usize, StoreError> {
        let deletable: Vec<&str> = states
            .iter()
            .filter(|s| {
                !matches!(
                    s,
                    JobState::Probing | JobState::Downloading | JobState::PostProcessing
                )
            })
            .map(|s| s.as_str())
            .collect();
        if deletable.is_empty() {
            return Ok(0);
        }
        let states_json = serde_json::to_string(&deletable)?;
        let mut stmt = self.conn.prepare_cached(
            "DELETE FROM jobs
             WHERE state IN (SELECT value FROM json_each(?1))
               AND state NOT IN ('probing', 'downloading', 'post_processing')",
        )?;
        let affected = stmt.execute([states_json])?;
        Ok(affected)
    }

    /// Updates the persisted browser cookie setting on an existing job (used when retrying/resuming).
    pub fn update_job_cookies(
        &self,
        id: JobId,
        cookies: BrowserCookies,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let affected = {
            let mut stmt = tx.prepare_cached(
                "UPDATE jobs
                 SET cookies = ?1,
                     updated_at_ms = ?2
                 WHERE id = ?3",
            )?;
            stmt.execute(params![cookies.as_str(), now_ms, id.to_string()])?
        };
        if affected == 0 {
            return Err(StoreError::JobNotFound(id));
        }
        tx.commit()?;
        Ok(())
    }

    /// Reads a persisted string setting by key, if present.
    pub fn get_setting(&self, key: &str) -> Result<Option<String>, StoreError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT value FROM settings WHERE key = ?1")?;
        let value = stmt.query_row([key], |row| row.get(0)).optional()?;
        Ok(value)
    }

    /// Atomically merges a normalised domain token into a comma-separated `settings` list
    /// inside a single `BEGIN IMMEDIATE` transaction so concurrent workers never lose updates.
    pub fn add_setting_csv_item(
        &self,
        key: &str,
        item: &str,
        now_ms: i64,
    ) -> Result<Vec<String>, StoreError> {
        let clean = item.trim().trim_start_matches('.').to_ascii_lowercase();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let merged = {
            let mut select_stmt = tx.prepare_cached("SELECT value FROM settings WHERE key = ?1")?;
            let existing: Option<String> =
                select_stmt.query_row([key], |row| row.get(0)).optional()?;
            let mut set = std::collections::BTreeSet::new();
            if let Some(raw) = existing {
                for part in raw.split(',') {
                    let token = part.trim().trim_start_matches('.').to_ascii_lowercase();
                    if !token.is_empty() && !token.chars().any(char::is_whitespace) {
                        set.insert(token);
                    }
                }
            }
            if !clean.is_empty() && !clean.chars().any(char::is_whitespace) {
                set.insert(clean);
            }
            let merged_vec: Vec<String> = set.into_iter().collect();
            let joined = merged_vec.join(",");
            let mut upsert_stmt = tx.prepare_cached(
                "INSERT INTO settings (key, value, updated_at_ms)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET
                     value = excluded.value,
                     updated_at_ms = excluded.updated_at_ms",
            )?;
            upsert_stmt.execute(params![key, joined, now_ms])?;
            merged_vec
        };
        tx.commit()?;
        Ok(merged)
    }

    /// Inserts or updates a persisted string setting.
    pub fn set_setting(&self, key: &str, value: &str, now_ms: i64) -> Result<(), StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO settings (key, value, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                 value = excluded.value,
                 updated_at_ms = excluded.updated_at_ms",
        )?;
        stmt.execute(params![key, value, now_ms])?;
        Ok(())
    }

    /// Inserts a new media item into the library and atomically records a
    /// [`EventKind::MediaAdded`] event.
    pub fn insert_media(&self, media: &MediaRecord) -> Result<(), StoreError> {
        let chapters_json = if media.chapters.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&media.chapters)?)
        };
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO media_items (
                    id, url, external_id, title, uploader, duration_seconds, file_path, codec,
                    size_bytes, thumbnail_path, chapters_json, created_at_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;
            stmt.execute(params![
                media.id.to_string(),
                media.url,
                media.external_id,
                media.title,
                media.uploader,
                media.duration_seconds.map(u64_to_i64),
                media.file_path,
                media.codec,
                u64_to_i64(media.size_bytes),
                media.thumbnail_path,
                chapters_json,
                media.created_at_ms,
            ])?;
            drop(insert_event_tx(
                &tx,
                EventKind::MediaAdded,
                None,
                Some(media.id),
                None,
                None,
                None,
                Some(media.file_path.as_str()),
                media.created_at_ms,
            )?);
        }
        tx.commit()?;
        Ok(())
    }

    /// Fetches a media item by ID, if it exists.
    pub fn get_media(&self, id: MediaId) -> Result<Option<MediaRecord>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, url, external_id, title, uploader, duration_seconds, file_path, codec,
                    size_bytes, thumbnail_path, chapters_json, created_at_ms
             FROM media_items
             WHERE id = ?1",
        )?;
        let row = stmt
            .query_row([id.to_string()], read_media_row)
            .optional()?
            .transpose()?;
        Ok(row)
    }

    /// Finds the most recent media item matching an exact URL.
    pub fn find_media_by_url(&self, url: &str) -> Result<Option<MediaRecord>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, url, external_id, title, uploader, duration_seconds, file_path, codec,
                    size_bytes, thumbnail_path, chapters_json, created_at_ms
             FROM media_items
             WHERE url = ?1
             ORDER BY created_at_ms DESC, rowid DESC
             LIMIT 1",
        )?;
        let row = stmt
            .query_row([url], read_media_row)
            .optional()?
            .transpose()?;
        Ok(row)
    }

    /// Finds the most recent media item matching an exact platform external ID (e.g. `YouTube` ID).
    pub fn find_media_by_external_id(
        &self,
        external_id: &str,
    ) -> Result<Option<MediaRecord>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, url, external_id, title, uploader, duration_seconds, file_path, codec,
                    size_bytes, thumbnail_path, chapters_json, created_at_ms
             FROM media_items
             WHERE external_id = ?1
             ORDER BY created_at_ms DESC, rowid DESC
             LIMIT 1",
        )?;
        let row = stmt
            .query_row([external_id], read_media_row)
            .optional()?
            .transpose()?;
        Ok(row)
    }

    /// Finds up to `limit` media items whose UUID string starts with `prefix` (case-insensitive).
    pub fn find_media_by_id_prefix(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<MediaRecord>, StoreError> {
        let clean = prefix.trim().to_ascii_lowercase();
        if clean.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let pattern = format!("{clean}%");
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, url, external_id, title, uploader, duration_seconds, file_path, codec,
                    size_bytes, thumbnail_path, chapters_json, created_at_ms
             FROM media_items
             WHERE LOWER(id) LIKE ?1
             ORDER BY created_at_ms DESC, rowid DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![pattern, usize_to_i64(limit)], read_media_row)?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row??);
        }
        Ok(results)
    }

    /// Persists chapters (and optional external ID) on an existing media item.
    ///
    /// Returns `true` when the row existed and was updated.
    pub fn update_media_chapters(
        &self,
        id: MediaId,
        external_id: Option<&str>,
        chapters: &[Chapter],
    ) -> Result<bool, StoreError> {
        let chapters_json = if chapters.is_empty() {
            None
        } else {
            Some(serde_json::to_string(chapters)?)
        };
        let mut stmt = self.conn.prepare_cached(
            "UPDATE media_items
             SET external_id = COALESCE(?1, external_id),
                 chapters_json = COALESCE(?2, chapters_json)
             WHERE id = ?3",
        )?;
        let affected = stmt.execute(params![external_id, chapters_json, id.to_string()])?;
        Ok(affected > 0)
    }

    /// Lists library media items ordered from newest to oldest.
    pub fn list_media(&self, limit: usize) -> Result<Vec<MediaRecord>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, url, external_id, title, uploader, duration_seconds, file_path, codec,
                    size_bytes, thumbnail_path, chapters_json, created_at_ms
             FROM media_items
             ORDER BY created_at_ms DESC, rowid DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map([usize_to_i64(limit)], read_media_row)?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row??);
        }
        Ok(results)
    }

    /// Returns `(total_media_count, media_with_transcript_count)` in a single SQL query.
    pub fn library_counts(&self) -> Result<(usize, usize), StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT
                 (SELECT COUNT(*) FROM media_items),
                 (SELECT COUNT(DISTINCT media_id) FROM transcripts)",
        )?;
        let (total_raw, with_transcript_raw): (i64, i64) =
            stmt.query_row([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let total =
            usize::try_from(i64_to_u64("media_items.count", total_raw)?).unwrap_or(usize::MAX);
        let with_transcript =
            usize::try_from(i64_to_u64("transcripts.media_count", with_transcript_raw)?)
                .unwrap_or(usize::MAX);
        Ok((total, with_transcript))
    }

    /// Returns batched transcript-availability, update timestamp, and clip-count summaries
    /// for all media items using aggregated `LEFT JOIN` subqueries.
    pub fn list_media_meta(&self) -> Result<Vec<MediaSummaryMeta>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.id,
                    COALESCE(t.has_transcript, 0) AS has_transcript,
                    COALESCE(c.clip_count, 0) AS clip_count,
                    t.transcript_updated_at_ms
             FROM media_items m
             LEFT JOIN (
                 SELECT media_id,
                        1 AS has_transcript,
                        MAX(created_at_ms) AS transcript_updated_at_ms
                 FROM transcripts
                 GROUP BY media_id
             ) t ON t.media_id = m.id
             LEFT JOIN (
                 SELECT media_id,
                        COUNT(*) AS clip_count
                 FROM clips
                 GROUP BY media_id
             ) c ON c.media_id = m.id
             ORDER BY m.created_at_ms DESC, m.rowid DESC",
        )?;
        read_media_meta_rows(&mut stmt, [])
    }

    /// Returns batched transcript-availability, update timestamp, and clip-count summaries
    /// for only the requested `media_ids`.
    pub fn list_media_meta_for_ids(
        &self,
        media_ids: &[MediaId],
    ) -> Result<Vec<MediaSummaryMeta>, StoreError> {
        if media_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids_json = serde_json::to_string(media_ids)?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.id,
                    COALESCE(t.has_transcript, 0) AS has_transcript,
                    COALESCE(c.clip_count, 0) AS clip_count,
                    t.transcript_updated_at_ms
             FROM media_items m
             LEFT JOIN (
                 SELECT media_id,
                        1 AS has_transcript,
                        MAX(created_at_ms) AS transcript_updated_at_ms
                 FROM transcripts
                 WHERE media_id IN (SELECT value FROM json_each(?1))
                 GROUP BY media_id
             ) t ON t.media_id = m.id
             LEFT JOIN (
                 SELECT media_id,
                        COUNT(*) AS clip_count
                 FROM clips
                 WHERE media_id IN (SELECT value FROM json_each(?1))
                 GROUP BY media_id
             ) c ON c.media_id = m.id
             WHERE m.id IN (SELECT value FROM json_each(?1))
             ORDER BY m.created_at_ms DESC, m.rowid DESC",
        )?;
        read_media_meta_rows(&mut stmt, [ids_json])
    }

    /// Deletes a media item and cascades to its transcripts, FTS5 entries, and clips.
    ///
    /// Atomically records [`EventKind::MediaDeleted`] when a row was deleted.
    /// Returns `true` when a row was deleted.
    pub fn delete_media(&self, id: MediaId) -> Result<bool, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let affected = {
            let mut stmt = tx.prepare_cached("DELETE FROM media_items WHERE id = ?1")?;
            let affected = stmt.execute([id.to_string()])?;
            if affected > 0 {
                let now_ms = sql_now_ms(&tx)?;
                drop(insert_event_tx(
                    &tx,
                    EventKind::MediaDeleted,
                    None,
                    Some(id),
                    None,
                    None,
                    None,
                    None,
                    now_ms,
                )?);
            }
            affected
        };
        tx.commit()?;
        Ok(affected > 0)
    }

    /// Inserts a clip derived from a media item and atomically records a
    /// [`EventKind::ClipCreated`] event.
    pub fn insert_clip(&self, clip: &ClipRecord) -> Result<(), StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO clips (
                    id, media_id, start_seconds, end_seconds, file_path, created_at_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            stmt.execute(params![
                clip.id.to_string(),
                clip.media_id.to_string(),
                u64_to_i64(clip.start_seconds),
                u64_to_i64(clip.end_seconds),
                clip.file_path,
                clip.created_at_ms,
            ])?;
            drop(insert_event_tx(
                &tx,
                EventKind::ClipCreated,
                None,
                Some(clip.media_id),
                Some(clip.id),
                None,
                None,
                Some(clip.file_path.as_str()),
                clip.created_at_ms,
            )?);
        }
        tx.commit()?;
        Ok(())
    }

    /// Fetches a single clip record by ID.
    pub fn get_clip(&self, id: ClipId) -> Result<Option<ClipRecord>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, media_id, start_seconds, end_seconds, file_path, created_at_ms
             FROM clips
             WHERE id = ?1",
        )?;
        match stmt.query_row([id.to_string()], read_clip_row) {
            Ok(parsed) => Ok(Some(parsed?)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(StoreError::Sqlite(err)),
        }
    }

    /// Deletes a single clip record by ID without deleting any files on disk.
    ///
    /// No event is emitted because [`EventKind`] has no `ClipDeleted` variant.
    /// Returns `true` when a row was deleted.
    pub fn delete_clip(&self, id: ClipId) -> Result<bool, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let affected = {
            let mut stmt = tx.prepare_cached("DELETE FROM clips WHERE id = ?1")?;
            stmt.execute([id.to_string()])?
        };
        tx.commit()?;
        Ok(affected > 0)
    }

    /// Returns `true` when any `media_items` (`file_path` or `thumbnail_path`) or `clips`
    /// (`file_path`) row still references `path`.
    pub fn is_file_path_referenced(&self, path: &str) -> Result<bool, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM media_items WHERE file_path = ?1 OR thumbnail_path = ?1
                 UNION ALL
                 SELECT 1 FROM clips WHERE file_path = ?1
             )",
        )?;
        let referenced: bool = stmt.query_row([path], |row| row.get(0))?;
        Ok(referenced)
    }

    /// Lists clips belonging to a media item ordered by start time.
    pub fn list_clips(&self, media_id: MediaId) -> Result<Vec<ClipRecord>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, media_id, start_seconds, end_seconds, file_path, created_at_ms
             FROM clips
             WHERE media_id = ?1
             ORDER BY start_seconds ASC, rowid ASC",
        )?;
        let rows = stmt.query_map([media_id.to_string()], read_clip_row)?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row??);
        }
        Ok(results)
    }

    /// Inserts or updates a transcript for `(media_id, language)`, keeps FTS5 in sync, and
    /// atomically records a [`EventKind::TranscriptSaved`] event.
    pub fn upsert_transcript(&self, record: &TranscriptRecord) -> Result<(), StoreError> {
        let segments_json = serde_json::to_string(&record.segments)?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO transcripts (media_id, language, plain_text, segments_json, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(media_id, language) DO UPDATE SET
                     plain_text = excluded.plain_text,
                     segments_json = excluded.segments_json,
                     created_at_ms = excluded.created_at_ms",
            )?;
            stmt.execute(params![
                record.media_id.to_string(),
                record.language,
                record.plain_text,
                segments_json,
                record.created_at_ms,
            ])?;
            drop(insert_event_tx(
                &tx,
                EventKind::TranscriptSaved,
                None,
                Some(record.media_id),
                None,
                None,
                None,
                Some(record.language.as_str()),
                record.created_at_ms,
            )?);
        }
        tx.commit()?;
        Ok(())
    }

    /// Fetches a transcript for a media item, optionally selecting a specific language.
    pub fn get_transcript(
        &self,
        media_id: MediaId,
        language: Option<&str>,
    ) -> Result<Option<TranscriptRecord>, StoreError> {
        let row = if let Some(lang) = language {
            let mut stmt = self.conn.prepare_cached(
                "SELECT media_id, language, plain_text, segments_json, created_at_ms
                 FROM transcripts
                 WHERE media_id = ?1 AND language = ?2",
            )?;
            stmt.query_row(params![media_id.to_string(), lang], read_transcript_row)
                .optional()?
                .transpose()?
        } else {
            let mut stmt = self.conn.prepare_cached(
                "SELECT media_id, language, plain_text, segments_json, created_at_ms
                 FROM transcripts
                 WHERE media_id = ?1
                 ORDER BY created_at_ms DESC, rowid DESC
                 LIMIT 1",
            )?;
            stmt.query_row([media_id.to_string()], read_transcript_row)
                .optional()?
                .transpose()?
        };
        Ok(row)
    }

    /// Returns the language of the most recently saved transcript for a media item without
    /// loading or parsing `segments_json`.
    pub fn get_transcript_language(&self, media_id: MediaId) -> Result<Option<String>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT language
             FROM transcripts
             WHERE media_id = ?1
             ORDER BY created_at_ms DESC, rowid DESC
             LIMIT 1",
        )?;
        let lang = stmt
            .query_row([media_id.to_string()], |row| row.get(0))
            .optional()?;
        Ok(lang)
    }

    /// Performs a safe, ranked FTS5 search over cached transcripts.
    ///
    /// User tokens are quoted individually so punctuation such as `yt-dlp`, `C++`, or quotes never
    /// produces an FTS5 syntax error.
    pub fn search_transcripts(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<TranscriptSearchHit>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(match_query) = sanitize_fts_query(query) else {
            return Ok(Vec::new());
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT t.media_id, m.title, t.language,
                    snippet(transcripts_fts, 0, '[', ']', '...', 12) AS snippet
             FROM transcripts_fts
             JOIN transcripts t ON t.rowid = transcripts_fts.rowid
             JOIN media_items m ON m.id = t.media_id
             WHERE transcripts_fts MATCH ?1
             ORDER BY bm25(transcripts_fts)
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![match_query, usize_to_i64(limit)], |row| {
            let media_id_raw: String = row.get(0)?;
            let title: String = row.get(1)?;
            let language: String = row.get(2)?;
            let snippet: String = row.get(3)?;
            Ok((media_id_raw, title, language, snippet))
        })?;
        let mut hits = Vec::new();
        for row in rows {
            let (media_id_raw, title, language, snippet) = row?;
            hits.push(TranscriptSearchHit {
                media_id: parse_media_id(&media_id_raw)?,
                title,
                language,
                snippet,
                match_source: Some("transcript".to_owned()),
            });
        }
        Ok(hits)
    }

    /// Performs a safe, ranked FTS5 search across cached transcripts AND media metadata
    /// (titles, uploaders, and external video IDs).
    ///
    /// Transcript hits appear first with highlighted transcript snippets; matching library items
    /// not already returned via transcript hits are appended from `media_fts`.
    pub fn search_library(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<TranscriptSearchHit>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(match_query) = sanitize_fts_query(query) else {
            return Ok(Vec::new());
        };

        let mut hits = self.search_transcripts(query, limit)?;
        if hits.len() >= limit {
            return Ok(hits);
        }

        let remaining = limit.saturating_sub(hits.len());
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.id, m.title, m.uploader,
                    snippet(media_fts, -1, '[', ']', '...', 12) AS snippet,
                    (SELECT t.language FROM transcripts t
                     WHERE t.media_id = m.id
                     ORDER BY t.created_at_ms DESC, t.rowid DESC
                     LIMIT 1) AS lang
             FROM media_fts
             JOIN media_items m ON m.rowid = media_fts.rowid
             WHERE media_fts MATCH ?1
             ORDER BY bm25(media_fts), m.created_at_ms DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![match_query, usize_to_i64(limit.max(remaining))],
            |row| {
                let media_id_raw: String = row.get(0)?;
                let title: String = row.get(1)?;
                let uploader: Option<String> = row.get(2)?;
                let snippet: String = row.get(3)?;
                let lang: Option<String> = row.get(4)?;
                Ok((media_id_raw, title, uploader, snippet, lang))
            },
        )?;
        for row in rows {
            if hits.len() >= limit {
                break;
            }
            let (media_id_raw, title, uploader, snippet, lang) = row?;
            let media_id = parse_media_id(&media_id_raw)?;
            if hits.iter().any(|h| h.media_id == media_id) {
                continue;
            }
            let clean_snippet = if snippet.trim().is_empty() {
                uploader
                    .as_deref()
                    .filter(|u| !u.trim().is_empty())
                    .map_or_else(|| title.clone(), |up| format!("{title} — {up}"))
            } else {
                snippet
            };
            hits.push(TranscriptSearchHit {
                media_id,
                title,
                language: lang.unwrap_or_default(),
                snippet: clean_snippet,
                match_source: Some("metadata".to_owned()),
            });
        }
        Ok(hits)
    }

    /// Inserts or replaces a tool health check snapshot.
    pub fn record_tool_status(
        &self,
        status: &ToolStatus,
        checked_at_ms: i64,
    ) -> Result<(), StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO tool_checks (tool, available, version, path, error, checked_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(tool) DO UPDATE SET
                 available = excluded.available,
                 version = excluded.version,
                 path = excluded.path,
                 error = excluded.error,
                 checked_at_ms = excluded.checked_at_ms",
        )?;
        stmt.execute(params![
            status.tool.as_str(),
            i64::from(status.available),
            status.version,
            status.path,
            status.error,
            checked_at_ms,
        ])?;
        Ok(())
    }

    /// Inserts or replaces a batch of tool health check snapshots inside a single
    /// `BEGIN IMMEDIATE` transaction.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(store-clock): batch tool status persistence stamps check time inside the transaction"
    )]
    pub fn record_tool_statuses(&self, statuses: &[ToolStatus]) -> Result<(), StoreError> {
        if statuses.is_empty() {
            return Ok(());
        }
        let checked_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        {
            let mut clear_stmt = tx.prepare_cached("DELETE FROM tool_checks")?;
            clear_stmt.execute([])?;
            let mut stmt = tx.prepare_cached(
                "INSERT INTO tool_checks (tool, available, version, path, error, checked_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(tool) DO UPDATE SET
                     available = excluded.available,
                     version = excluded.version,
                     path = excluded.path,
                     error = excluded.error,
                     checked_at_ms = excluded.checked_at_ms",
            )?;
            for status in statuses {
                stmt.execute(params![
                    status.tool.as_str(),
                    i64::from(status.available),
                    status.version,
                    status.path,
                    status.error,
                    checked_at_ms,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Lists all recorded tool health check snapshots ordered by tool name.
    pub fn list_tool_statuses(&self) -> Result<Vec<ToolStatus>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT tool, available, version, path, error
             FROM tool_checks
             ORDER BY tool ASC",
        )?;
        let rows = stmt.query_map([], read_tool_status_row)?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row??);
        }
        Ok(results)
    }

    /// Appends an entry to the agent audit log and returns its row ID.
    pub fn record_agent_audit(
        &self,
        agent_name: &str,
        action: &str,
        target: &str,
        now_ms: i64,
    ) -> Result<i64, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO agent_audit (agent_name, action, target, created_at_ms)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        stmt.execute(params![agent_name, action, target, now_ms])?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Lists agent audit entries ordered from newest to oldest.
    pub fn list_agent_audit(&self, limit: usize) -> Result<Vec<AgentAuditEntry>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, agent_name, action, target, created_at_ms
             FROM agent_audit
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map([usize_to_i64(limit)], |row| {
            Ok(AgentAuditEntry {
                id: row.get(0)?,
                agent_name: row.get(1)?,
                action: row.get(2)?,
                target: row.get(3)?,
                created_at_ms: row.get(4)?,
            })
        })?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row?);
        }
        Ok(results)
    }

    /// Inserts a new channel or playlist subscription.
    pub fn insert_subscription(&self, sub: &SubscriptionRecord) -> Result<(), StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO subscriptions (id, url, title, preset, last_checked_ms, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        stmt.execute(params![
            sub.id.to_string(),
            sub.url,
            sub.title,
            sub.preset.as_str(),
            sub.last_checked_ms,
            sub.created_at_ms,
        ])?;
        Ok(())
    }

    /// Lists all subscriptions ordered from newest to oldest.
    pub fn list_subscriptions(&self) -> Result<Vec<SubscriptionRecord>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, url, title, preset, last_checked_ms, created_at_ms
             FROM subscriptions
             ORDER BY created_at_ms DESC, rowid DESC",
        )?;
        let rows = stmt.query_map([], read_subscription_row)?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row??);
        }
        Ok(results)
    }

    /// Deletes a subscription by ID. Returns `true` when a row was deleted.
    pub fn delete_subscription(&self, id: SubscriptionId) -> Result<bool, StoreError> {
        let mut stmt = self
            .conn
            .prepare_cached("DELETE FROM subscriptions WHERE id = ?1")?;
        let affected = stmt.execute([id.to_string()])?;
        Ok(affected > 0)
    }

    /// Updates `last_checked_ms` for an existing subscription.
    pub fn mark_subscription_checked(
        &self,
        id: SubscriptionId,
        checked_at_ms: i64,
    ) -> Result<(), StoreError> {
        let mut stmt = self
            .conn
            .prepare_cached("UPDATE subscriptions SET last_checked_ms = ?1 WHERE id = ?2")?;
        stmt.execute(params![checked_at_ms, id.to_string()])?;
        Ok(())
    }

    /// Inserts a new reactive event hook.
    pub fn insert_hook(&self, hook: &HookRecord) -> Result<(), StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO hooks (
                id, name, event_kind, command, enabled,
                last_run_at_ms, last_status, last_error, created_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        let last_error = cap_utf8_bytes(hook.last_error.as_deref(), MAX_HOOK_ERROR_BYTES);
        stmt.execute(params![
            hook.id.to_string(),
            hook.name,
            hook.event_kind.as_str(),
            hook.command,
            i64::from(hook.enabled),
            hook.last_run_at_ms,
            hook.last_status,
            last_error,
            hook.created_at_ms,
        ])?;
        Ok(())
    }

    /// Lists all configured hooks ordered by creation time ascending.
    pub fn list_hooks(&self) -> Result<Vec<HookRecord>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, name, event_kind, command, enabled,
                    last_run_at_ms, last_status, last_error, created_at_ms
             FROM hooks
             ORDER BY created_at_ms ASC, rowid ASC",
        )?;
        let rows = stmt.query_map([], read_hook_row)?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row??);
        }
        Ok(results)
    }

    /// Lists enabled hooks matching `kind`, ordered by creation time ascending.
    pub fn list_enabled_hooks_for_kind(
        &self,
        kind: EventKind,
    ) -> Result<Vec<HookRecord>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, name, event_kind, command, enabled,
                    last_run_at_ms, last_status, last_error, created_at_ms
             FROM hooks
             WHERE event_kind = ?1 AND enabled = 1
             ORDER BY created_at_ms ASC, rowid ASC",
        )?;
        let rows = stmt.query_map([kind.as_str()], read_hook_row)?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row??);
        }
        Ok(results)
    }

    /// Enables or disables a hook by ID. Returns `true` when a row was updated.
    pub fn set_hook_enabled(&self, id: HookId, enabled: bool) -> Result<bool, StoreError> {
        let mut stmt = self
            .conn
            .prepare_cached("UPDATE hooks SET enabled = ?1 WHERE id = ?2")?;
        let affected = stmt.execute(params![i64::from(enabled), id.to_string()])?;
        Ok(affected > 0)
    }

    /// Deletes a hook by ID. Returns `true` when a row was deleted.
    pub fn delete_hook(&self, id: HookId) -> Result<bool, StoreError> {
        let mut stmt = self
            .conn
            .prepare_cached("DELETE FROM hooks WHERE id = ?1")?;
        let affected = stmt.execute([id.to_string()])?;
        Ok(affected > 0)
    }

    /// Records the latest execution timestamp, status, and optional error (UTF-8-safely capped
    /// to [`MAX_HOOK_ERROR_BYTES`]) for a hook. Returns `true` when a row was updated.
    pub fn record_hook_run(
        &self,
        id: HookId,
        at_ms: i64,
        status: &str,
        error: Option<&str>,
    ) -> Result<bool, StoreError> {
        let capped_error = cap_utf8_bytes(error, MAX_HOOK_ERROR_BYTES);
        let mut stmt = self.conn.prepare_cached(
            "UPDATE hooks
             SET last_run_at_ms = ?1,
                 last_status = ?2,
                 last_error = ?3
             WHERE id = ?4",
        )?;
        let affected = stmt.execute(params![at_ms, status, capped_error, id.to_string()])?;
        Ok(affected > 0)
    }

    /// Returns `true` if `url` already exists in `media_items` or in a non-failed,
    /// non-cancelled `jobs` row so subscription polling avoids duplicate grabs.
    pub fn has_media_url(&self, url: &str) -> Result<bool, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT EXISTS(
                SELECT 1 FROM media_items WHERE url = ?1
                UNION ALL
                SELECT 1 FROM jobs WHERE url = ?1 AND state NOT IN ('failed', 'cancelled')
            )",
        )?;
        let exists: i64 = stmt.query_row([url], |row| row.get(0))?;
        Ok(exists != 0)
    }

    /// Returns the persisted non-zero 53-bit JavaScript-safe event boot epoch for this store.
    pub fn event_boot_epoch(&self) -> Result<u64, StoreError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT value FROM settings WHERE key = ?1")?;
        let raw: Option<String> = stmt
            .query_row([EVENTS_BOOT_EPOCH_KEY], |row| row.get(0))
            .optional()?;
        let value = raw.ok_or_else(|| StoreError::InvalidStoredValue {
            column: "settings.events.boot_epoch",
            value: String::new(),
        })?;
        value
            .parse::<u64>()
            .ok()
            .filter(|epoch| (1..=JS_SAFE_INT_MASK).contains(epoch))
            .ok_or(StoreError::InvalidStoredValue {
                column: "settings.events.boot_epoch",
                value,
            })
    }

    /// Returns SQLite's connection-local `PRAGMA data_version` counter for cheap WAL change detection.
    pub fn data_version(&self) -> Result<i64, StoreError> {
        let mut stmt = self.conn.prepare_cached("PRAGMA data_version;")?;
        let version: i64 = stmt.query_row([], |row| row.get(0))?;
        Ok(version)
    }

    /// Returns the latest sequence number in `events`, or `0` when the log is empty.
    pub fn latest_event_seq(&self) -> Result<i64, StoreError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT COALESCE(MAX(seq), 0) FROM events")?;
        let seq: i64 = stmt.query_row([], |row| row.get(0))?;
        Ok(seq)
    }

    /// Returns the earliest sequence number currently retained in `events`, if any.
    pub fn earliest_event_seq(&self) -> Result<Option<i64>, StoreError> {
        let mut stmt = self.conn.prepare_cached("SELECT MIN(seq) FROM events")?;
        let seq: Option<i64> = stmt.query_row([], |row| row.get(0))?;
        Ok(seq)
    }

    /// Returns the high-water sequence number cleared or pruned from `events`.
    pub fn purged_before_seq(&self) -> Result<i64, StoreError> {
        read_purged_before_seq(&self.conn)
    }

    /// Reads the configured `(retention_days, max_rows)` event retention policy from `settings`,
    /// falling back to [`DEFAULT_EVENT_RETENTION_DAYS`] and [`DEFAULT_EVENT_MAX_ROWS`].
    ///
    /// A value of `0` disables that bound.
    pub fn event_retention_policy(&self) -> Result<(u64, usize), StoreError> {
        read_retention_policy(&self.conn)
    }

    /// Prunes expired and excess rows from `events` inside a single `BEGIN IMMEDIATE` transaction
    /// and advances `events.purged_before_seq` atomically.
    ///
    /// Passing `0` for `retention_days` or `max_rows` disables that bound.
    pub fn prune_events(
        &self,
        now_ms: i64,
        retention_days: u64,
        max_rows: usize,
    ) -> Result<EventPruneOutcome, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let outcome = prune_events_in_tx(&tx, now_ms, retention_days, max_rows)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Prunes `events` using the policy returned by [`Self::event_retention_policy`].
    pub fn prune_events_default(&self, now_ms: i64) -> Result<EventPruneOutcome, StoreError> {
        let (retention_days, max_rows) = self.event_retention_policy()?;
        self.prune_events(now_ms, retention_days, max_rows)
    }

    /// Appends a durable event to the log and returns the persisted [`SpoolEvent`].
    #[expect(
        clippy::too_many_arguments,
        reason = "maps 1:1 to durable events table columns"
    )]
    pub fn record_event(
        &self,
        kind: EventKind,
        job_id: Option<JobId>,
        media_id: Option<MediaId>,
        clip_id: Option<ClipId>,
        source: Option<&str>,
        actor_name: Option<&str>,
        detail: Option<&str>,
        at_ms: i64,
    ) -> Result<SpoolEvent, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let event = insert_event_tx(
            &tx, kind, job_id, media_id, clip_id, source, actor_name, detail, at_ms,
        )?;
        tx.commit()?;
        Ok(event)
    }

    /// Returns up to `limit` events with `seq > after_seq` matching `filter`, ordered ascending.
    pub fn events_after(
        &self,
        after_seq: i64,
        filter: &EventFilter,
        limit: usize,
    ) -> Result<Vec<SpoolEvent>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let kind = filter.kind.map(EventKind::as_str);
        let job_id = filter.job_id.map(|id| id.to_string());
        let media_id = filter.media_id.map(|id| id.to_string());
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, event_id, at_ms, kind, job_id, media_id, clip_id, source, actor_name, detail
             FROM events
             WHERE seq > ?1
               AND (?2 IS NULL OR kind = ?2)
               AND (?3 IS NULL OR source = ?3)
               AND (?4 IS NULL OR job_id = ?4)
               AND (?5 IS NULL OR media_id = ?5)
             ORDER BY seq ASC
             LIMIT ?6",
        )?;
        let rows = stmt.query_map(
            params![
                after_seq,
                kind,
                filter.source.as_deref(),
                job_id,
                media_id,
                usize_to_i64(limit),
            ],
            read_event_row,
        )?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row??);
        }
        Ok(results)
    }

    /// Returns up to `limit` most recent events matching `filter`, ordered descending.
    pub fn recent_events(
        &self,
        filter: &EventFilter,
        limit: usize,
    ) -> Result<Vec<SpoolEvent>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let kind = filter.kind.map(EventKind::as_str);
        let job_id = filter.job_id.map(|id| id.to_string());
        let media_id = filter.media_id.map(|id| id.to_string());
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, event_id, at_ms, kind, job_id, media_id, clip_id, source, actor_name, detail
             FROM events
             WHERE (?1 IS NULL OR kind = ?1)
               AND (?2 IS NULL OR source = ?2)
               AND (?3 IS NULL OR job_id = ?3)
               AND (?4 IS NULL OR media_id = ?4)
             ORDER BY seq DESC
             LIMIT ?5",
        )?;
        let rows = stmt.query_map(
            params![
                kind,
                filter.source.as_deref(),
                job_id,
                media_id,
                usize_to_i64(limit),
            ],
            read_event_row,
        )?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row??);
        }
        Ok(results)
    }

    /// Clears all rows from `events` and advances `events.purged_before_seq` inside a single
    /// `BEGIN IMMEDIATE` transaction. Returns the number of deleted event rows.
    pub fn clear_events(&self) -> Result<usize, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let deleted = {
            let latest: i64 = {
                let mut stmt = tx.prepare_cached("SELECT COALESCE(MAX(seq), 0) FROM events")?;
                stmt.query_row([], |row| row.get(0))?
            };
            let now_ms = sql_now_ms(&tx)?;
            let _: i64 = advance_purged_before_seq(&tx, latest, now_ms)?;
            let mut del_stmt = tx.prepare_cached("DELETE FROM events")?;
            del_stmt.execute([])?
        };
        tx.commit()?;
        Ok(deleted)
    }
}

fn cap_utf8_bytes(text: Option<&str>, max_bytes: usize) -> Option<&str> {
    text.map(|value| {
        if value.len() <= max_bytes {
            value
        } else {
            let end = value.floor_char_boundary(max_bytes);
            value.get(..end).unwrap_or("")
        }
    })
}

fn cap_event_detail(detail: Option<&str>) -> Option<&str> {
    cap_utf8_bytes(detail, MAX_EVENT_DETAIL_BYTES)
}

fn read_purged_before_seq(conn: &Connection) -> Result<i64, StoreError> {
    let mut stmt = conn.prepare_cached("SELECT value FROM settings WHERE key = ?1")?;
    let raw: Option<String> = stmt
        .query_row([EVENTS_PURGED_BEFORE_SEQ_KEY], |row| row.get(0))
        .optional()?;
    let Some(value) = raw else {
        return Ok(0);
    };
    value
        .parse::<i64>()
        .map_err(|_| StoreError::InvalidStoredValue {
            column: "settings.events.purged_before_seq",
            value,
        })
}

fn read_retention_policy(conn: &Connection) -> Result<(u64, usize), StoreError> {
    let mut stmt = conn.prepare_cached("SELECT value FROM settings WHERE key = ?1")?;
    let days_raw: Option<String> = stmt
        .query_row([EVENTS_RETENTION_DAYS_KEY], |row| row.get(0))
        .optional()?;
    let rows_raw: Option<String> = stmt
        .query_row([EVENTS_MAX_ROWS_KEY], |row| row.get(0))
        .optional()?;
    let retention_days = days_raw
        .as_deref()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_EVENT_RETENTION_DAYS);
    let max_rows = rows_raw
        .as_deref()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_EVENT_MAX_ROWS);
    Ok((retention_days, max_rows))
}

fn advance_purged_before_seq(
    tx: &Transaction<'_>,
    cutoff_seq: i64,
    now_ms: i64,
) -> Result<i64, StoreError> {
    let current = read_purged_before_seq(tx)?;
    if cutoff_seq > current {
        let mut set_stmt = tx.prepare_cached(
            "INSERT INTO settings (key, value, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                 value = excluded.value,
                 updated_at_ms = excluded.updated_at_ms",
        )?;
        set_stmt.execute(params![
            EVENTS_PURGED_BEFORE_SEQ_KEY,
            cutoff_seq.to_string(),
            now_ms,
        ])?;
        Ok(cutoff_seq)
    } else {
        Ok(current)
    }
}

fn prune_events_in_tx(
    tx: &Transaction<'_>,
    now_ms: i64,
    retention_days: u64,
    max_rows: usize,
) -> Result<EventPruneOutcome, StoreError> {
    let age_seq: Option<i64> = if retention_days > 0 {
        let max_age_ms =
            i64::try_from(retention_days.saturating_mul(MILLIS_PER_DAY)).unwrap_or(i64::MAX);
        let cutoff_ms = now_ms.saturating_sub(max_age_ms);
        let mut stmt = tx.prepare_cached("SELECT MAX(seq) FROM events WHERE at_ms < ?1")?;
        stmt.query_row([cutoff_ms], |row| row.get(0))?
    } else {
        None
    };

    let count_seq: Option<i64> = if max_rows > 0 {
        let mut stmt =
            tx.prepare_cached("SELECT seq FROM events ORDER BY seq DESC LIMIT 1 OFFSET ?1")?;
        stmt.query_row([usize_to_i64(max_rows)], |row| row.get(0))
            .optional()?
    } else {
        None
    };

    let prune_through = match (age_seq, count_seq) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    let (deleted, purged_before_seq) = if let Some(cutoff_seq) = prune_through {
        let mut del_stmt = tx.prepare_cached("DELETE FROM events WHERE seq <= ?1")?;
        let deleted = del_stmt.execute([cutoff_seq])?;
        let purged_before_seq = advance_purged_before_seq(tx, cutoff_seq, now_ms)?;
        (deleted, purged_before_seq)
    } else {
        (0, read_purged_before_seq(tx)?)
    };

    Ok(EventPruneOutcome {
        deleted,
        purged_before_seq,
        retention_days,
        max_rows,
    })
}

fn generate_boot_epoch() -> u64 {
    let bytes = Uuid::now_v7().into_bytes();
    let raw = u64::from_le_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    (raw & JS_SAFE_INT_MASK).max(1)
}

fn sql_now_ms(tx: &Transaction<'_>) -> Result<i64, StoreError> {
    let mut stmt = tx.prepare_cached("SELECT CAST(unixepoch('subsec') * 1000 AS INTEGER)")?;
    let ms: i64 = stmt.query_row([], |row| row.get(0))?;
    Ok(ms)
}

#[expect(
    clippy::too_many_arguments,
    reason = "maps 1:1 to durable events table columns"
)]
fn insert_event_tx(
    tx: &Transaction<'_>,
    kind: EventKind,
    job_id: Option<JobId>,
    media_id: Option<MediaId>,
    clip_id: Option<ClipId>,
    source: Option<&str>,
    actor_name: Option<&str>,
    detail: Option<&str>,
    at_ms: i64,
) -> Result<SpoolEvent, StoreError> {
    let detail = cap_event_detail(detail);
    let mut insert_stmt = tx.prepare_cached(
        "INSERT INTO events (
            event_id, at_ms, kind, job_id, media_id, clip_id, source, actor_name, detail
        ) VALUES ('', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    let job_id_str = job_id.map(|id| id.to_string());
    let media_id_str = media_id.map(|id| id.to_string());
    let clip_id_str = clip_id.map(|id| id.to_string());
    insert_stmt.execute(params![
        at_ms,
        kind.as_str(),
        job_id_str,
        media_id_str,
        clip_id_str,
        source,
        actor_name,
        detail,
    ])?;
    let seq = tx.last_insert_rowid();
    let event_id = format!("ev-{seq}");
    let mut update_stmt = tx.prepare_cached("UPDATE events SET event_id = ?1 WHERE seq = ?2")?;
    update_stmt.execute(params![&event_id, seq])?;
    if seq > 0 && seq % EVENT_LAZY_PRUNE_INTERVAL == 0 {
        let (retention_days, max_rows) = read_retention_policy(tx)?;
        let _: EventPruneOutcome = prune_events_in_tx(tx, at_ms, retention_days, max_rows)?;
    }
    Ok(SpoolEvent {
        seq,
        event_id,
        at_ms,
        kind,
        job_id,
        media_id,
        clip_id,
        source: source.map(str::to_owned),
        actor_name: actor_name.map(str::to_owned),
        detail: detail.map(str::to_owned),
    })
}

fn parse_event_kind(raw: &str) -> Result<EventKind, StoreError> {
    raw.parse::<EventKind>()
        .map_err(|_| StoreError::InvalidStoredValue {
            column: "events.kind",
            value: raw.to_owned(),
        })
}

fn read_event_row(row: &Row<'_>) -> rusqlite::Result<Result<SpoolEvent, StoreError>> {
    let seq: i64 = row.get(0)?;
    let event_id: String = row.get(1)?;
    let at_ms: i64 = row.get(2)?;
    let kind_raw: String = row.get(3)?;
    let job_id_raw: Option<String> = row.get(4)?;
    let media_id_raw: Option<String> = row.get(5)?;
    let clip_id_raw: Option<String> = row.get(6)?;
    let source: Option<String> = row.get(7)?;
    let actor_name: Option<String> = row.get(8)?;
    let detail: Option<String> = row.get(9)?;

    Ok((|| {
        Ok(SpoolEvent {
            seq,
            event_id,
            at_ms,
            kind: parse_event_kind(&kind_raw)?,
            job_id: job_id_raw.as_deref().map(parse_job_id).transpose()?,
            media_id: media_id_raw.as_deref().map(parse_media_id).transpose()?,
            clip_id: clip_id_raw.as_deref().map(parse_clip_id).transpose()?,
            source,
            actor_name,
            detail,
        })
    })())
}

fn read_media_meta_rows<P: rusqlite::Params>(
    stmt: &mut rusqlite::Statement<'_>,
    params: P,
) -> Result<Vec<MediaSummaryMeta>, StoreError> {
    let rows = stmt.query_map(params, |row| {
        let media_id_raw: String = row.get(0)?;
        let has_transcript_raw: i64 = row.get(1)?;
        let clip_count_raw: i64 = row.get(2)?;
        let transcript_updated_at_ms: Option<i64> = row.get(3)?;
        Ok((
            media_id_raw,
            has_transcript_raw,
            clip_count_raw,
            transcript_updated_at_ms,
        ))
    })?;
    let mut results = Vec::new();
    for row in rows {
        let (media_id_raw, has_transcript_raw, clip_count_raw, transcript_updated_at_ms) = row?;
        let clip_count_u64 = i64_to_u64("clips.count", clip_count_raw)?;
        let clip_count = usize::try_from(clip_count_u64).unwrap_or(usize::MAX);
        results.push(MediaSummaryMeta {
            media_id: parse_media_id(&media_id_raw)?,
            has_transcript: has_transcript_raw != 0,
            clip_count,
            transcript_updated_at_ms,
        });
    }
    Ok(results)
}

fn table_exists(conn: &Connection, table: &str) -> Result<bool, StoreError> {
    let exists: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |row| row.get(0),
    )?;
    Ok(exists != 0)
}

fn ensure_column(
    conn: &Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> Result<(), StoreError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let existing = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    if !existing.iter().any(|name| name == column) {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
            [],
        )?;
    }
    Ok(())
}

fn sanitize_fts_query(raw: &str) -> Option<String> {
    let mut quoted = Vec::new();
    for token in raw.split_whitespace() {
        let escaped = token.replace('"', "\"\"");
        quoted.push(format!("\"{escaped}\""));
    }
    if quoted.is_empty() {
        None
    } else {
        Some(quoted.join(" "))
    }
}

fn u64_to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn usize_to_i64(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn i64_to_u64(column: &'static str, value: i64) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| StoreError::InvalidStoredValue {
        column,
        value: value.to_string(),
    })
}

fn parse_uuid(column: &'static str, raw: &str) -> Result<Uuid, StoreError> {
    Uuid::parse_str(raw).map_err(|_| StoreError::InvalidStoredValue {
        column,
        value: raw.to_owned(),
    })
}

fn parse_job_id(raw: &str) -> Result<JobId, StoreError> {
    Ok(JobId(parse_uuid("jobs.id", raw)?))
}

fn parse_media_id(raw: &str) -> Result<MediaId, StoreError> {
    Ok(MediaId(parse_uuid("media_id", raw)?))
}

fn parse_clip_id(raw: &str) -> Result<ClipId, StoreError> {
    Ok(ClipId(parse_uuid("clips.id", raw)?))
}

fn parse_subscription_id(raw: &str) -> Result<SubscriptionId, StoreError> {
    Ok(SubscriptionId(parse_uuid("subscriptions.id", raw)?))
}

fn parse_hook_id(raw: &str) -> Result<HookId, StoreError> {
    Ok(HookId(parse_uuid("hooks.id", raw)?))
}

fn parse_hook_event_kind(raw: &str) -> Result<EventKind, StoreError> {
    raw.parse::<EventKind>()
        .map_err(|_| StoreError::InvalidStoredValue {
            column: "hooks.event_kind",
            value: raw.to_owned(),
        })
}

fn parse_job_state(raw: &str) -> Result<JobState, StoreError> {
    JobState::parse(raw).ok_or_else(|| StoreError::InvalidStoredValue {
        column: "jobs.state",
        value: raw.to_owned(),
    })
}

fn parse_preset(raw: &str) -> Result<Preset, StoreError> {
    Preset::parse(raw).ok_or_else(|| StoreError::InvalidStoredValue {
        column: "jobs.preset",
        value: raw.to_owned(),
    })
}

fn parse_video_quality(raw: &str) -> Result<VideoQuality, StoreError> {
    VideoQuality::parse(raw).ok_or_else(|| StoreError::InvalidStoredValue {
        column: "jobs.quality",
        value: raw.to_owned(),
    })
}

fn parse_output_format(raw: &str) -> Result<OutputFormat, StoreError> {
    OutputFormat::parse(raw).ok_or_else(|| StoreError::InvalidStoredValue {
        column: "jobs.output_format",
        value: raw.to_owned(),
    })
}

fn parse_browser_cookies(raw: &str) -> Result<BrowserCookies, StoreError> {
    BrowserCookies::parse(raw).ok_or_else(|| StoreError::InvalidStoredValue {
        column: "jobs.cookies",
        value: raw.to_owned(),
    })
}

fn parse_tool_kind(raw: &str) -> Result<ToolKind, StoreError> {
    ToolKind::parse(raw).ok_or_else(|| StoreError::InvalidStoredValue {
        column: "tool_checks.tool",
        value: raw.to_owned(),
    })
}

fn read_job_row(row: &Row<'_>) -> rusqlite::Result<Result<JobRecord, StoreError>> {
    let id_raw: String = row.get(0)?;
    let url: String = row.get(1)?;
    let preset_raw: String = row.get(2)?;
    let quality_raw: Option<String> = row.get(3)?;
    let output_format_raw: Option<String> = row.get(4)?;
    let cookies_raw: Option<String> = row.get(5)?;
    let state_raw: String = row.get(6)?;
    let source_agent: Option<String> = row.get(7)?;
    let media_id_raw: Option<String> = row.get(8)?;
    let output_path: Option<String> = row.get(9)?;
    let error: Option<String> = row.get(10)?;
    let title: Option<String> = row.get(11)?;
    let uploader: Option<String> = row.get(12)?;
    let duration_raw: Option<i64> = row.get(13)?;
    let thumbnail_path: Option<String> = row.get(14)?;
    let created_at_ms: i64 = row.get(15)?;
    let updated_at_ms: i64 = row.get(16)?;

    Ok((|| {
        let id = parse_job_id(&id_raw)?;
        let preset = parse_preset(&preset_raw)?;
        let quality = quality_raw
            .as_deref()
            .map(parse_video_quality)
            .transpose()?;
        let output_format = output_format_raw
            .as_deref()
            .map(parse_output_format)
            .transpose()?;
        let cookies = cookies_raw
            .as_deref()
            .map(parse_browser_cookies)
            .transpose()?
            .unwrap_or_default();
        let state = parse_job_state(&state_raw)?;
        let media_id = media_id_raw.as_deref().map(parse_media_id).transpose()?;
        let duration_seconds = duration_raw
            .map(|v| i64_to_u64("jobs.duration_seconds", v))
            .transpose()?;
        Ok(JobRecord {
            id,
            url,
            preset,
            quality,
            output_format,
            cookies,
            state,
            source_agent,
            media_id,
            output_path,
            error,
            title,
            uploader,
            duration_seconds,
            thumbnail_path,
            created_at_ms,
            updated_at_ms,
        })
    })())
}

fn read_media_row(row: &Row<'_>) -> rusqlite::Result<Result<MediaRecord, StoreError>> {
    let id_raw: String = row.get(0)?;
    let url: String = row.get(1)?;
    let external_id: Option<String> = row.get(2)?;
    let title: String = row.get(3)?;
    let uploader: Option<String> = row.get(4)?;
    let duration_raw: Option<i64> = row.get(5)?;
    let file_path: String = row.get(6)?;
    let codec: Option<String> = row.get(7)?;
    let size_raw: i64 = row.get(8)?;
    let thumbnail_path: Option<String> = row.get(9)?;
    let chapters_raw: Option<String> = row.get(10)?;
    let created_at_ms: i64 = row.get(11)?;

    Ok((|| {
        let id = parse_media_id(&id_raw)?;
        let duration_seconds = duration_raw
            .map(|v| i64_to_u64("media_items.duration_seconds", v))
            .transpose()?;
        let size_bytes = i64_to_u64("media_items.size_bytes", size_raw)?;
        let chapters: Vec<Chapter> = match chapters_raw.as_deref() {
            Some(raw) if !raw.trim().is_empty() => serde_json::from_str(raw)?,
            _ => Vec::new(),
        };
        Ok(MediaRecord {
            id,
            url,
            external_id,
            title,
            uploader,
            duration_seconds,
            file_path,
            codec,
            size_bytes,
            thumbnail_path,
            chapters,
            created_at_ms,
        })
    })())
}

fn read_clip_row(row: &Row<'_>) -> rusqlite::Result<Result<ClipRecord, StoreError>> {
    let id_raw: String = row.get(0)?;
    let media_id_raw: String = row.get(1)?;
    let start_raw: i64 = row.get(2)?;
    let end_raw: i64 = row.get(3)?;
    let file_path: String = row.get(4)?;
    let created_at_ms: i64 = row.get(5)?;

    Ok((|| {
        Ok(ClipRecord {
            id: parse_clip_id(&id_raw)?,
            media_id: parse_media_id(&media_id_raw)?,
            start_seconds: i64_to_u64("clips.start_seconds", start_raw)?,
            end_seconds: i64_to_u64("clips.end_seconds", end_raw)?,
            file_path,
            created_at_ms,
        })
    })())
}

fn read_transcript_row(row: &Row<'_>) -> rusqlite::Result<Result<TranscriptRecord, StoreError>> {
    let media_id_raw: String = row.get(0)?;
    let language: String = row.get(1)?;
    let plain_text: String = row.get(2)?;
    let segments_json: String = row.get(3)?;
    let created_at_ms: i64 = row.get(4)?;

    Ok((|| {
        let segments: Vec<TranscriptSegment> = serde_json::from_str(&segments_json)?;
        Ok(TranscriptRecord {
            media_id: parse_media_id(&media_id_raw)?,
            language,
            plain_text,
            segments,
            created_at_ms,
        })
    })())
}

fn read_tool_status_row(row: &Row<'_>) -> rusqlite::Result<Result<ToolStatus, StoreError>> {
    let tool_raw: String = row.get(0)?;
    let available_raw: i64 = row.get(1)?;
    let version: Option<String> = row.get(2)?;
    let path: Option<String> = row.get(3)?;
    let error: Option<String> = row.get(4)?;

    Ok((|| {
        Ok(ToolStatus {
            tool: parse_tool_kind(&tool_raw)?,
            available: available_raw != 0,
            version,
            path,
            error,
        })
    })())
}

fn read_subscription_row(
    row: &Row<'_>,
) -> rusqlite::Result<Result<SubscriptionRecord, StoreError>> {
    let id_raw: String = row.get(0)?;
    let url: String = row.get(1)?;
    let title: Option<String> = row.get(2)?;
    let preset_raw: String = row.get(3)?;
    let last_checked_ms: Option<i64> = row.get(4)?;
    let created_at_ms: i64 = row.get(5)?;

    Ok((|| {
        let id = parse_subscription_id(&id_raw)?;
        let preset = Preset::parse(&preset_raw).ok_or_else(|| StoreError::InvalidStoredValue {
            column: "subscriptions.preset",
            value: preset_raw.clone(),
        })?;
        Ok(SubscriptionRecord {
            id,
            url,
            title,
            preset,
            last_checked_ms,
            created_at_ms,
        })
    })())
}

fn read_hook_row(row: &Row<'_>) -> rusqlite::Result<Result<HookRecord, StoreError>> {
    let id_raw: String = row.get(0)?;
    let name: String = row.get(1)?;
    let event_kind_raw: String = row.get(2)?;
    let command: String = row.get(3)?;
    let enabled_raw: i64 = row.get(4)?;
    let last_run_at_ms: Option<i64> = row.get(5)?;
    let last_status: Option<String> = row.get(6)?;
    let last_error: Option<String> = row.get(7)?;
    let created_at_ms: i64 = row.get(8)?;

    Ok((|| {
        Ok(HookRecord {
            id: parse_hook_id(&id_raw)?,
            name,
            event_kind: parse_hook_event_kind(&event_kind_raw)?,
            command,
            enabled: enabled_raw != 0,
            last_run_at_ms,
            last_status,
            last_error,
            created_at_ms,
        })
    })())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_job(state: JobState, created_at_ms: i64) -> JobRecord {
        JobRecord {
            id: JobId::new(),
            url: "https://example.com/watch?v=1".to_owned(),
            preset: Preset::Best,
            quality: None,
            output_format: None,
            cookies: BrowserCookies::None,
            state,
            source_agent: Some("claude".to_owned()),
            media_id: None,
            output_path: None,
            error: None,
            title: None,
            uploader: None,
            duration_seconds: None,
            thumbnail_path: None,
            created_at_ms,
            updated_at_ms: created_at_ms,
        }
    }

    fn sample_media(title: &str, created_at_ms: i64) -> MediaRecord {
        MediaRecord {
            id: MediaId::new(),
            url: format!("https://example.com/{title}"),
            external_id: None,
            title: title.to_owned(),
            uploader: Some("Channel".to_owned()),
            duration_seconds: Some(120),
            file_path: format!("/tmp/{title}.mp4"),
            codec: Some("h264".to_owned()),
            size_bytes: 4096,
            thumbnail_path: None,
            chapters: Vec::new(),
            created_at_ms,
        }
    }

    #[test]
    fn in_memory_store_initialises_schema_version() {
        let store = SpoolStore::open_in_memory().unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn file_store_enables_wal_and_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("spool.sqlite");

        let media = sample_media("Persisted", 1_000);
        let job = sample_job(JobState::Queued, 1_000);
        {
            let store = SpoolStore::open(&db_path).unwrap();
            assert_eq!(store.journal_mode().unwrap().to_ascii_lowercase(), "wal");
            assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
            store.insert_media(&media).unwrap();
            store.insert_job(&job).unwrap();
            store
                .record_agent_audit("codex", "grab", &job.url, 1_050)
                .unwrap();
        }

        let reopened = SpoolStore::open(&db_path).unwrap();
        assert_eq!(reopened.get_media(media.id).unwrap(), Some(media));
        assert_eq!(reopened.get_job(job.id).unwrap(), Some(job));
        let audit = reopened.list_agent_audit(10).unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].agent_name, "codex");
    }

    #[test]
    fn job_insert_list_and_transitions_enforce_state_machine() {
        let store = SpoolStore::open_in_memory().unwrap();
        let job = sample_job(JobState::Queued, 100);
        let media_id = MediaId::new();
        store.insert_job(&job).unwrap();

        let err = store
            .transition_job(job.id, JobState::Completed, None, None, None, 110)
            .unwrap_err();
        assert!(matches!(
            err,
            StoreError::InvalidTransition {
                from: JobState::Queued,
                to: JobState::Completed
            }
        ));

        let probing = store
            .transition_job(job.id, JobState::Probing, None, None, None, 120)
            .unwrap();
        assert_eq!(probing.state, JobState::Probing);

        let downloading = store
            .transition_job(job.id, JobState::Downloading, None, None, None, 130)
            .unwrap();
        assert_eq!(downloading.state, JobState::Downloading);

        let completed = store
            .transition_job(
                job.id,
                JobState::Completed,
                Some("/tmp/out.mp4"),
                Some(media_id),
                None,
                140,
            )
            .unwrap();
        assert_eq!(completed.state, JobState::Completed);
        assert_eq!(completed.output_path.as_deref(), Some("/tmp/out.mp4"));
        assert_eq!(completed.media_id, Some(media_id));
        assert_eq!(completed.updated_at_ms, 140);

        let other = sample_job(JobState::Queued, 200);
        store.insert_job(&other).unwrap();

        assert_eq!(store.list_jobs(None, 10).unwrap().len(), 2);
        let queued = store.list_jobs(Some(JobState::Queued), 10).unwrap();
        assert_eq!(queued, vec![other]);
    }

    #[test]
    fn media_and_clip_crud_cascades_deletes() {
        let store = SpoolStore::open_in_memory().unwrap();
        let media = sample_media("ClipSource", 500);
        store.insert_media(&media).unwrap();
        assert_eq!(store.get_media(media.id).unwrap(), Some(media.clone()));
        assert_eq!(store.list_media(10).unwrap(), vec![media.clone()]);

        let clip = ClipRecord {
            id: ClipId::new(),
            media_id: media.id,
            start_seconds: 10,
            end_seconds: 25,
            file_path: "/tmp/clip.mp4".to_owned(),
            created_at_ms: 510,
        };
        store.insert_clip(&clip).unwrap();
        assert_eq!(store.list_clips(media.id).unwrap(), vec![clip]);

        let transcript = TranscriptRecord {
            media_id: media.id,
            language: "en".to_owned(),
            plain_text: "Cascade check phrase".to_owned(),
            segments: vec![TranscriptSegment {
                start_ms: 0,
                end_ms: 1_000,
                text: "Cascade check phrase".to_owned(),
            }],
            created_at_ms: 520,
        };
        store.upsert_transcript(&transcript).unwrap();
        assert_eq!(store.search_transcripts("Cascade", 10).unwrap().len(), 1);

        assert!(store.delete_media(media.id).unwrap());
        assert!(!store.delete_media(media.id).unwrap());
        assert_eq!(store.get_media(media.id).unwrap(), None);
        assert!(store.list_clips(media.id).unwrap().is_empty());
        assert_eq!(store.get_transcript(media.id, None).unwrap(), None);
        assert!(store.search_transcripts("Cascade", 10).unwrap().is_empty());
    }

    #[test]
    fn delete_clip_removes_only_target_row() {
        let store = SpoolStore::open_in_memory().unwrap();
        let media = sample_media("ClipOwner", 500);
        store.insert_media(&media).unwrap();

        let clip_a = ClipRecord {
            id: ClipId::new(),
            media_id: media.id,
            start_seconds: 1,
            end_seconds: 10,
            file_path: "/tmp/clip-a.mp4".to_owned(),
            created_at_ms: 510,
        };
        let clip_b = ClipRecord {
            id: ClipId::new(),
            media_id: media.id,
            start_seconds: 11,
            end_seconds: 20,
            file_path: "/tmp/clip-b.mp4".to_owned(),
            created_at_ms: 520,
        };
        store.insert_clip(&clip_a).unwrap();
        store.insert_clip(&clip_b).unwrap();

        assert!(store.delete_clip(clip_a.id).unwrap());
        assert!(!store.delete_clip(clip_a.id).unwrap());
        assert_eq!(store.get_clip(clip_a.id).unwrap(), None);
        assert_eq!(store.get_clip(clip_b.id).unwrap(), Some(clip_b.clone()));
        assert_eq!(store.list_clips(media.id).unwrap(), vec![clip_b]);
        assert!(store.get_media(media.id).unwrap().is_some());
    }

    #[test]
    fn is_file_path_referenced_checks_media_thumbnails_and_clips() {
        let store = SpoolStore::open_in_memory().unwrap();
        let mut media = sample_media("RefOwner", 500);
        media.file_path = "/tmp/shared-media.mp4".to_owned();
        media.thumbnail_path = Some("/tmp/shared-thumb.jpg".to_owned());
        store.insert_media(&media).unwrap();

        let clip = ClipRecord {
            id: ClipId::new(),
            media_id: media.id,
            start_seconds: 0,
            end_seconds: 5,
            file_path: "/tmp/shared-clip.mp4".to_owned(),
            created_at_ms: 510,
        };
        store.insert_clip(&clip).unwrap();

        assert!(
            store
                .is_file_path_referenced("/tmp/shared-media.mp4")
                .unwrap()
        );
        assert!(
            store
                .is_file_path_referenced("/tmp/shared-thumb.jpg")
                .unwrap()
        );
        assert!(
            store
                .is_file_path_referenced("/tmp/shared-clip.mp4")
                .unwrap()
        );
        assert!(
            !store
                .is_file_path_referenced("/tmp/unreferenced.mp4")
                .unwrap()
        );

        assert!(store.delete_clip(clip.id).unwrap());
        assert!(
            !store
                .is_file_path_referenced("/tmp/shared-clip.mp4")
                .unwrap()
        );

        assert!(store.delete_media(media.id).unwrap());
        assert!(
            !store
                .is_file_path_referenced("/tmp/shared-media.mp4")
                .unwrap()
        );
        assert!(
            !store
                .is_file_path_referenced("/tmp/shared-thumb.jpg")
                .unwrap()
        );
    }

    #[test]
    fn transcript_upsert_and_fts5_search_handles_reupsert_and_punctuation() {
        let store = SpoolStore::open_in_memory().unwrap();
        let media_a = sample_media("Tooling Talk", 100);
        let media_b = sample_media("Rust Talk", 200);
        store.insert_media(&media_a).unwrap();
        store.insert_media(&media_b).unwrap();

        let original = TranscriptRecord {
            media_id: media_a.id,
            language: "en".to_owned(),
            plain_text: "Obsolete oldtoken before update".to_owned(),
            segments: vec![TranscriptSegment {
                start_ms: 0,
                end_ms: 1_000,
                text: "Obsolete oldtoken before update".to_owned(),
            }],
            created_at_ms: 110,
        };
        store.upsert_transcript(&original).unwrap();
        assert_eq!(store.search_transcripts("oldtoken", 10).unwrap().len(), 1);

        let updated = TranscriptRecord {
            media_id: media_a.id,
            language: "en".to_owned(),
            plain_text: "Using yt-dlp with quoted \"presets\" and C++ encoders".to_owned(),
            segments: vec![TranscriptSegment {
                start_ms: 0,
                end_ms: 2_000,
                text: "Using yt-dlp with quoted \"presets\" and C++ encoders".to_owned(),
            }],
            created_at_ms: 120,
        };
        store.upsert_transcript(&updated).unwrap();

        assert_eq!(
            store.get_transcript(media_a.id, Some("en")).unwrap(),
            Some(updated)
        );
        assert!(store.search_transcripts("oldtoken", 10).unwrap().is_empty());

        let hit = store.search_transcripts("yt-dlp", 10).unwrap();
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].media_id, media_a.id);
        assert_eq!(hit[0].title, "Tooling Talk");

        assert_eq!(
            store.search_transcripts("\"presets\"", 10).unwrap().len(),
            1
        );
        assert_eq!(store.search_transcripts("C++", 10).unwrap().len(), 1);
        assert_eq!(
            store
                .search_transcripts("yt-dlp encoders", 10)
                .unwrap()
                .len(),
            1
        );
        assert!(store.search_transcripts("   ", 10).unwrap().is_empty());

        let rust_transcript = TranscriptRecord {
            media_id: media_b.id,
            language: "en".to_owned(),
            plain_text: "SQLite WAL and FTS5 in Rust".to_owned(),
            segments: vec![TranscriptSegment {
                start_ms: 0,
                end_ms: 1_000,
                text: "SQLite WAL and FTS5 in Rust".to_owned(),
            }],
            created_at_ms: 210,
        };
        store.upsert_transcript(&rust_transcript).unwrap();
        let wal_hits = store.search_transcripts("FTS5 Rust", 10).unwrap();
        assert_eq!(wal_hits.len(), 1);
        assert_eq!(wal_hits[0].media_id, media_b.id);
    }

    #[test]
    fn tool_status_and_agent_audit_persist_and_update() {
        let store = SpoolStore::open_in_memory().unwrap();
        let ytdlp = ToolStatus {
            tool: ToolKind::YtDlp,
            available: true,
            version: Some("2026.12.01".to_owned()),
            path: Some("/opt/homebrew/bin/yt-dlp".to_owned()),
            error: None,
        };
        let ffmpeg_broken = ToolStatus {
            tool: ToolKind::Ffmpeg,
            available: false,
            version: None,
            path: Some("/opt/homebrew/bin/ffmpeg".to_owned()),
            error: Some("missing dylib".to_owned()),
        };
        store.record_tool_status(&ytdlp, 100).unwrap();
        store.record_tool_status(&ffmpeg_broken, 100).unwrap();

        let ffmpeg_fixed = ToolStatus {
            available: true,
            version: Some("7.1".to_owned()),
            error: None,
            ..ffmpeg_broken
        };
        store.record_tool_status(&ffmpeg_fixed, 200).unwrap();

        let statuses = store.list_tool_statuses().unwrap();
        assert_eq!(statuses, vec![ffmpeg_fixed, ytdlp]);

        let id1 = store
            .record_agent_audit("claude", "probe", "https://example.com/a", 100)
            .unwrap();
        let id2 = store
            .record_agent_audit("codex", "clip", "media-1", 200)
            .unwrap();
        assert!(id2 > id1);

        let entries = store.list_agent_audit(10).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, id2);
        assert_eq!(entries[0].action, "clip");
        assert_eq!(entries[1].id, id1);
        assert_eq!(entries[1].agent_name, "claude");
    }

    #[test]
    fn atomic_write_persists_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("state.json");
        durable::write_atomic(&target, br#"{"ok":true}"#).unwrap();
        let read_back = std::fs::read(&target).unwrap();
        assert_eq!(read_back, br#"{"ok":true}"#);
    }

    #[test]
    fn subscription_crud_and_mark_checked() {
        let store = SpoolStore::open_in_memory().unwrap();
        let older = SubscriptionRecord {
            id: SubscriptionId::new(),
            url: "https://example.com/@older/videos".to_owned(),
            title: Some("Older".to_owned()),
            preset: Preset::Best,
            last_checked_ms: None,
            created_at_ms: 100,
        };
        let newer = SubscriptionRecord {
            id: SubscriptionId::new(),
            url: "https://example.com/@newer/videos".to_owned(),
            title: None,
            preset: Preset::Audio,
            last_checked_ms: None,
            created_at_ms: 200,
        };
        store.insert_subscription(&older).unwrap();
        store.insert_subscription(&newer).unwrap();

        let listed = store.list_subscriptions().unwrap();
        assert_eq!(listed, vec![newer.clone(), older.clone()]);

        store.mark_subscription_checked(older.id, 350).unwrap();
        let after_check = store.list_subscriptions().unwrap();
        assert_eq!(after_check[1].last_checked_ms, Some(350));

        assert!(store.delete_subscription(newer.id).unwrap());
        assert!(!store.delete_subscription(newer.id).unwrap());
        assert_eq!(store.list_subscriptions().unwrap().len(), 1);
    }

    #[test]
    fn has_media_url_dedupes_media_and_active_jobs() {
        let store = SpoolStore::open_in_memory().unwrap();
        let media = sample_media("Saved", 100);
        store.insert_media(&media).unwrap();
        assert!(store.has_media_url(&media.url).unwrap());
        assert!(!store.has_media_url("https://example.com/missing").unwrap());

        let queued_url = "https://example.com/queued";
        let mut queued = sample_job(JobState::Queued, 110);
        queued_url.clone_into(&mut queued.url);
        store.insert_job(&queued).unwrap();
        assert!(store.has_media_url(queued_url).unwrap());

        let failed_url = "https://example.com/failed";
        let mut failed = sample_job(JobState::Failed, 120);
        failed_url.clone_into(&mut failed.url);
        store.insert_job(&failed).unwrap();
        assert!(!store.has_media_url(failed_url).unwrap());

        let cancelled_url = "https://example.com/cancelled";
        let mut cancelled = sample_job(JobState::Cancelled, 130);
        cancelled_url.clone_into(&mut cancelled.url);
        store.insert_job(&cancelled).unwrap();
        assert!(!store.has_media_url(cancelled_url).unwrap());
    }

    #[test]
    fn delete_job_and_clear_jobs_preserve_active_jobs() {
        let store = SpoolStore::open_in_memory().unwrap();
        let queued = sample_job(JobState::Queued, 100);
        let downloading = sample_job(JobState::Downloading, 110);
        let completed_a = sample_job(JobState::Completed, 120);
        let completed_b = sample_job(JobState::Completed, 130);
        let failed = sample_job(JobState::Failed, 140);
        let cancelled = sample_job(JobState::Cancelled, 150);

        for job in [
            &queued,
            &downloading,
            &completed_a,
            &completed_b,
            &failed,
            &cancelled,
        ] {
            store.insert_job(job).unwrap();
        }

        assert!(store.delete_job(completed_a.id).unwrap());
        assert!(!store.delete_job(completed_a.id).unwrap());
        assert_eq!(store.get_job(completed_a.id).unwrap(), None);

        assert_eq!(store.clear_jobs(&[]).unwrap(), 0);

        let cleared = store
            .clear_jobs(&[JobState::Completed, JobState::Failed, JobState::Cancelled])
            .unwrap();
        assert_eq!(cleared, 3);

        let remaining = store.list_jobs(None, 20).unwrap();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().any(|j| j.id == queued.id));
        assert!(remaining.iter().any(|j| j.id == downloading.id));
    }

    #[test]
    fn update_job_metadata_persists_fields_across_reads() {
        let store = SpoolStore::open_in_memory().unwrap();
        let job = sample_job(JobState::Queued, 100);
        store.insert_job(&job).unwrap();

        store
            .update_job_metadata(
                job.id,
                Some("Sample Title"),
                Some("Sample Uploader"),
                Some(245),
                Some("/tmp/thumbs/sample.img"),
                150,
            )
            .unwrap();

        let loaded = store.get_job(job.id).unwrap().unwrap();
        assert_eq!(loaded.title.as_deref(), Some("Sample Title"));
        assert_eq!(loaded.uploader.as_deref(), Some("Sample Uploader"));
        assert_eq!(loaded.duration_seconds, Some(245));
        assert_eq!(
            loaded.thumbnail_path.as_deref(),
            Some("/tmp/thumbs/sample.img")
        );
        assert_eq!(loaded.updated_at_ms, 150);

        let listed = store.list_jobs(None, 10).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0], loaded);
    }

    #[test]
    fn transition_job_clears_error_on_retry_and_complete() {
        let store = SpoolStore::open_in_memory().unwrap();
        let job = sample_job(JobState::Downloading, 100);
        store.insert_job(&job).unwrap();

        let failed = store
            .transition_job(job.id, JobState::Failed, None, None, Some("network"), 110)
            .unwrap();
        assert_eq!(failed.error.as_deref(), Some("network"));

        let retried = store
            .transition_job(job.id, JobState::Queued, None, None, None, 120)
            .unwrap();
        assert_eq!(retried.state, JobState::Queued);
        assert_eq!(retried.error, None);

        let _: JobRecord = store
            .transition_job(job.id, JobState::Probing, None, None, None, 130)
            .unwrap();
        let _: JobRecord = store
            .transition_job(
                job.id,
                JobState::Downloading,
                None,
                None,
                Some("transient warning"),
                140,
            )
            .unwrap();
        let completed = store
            .transition_job(
                job.id,
                JobState::Completed,
                Some("/tmp/final.mp4"),
                None,
                None,
                150,
            )
            .unwrap();
        assert_eq!(completed.state, JobState::Completed);
        assert_eq!(completed.error, None);
    }

    #[test]
    fn settings_get_and_set_round_trip() {
        let store = SpoolStore::open_in_memory().unwrap();
        assert_eq!(store.get_setting("default_quality").unwrap(), None);

        store.set_setting("default_quality", "1080p", 100).unwrap();
        assert_eq!(
            store.get_setting("default_quality").unwrap().as_deref(),
            Some("1080p")
        );

        store.set_setting("default_quality", "4k", 200).unwrap();
        assert_eq!(
            store.get_setting("default_quality").unwrap().as_deref(),
            Some("4k")
        );
    }

    #[test]
    fn recover_interrupted_jobs_pauses_active_and_queued_only() {
        let store = SpoolStore::open_in_memory().unwrap();
        let queued = sample_job(JobState::Queued, 100);
        let probing = sample_job(JobState::Probing, 110);
        let downloading = sample_job(JobState::Downloading, 120);
        let post = sample_job(JobState::PostProcessing, 130);
        let completed = sample_job(JobState::Completed, 140);
        let mut failed = sample_job(JobState::Failed, 150);
        failed.error = Some("keep me".to_owned());

        for job in [&queued, &probing, &downloading, &post, &completed, &failed] {
            store.insert_job(job).unwrap();
        }

        let recovered = store.recover_interrupted_jobs(999).unwrap();
        assert_eq!(recovered, 4);

        for id in [queued.id, probing.id, downloading.id, post.id] {
            let loaded = store.get_job(id).unwrap().unwrap();
            assert_eq!(loaded.state, JobState::Paused);
            assert_eq!(loaded.error, None);
            assert_eq!(loaded.updated_at_ms, 999);
        }
        assert_eq!(
            store.get_job(completed.id).unwrap().unwrap().state,
            JobState::Completed
        );
        let loaded_failed = store.get_job(failed.id).unwrap().unwrap();
        assert_eq!(loaded_failed.state, JobState::Failed);
        assert_eq!(loaded_failed.error.as_deref(), Some("keep me"));
    }

    #[test]
    fn delete_job_rejects_active_downloading_job_and_clear_skips_in_flight() {
        let store = SpoolStore::open_in_memory().unwrap();
        let downloading = sample_job(JobState::Downloading, 100);
        let probing = sample_job(JobState::Probing, 110);
        let post = sample_job(JobState::PostProcessing, 120);
        let failed = sample_job(JobState::Failed, 130);
        for job in [&downloading, &probing, &post, &failed] {
            store.insert_job(job).unwrap();
        }

        for id in [downloading.id, probing.id, post.id] {
            let err = store.delete_job(id).unwrap_err();
            assert!(matches!(err, StoreError::JobInFlight(found) if found == id));
        }

        let cleared = store
            .clear_jobs(&[
                JobState::Downloading,
                JobState::Probing,
                JobState::PostProcessing,
                JobState::Failed,
            ])
            .unwrap();
        assert_eq!(cleared, 1);
        assert!(store.get_job(downloading.id).unwrap().is_some());
        assert!(store.get_job(failed.id).unwrap().is_none());
    }

    #[test]
    fn list_media_meta_batches_transcript_and_clip_counts() {
        let store = SpoolStore::open_in_memory().unwrap();
        let m1 = sample_media("One", 100);
        let m2 = sample_media("Two", 200);
        store.insert_media(&m1).unwrap();
        store.insert_media(&m2).unwrap();

        store
            .upsert_transcript(&TranscriptRecord {
                media_id: m1.id,
                language: "en".to_owned(),
                plain_text: "hello".to_owned(),
                segments: vec![TranscriptSegment {
                    start_ms: 0,
                    end_ms: 1_000,
                    text: "hello".to_owned(),
                }],
                created_at_ms: 110,
            })
            .unwrap();

        for idx in 0..2u64 {
            store
                .insert_clip(&ClipRecord {
                    id: ClipId::new(),
                    media_id: m1.id,
                    start_seconds: idx * 10,
                    end_seconds: idx * 10 + 5,
                    file_path: format!("/tmp/clip-{idx}.mp4"),
                    created_at_ms: 120,
                })
                .unwrap();
        }

        let meta = store.list_media_meta().unwrap();
        assert_eq!(
            meta,
            vec![
                MediaSummaryMeta {
                    media_id: m2.id,
                    has_transcript: false,
                    clip_count: 0,
                    transcript_updated_at_ms: None,
                },
                MediaSummaryMeta {
                    media_id: m1.id,
                    has_transcript: true,
                    clip_count: 2,
                    transcript_updated_at_ms: Some(110),
                },
            ]
        );
    }

    #[test]
    fn list_media_meta_for_ids_and_transcript_language_and_counts() {
        let store = SpoolStore::open_in_memory().unwrap();
        let m1 = sample_media("Alpha", 100);
        let m2 = sample_media("Beta", 200);
        let m3 = sample_media("Gamma", 300);
        store.insert_media(&m1).unwrap();
        store.insert_media(&m2).unwrap();
        store.insert_media(&m3).unwrap();

        assert_eq!(store.library_counts().unwrap(), (3, 0));
        assert!(store.list_media_meta_for_ids(&[]).unwrap().is_empty());
        assert_eq!(store.get_transcript_language(m1.id).unwrap(), None);

        store
            .upsert_transcript(&TranscriptRecord {
                media_id: m1.id,
                language: "en".to_owned(),
                plain_text: "first".to_owned(),
                segments: vec![TranscriptSegment {
                    start_ms: 0,
                    end_ms: 1_000,
                    text: "first".to_owned(),
                }],
                created_at_ms: 150,
            })
            .unwrap();
        store
            .upsert_transcript(&TranscriptRecord {
                media_id: m1.id,
                language: "fr".to_owned(),
                plain_text: "deuxieme".to_owned(),
                segments: vec![TranscriptSegment {
                    start_ms: 0,
                    end_ms: 1_000,
                    text: "deuxieme".to_owned(),
                }],
                created_at_ms: 250,
            })
            .unwrap();
        store
            .insert_clip(&ClipRecord {
                id: ClipId::new(),
                media_id: m1.id,
                start_seconds: 0,
                end_seconds: 5,
                file_path: "/tmp/a.mp4".to_owned(),
                created_at_ms: 260,
            })
            .unwrap();

        assert_eq!(store.library_counts().unwrap(), (3, 1));
        assert_eq!(
            store.get_transcript_language(m1.id).unwrap().as_deref(),
            Some("fr")
        );

        let subset = store.list_media_meta_for_ids(&[m1.id, m3.id]).unwrap();
        assert_eq!(
            subset,
            vec![
                MediaSummaryMeta {
                    media_id: m3.id,
                    has_transcript: false,
                    clip_count: 0,
                    transcript_updated_at_ms: None,
                },
                MediaSummaryMeta {
                    media_id: m1.id,
                    has_transcript: true,
                    clip_count: 1,
                    transcript_updated_at_ms: Some(250),
                },
            ]
        );
    }

    #[test]
    fn user_version_fast_path_preserves_pragmas_and_skips_ddl() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("fast_open.sqlite");

        {
            let store = SpoolStore::open(&db_path).unwrap();
            let user_version: i32 = store
                .conn
                .query_row("PRAGMA user_version;", [], |r| r.get(0))
                .unwrap();
            assert_eq!(user_version, USER_SCHEMA_VERSION);
            assert_eq!(store.journal_mode().unwrap().to_ascii_lowercase(), "wal");
            // Create a probe index check: ensure our new indexes exist.
            let idx_count: i64 = store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name IN ('idx_jobs_created', 'idx_transcripts_media_created')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(idx_count, 2);
        }

        // Reopen hits the fast path (user_version == USER_SCHEMA_VERSION) and still sets per-conn pragmas.
        let reopened = SpoolStore::open(&db_path).unwrap();
        let foreign_keys: i64 = reopened
            .conn
            .query_row("PRAGMA foreign_keys;", [], |r| r.get(0))
            .unwrap();
        let synchronous: i64 = reopened
            .conn
            .query_row("PRAGMA synchronous;", [], |r| r.get(0))
            .unwrap();
        let temp_store: i64 = reopened
            .conn
            .query_row("PRAGMA temp_store;", [], |r| r.get(0))
            .unwrap();
        let cache_size: i64 = reopened
            .conn
            .query_row("PRAGMA cache_size;", [], |r| r.get(0))
            .unwrap();
        let mmap_size: i64 = reopened
            .conn
            .query_row("PRAGMA mmap_size;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(foreign_keys, 1);
        assert_eq!(synchronous, 1); // NORMAL
        assert_eq!(temp_store, 2); // MEMORY
        assert_eq!(cache_size, -8192);
        assert_eq!(mmap_size, 33_554_432);
    }

    #[test]
    fn record_tool_statuses_batches_atomically_and_zero_limit_returns_empty() {
        let store = SpoolStore::open_in_memory().unwrap();
        store.record_tool_statuses(&[]).unwrap();
        let batch = vec![
            ToolStatus {
                tool: ToolKind::YtDlp,
                available: true,
                version: Some("2026.12.01".to_owned()),
                path: Some("/usr/local/bin/yt-dlp".to_owned()),
                error: None,
            },
            ToolStatus {
                tool: ToolKind::Ffmpeg,
                available: true,
                version: Some("7.1".to_owned()),
                path: Some("/usr/local/bin/ffmpeg".to_owned()),
                error: None,
            },
        ];
        store.record_tool_statuses(&batch).unwrap();
        let mut expected = batch;
        expected.sort_by_key(|s| s.tool.as_str());
        assert_eq!(store.list_tool_statuses().unwrap(), expected);

        store
            .insert_job(&sample_job(JobState::Queued, 100))
            .unwrap();
        store.insert_media(&sample_media("One", 100)).unwrap();
        store
            .record_agent_audit("codex", "list", "all", 100)
            .unwrap();
        assert!(store.list_jobs(None, 0).unwrap().is_empty());
        assert!(
            store
                .list_jobs(Some(JobState::Queued), 0)
                .unwrap()
                .is_empty()
        );
        assert!(store.list_media(0).unwrap().is_empty());
        assert!(store.search_transcripts("one", 0).unwrap().is_empty());
        assert!(store.list_agent_audit(0).unwrap().is_empty());
    }

    #[test]
    fn wal_multi_connection_concurrent_read_write() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("concurrent.sqlite");
        let writer = SpoolStore::open(&db_path).unwrap();
        let reader = SpoolStore::open(&db_path).unwrap();

        let job = sample_job(JobState::Queued, 100);
        writer.insert_job(&job).unwrap();

        let seen = reader.get_job(job.id).unwrap();
        assert_eq!(seen, Some(job.clone()));

        let probing = writer
            .transition_job(job.id, JobState::Probing, None, None, None, 200)
            .unwrap();
        assert_eq!(reader.get_job(job.id).unwrap(), Some(probing));

        // Second writer connection observes busy_timeout and succeeds sequentially.
        let writer2 = SpoolStore::open(&db_path).unwrap();
        let downloading = writer2
            .transition_job(job.id, JobState::Downloading, None, None, None, 300)
            .unwrap();
        assert_eq!(reader.get_job(job.id).unwrap(), Some(downloading));
    }

    #[test]
    fn job_quality_output_format_and_cookies_persist() {
        let store = SpoolStore::open_in_memory().unwrap();
        let mut job = sample_job(JobState::Queued, 100);
        job.quality = Some(VideoQuality::Fhd1080p);
        job.output_format = Some(OutputFormat::Mp4);
        job.cookies = BrowserCookies::Firefox;
        store.insert_job(&job).unwrap();

        let loaded = store.get_job(job.id).unwrap().unwrap();
        assert_eq!(loaded.quality, Some(VideoQuality::Fhd1080p));
        assert_eq!(loaded.output_format, Some(OutputFormat::Mp4));
        assert_eq!(loaded.cookies, BrowserCookies::Firefox);

        store
            .update_job_cookies(job.id, BrowserCookies::Brave, 200)
            .unwrap();
        let reloaded = store.get_job(job.id).unwrap().unwrap();
        assert_eq!(reloaded.cookies, BrowserCookies::Brave);
        assert_eq!(reloaded.updated_at_ms, 200);
        assert!(matches!(
            store.update_job_cookies(JobId::new(), BrowserCookies::Chrome, 300),
            Err(StoreError::JobNotFound(_))
        ));

        let d1 = store
            .add_setting_csv_item("ui.cookie_auth_domains", "Reddit.com", 400)
            .unwrap();
        assert_eq!(d1, vec!["reddit.com".to_owned()]);
        let d2 = store
            .add_setting_csv_item("ui.cookie_auth_domains", ".x.com", 401)
            .unwrap();
        assert_eq!(d2, vec!["reddit.com".to_owned(), "x.com".to_owned()]);
        let d3 = store
            .add_setting_csv_item("ui.cookie_auth_domains", "reddit.com", 402)
            .unwrap();
        assert_eq!(d3, vec!["reddit.com".to_owned(), "x.com".to_owned()]);
        assert_eq!(
            store.get_setting("ui.cookie_auth_domains").unwrap(),
            Some("reddit.com,x.com".to_owned())
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test constructs a legacy v1 SQLite database fixture before opening via SpoolStore"
    )]
    fn migrates_v1_schema_transactionally_to_v2() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy_v1.sqlite");
        let job_id = JobId::new();
        let media_id = MediaId::new();

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE jobs (
                    id TEXT PRIMARY KEY,
                    url TEXT NOT NULL,
                    preset TEXT NOT NULL,
                    state TEXT NOT NULL,
                    source_agent TEXT,
                    media_id TEXT,
                    output_path TEXT,
                    error TEXT,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );
                CREATE TABLE media_items (
                    id TEXT PRIMARY KEY,
                    url TEXT NOT NULL,
                    title TEXT NOT NULL,
                    uploader TEXT,
                    duration_seconds INTEGER,
                    file_path TEXT NOT NULL,
                    codec TEXT,
                    size_bytes INTEGER NOT NULL,
                    created_at_ms INTEGER NOT NULL
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO media_items (
                    id, url, title, uploader, duration_seconds, file_path, codec, size_bytes, created_at_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    media_id.to_string(),
                    "https://example.com/v1-media",
                    "Legacy Video",
                    Some("Legacy Channel"),
                    Some(90_i64),
                    "/tmp/legacy.mp4",
                    Some("h264"),
                    2048_i64,
                    1_000_i64,
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO jobs (
                    id, url, preset, state, source_agent, media_id, output_path, error, created_at_ms, updated_at_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    job_id.to_string(),
                    "https://example.com/v1-job",
                    "best",
                    "completed",
                    Some("codex"),
                    Some(media_id.to_string()),
                    Some("/tmp/legacy.mp4"),
                    Option::<String>::None,
                    1_000_i64,
                    1_100_i64,
                ],
            )
            .unwrap();
            let v: i32 = conn
                .query_row("PRAGMA user_version;", [], |row| row.get(0))
                .unwrap();
            assert_eq!(v, 0);
        }

        let store = SpoolStore::open(&db_path).unwrap();
        let user_version: i32 = store
            .conn
            .query_row("PRAGMA user_version;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(user_version, USER_SCHEMA_VERSION);
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);

        let loaded_job = store.get_job(job_id).unwrap().unwrap();
        assert_eq!(loaded_job.url, "https://example.com/v1-job");
        assert_eq!(loaded_job.quality, None);
        assert_eq!(loaded_job.output_format, None);
        assert_eq!(loaded_job.cookies, BrowserCookies::None);
        assert_eq!(loaded_job.title, None);
        assert_eq!(loaded_job.uploader, None);
        assert_eq!(loaded_job.duration_seconds, None);
        assert_eq!(loaded_job.thumbnail_path, None);

        let loaded_media = store.get_media(media_id).unwrap().unwrap();
        assert_eq!(loaded_media.title, "Legacy Video");
        assert_eq!(loaded_media.thumbnail_path, None);

        let epoch = store.event_boot_epoch().unwrap();
        assert!((1..=JS_SAFE_INT_MASK).contains(&epoch));
        assert_eq!(store.purged_before_seq().unwrap(), 0);
        assert_eq!(store.latest_event_seq().unwrap(), 0);
        assert_eq!(store.earliest_event_seq().unwrap(), None);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test constructs a legacy v2 SQLite database fixture before opening via SpoolStore"
    )]
    fn migrates_v2_schema_transactionally_to_v3() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy_v2.sqlite");
        let job_id = JobId::new();
        let media_id = MediaId::new();

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER PRIMARY KEY NOT NULL);
                 INSERT INTO schema_version (version) VALUES (2);
                 CREATE TABLE jobs (
                    id TEXT PRIMARY KEY,
                    url TEXT NOT NULL,
                    preset TEXT NOT NULL,
                    quality TEXT,
                    output_format TEXT,
                    cookies TEXT,
                    state TEXT NOT NULL,
                    source_agent TEXT,
                    media_id TEXT,
                    output_path TEXT,
                    error TEXT,
                    title TEXT,
                    uploader TEXT,
                    duration_seconds INTEGER,
                    thumbnail_path TEXT,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );
                CREATE TABLE media_items (
                    id TEXT PRIMARY KEY,
                    url TEXT NOT NULL,
                    title TEXT NOT NULL,
                    uploader TEXT,
                    duration_seconds INTEGER,
                    file_path TEXT NOT NULL,
                    codec TEXT,
                    size_bytes INTEGER NOT NULL,
                    thumbnail_path TEXT,
                    created_at_ms INTEGER NOT NULL
                );
                CREATE TABLE settings (
                    key TEXT PRIMARY KEY NOT NULL,
                    value TEXT NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );
                PRAGMA user_version = 2;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO media_items (
                    id, url, title, uploader, duration_seconds, file_path, codec, size_bytes, thumbnail_path, created_at_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    media_id.to_string(),
                    "https://example.com/v2-media",
                    "V2 Video",
                    Some("Channel"),
                    Some(60_i64),
                    "/tmp/v2.mp4",
                    Some("h264"),
                    1024_i64,
                    Option::<String>::None,
                    2_000_i64,
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO jobs (
                    id, url, preset, quality, output_format, cookies, state, source_agent,
                    media_id, output_path, error, title, uploader, duration_seconds, thumbnail_path,
                    created_at_ms, updated_at_ms
                ) VALUES (?1, ?2, ?3, NULL, NULL, 'none', 'completed', 'codex', ?4, '/tmp/v2.mp4', NULL, NULL, NULL, NULL, NULL, 2000, 2100)",
                params![
                    job_id.to_string(),
                    "https://example.com/v2-job",
                    "best",
                    media_id.to_string(),
                ],
            )
            .unwrap();
        }

        let store = SpoolStore::open(&db_path).unwrap();
        let user_version: i32 = store
            .conn
            .query_row("PRAGMA user_version;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(user_version, USER_SCHEMA_VERSION);
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(
            store.get_media(media_id).unwrap().unwrap().title,
            "V2 Video"
        );
        assert_eq!(
            store.get_job(job_id).unwrap().unwrap().url,
            "https://example.com/v2-job"
        );
        let epoch = store.event_boot_epoch().unwrap();
        assert!((1..=JS_SAFE_INT_MASK).contains(&epoch));

        // Reopening preserves the exact same boot epoch.
        let reopened = SpoolStore::open(&db_path).unwrap();
        assert_eq!(reopened.event_boot_epoch().unwrap(), epoch);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test constructs a legacy v3 SQLite database fixture before opening via SpoolStore"
    )]
    fn migrates_v3_schema_transactionally_to_v4() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy_v3.sqlite");
        let saved_epoch: u64 = 42_424_242;

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER PRIMARY KEY NOT NULL);
                 INSERT INTO schema_version (version) VALUES (3);
                 CREATE TABLE settings (
                     key TEXT PRIMARY KEY NOT NULL,
                     value TEXT NOT NULL,
                     updated_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE events (
                     seq INTEGER PRIMARY KEY AUTOINCREMENT,
                     event_id TEXT NOT NULL,
                     at_ms INTEGER NOT NULL,
                     kind TEXT NOT NULL,
                     job_id TEXT,
                     media_id TEXT,
                     clip_id TEXT,
                     source TEXT,
                     actor_name TEXT,
                     detail TEXT
                 );
                 PRAGMA user_version = 3;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO settings (key, value, updated_at_ms) VALUES (?1, ?2, 1000)",
                params![EVENTS_BOOT_EPOCH_KEY, saved_epoch.to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO events (event_id, at_ms, kind, source, detail)
                 VALUES ('ev-1', 1000, 'trigger', 'legacy', 'kept')",
                [],
            )
            .unwrap();
        }

        let store = SpoolStore::open(&db_path).unwrap();
        let user_version: i32 = store
            .conn
            .query_row("PRAGMA user_version;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(user_version, USER_SCHEMA_VERSION);
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(store.event_boot_epoch().unwrap(), saved_epoch);

        let idx_count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_events_at_ms'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(idx_count, 1);

        let events = store.events_after(0, &EventFilter::default(), 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].detail.as_deref(), Some("kept"));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test constructs a legacy v4 SQLite database fixture before opening via SpoolStore"
    )]
    fn migrates_v4_schema_transactionally_to_v5() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy_v4.sqlite");
        let saved_epoch: u64 = 99_887_766;

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER PRIMARY KEY NOT NULL);
                 INSERT INTO schema_version (version) VALUES (4);
                 CREATE TABLE settings (
                     key TEXT PRIMARY KEY NOT NULL,
                     value TEXT NOT NULL,
                     updated_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE events (
                     seq INTEGER PRIMARY KEY AUTOINCREMENT,
                     event_id TEXT NOT NULL,
                     at_ms INTEGER NOT NULL,
                     kind TEXT NOT NULL,
                     job_id TEXT,
                     media_id TEXT,
                     clip_id TEXT,
                     source TEXT,
                     actor_name TEXT,
                     detail TEXT
                 );
                 CREATE INDEX idx_events_at_ms ON events(at_ms);
                 PRAGMA user_version = 4;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO settings (key, value, updated_at_ms) VALUES (?1, ?2, 1000)",
                params![EVENTS_BOOT_EPOCH_KEY, saved_epoch.to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO events (event_id, at_ms, kind, source, detail)
                 VALUES ('ev-1', 1000, 'trigger', 'v4', 'kept')",
                [],
            )
            .unwrap();
        }

        let store = SpoolStore::open(&db_path).unwrap();
        let user_version: i32 = store
            .conn
            .query_row("PRAGMA user_version;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(user_version, USER_SCHEMA_VERSION);
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(store.event_boot_epoch().unwrap(), saved_epoch);

        let idx_count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_hooks_kind_enabled'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(idx_count, 1);
        assert!(store.list_hooks().unwrap().is_empty());

        let events = store.events_after(0, &EventFilter::default(), 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].detail.as_deref(), Some("kept"));
    }

    #[test]
    fn hook_crud_filtering_and_run_status_work() {
        let store = SpoolStore::open_in_memory().unwrap();
        let first = HookRecord {
            id: HookId::new(),
            name: "First".to_owned(),
            event_kind: EventKind::MediaAdded,
            command: "echo {media_id}".to_owned(),
            enabled: true,
            last_run_at_ms: None,
            last_status: None,
            last_error: None,
            created_at_ms: 100,
        };
        let second = HookRecord {
            id: HookId::new(),
            name: "Disabled".to_owned(),
            event_kind: EventKind::MediaAdded,
            command: "echo disabled".to_owned(),
            enabled: false,
            last_run_at_ms: None,
            last_status: None,
            last_error: None,
            created_at_ms: 200,
        };
        let third = HookRecord {
            id: HookId::new(),
            name: "SameTime".to_owned(),
            event_kind: EventKind::TranscriptSaved,
            command: "echo saved".to_owned(),
            enabled: true,
            last_run_at_ms: None,
            last_status: None,
            last_error: None,
            created_at_ms: 100,
        };
        store.insert_hook(&first).unwrap();
        store.insert_hook(&second).unwrap();
        store.insert_hook(&third).unwrap();

        assert_eq!(
            store.list_hooks().unwrap(),
            vec![first.clone(), third.clone(), second.clone()]
        );
        assert_eq!(
            store
                .list_enabled_hooks_for_kind(EventKind::MediaAdded)
                .unwrap(),
            vec![first.clone()]
        );
        assert_eq!(
            store
                .list_enabled_hooks_for_kind(EventKind::TranscriptSaved)
                .unwrap(),
            vec![third.clone()]
        );
        assert!(
            store
                .list_enabled_hooks_for_kind(EventKind::ClipCreated)
                .unwrap()
                .is_empty()
        );

        assert!(store.set_hook_enabled(second.id, true).unwrap());
        assert_eq!(
            store
                .list_enabled_hooks_for_kind(EventKind::MediaAdded)
                .unwrap()
                .len(),
            2
        );
        assert!(!store.set_hook_enabled(HookId::new(), false).unwrap());

        let mut long_err = "e".repeat(MAX_HOOK_ERROR_BYTES - 1);
        long_err.push('🚀'); // crosses 512-byte boundary
        long_err.push_str("tail");
        assert!(
            store
                .record_hook_run(first.id, 500, "failed", Some(&long_err))
                .unwrap()
        );
        assert!(
            !store
                .record_hook_run(HookId::new(), 500, "ok", None)
                .unwrap()
        );

        let updated = store
            .list_hooks()
            .unwrap()
            .into_iter()
            .find(|h| h.id == first.id)
            .unwrap();
        assert_eq!(updated.last_run_at_ms, Some(500));
        assert_eq!(updated.last_status.as_deref(), Some("failed"));
        let err_str = updated.last_error.unwrap();
        assert_eq!(err_str.len(), MAX_HOOK_ERROR_BYTES - 1);

        assert!(store.delete_hook(third.id).unwrap());
        assert!(!store.delete_hook(third.id).unwrap());
        assert_eq!(store.list_hooks().unwrap().len(), 2);
    }

    #[test]
    fn record_tool_statuses_replaces_stale_tool_rows() {
        let store = SpoolStore::open_in_memory().unwrap();
        let initial = vec![
            ToolStatus {
                tool: ToolKind::YtDlp,
                available: true,
                version: Some("2026.12.01".to_owned()),
                path: Some("/usr/local/bin/yt-dlp".to_owned()),
                error: None,
            },
            ToolStatus {
                tool: ToolKind::Deno,
                available: false,
                version: None,
                path: None,
                error: Some("deno not found".to_owned()),
            },
            ToolStatus {
                tool: ToolKind::Ffmpeg,
                available: true,
                version: Some("7.1".to_owned()),
                path: Some("/usr/local/bin/ffmpeg".to_owned()),
                error: None,
            },
            ToolStatus {
                tool: ToolKind::Ffprobe,
                available: true,
                version: Some("7.1".to_owned()),
                path: Some("/usr/local/bin/ffprobe".to_owned()),
                error: None,
            },
        ];
        store.record_tool_statuses(&initial).unwrap();
        assert!(
            store
                .list_tool_statuses()
                .unwrap()
                .iter()
                .any(|status| status.tool == ToolKind::Deno)
        );

        let fresh = vec![
            ToolStatus {
                tool: ToolKind::YtDlp,
                available: true,
                version: Some("2026.12.22".to_owned()),
                path: Some("/usr/local/bin/yt-dlp".to_owned()),
                error: None,
            },
            ToolStatus {
                tool: ToolKind::Node,
                available: true,
                version: Some("22.12.0".to_owned()),
                path: Some("/opt/homebrew/bin/node".to_owned()),
                error: None,
            },
            ToolStatus {
                tool: ToolKind::Ffmpeg,
                available: true,
                version: Some("7.1".to_owned()),
                path: Some("/usr/local/bin/ffmpeg".to_owned()),
                error: None,
            },
            ToolStatus {
                tool: ToolKind::Ffprobe,
                available: true,
                version: Some("7.1".to_owned()),
                path: Some("/usr/local/bin/ffprobe".to_owned()),
                error: None,
            },
        ];
        store.record_tool_statuses(&fresh).unwrap();

        let stored = store.list_tool_statuses().unwrap();
        assert_eq!(stored.len(), 4);
        assert!(stored.iter().all(|status| status.tool != ToolKind::Deno));
        assert!(
            stored
                .iter()
                .any(|status| status.tool == ToolKind::Node && status.available)
        );

        // Empty slice leaves the persisted rows intact.
        store.record_tool_statuses(&[]).unwrap();
        assert_eq!(store.list_tool_statuses().unwrap().len(), 4);
    }

    #[test]
    fn event_detail_is_capped_utf8_safely_at_4_kib() {
        let store = SpoolStore::open_in_memory().unwrap();
        let mut payload = "a".repeat(MAX_EVENT_DETAIL_BYTES - 1);
        payload.push('🚀'); // 4 bytes crossing the 4,096-byte boundary
        payload.push_str("你好世界");

        let ev = store
            .record_event(
                EventKind::Trigger,
                None,
                None,
                None,
                Some("utf8"),
                None,
                Some(&payload),
                1_000,
            )
            .unwrap();
        let returned = ev.detail.unwrap();
        assert!(returned.len() <= MAX_EVENT_DETAIL_BYTES);
        assert_eq!(returned.len(), MAX_EVENT_DETAIL_BYTES - 1);

        let stored = store.events_after(0, &EventFilter::default(), 1).unwrap();
        assert_eq!(stored[0].detail.as_deref(), Some(returned.as_str()));

        // Pure CJK string crossing boundary stays valid UTF-8 and <= 4,096 bytes.
        let cjk = "漢".repeat(2_000); // 6,000 bytes (3 bytes each)
        let ev_cjk = store
            .record_event(
                EventKind::Trigger,
                None,
                None,
                None,
                Some("cjk"),
                None,
                Some(&cjk),
                1_001,
            )
            .unwrap();
        let cjk_detail = ev_cjk.detail.unwrap();
        assert!(cjk_detail.len() <= MAX_EVENT_DETAIL_BYTES);
        assert_eq!(cjk_detail.len() % 3, 0);
        assert_eq!(cjk_detail.len(), (MAX_EVENT_DETAIL_BYTES / 3) * 3);
    }

    #[test]
    fn prune_events_enforces_age_and_max_rows_and_advances_purged_before_seq() {
        let store = SpoolStore::open_in_memory().unwrap();
        let day_ms = i64::try_from(MILLIS_PER_DAY).unwrap();
        let now = 100 * day_ms;

        // 2 old events (40 days old), 4 recent events.
        let mut seqs = Vec::new();
        for age_days in [45_i64, 35, 10, 5, 2, 1] {
            let ev = store
                .record_event(
                    EventKind::Trigger,
                    None,
                    None,
                    None,
                    Some("prune"),
                    None,
                    Some("item"),
                    now - age_days * day_ms,
                )
                .unwrap();
            seqs.push(ev.seq);
        }

        // Disabling both bounds prunes nothing.
        let noop = store.prune_events(now, 0, 0).unwrap();
        assert_eq!(noop.deleted, 0);
        assert_eq!(noop.purged_before_seq, 0);

        // Age pruning removes the 2 events older than 30 days.
        let age_out = store.prune_events(now, 30, 0).unwrap();
        assert_eq!(age_out.deleted, 2);
        assert_eq!(age_out.purged_before_seq, seqs[1]);
        assert_eq!(store.purged_before_seq().unwrap(), seqs[1]);
        assert_eq!(store.earliest_event_seq().unwrap(), Some(seqs[2]));

        // Row-count pruning trims down to the 2 newest rows.
        let count_out = store.prune_events(now, 0, 2).unwrap();
        assert_eq!(count_out.deleted, 2);
        assert_eq!(count_out.purged_before_seq, seqs[3]);
        assert_eq!(store.earliest_event_seq().unwrap(), Some(seqs[4]));

        // Combined pruning keeps the stricter bound (max_rows=1 removes seqs[4]).
        let combined = store.prune_events(now, 30, 1).unwrap();
        assert_eq!(combined.deleted, 1);
        assert_eq!(combined.purged_before_seq, seqs[4]);
        let remaining = store.events_after(0, &EventFilter::default(), 10).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].seq, seqs[5]);
    }

    #[test]
    fn lazy_prune_runs_on_500th_event_using_settings_policy() {
        let store = SpoolStore::open_in_memory().unwrap();
        store.set_setting(EVENTS_MAX_ROWS_KEY, "20", 1_000).unwrap();
        assert_eq!(
            store.event_retention_policy().unwrap(),
            (DEFAULT_EVENT_RETENTION_DAYS, 20)
        );

        for i in 1..=500_i64 {
            let _: SpoolEvent = store
                .record_event(
                    EventKind::Trigger,
                    None,
                    None,
                    None,
                    Some("lazy"),
                    None,
                    Some("tick"),
                    1_000 + i,
                )
                .unwrap();
        }

        let remaining = store
            .events_after(0, &EventFilter::default(), 1_000)
            .unwrap();
        assert_eq!(remaining.len(), 20);
        assert_eq!(remaining[0].seq, 481);
        assert_eq!(remaining[19].seq, 500);
        assert!(store.purged_before_seq().unwrap() >= 480);
    }

    #[test]
    fn mutations_emit_durable_events_atomically() {
        let store = SpoolStore::open_in_memory().unwrap();
        let job = sample_job(JobState::Queued, 100);
        store.insert_job(&job).unwrap();

        let media = sample_media("EventMedia", 200);
        store.insert_media(&media).unwrap();

        let _: JobRecord = store
            .transition_job(job.id, JobState::Probing, None, Some(media.id), None, 210)
            .unwrap();

        let transcript = TranscriptRecord {
            media_id: media.id,
            language: "en".to_owned(),
            plain_text: "hello events".to_owned(),
            segments: vec![TranscriptSegment {
                start_ms: 0,
                end_ms: 1_000,
                text: "hello events".to_owned(),
            }],
            created_at_ms: 220,
        };
        store.upsert_transcript(&transcript).unwrap();

        let clip = ClipRecord {
            id: ClipId::new(),
            media_id: media.id,
            start_seconds: 1,
            end_seconds: 5,
            file_path: "/tmp/ev-clip.mp4".to_owned(),
            created_at_ms: 230,
        };
        store.insert_clip(&clip).unwrap();

        assert!(store.delete_media(media.id).unwrap());

        let events = store.events_after(0, &EventFilter::default(), 20).unwrap();
        assert_eq!(events.len(), 6);
        assert_eq!(events[0].kind, EventKind::JobQueued);
        assert_eq!(events[0].job_id, Some(job.id));
        assert_eq!(events[0].actor_name.as_deref(), Some("claude"));
        assert_eq!(events[0].detail.as_deref(), Some(job.url.as_str()));
        assert_eq!(events[0].event_id, format!("ev-{}", events[0].seq));

        assert_eq!(events[1].kind, EventKind::MediaAdded);
        assert_eq!(events[1].media_id, Some(media.id));
        assert_eq!(events[1].detail.as_deref(), Some(media.file_path.as_str()));

        assert_eq!(events[2].kind, EventKind::JobStateChanged);
        assert_eq!(events[2].job_id, Some(job.id));
        assert_eq!(events[2].media_id, Some(media.id));
        assert_eq!(events[2].detail.as_deref(), Some("probing"));

        assert_eq!(events[3].kind, EventKind::TranscriptSaved);
        assert_eq!(events[3].media_id, Some(media.id));
        assert_eq!(events[3].detail.as_deref(), Some("en"));

        assert_eq!(events[4].kind, EventKind::ClipCreated);
        assert_eq!(events[4].media_id, Some(media.id));
        assert_eq!(events[4].clip_id, Some(clip.id));
        assert_eq!(events[4].detail.as_deref(), Some("/tmp/ev-clip.mp4"));

        assert_eq!(events[5].kind, EventKind::MediaDeleted);
        assert_eq!(events[5].media_id, Some(media.id));
        assert!(events[5].at_ms > 0);
    }

    #[test]
    fn event_queries_filtering_and_clear_events_work() {
        let store = SpoolStore::open_in_memory().unwrap();
        let media_id = MediaId::new();

        let e1 = store
            .record_event(
                EventKind::Trigger,
                None,
                None,
                None,
                Some("cli"),
                Some("micheal"),
                Some("wake"),
                100,
            )
            .unwrap();
        let e2 = store
            .record_event(
                EventKind::TranscriptMissing,
                None,
                Some(media_id),
                None,
                Some("engine"),
                None,
                Some("no subs"),
                200,
            )
            .unwrap();
        let e3 = store
            .record_event(
                EventKind::SubFound,
                None,
                Some(media_id),
                None,
                Some("watcher"),
                None,
                Some("https://example.com/new"),
                300,
            )
            .unwrap();

        assert_eq!(store.earliest_event_seq().unwrap(), Some(e1.seq));
        assert_eq!(store.latest_event_seq().unwrap(), e3.seq);
        assert!(
            store
                .events_after(0, &EventFilter::default(), 0)
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .recent_events(&EventFilter::default(), 0)
                .unwrap()
                .is_empty()
        );

        let after_e1 = store
            .events_after(e1.seq, &EventFilter::default(), 10)
            .unwrap();
        assert_eq!(after_e1, vec![e2.clone(), e3.clone()]);

        let filtered = store
            .events_after(
                0,
                &EventFilter {
                    kind: Some(EventKind::SubFound),
                    source: Some("watcher".to_owned()),
                    job_id: None,
                    media_id: Some(media_id),
                },
                10,
            )
            .unwrap();
        assert_eq!(filtered, vec![e3.clone()]);

        let recent = store.recent_events(&EventFilter::default(), 2).unwrap();
        assert_eq!(recent, vec![e3.clone(), e2]);

        let cleared = store.clear_events().unwrap();
        assert_eq!(cleared, 3);
        assert_eq!(store.earliest_event_seq().unwrap(), None);
        assert_eq!(store.latest_event_seq().unwrap(), 0);
        assert_eq!(store.purged_before_seq().unwrap(), e3.seq);

        // Clearing an empty log keeps purged_before_seq at the high-water mark.
        assert_eq!(store.clear_events().unwrap(), 0);
        assert_eq!(store.purged_before_seq().unwrap(), e3.seq);
    }

    #[test]
    fn data_version_advances_across_wal_connections() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("data_version.sqlite");
        let writer = SpoolStore::open(&db_path).unwrap();
        let observer = SpoolStore::open(&db_path).unwrap();

        let v0 = observer.data_version().unwrap();
        let _: SpoolEvent = writer
            .record_event(
                EventKind::Trigger,
                None,
                None,
                None,
                Some("test"),
                None,
                Some("ping"),
                1_000,
            )
            .unwrap();
        let v1 = observer.data_version().unwrap();
        assert!(v1 > v0, "expected data_version to advance ({v0} -> {v1})");
    }

    #[test]
    fn get_transcript_errors_cleanly_on_corrupt_segments_json() {
        let store = SpoolStore::open_in_memory().unwrap();
        let media = sample_media("CorruptTranscript", 100);
        store.insert_media(&media).unwrap();
        store
            .conn
            .execute(
                "INSERT INTO transcripts (media_id, language, plain_text, segments_json, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![media.id.to_string(), "en", "hello", "{not valid json", 110_i64],
            )
            .unwrap();

        let err = store.get_transcript(media.id, Some("en")).unwrap_err();
        assert!(matches!(err, StoreError::Json(_)));
    }

    #[test]
    fn persists_chapters_external_id_and_resolves_flexible_lookups() {
        let store = SpoolStore::open_in_memory().unwrap();
        let mut media = sample_media("Learning From Failure", 1_000);
        media.url = "https://www.youtube.com/watch?v=u9KNtnCZDMI".to_owned();
        media.external_id = Some("u9KNtnCZDMI".to_owned());
        media.uploader = Some("Media Molecule".to_owned());
        media.chapters = vec![
            Chapter {
                title: "Introduction".to_owned(),
                start_seconds: 0,
                end_seconds: Some(90),
            },
            Chapter {
                title: "The Splat Engine".to_owned(),
                start_seconds: 1310,
                end_seconds: Some(1470),
            },
        ];
        store.insert_media(&media).unwrap();

        let loaded = store.get_media(media.id).unwrap().unwrap();
        assert_eq!(loaded.external_id.as_deref(), Some("u9KNtnCZDMI"));
        assert_eq!(loaded.chapters.len(), 2);
        assert_eq!(loaded.chapters[1].title, "The Splat Engine");

        assert_eq!(
            store.find_media_by_url(&media.url).unwrap().map(|m| m.id),
            Some(media.id)
        );
        assert_eq!(
            store
                .find_media_by_external_id("u9KNtnCZDMI")
                .unwrap()
                .map(|m| m.id),
            Some(media.id)
        );
        let prefix = &media.id.to_string()[..8];
        let prefixed = store.find_media_by_id_prefix(prefix, 2).unwrap();
        assert_eq!(prefixed.len(), 1);
        assert_eq!(prefixed[0].id, media.id);

        // Update chapters on a legacy item without chapters.
        let legacy = sample_media("Legacy Video", 2_000);
        store.insert_media(&legacy).unwrap();
        assert!(
            store
                .get_media(legacy.id)
                .unwrap()
                .unwrap()
                .chapters
                .is_empty()
        );
        assert!(
            store
                .update_media_chapters(
                    legacy.id,
                    Some("legacy123"),
                    &[Chapter {
                        title: "Act 1".to_owned(),
                        start_seconds: 0,
                        end_seconds: Some(60),
                    }]
                )
                .unwrap()
        );
        let updated = store.get_media(legacy.id).unwrap().unwrap();
        assert_eq!(updated.external_id.as_deref(), Some("legacy123"));
        assert_eq!(updated.chapters.len(), 1);
    }

    #[test]
    fn search_library_matches_titles_uploaders_and_transcripts_without_duplicates() {
        let store = SpoolStore::open_in_memory().unwrap();
        let mut a = sample_media("Learning From Failure", 1_000);
        a.uploader = Some("Media Molecule".to_owned());
        a.external_id = Some("u9KNtnCZDMI".to_owned());
        store.insert_media(&a).unwrap();

        let mut b = sample_media("Unrelated Title", 2_000);
        b.uploader = Some("Rust Conf".to_owned());
        store.insert_media(&b).unwrap();
        store
            .upsert_transcript(&TranscriptRecord {
                media_id: b.id,
                language: "en".to_owned(),
                plain_text: "Distance fields and learning from failure in graphics".to_owned(),
                segments: vec![TranscriptSegment {
                    start_ms: 0,
                    end_ms: 3_000,
                    text: "Distance fields and learning from failure in graphics".to_owned(),
                }],
                created_at_ms: 2_100,
            })
            .unwrap();

        // Title match works even with no cached transcript.
        let title_hits = store.search_library("Learning From Failure", 10).unwrap();
        assert_eq!(title_hits.len(), 2);
        // Transcript hit first, then metadata hit.
        assert_eq!(title_hits[0].media_id, b.id);
        assert_eq!(title_hits[0].match_source.as_deref(), Some("transcript"));
        assert_eq!(title_hits[1].media_id, a.id);
        assert_eq!(title_hits[1].match_source.as_deref(), Some("metadata"));

        // Uploader match works.
        let uploader_hits = store.search_library("Media Molecule", 10).unwrap();
        assert_eq!(uploader_hits.len(), 1);
        assert_eq!(uploader_hits[0].media_id, a.id);

        // When both title and transcript match the same item, it appears only once.
        store
            .upsert_transcript(&TranscriptRecord {
                media_id: a.id,
                language: "en".to_owned(),
                plain_text: "Welcome to Learning From Failure".to_owned(),
                segments: vec![TranscriptSegment {
                    start_ms: 0,
                    end_ms: 2_000,
                    text: "Welcome to Learning From Failure".to_owned(),
                }],
                created_at_ms: 2_200,
            })
            .unwrap();
        let deduped = store.search_library("Learning From Failure", 10).unwrap();
        assert_eq!(deduped.len(), 2);
        let a_count = deduped.iter().filter(|h| h.media_id == a.id).count();
        assert_eq!(a_count, 1);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "migration test seeds a legacy v5 SQLite database before reopening via SpoolStore::open"
    )]
    fn v5_database_migrates_to_v6_and_rebuilds_media_fts() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy-v5.sqlite");
        let media_id = MediaId::new();
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER PRIMARY KEY NOT NULL);
                 INSERT INTO schema_version (version) VALUES (5);
                 CREATE TABLE jobs (
                     id TEXT PRIMARY KEY, url TEXT NOT NULL, preset TEXT NOT NULL,
                     quality TEXT, output_format TEXT, cookies TEXT, state TEXT NOT NULL,
                     source_agent TEXT, media_id TEXT, output_path TEXT, error TEXT,
                     title TEXT, uploader TEXT, duration_seconds INTEGER, thumbnail_path TEXT,
                     created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE media_items (
                     id TEXT PRIMARY KEY, url TEXT NOT NULL, title TEXT NOT NULL,
                     uploader TEXT, duration_seconds INTEGER, file_path TEXT NOT NULL,
                     codec TEXT, size_bytes INTEGER NOT NULL, thumbnail_path TEXT,
                     created_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE settings (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL, updated_at_ms INTEGER NOT NULL);
                 PRAGMA user_version = 5;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO media_items (id, url, title, uploader, duration_seconds, file_path, codec, size_bytes, thumbnail_path, created_at_ms)
                 VALUES (?1, 'https://example.com/v', 'Old Migrated Title', 'Old Uploader', 60, '/tmp/old.mp4', 'h264', 100, NULL, 1000)",
                [media_id.to_string()],
            )
            .unwrap();
        }

        let store = SpoolStore::open(&db_path).unwrap();
        assert_eq!(store.schema_version().unwrap(), 6);
        let hits = store.search_library("Migrated Title", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].media_id, media_id);
        let loaded = store.get_media(media_id).unwrap().unwrap();
        assert_eq!(loaded.external_id, None);
        assert!(loaded.chapters.is_empty());
    }
}
