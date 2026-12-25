//! Durable atomic filesystem helpers for `spool-store`.

use std::fs;
use std::io;
use std::path::Path;

/// Atomically writes `bytes` to `path` via a sibling temporary file and rename.
#[expect(
    clippy::disallowed_methods,
    reason = "home(durable-fs): atomic write helper owns filesystem persistence"
)]
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must end with a file name",
        )
    })?;

    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));
    fs::write(&tmp_path, bytes)?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        if fs::remove_file(&tmp_path).is_err() {
            // Best-effort cleanup of temp file after rename failure.
        }
        return Err(err);
    }
    Ok(())
}
