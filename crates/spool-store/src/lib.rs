//! SQLite WAL persistence layer for Spool.

pub mod durable;

use std::path::Path;
use std::time::Duration;

use rusqlite::Connection;
use thiserror::Error;

const SCHEMA_VERSION: i64 = 1;

/// Persistence errors returned by `spool-store`.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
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
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS schema_version (
                 version INTEGER PRIMARY KEY NOT NULL
             );",
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO schema_version (version) VALUES (?1)",
            [SCHEMA_VERSION],
        )?;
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_memory_store_initialises_schema_version() {
        let store = SpoolStore::open_in_memory();
        assert!(store.is_ok(), "open_in_memory failed: {store:?}");
        if let Ok(store) = store {
            assert_eq!(store.schema_version().ok(), Some(SCHEMA_VERSION));
        }
    }

    #[test]
    fn file_store_enables_wal_and_schema_version() {
        let dir = tempfile::tempdir();
        assert!(dir.is_ok(), "tempdir failed: {dir:?}");
        if let Ok(dir) = dir {
            let db_path = dir.path().join("spool.sqlite");
            let store = SpoolStore::open(&db_path);
            assert!(store.is_ok(), "open failed: {store:?}");
            if let Ok(store) = store {
                let mode = store.journal_mode().map(|m| m.to_ascii_lowercase());
                assert_eq!(mode.ok().as_deref(), Some("wal"));
                assert_eq!(store.schema_version().ok(), Some(SCHEMA_VERSION));
            }
        }
    }

    #[test]
    fn atomic_write_persists_bytes() {
        let dir = tempfile::tempdir();
        assert!(dir.is_ok(), "tempdir failed: {dir:?}");
        if let Ok(dir) = dir {
            let target = dir.path().join("state.json");
            let res = durable::write_atomic(&target, br#"{"ok":true}"#);
            assert!(res.is_ok(), "write_atomic failed: {res:?}");
            let read_back = std::fs::read(&target);
            assert_eq!(read_back.ok().as_deref(), Some(&br#"{"ok":true}"#[..]));
        }
    }
}
