//! Unix socket wakeup ping, push subscribe client, and durable event waiter/follower.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use spool_protocol::{
    EventKind, PushFrame, SpoolEvent, SubscribeRequest, WaitOutcome, WaitTransport,
};
use spool_store::{EventFilter, SpoolStore, StoreError};

use crate::paths::SpoolPaths;

/// Default wait timeout in seconds when `--timeout-sec` / `timeout_sec` is omitted.
pub(crate) const DEFAULT_WAIT_SECS: u64 = 45;

/// Hard maximum wait timeout in seconds (aligned with MCP client timeouts).
pub(crate) const MAX_WAIT_SECS: u64 = 55;

/// Unix domain socket filename inside `data_dir` shared with the desktop app.
#[cfg(unix)]
const SOCKET_NAME: &str = "spool.sock";

#[cfg(unix)]
const MAX_FRAME_BYTES: u64 = 1024 * 1024;
#[cfg(unix)]
const PUSH_READ_SLICE: Duration = Duration::from_millis(250);

const POLL_INITIAL_MS: u64 = 50;
const POLL_STEADY_MS: u64 = 100;

/// Best-effort Unix socket ping telling a running `Spool.app` to reload its store snapshot.
///
/// Returns `true` if a listener accepted the ping and received `reload\n`.
#[cfg(unix)]
pub(crate) fn notify_desktop_status(paths: &SpoolPaths) -> bool {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    let sock_path = paths.data_dir.join(SOCKET_NAME);
    let Ok(mut stream) = UnixStream::connect(&sock_path) else {
        return false;
    };
    // Best-effort wake: the desktop app may not be running or may close the socket
    // before reading, so non-blocking mode and write errors are intentionally ignored.
    drop(stream.set_nonblocking(true));
    stream.write_all(b"reload\n").is_ok()
}

#[cfg(not(unix))]
pub(crate) fn notify_desktop_status(_paths: &SpoolPaths) -> bool {
    false
}

/// Fire-and-forget wrapper around [`notify_desktop_status`] for callers that do not report status.
pub(crate) fn notify_desktop(paths: &SpoolPaths) {
    let _notified: bool = notify_desktop_status(paths);
}

/// Returns the socket path for the desktop IPC listener inside `paths.data_dir`.
#[cfg(unix)]
pub(crate) fn socket_path(paths: &SpoolPaths) -> std::path::PathBuf {
    paths.data_dir.join(SOCKET_NAME)
}

#[cfg(not(unix))]
pub(crate) fn socket_path(paths: &SpoolPaths) -> std::path::PathBuf {
    paths.data_dir.join("spool.sock")
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(cli-wait): monotonic deadline tracking for reactive wait/follow loops"
)]
fn monotonic_now() -> Instant {
    Instant::now()
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(cli-wait): adaptive poll backoff when spool.sock push is unavailable"
)]
fn wait_sleep(duration: Duration) {
    std::thread::sleep(duration);
}

fn filter_from_request(req: &SubscribeRequest) -> EventFilter {
    EventFilter {
        kind: req.kind,
        source: req.source.clone(),
        job_id: req.job_id,
        media_id: req.media_id,
    }
}

fn event_matches_filter(event: &SpoolEvent, filter: &EventFilter) -> bool {
    if let Some(kind) = filter.kind
        && event.kind != kind
    {
        return false;
    }
    if let Some(source) = &filter.source
        && event.source.as_deref() != Some(source.as_str())
    {
        return false;
    }
    if let Some(job_id) = filter.job_id
        && event.job_id != Some(job_id)
    {
        return false;
    }
    if let Some(media_id) = filter.media_id
        && event.media_id != Some(media_id)
    {
        return false;
    }
    true
}

/// Resolves starting `(cursor_seq, boot_epoch)` before blocking.
pub(crate) fn initial_cursor(
    store: &SpoolStore,
    after_seq: Option<i64>,
) -> Result<(i64, u64), StoreError> {
    let boot_epoch = store.event_boot_epoch()?;
    let cursor_seq = match after_seq {
        Some(seq) => seq,
        None => store.latest_event_seq()?,
    };
    Ok((cursor_seq, boot_epoch))
}

fn check_lag(
    store: &SpoolStore,
    after_seq: Option<i64>,
    requested_boot_epoch: Option<u64>,
) -> Result<Option<WaitOutcome>, StoreError> {
    let boot_epoch = store.event_boot_epoch()?;
    let latest = store.latest_event_seq()?;
    let purged_before = store.purged_before_seq()?;

    let epoch_mismatch = requested_boot_epoch.is_some_and(|epoch| epoch != boot_epoch);
    let seq_purged = after_seq.is_some_and(|seq| seq < purged_before);
    if !epoch_mismatch && !seq_purged {
        return Ok(None);
    }

    let earliest_seq = store
        .earliest_event_seq()?
        .unwrap_or_else(|| purged_before.max(latest).saturating_add(1));
    Ok(Some(WaitOutcome {
        timed_out: false,
        lagged: true,
        earliest_seq: Some(earliest_seq),
        cursor_seq: latest,
        boot_epoch,
        transport: WaitTransport::Durable,
        event: None,
    }))
}

/// Outcome of a push-socket wait attempt.
#[cfg(unix)]
enum PushWaitResult {
    /// A matching event or lag frame arrived.
    Done(WaitOutcome),
    /// The socket connected and stayed alive until the wait deadline expired.
    TimedOut { cursor_seq: i64, boot_epoch: u64 },
    /// The socket was unavailable, disconnected, or failed to parse; fall back to poll.
    Fallback,
}

#[cfg(unix)]
fn try_push_wait(
    sock_path: &Path,
    req: &SubscribeRequest,
    cursor_seq: i64,
    boot_epoch: u64,
    filter: &EventFilter,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> PushWaitResult {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixStream;

    let Ok(mut stream) = UnixStream::connect(sock_path) else {
        return PushWaitResult::Fallback;
    };
    let wire_req = SubscribeRequest {
        after_seq: Some(cursor_seq),
        boot_epoch: Some(boot_epoch),
        kind: req.kind,
        source: req.source.clone(),
        job_id: req.job_id,
        media_id: req.media_id,
        label: req.label.clone(),
    };
    let Ok(payload) = serde_json::to_string(&serde_json::json!({ "subscribe": wire_req })) else {
        return PushWaitResult::Fallback;
    };
    drop(stream.set_write_timeout(Some(PUSH_READ_SLICE)));
    if stream.write_all(payload.as_bytes()).is_err() || stream.write_all(b"\n").is_err() {
        return PushWaitResult::Fallback;
    }

    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    let mut saw_ready = false;

    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return PushWaitResult::TimedOut {
                cursor_seq,
                boot_epoch,
            };
        }
        let now = monotonic_now();
        if now >= deadline {
            return if saw_ready {
                PushWaitResult::TimedOut {
                    cursor_seq,
                    boot_epoch,
                }
            } else {
                PushWaitResult::Fallback
            };
        }
        let remaining = deadline.saturating_duration_since(now);
        let slice = remaining.min(PUSH_READ_SLICE);
        drop(reader.get_ref().set_read_timeout(Some(slice)));

        buf.clear();
        match reader
            .by_ref()
            .take(MAX_FRAME_BYTES + 1)
            .read_until(b'\n', &mut buf)
        {
            Ok(0) => return PushWaitResult::Fallback,
            Ok(n) if u64::try_from(n).unwrap_or(u64::MAX) > MAX_FRAME_BYTES => {
                return PushWaitResult::Fallback;
            }
            Ok(_) => {
                let Ok(raw_line) = std::str::from_utf8(&buf) else {
                    return PushWaitResult::Fallback;
                };
                let line = raw_line.trim();
                let Some(json_str) = line.strip_prefix('>') else {
                    return PushWaitResult::Fallback;
                };
                let Ok(frame) = serde_json::from_str::<PushFrame>(json_str) else {
                    return PushWaitResult::Fallback;
                };
                match frame {
                    PushFrame::Ready { .. } => {
                        saw_ready = true;
                    }
                    PushFrame::Lagged {
                        earliest_seq,
                        boot_epoch: frame_epoch,
                    } => {
                        return PushWaitResult::Done(WaitOutcome {
                            timed_out: false,
                            lagged: true,
                            earliest_seq: Some(earliest_seq),
                            cursor_seq,
                            boot_epoch: frame_epoch,
                            transport: WaitTransport::Push,
                            event: None,
                        });
                    }
                    PushFrame::Item { event } => {
                        if event.seq > cursor_seq && event_matches_filter(&event, filter) {
                            return PushWaitResult::Done(WaitOutcome {
                                timed_out: false,
                                lagged: false,
                                earliest_seq: None,
                                cursor_seq: event.seq,
                                boot_epoch,
                                transport: WaitTransport::Push,
                                event: Some(event),
                            });
                        }
                    }
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                // Keep waiting until deadline or cancellation.
            }
            Err(_) => return PushWaitResult::Fallback,
        }
    }
}

#[cfg(not(unix))]
enum PushWaitResult {
    Fallback,
}

#[cfg(not(unix))]
fn try_push_wait(
    _sock_path: &Path,
    _req: &SubscribeRequest,
    _cursor_seq: i64,
    _boot_epoch: u64,
    _filter: &EventFilter,
    _deadline: Instant,
    _cancel: Option<&AtomicBool>,
) -> PushWaitResult {
    PushWaitResult::Fallback
}

/// Waits for a single durable event matching `req` using:
/// 1. lag check (`boot_epoch` mismatch or `after_seq < purged_before_seq`),
/// 2. durable SQLite catch-up,
/// 3. `spool.sock` push subscribe,
/// 4. unconditional SQLite drain + `PRAGMA data_version` polling fallback.
pub(crate) fn wait_for_event(
    store: &SpoolStore,
    sock_path: &Path,
    req: &SubscribeRequest,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<WaitOutcome, StoreError> {
    if let Some(lagged) = check_lag(store, req.after_seq, req.boot_epoch)? {
        return Ok(lagged);
    }

    let (cursor_seq, boot_epoch) = initial_cursor(store, req.after_seq)?;
    let filter = filter_from_request(req);

    if req.after_seq.is_some()
        && let Some(event) = store
            .events_after(cursor_seq, &filter, 1)?
            .into_iter()
            .next()
    {
        return Ok(WaitOutcome {
            timed_out: false,
            lagged: false,
            earliest_seq: None,
            cursor_seq: event.seq,
            boot_epoch,
            transport: WaitTransport::Durable,
            event: Some(event),
        });
    }

    let mut last_data_version = store.data_version()?;
    let deadline = monotonic_now() + timeout;

    match try_push_wait(
        sock_path, req, cursor_seq, boot_epoch, &filter, deadline, cancel,
    ) {
        PushWaitResult::Done(outcome) => return Ok(outcome),
        PushWaitResult::TimedOut {
            cursor_seq: final_cursor,
            boot_epoch: final_epoch,
        } => {
            // Drain once in case an event committed concurrently as the slice ended.
            if let Some(event) = store
                .events_after(final_cursor, &filter, 1)?
                .into_iter()
                .next()
            {
                return Ok(WaitOutcome {
                    timed_out: false,
                    lagged: false,
                    earliest_seq: None,
                    cursor_seq: event.seq,
                    boot_epoch: final_epoch,
                    transport: WaitTransport::Durable,
                    event: Some(event),
                });
            }
            return Ok(WaitOutcome {
                timed_out: true,
                lagged: false,
                earliest_seq: None,
                cursor_seq: final_cursor,
                boot_epoch: final_epoch,
                transport: WaitTransport::Push,
                event: None,
            });
        }
        PushWaitResult::Fallback => {}
    }

    // Unconditional drain after push unavailable or early disconnect.
    if let Some(lagged) = check_lag(store, Some(cursor_seq), Some(boot_epoch))? {
        return Ok(lagged);
    }
    if let Some(event) = store
        .events_after(cursor_seq, &filter, 1)?
        .into_iter()
        .next()
    {
        return Ok(WaitOutcome {
            timed_out: false,
            lagged: false,
            earliest_seq: None,
            cursor_seq: event.seq,
            boot_epoch,
            transport: WaitTransport::Poll,
            event: Some(event),
        });
    }

    let mut poll_ms = POLL_INITIAL_MS;
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Ok(WaitOutcome {
                timed_out: true,
                lagged: false,
                earliest_seq: None,
                cursor_seq,
                boot_epoch,
                transport: WaitTransport::Poll,
                event: None,
            });
        }
        let now = monotonic_now();
        if now >= deadline {
            return Ok(WaitOutcome {
                timed_out: true,
                lagged: false,
                earliest_seq: None,
                cursor_seq,
                boot_epoch,
                transport: WaitTransport::Poll,
                event: None,
            });
        }
        let remaining = deadline.saturating_duration_since(now);
        wait_sleep(remaining.min(Duration::from_millis(poll_ms)));
        poll_ms = POLL_STEADY_MS;

        let current_version = store.data_version()?;
        if current_version == last_data_version {
            continue;
        }
        last_data_version = current_version;

        if let Some(lagged) = check_lag(store, Some(cursor_seq), Some(boot_epoch))? {
            return Ok(lagged);
        }
        if let Some(event) = store
            .events_after(cursor_seq, &filter, 1)?
            .into_iter()
            .next()
        {
            return Ok(WaitOutcome {
                timed_out: false,
                lagged: false,
                earliest_seq: None,
                cursor_seq: event.seq,
                boot_epoch,
                transport: WaitTransport::Poll,
                event: Some(event),
            });
        }
    }
}

/// Errors produced while streaming events in `--follow` mode.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FollowError {
    #[error("{0}")]
    Store(#[from] StoreError),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("event stream lagged (earliest available seq={earliest_seq}, boot_epoch={boot_epoch})")]
    Lagged { earliest_seq: i64, boot_epoch: u64 },
}

/// Streams matching events in ascending commit order via durable catch-up, `spool.sock` push,
/// and `PRAGMA data_version` polling fallback.
pub(crate) fn follow_events(
    store: &SpoolStore,
    sock_path: &Path,
    after_seq: Option<i64>,
    filter: &EventFilter,
    timeout: Option<Duration>,
    on_event: &mut dyn FnMut(&SpoolEvent) -> io::Result<()>,
) -> Result<(), FollowError> {
    if let Some(lagged) = check_lag(store, after_seq, None)? {
        return Err(FollowError::Lagged {
            earliest_seq: lagged.earliest_seq.unwrap_or(lagged.cursor_seq),
            boot_epoch: lagged.boot_epoch,
        });
    }

    let (mut cursor_seq, boot_epoch) = initial_cursor(store, after_seq)?;
    let deadline = timeout.map(|dur| monotonic_now() + dur);

    // Durable catch-up when resuming from an explicit cursor.
    if after_seq.is_some() {
        loop {
            let batch = store.events_after(cursor_seq, filter, 100)?;
            if batch.is_empty() {
                break;
            }
            for event in batch {
                cursor_seq = event.seq;
                on_event(&event)?;
            }
        }
    }

    loop {
        if let Some(end) = deadline
            && monotonic_now() >= end
        {
            return Ok(());
        }

        let slice_timeout = deadline.map_or(Duration::from_secs(30), |end| {
            end.saturating_duration_since(monotonic_now())
        });
        let req = SubscribeRequest {
            after_seq: Some(cursor_seq),
            boot_epoch: Some(boot_epoch),
            kind: filter.kind,
            source: filter.source.clone(),
            job_id: filter.job_id,
            media_id: filter.media_id,
            label: Some("follow".to_owned()),
        };

        let outcome = wait_for_event(store, sock_path, &req, slice_timeout, None)?;
        if outcome.lagged {
            return Err(FollowError::Lagged {
                earliest_seq: outcome.earliest_seq.unwrap_or(outcome.cursor_seq),
                boot_epoch: outcome.boot_epoch,
            });
        }
        if let Some(event) = outcome.event {
            cursor_seq = event.seq;
            on_event(&event)?;
        }
    }
}

/// Parses an [`EventKind`] from CLI/MCP string input.
pub(crate) fn parse_event_kind(raw: &str) -> Result<EventKind, String> {
    raw.trim()
        .parse::<EventKind>()
        .map_err(|err| err.to_string())
}
