//! Filesystem path resolution for Spool data, SQLite store, and media library.

use std::env;
use std::path::{Path, PathBuf};

/// Resolved filesystem locations for a Spool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpoolPaths {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub library_dir: PathBuf,
}

impl SpoolPaths {
    /// Resolves Spool directories using CLI overrides, then environment variables, then OS defaults.
    pub(crate) fn resolve(
        override_data_dir: Option<&Path>,
        override_library_dir: Option<&Path>,
    ) -> Self {
        let data_dir = override_data_dir
            .map(Path::to_path_buf)
            .or_else(|| non_empty_env_path("SPOOL_DATA_DIR"))
            .unwrap_or_else(default_data_dir);
        let db_path = data_dir.join("spool.sqlite");
        let library_dir = override_library_dir
            .map(Path::to_path_buf)
            .or_else(|| non_empty_env_path("SPOOL_LIBRARY_DIR"))
            .unwrap_or_else(default_library_dir);

        Self {
            data_dir,
            db_path,
            library_dir,
        }
    }
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

fn home_dir() -> PathBuf {
    non_empty_env_path("HOME").unwrap_or_else(|| PathBuf::from("."))
}

fn default_data_dir() -> PathBuf {
    let home = home_dir();
    if cfg!(target_os = "macos") {
        home.join("Library")
            .join("Application Support")
            .join("dev.fairlycertain.spool")
    } else {
        home.join(".local").join("share").join("spool")
    }
}

fn default_library_dir() -> PathBuf {
    let home = home_dir();
    if cfg!(target_os = "macos") {
        home.join("Movies").join("Spool")
    } else {
        home.join("Videos").join("Spool")
    }
}
