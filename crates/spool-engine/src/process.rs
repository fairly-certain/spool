//! Bounded subprocess supervisor with concurrent pipe draining and process-group termination.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::EngineError;

const POLL_BACKOFF_MS: [u64; 4] = [1, 2, 5, 10];
const KILL_GRACE_PERIOD: Duration = Duration::from_millis(250);
const READ_CHUNK_BYTES: usize = 64 * 1024;
const MAX_PENDING_LINE_BYTES: usize = 64 * 1024;
const MAX_BUFFERED_LINES: usize = 4096;

/// Default maximum stdout captured per command (16 MiB).
pub const DEFAULT_MAX_STDOUT_BYTES: usize = 16 * 1024 * 1024;
/// Default maximum stderr captured per command (2 MiB).
pub const DEFAULT_MAX_STDERR_BYTES: usize = 2 * 1024 * 1024;

/// Specification for running a bounded external command.
#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub timeout: Duration,
    pub max_stdout_bytes: usize,
    pub max_stderr_bytes: usize,
}

impl CommandSpec {
    /// Creates a specification with default timeout (30s) and capture limits.
    #[must_use]
    pub fn new(program: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
            cwd: None,
            timeout: Duration::from_secs(30),
            max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
            max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
        }
    }
}

/// Captured result of a completed command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

struct StreamCapture {
    data: String,
    truncated: bool,
}

/// Runs a command to completion, enforcing timeout, cancellation, and output bounds.
pub fn run_command(
    spec: &CommandSpec,
    cancel: Option<&AtomicBool>,
) -> Result<CommandOutput, EngineError> {
    run_command_inner(spec, cancel, None)
}

/// Runs a command to completion while forwarding each stdout line to `on_stdout_line`.
pub fn run_command_streaming<F>(
    spec: &CommandSpec,
    cancel: Option<&AtomicBool>,
    mut on_stdout_line: F,
) -> Result<CommandOutput, EngineError>
where
    F: FnMut(&str),
{
    run_command_inner(spec, cancel, Some(&mut on_stdout_line))
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(process): spool_engine::process is the single owner for subprocess execution, clocks, polling, and joined reader threads"
)]
fn run_command_inner(
    spec: &CommandSpec,
    cancel: Option<&AtomicBool>,
    mut on_stdout_line: Option<&mut dyn FnMut(&str)>,
) -> Result<CommandOutput, EngineError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(EngineError::Cancelled {
            program: spec.program.clone(),
        });
    }

    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let mut child = spawn_with_etxtbsy_retry(&mut command, &spec.program)?;

    let (line_tx, line_rx) = if on_stdout_line.is_some() {
        let (tx, rx) = mpsc::sync_channel::<String>(MAX_BUFFERED_LINES);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    let stdout_handle = child.stdout.take().map(|stdout| {
        let max_bytes = spec.max_stdout_bytes;
        std::thread::spawn(move || read_bounded_stream(stdout, max_bytes, line_tx.as_ref()))
    });

    let stderr_handle = child.stderr.take().map(|stderr| {
        let max_bytes = spec.max_stderr_bytes;
        std::thread::spawn(move || read_bounded_stream(stderr, max_bytes, None))
    });

    let started = Instant::now();
    let mut poll_step = 0usize;
    let exit_status = loop {
        if let (Some(rx), Some(callback)) = (&line_rx, on_stdout_line.as_deref_mut()) {
            drain_lines(rx, callback);
        }

        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            terminate_child(&mut child);
            drop(join_capture(stdout_handle));
            drop(join_capture(stderr_handle));
            if let (Some(rx), Some(callback)) = (&line_rx, on_stdout_line.as_deref_mut()) {
                drain_lines(rx, callback);
            }
            return Err(EngineError::Cancelled {
                program: spec.program.clone(),
            });
        }

        if started.elapsed() >= spec.timeout {
            terminate_child(&mut child);
            drop(join_capture(stdout_handle));
            drop(join_capture(stderr_handle));
            if let (Some(rx), Some(callback)) = (&line_rx, on_stdout_line.as_deref_mut()) {
                drain_lines(rx, callback);
            }
            return Err(EngineError::TimedOut {
                program: spec.program.clone(),
                timeout_ms: u64::try_from(spec.timeout.as_millis()).unwrap_or(u64::MAX),
            });
        }

        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                std::thread::sleep(Duration::from_millis(POLL_BACKOFF_MS[poll_step]));
                poll_step = (poll_step + 1).min(POLL_BACKOFF_MS.len() - 1);
            }
            Err(err) => {
                terminate_child(&mut child);
                drop(join_capture(stdout_handle));
                drop(join_capture(stderr_handle));
                return Err(EngineError::Io {
                    context: format!("waiting on '{}'", spec.program.display()),
                    detail: err.to_string(),
                });
            }
        }
    };

    let stdout = join_capture(stdout_handle);
    let stderr = join_capture(stderr_handle);
    if let (Some(rx), Some(callback)) = (&line_rx, on_stdout_line) {
        drain_lines(rx, callback);
    }

    let exit_code = exit_status.code().unwrap_or(-1);
    if exit_code != 0 {
        let diagnostic = if stderr.data.trim().is_empty() && !stdout.data.trim().is_empty() {
            stdout.data
        } else {
            stderr.data
        };
        return Err(EngineError::ProcessFailed {
            program: spec.program.clone(),
            exit_code,
            stderr: diagnostic,
        });
    }

    Ok(CommandOutput {
        exit_code,
        stdout: stdout.data,
        stderr: stderr.data,
        stdout_truncated: stdout.truncated,
        stderr_truncated: stderr.truncated,
    })
}

/// Spawns a subprocess, retrying transient `ETXTBSY` (`ExecutableFileBusy`) errors.
///
/// On Linux, a concurrent thread writing a freshly created executable (e.g. during
/// `yt-dlp` installation or parallel tests) can briefly overlap with another thread's
/// `fork()` before `execve()` closes `O_CLOEXEC` descriptors. A tiny bounded backoff
/// lets the sibling `execve()` complete instead of spuriously failing the spawn.
#[expect(
    clippy::disallowed_methods,
    reason = "home(process): bounded backoff retry for transient Linux ETXTBSY across concurrent fork/exec"
)]
fn spawn_with_etxtbsy_retry(
    command: &mut Command,
    program: &std::path::Path,
) -> Result<Child, EngineError> {
    const RETRY_DELAYS_MS: [u64; 5] = [5, 10, 20, 40, 80];

    let mut attempt = 0usize;
    loop {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(err)
                if err.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && attempt < RETRY_DELAYS_MS.len() =>
            {
                std::thread::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt]));
                attempt += 1;
            }
            Err(err) => {
                return Err(EngineError::SpawnFailed {
                    program: program.to_path_buf(),
                    detail: err.to_string(),
                });
            }
        }
    }
}

fn drain_lines(rx: &mpsc::Receiver<String>, on_stdout_line: &mut dyn FnMut(&str)) {
    while let Ok(line) = rx.try_recv() {
        on_stdout_line(&line);
    }
}

fn join_capture(handle: Option<JoinHandle<StreamCapture>>) -> StreamCapture {
    handle.and_then(|h| h.join().ok()).unwrap_or(StreamCapture {
        data: String::new(),
        truncated: false,
    })
}

fn read_bounded_stream<R: Read>(
    mut reader: R,
    max_bytes: usize,
    line_tx: Option<&mpsc::SyncSender<String>>,
) -> StreamCapture {
    let mut buf = vec![0u8; READ_CHUNK_BYTES];
    let mut captured = Vec::new();
    let mut truncated = false;
    let mut pending_line = Vec::new();

    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let chunk = &buf[..n];

                if captured.len() < max_bytes {
                    let remaining = max_bytes - captured.len();
                    let take = remaining.min(n);
                    captured.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }

                if let Some(tx) = &line_tx {
                    forward_lines(tx, &mut pending_line, chunk);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }

    if let Some(tx) = &line_tx
        && !pending_line.is_empty()
    {
        if pending_line.ends_with(b"\r") {
            pending_line.pop();
        }
        drop(tx.try_send(bytes_to_string(pending_line)));
    }

    StreamCapture {
        data: bytes_to_string(captured),
        truncated,
    }
}

fn bytes_to_string(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

fn forward_lines(tx: &mpsc::SyncSender<String>, pending: &mut Vec<u8>, chunk: &[u8]) {
    let mut rest = chunk;
    while let Some(pos) = rest.iter().position(|&b| b == b'\n') {
        let segment = &rest[..pos];
        let line = if pending.is_empty() {
            let trimmed = segment.strip_suffix(b"\r").unwrap_or(segment);
            let capped = &trimmed[..trimmed.len().min(MAX_PENDING_LINE_BYTES)];
            String::from_utf8_lossy(capped).into_owned()
        } else {
            append_capped(pending, segment, MAX_PENDING_LINE_BYTES);
            if pending.ends_with(b"\r") {
                pending.pop();
            }
            let out = String::from_utf8_lossy(pending).into_owned();
            pending.clear();
            out
        };
        drop(tx.try_send(line));
        rest = &rest[pos + 1..];
    }
    if !rest.is_empty() {
        append_capped(pending, rest, MAX_PENDING_LINE_BYTES);
    }
}

fn append_capped(target: &mut Vec<u8>, data: &[u8], cap: usize) {
    if target.len() < cap {
        let take = (cap - target.len()).min(data.len());
        target.extend_from_slice(&data[..take]);
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(process): bounded grace wait while escalating SIGTERM to SIGKILL on an owned child process group"
)]
fn terminate_child(child: &mut Child) {
    signal_process_group(child, false);

    let grace_start = Instant::now();
    let mut child_exited = false;
    let mut poll_step = 0usize;
    while grace_start.elapsed() < KILL_GRACE_PERIOD {
        if let Ok(Some(_status)) = child.try_wait() {
            child_exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(POLL_BACKOFF_MS[poll_step]));
        poll_step = (poll_step + 1).min(POLL_BACKOFF_MS.len() - 1);
    }

    // Always SIGKILL the process group even if the direct child exited early,
    // so surviving grandchildren holding inherited pipe FDs cannot deadlock join_capture.
    signal_process_group(child, true);
    if !child_exited {
        drop(child.wait());
    }
}

#[cfg(unix)]
fn signal_process_group(child: &mut Child, force: bool) {
    if let Ok(raw_pid) = i32::try_from(child.id())
        && let Some(pgid) = rustix::process::Pid::from_raw(raw_pid)
    {
        let signal = if force {
            rustix::process::Signal::KILL
        } else {
            rustix::process::Signal::TERM
        };
        // Best-effort: ESRCH means the process group already exited.
        #[expect(
            clippy::let_underscore_must_use,
            reason = "best-effort signal delivery; ESRCH means the process group already exited"
        )]
        let _: Result<(), _> = rustix::process::kill_process_group(pgid, signal);
    }
    if force {
        drop(child.kill());
    }
}

#[cfg(not(unix))]
fn signal_process_group(child: &mut Child, _force: bool) {
    drop(child.kill());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Arc;
    use tempfile::TempDir;

    #[cfg(unix)]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates executable shell scripts inside a TempDir"
    )]
    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        let content = format!("#!/bin/sh\n{body}\n");
        std::fs::write(&path, content).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn runs_command_and_captures_stdout() {
        let dir = TempDir::new().unwrap();
        let script = write_script(dir.path(), "ok.sh", "echo hello\necho world");
        let spec = CommandSpec::new(script, vec![]);
        let mut lines = Vec::new();
        let output = run_command_streaming(&spec, None, |line| lines.push(line.to_owned()))
            .expect("script should succeed");

        assert_eq!(output.exit_code, 0);
        assert_eq!(output.stdout, "hello\nworld\n");
        assert_eq!(lines, vec!["hello", "world"]);
        assert!(!output.stdout_truncated);
    }

    #[cfg(unix)]
    #[test]
    fn returns_process_failed_with_stderr() {
        let dir = TempDir::new().unwrap();
        let script = write_script(dir.path(), "fail.sh", "echo 'boom details' >&2\nexit 42");
        let spec = CommandSpec::new(script, vec![]);
        let err = run_command(&spec, None).expect_err("script should fail");

        assert!(matches!(
            err,
            EngineError::ProcessFailed { exit_code: 42, stderr, .. }
            if stderr.contains("boom details")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn truncates_large_stdout_without_deadlocking() {
        let dir = TempDir::new().unwrap();
        let script = write_script(
            dir.path(),
            "big.sh",
            "i=0\nwhile [ \"$i\" -lt 200 ]; do\n  printf '0123456789abcdef\\n'\n  i=$((i + 1))\ndone",
        );
        let mut spec = CommandSpec::new(script, vec![]);
        spec.max_stdout_bytes = 64;

        let output = run_command(&spec, None).expect("script should succeed with truncation");
        assert!(output.stdout_truncated);
        assert_eq!(output.stdout.len(), 64);
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test triggers cooperative cancellation flag from a joined helper thread"
    )]
    fn cancels_running_process() {
        let dir = TempDir::new().unwrap();
        let script = write_script(dir.path(), "sleep.sh", "sleep 30");
        let mut spec = CommandSpec::new(script, vec![]);
        spec.timeout = Duration::from_secs(10);

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_clone = Arc::clone(&cancel);
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            cancel_clone.store(true, Ordering::Relaxed);
        });

        let err = run_command(&spec, Some(&cancel)).expect_err("script should be cancelled");
        trigger.join().unwrap();
        assert!(matches!(err, EngineError::Cancelled { .. }));
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test waits briefly to verify grandchild process termination"
    )]
    fn timeout_kills_script_and_grandchild_process_group() {
        let dir = TempDir::new().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let script = write_script(
            dir.path(),
            "tree.sh",
            &format!("sleep 30 &\necho $! > '{}'\nwait", pid_file.display()),
        );
        let mut spec = CommandSpec::new(script, vec![]);
        spec.timeout = Duration::from_millis(1200);

        let err = run_command(&spec, None).expect_err("script should time out");
        assert!(matches!(err, EngineError::TimedOut { .. }));

        std::thread::sleep(Duration::from_millis(80));
        let raw_pid = std::fs::read_to_string(&pid_file).expect("grandchild pid recorded");
        let pid: i32 = raw_pid.trim().parse().expect("valid pid integer");
        let rustix_pid = rustix::process::Pid::from_raw(pid).expect("positive pid");
        let alive = rustix::process::test_kill_process(rustix_pid).is_ok();
        assert!(!alive, "grandchild process {pid} should have been killed");
    }
}
