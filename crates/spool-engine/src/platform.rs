//! Platform opener helpers (`open` on macOS, `xdg-open` elsewhere).

use std::path::Path;
use std::process::{Command, Stdio};

use crate::EngineError;

/// Result of attempting to open or reveal a media path in the OS file manager or player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenPathOutcome {
    /// Spawned the platform opener for the requested path (or its parent directory when revealing).
    Opened,
    /// Requested path was missing during a reveal; opened the closest existing parent or library folder.
    OpenedFallbackFolder,
    /// Requested path was missing during an open (not a reveal), so nothing was spawned.
    MissingFile,
}

/// Opens `path` with the default handler or reveals it in the file manager.
///
/// Spawns the platform opener detached from stdio and reaps it on a dedicated helper thread,
/// forwarding any non-zero exit or wait failure to `on_exit_error`.
#[expect(
    clippy::disallowed_methods,
    reason = "home(engine-open): isolate OS opener Command::new and its child-reaping thread inside spool_engine::platform"
)]
pub fn open_or_reveal_path<F>(
    path: &str,
    reveal: bool,
    library_dir: &Path,
    on_exit_error: F,
) -> Result<OpenPathOutcome, EngineError>
where
    F: FnOnce(EngineError) + Send + 'static,
{
    let target_path = Path::new(path);
    let exists = target_path.exists();

    if !reveal && !exists {
        return Ok(OpenPathOutcome::MissingFile);
    }

    let missing_reveal = reveal && !exists;
    let fallback_dir = missing_reveal.then(|| {
        target_path
            .parent()
            .filter(|p| p.is_dir())
            .unwrap_or(library_dir)
    });

    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(not(target_os = "macos"))]
    let program = "xdg-open";

    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(target_os = "macos")]
    {
        if let Some(dir) = fallback_dir {
            cmd.arg(dir);
        } else {
            if reveal {
                cmd.arg("-R");
            }
            cmd.arg(path);
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        if let Some(dir) = fallback_dir {
            cmd.arg(dir);
        } else if reveal {
            let target = target_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(target_path);
            cmd.arg(target);
        } else {
            cmd.arg(path);
        }
    }

    let mut child = cmd.spawn().map_err(|err| EngineError::SpawnFailed {
        program: program.into(),
        detail: err.to_string(),
    })?;

    let verb = if reveal { "reveal" } else { "open" };
    let owned_path = path.to_owned();
    let program_path = program.into();
    if let Err(err) = std::thread::Builder::new()
        .name("spool-reap-open".to_owned())
        .spawn(move || match child.wait() {
            Ok(status) if !status.success() => {
                on_exit_error(EngineError::ProcessFailed {
                    program: program_path,
                    exit_code: status.code().unwrap_or(-1),
                    stderr: format!("{verb} '{owned_path}' exited with status {status}"),
                });
            }
            Ok(_) => {}
            Err(err) => {
                on_exit_error(EngineError::Io {
                    context: format!("waiting on {verb} '{owned_path}'"),
                    detail: err.to_string(),
                });
            }
        })
    {
        return Err(EngineError::Io {
            context: format!("spawning reaper thread for {verb} '{path}'"),
            detail: err.to_string(),
        });
    }

    Ok(if missing_reveal {
        OpenPathOutcome::OpenedFallbackFolder
    } else {
        OpenPathOutcome::Opened
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_missing_file_returns_missing_without_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.mp4");
        let outcome =
            open_or_reveal_path(&missing.display().to_string(), false, dir.path(), |_| {}).unwrap();
        assert_eq!(outcome, OpenPathOutcome::MissingFile);
    }
}
