//! Local/remote HTTP/1.1 JSON API server backing thin clients (`spool serve`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde::de::DeserializeOwned;
use spool_core::{is_ytdlp_stale_error, validate_media_url};
use spool_engine::{
    EngineError, IDLE_RELEASE_DURATION, InlineMediaMeta, TermuxWakeLock, ToolDoctor,
};
use spool_protocol::{
    ApiClearQueueResponse, ApiClipRequest, ApiClipResponse, ApiCookieImportRequest,
    ApiCookieStatusResponse, ApiDeleteResponse, ApiDoctorResponse, ApiDoctorUpdateResponse,
    ApiErrorBody, ApiEventsResponse, ApiGrabRequest, ApiHealthResponse, ApiJobResponse,
    ApiLibraryResponse, ApiMediaDetailResponse, ApiPlaylistGrabRequest, ApiPlaylistGrabResponse,
    ApiProbeRequest, ApiQueueResponse, ApiShutdownResponse, ApiTranscriptHit, ApiTranscriptRequest,
    ApiTranscriptResponse, BrowserCookies, ClipId, ClipRecord, CookieAccessState,
    CookieHealthReport, HTTP_API_VERSION, JobId, JobRecord, JobState, MediaId, MediaProbe,
    MediaRecord, OutputFormat, Preset, ProgressEvent, ToolKind, TranscriptRecord,
    TranscriptSegment, VideoQuality,
};
use spool_store::{EventFilter, SpoolStore, StoreError};
use uuid::Uuid;

use crate::events_ipc::notify_desktop;
use crate::ops::{OpsError, SpoolOps, TranscriptFormat, TranscriptRequest, now_ms};
use crate::paths::SpoolPaths;

/// Default loopback bind address for `spool serve`.
pub(crate) const DEFAULT_BIND_ADDR: &str = "127.0.0.1:7780";
/// Environment variable fallback for `--token`.
pub(crate) const TOKEN_ENV_VAR: &str = "SPOOL_SERVE_TOKEN";
/// Default background grab worker count.
pub(crate) const DEFAULT_MAX_WORKERS: usize = 2;
/// Minimum allowed background grab worker count.
pub(crate) const MIN_MAX_WORKERS: usize = 1;
/// Maximum allowed background grab worker count.
pub(crate) const MAX_MAX_WORKERS: usize = 8;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_THUMBNAIL_BYTES: u64 = 8 * 1024 * 1024;
const MAX_IN_FLIGHT_CONNS: usize = 32;
const MAX_PENDING_GRABS: usize = 128;
const DEFAULT_PLAYLIST_LIMIT: usize = 20;
const MAX_PLAYLIST_LIMIT: usize = 50;
const DEFAULT_LIST_LIMIT: usize = 50;
const MAX_LIST_LIMIT: usize = 500;
const FILE_CHUNK_BYTES: usize = 64 * 1024;
const HEADER_READ_CHUNK_BYTES: usize = 2048;

const JSON_IO_TIMEOUT: Duration = Duration::from_secs(15);
const FILE_WRITE_TIMEOUT: Duration = Duration::from_secs(60);
const GRAB_TIMEOUT: Duration = Duration::from_secs(3_600);
const WAKE_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

const DEFAULT_SOURCE_AGENT: &str = "http-api";
/// Environment variable override for background `yt-dlp` auto-updates (`0`/`false` disables).
pub(crate) const AUTO_UPDATE_ENV_VAR: &str = "SPOOL_AUTO_UPDATE_YTDLP";
const SETTING_YTDLP_AUTO_UPDATE: &str = "yt_dlp.auto_update";
const SETTING_YTDLP_LAST_UPDATE_ATTEMPT_MS: &str = "yt_dlp.last_update_attempt_ms";
const SETTING_YTDLP_LAST_UPDATE_OK_MS: &str = "yt_dlp.last_update_ok_ms";
const AUTO_UPDATE_INTERVAL_MS: i64 = 24 * 60 * 60 * 1000;
const AUTO_UPDATE_RETRY_BACKOFF_MS: i64 = 60 * 60 * 1000;
const AUTO_UPDATE_FAILURE_COOLDOWN_MS: i64 = 15 * 60 * 1000;
const AUTO_UPDATE_INITIAL_DELAY: Duration = Duration::from_secs(5);
const AUTO_UPDATE_POLL_INTERVAL: Duration = Duration::from_hours(1);

static NEXT_INFO_DIR: AtomicU64 = AtomicU64::new(0);
static NEXT_COOKIE_IMPORT_FILE: AtomicU64 = AtomicU64::new(0);

/// Resolves whether background `yt-dlp` auto-updates are enabled via `SPOOL_AUTO_UPDATE_YTDLP`.
pub(crate) fn resolve_auto_update_enabled() -> bool {
    std::env::var(AUTO_UPDATE_ENV_VAR)
        .ok()
        .is_none_or(|raw| !is_disabled_flag(&raw))
}

fn is_disabled_flag(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no" | "disabled"
    )
}

/// Configuration for starting the HTTP/1.1 API server.
#[derive(Debug, Clone)]
pub(crate) struct ServeConfig {
    pub bind: SocketAddr,
    pub token: Option<String>,
    pub allow_remote: bool,
    pub max_workers: usize,
    pub auto_update_yt_dlp: bool,
}

/// Handle to a running background `spool serve` instance with graceful shutdown.
#[derive(Debug)]
pub(crate) struct ServerHandle {
    local_addr: SocketAddr,
    db_path: PathBuf,
    shutdown: Arc<AtomicBool>,
    stopped: bool,
    tools_ready: Arc<AtomicBool>,
    queue: Arc<QueueCoordinator>,
    auto_update_wake: Arc<(Mutex<bool>, Condvar)>,
    accept_thread: Option<JoinHandle<()>>,
    worker_threads: Vec<JoinHandle<()>>,
    auto_update_thread: Option<JoinHandle<()>>,
}

impl ServerHandle {
    /// Returns the actual bound socket address (useful when binding port `0`).
    #[cfg(test)]
    pub(crate) const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Signals shutdown, wakes the accept loop and workers, and joins all owned threads.
    pub(crate) fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.shutdown.store(true, Ordering::SeqCst);
        notify_auto_update_shutdown(&self.auto_update_wake);
        let drained = self.queue.cancel_all_and_wake();
        if self.accept_thread.is_some() {
            wake_listener(self.local_addr);
        }
        if let Some(handle) = self.accept_thread.take() {
            drop(handle.join());
        }
        for handle in self.worker_threads.drain(..) {
            drop(handle.join());
        }
        if let Some(handle) = self.auto_update_thread.take() {
            drop(handle.join());
        }
        cancel_pending_jobs(&self.db_path, &drained);
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

struct SharedState {
    paths: SpoolPaths,
    local_addr: SocketAddr,
    source_agent: String,
    token: Option<String>,
    tools_ready: Arc<AtomicBool>,
    in_flight: AtomicUsize,
    shutdown: Arc<AtomicBool>,
    queue: Arc<QueueCoordinator>,
    cookies_lock: Mutex<()>,
    yt_dlp_update_lock: Mutex<()>,
    auto_update_enabled: bool,
    auto_update_wake: Arc<(Mutex<bool>, Condvar)>,
}

fn notify_auto_update_shutdown(wake: &(Mutex<bool>, Condvar)) {
    let mut stop = wake
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *stop = true;
    wake.1.notify_all();
}

#[derive(Debug)]
struct QueueCoordinator {
    inner: Mutex<QueueInner>,
    wake_lock: Mutex<TermuxWakeLock>,
    condvar: Condvar,
}

#[derive(Debug)]
struct QueueInner {
    pending: VecDeque<JobId>,
    active_cancels: HashMap<JobId, Arc<AtomicBool>>,
    auto_transcribe: HashSet<JobId>,
    progress: HashMap<JobId, ProgressEvent>,
    wake_idle_deadline: Option<Instant>,
    closed: bool,
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(serve): monotonic clock feeding TermuxWakeLock idle-release deadlines"
)]
fn now_instant() -> Instant {
    Instant::now()
}

fn lock_queue_inner(mutex: &Mutex<QueueInner>) -> std::sync::MutexGuard<'_, QueueInner> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn cancel_pending_jobs(db_path: &Path, drained: &[JobId]) {
    if drained.is_empty() {
        return;
    }
    if let Ok(store) = SpoolStore::open(db_path) {
        let ts = now_ms();
        for &job_id in drained {
            drop(store.transition_job(
                job_id,
                JobState::Cancelled,
                None,
                None,
                Some("server shut down before job started"),
                ts,
            ));
        }
    }
}

impl QueueCoordinator {
    fn new() -> Self {
        Self {
            inner: Mutex::new(QueueInner {
                pending: VecDeque::new(),
                active_cancels: HashMap::new(),
                auto_transcribe: HashSet::new(),
                progress: HashMap::new(),
                wake_idle_deadline: None,
                closed: false,
            }),
            wake_lock: Mutex::new(TermuxWakeLock::new()),
            condvar: Condvar::new(),
        }
    }

    fn sync_wake_lock(&self, now: Instant) {
        let mut wl = self
            .wake_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (active_or_pending, closed) = {
            let inner = lock_queue_inner(&self.inner);
            (
                inner.pending.len() + inner.active_cancels.len(),
                inner.closed,
            )
        };
        let prev_idle = wl.idle_since();
        if closed {
            wl.release();
        } else {
            wl.on_activity_changed(active_or_pending, now);
        }
        let next_idle = wl.idle_since();
        let next_deadline = next_idle.and_then(|since| since.checked_add(IDLE_RELEASE_DURATION));
        {
            let mut inner = lock_queue_inner(&self.inner);
            inner.wake_idle_deadline = next_deadline;
        }
        drop(wl);
        if prev_idle != next_idle {
            self.condvar.notify_one();
        }
    }

    fn is_tracked(&self, job_id: JobId) -> bool {
        let inner = lock_queue_inner(&self.inner);
        inner.pending.iter().any(|id| *id == job_id) || inner.active_cancels.contains_key(&job_id)
    }

    fn enqueue(&self, job_id: JobId) -> Result<(), &'static str> {
        self.enqueue_with_options(job_id, false)
    }

    fn enqueue_with_options(
        &self,
        job_id: JobId,
        auto_transcribe: bool,
    ) -> Result<(), &'static str> {
        {
            let mut inner = lock_queue_inner(&self.inner);
            if inner.closed {
                return Err("server is shutting down");
            }
            if inner.pending.iter().any(|id| *id == job_id)
                || inner.active_cancels.contains_key(&job_id)
            {
                return Err("job is already active or pending");
            }
            if inner.pending.len() >= MAX_PENDING_GRABS {
                return Err("grab queue is full");
            }
            inner.pending.push_back(job_id);
            if auto_transcribe {
                inner.auto_transcribe.insert(job_id);
            }
        }
        self.condvar.notify_one();
        self.sync_wake_lock(now_instant());
        Ok(())
    }

    fn take_auto_transcribe(&self, job_id: JobId) -> bool {
        let mut inner = lock_queue_inner(&self.inner);
        inner.auto_transcribe.remove(&job_id)
    }

    fn auto_transcribe_ids(&self) -> Vec<JobId> {
        let inner = lock_queue_inner(&self.inner);
        inner.auto_transcribe.iter().copied().collect()
    }

    fn remove_auto_transcribe(&self, job_id: JobId) {
        let mut inner = lock_queue_inner(&self.inner);
        inner.auto_transcribe.remove(&job_id);
    }

    fn has_capacity(&self) -> bool {
        let inner = lock_queue_inner(&self.inner);
        !inner.closed && inner.pending.len() < MAX_PENDING_GRABS
    }

    fn pop_next(&self) -> Option<(JobId, Arc<AtomicBool>)> {
        let mut inner = lock_queue_inner(&self.inner);
        loop {
            if inner.closed {
                return None;
            }
            if let Some(job_id) = inner.pending.pop_front() {
                let cancel = Arc::new(AtomicBool::new(false));
                inner.active_cancels.insert(job_id, Arc::clone(&cancel));
                return Some((job_id, cancel));
            }
            let idle_deadline = if inner.active_cancels.is_empty() {
                inner.wake_idle_deadline
            } else {
                None
            };
            if let Some(deadline) = idle_deadline {
                let now = now_instant();
                if now >= deadline {
                    drop(inner);
                    self.sync_wake_lock(now);
                    inner = lock_queue_inner(&self.inner);
                    continue;
                }
                let (next, _) = self
                    .condvar
                    .wait_timeout(inner, deadline.saturating_duration_since(now))
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                inner = next;
            } else {
                inner = self
                    .condvar
                    .wait(inner)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    }

    fn finish_active(&self, job_id: JobId) {
        {
            let mut inner = lock_queue_inner(&self.inner);
            inner.active_cancels.remove(&job_id);
            inner.progress.remove(&job_id);
        }
        self.sync_wake_lock(now_instant());
    }

    fn update_progress(&self, event: ProgressEvent) {
        let mut inner = lock_queue_inner(&self.inner);
        inner.progress.insert(event.job_id, event);
    }

    fn active_count(&self) -> usize {
        let inner = lock_queue_inner(&self.inner);
        inner.active_cancels.len()
    }

    fn progress_snapshot(&self) -> Vec<ProgressEvent> {
        let inner = lock_queue_inner(&self.inner);
        inner.progress.values().cloned().collect()
    }

    /// Removes `job_id` from pending queue or signals its active cancel flag.
    fn request_cancel(&self, job_id: JobId) -> CancelTarget {
        let target = {
            let mut inner = lock_queue_inner(&self.inner);
            if let Some(pos) = inner.pending.iter().position(|id| *id == job_id) {
                inner.pending.remove(pos);
                CancelTarget::RemovedPending
            } else if let Some(flag) = inner.active_cancels.get(&job_id) {
                flag.store(true, Ordering::SeqCst);
                CancelTarget::SignalledActive
            } else {
                CancelTarget::NotTracked
            }
        };
        if matches!(target, CancelTarget::RemovedPending) {
            self.sync_wake_lock(now_instant());
        }
        target
    }

    fn cancel_all_and_wake(&self) -> Vec<JobId> {
        let drained = {
            let mut inner = lock_queue_inner(&self.inner);
            inner.closed = true;
            inner.wake_idle_deadline = None;
            let drained: Vec<JobId> = inner.pending.drain(..).collect();
            inner.auto_transcribe.clear();
            for flag in inner.active_cancels.values() {
                flag.store(true, Ordering::SeqCst);
            }
            drained
        };
        self.condvar.notify_all();
        self.sync_wake_lock(now_instant());
        drained
    }
}

enum CancelTarget {
    RemovedPending,
    SignalledActive,
    NotTracked,
}

struct InFlightGuard<'a> {
    counter: &'a AtomicUsize,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

struct ActiveJobGuard<'a> {
    queue: &'a QueueCoordinator,
    job_id: JobId,
}

impl Drop for ActiveJobGuard<'_> {
    fn drop(&mut self) {
        self.queue.finish_active(self.job_id);
    }
}

struct TempInfoDir {
    path: PathBuf,
}

impl TempInfoDir {
    fn create() -> io::Result<Self> {
        let seq = NEXT_INFO_DIR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("spool-serve-info-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempInfoDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

struct TempCookieImportFile {
    path: PathBuf,
}

impl TempCookieImportFile {
    #[expect(
        clippy::disallowed_methods,
        reason = "home(cookie-import): creates unique 0600 temp file inside data_dir for immediate validation and removal"
    )]
    fn create(data_dir: &Path, contents: &[u8]) -> io::Result<Self> {
        fs::create_dir_all(data_dir)?;
        let pid = std::process::id();
        let mut last_err = None;
        for _ in 0..8 {
            let seq = NEXT_COOKIE_IMPORT_FILE.fetch_add(1, Ordering::Relaxed);
            let path = data_dir.join(format!(".cookies-import-{pid}-{seq}.tmp"));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&path) {
                Ok(mut file) => {
                    let guard = Self { path };
                    file.write_all(contents)?;
                    file.flush()?;
                    return Ok(guard);
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    last_err = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "failed to allocate unique temp cookie import file",
            )
        }))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempCookieImportFile {
    fn drop(&mut self) {
        drop(fs::remove_file(&self.path));
    }
}

struct ParsedRequest {
    method: String,
    path: String,
    query: String,
    if_none_match: Option<String>,
    range: Option<String>,
    body: Vec<u8>,
}

struct HttpError {
    status: u16,
    reason: &'static str,
    code: &'static str,
    message: String,
    hint: Option<String>,
    retryable: Option<bool>,
    www_authenticate: bool,
    content_range: Option<String>,
}

impl HttpError {
    fn new(
        status: u16,
        reason: &'static str,
        code: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            status,
            reason,
            code,
            message: message.into(),
            hint: None,
            retryable: None,
            www_authenticate: false,
            content_range: None,
        }
    }

    fn with_hint(mut self, hint: Option<String>, retryable: Option<bool>) -> Self {
        self.hint = hint;
        self.retryable = retryable;
        self
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(400, "Bad Request", "bad_request", message)
    }

    fn unauthorized() -> Self {
        let mut err = Self::new(401, "Unauthorized", "unauthorized", "unauthorized");
        err.www_authenticate = true;
        err
    }

    fn forbidden(message: impl Into<String>) -> Self {
        Self::new(403, "Forbidden", "forbidden", message)
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self::new(404, "Not Found", "not_found", message)
    }

    fn method_not_allowed() -> Self {
        Self::new(
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "method not allowed",
        )
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self::new(409, "Conflict", "conflict", message)
    }

    fn length_required(message: impl Into<String>) -> Self {
        Self::new(411, "Length Required", "length_required", message)
    }

    fn payload_too_large(message: impl Into<String>) -> Self {
        Self::new(413, "Payload Too Large", "payload_too_large", message)
    }

    fn range_not_satisfiable(total: u64) -> Self {
        let mut err = Self::new(
            416,
            "Range Not Satisfiable",
            "range_not_satisfiable",
            format!("requested range is not satisfiable for resource length {total}"),
        );
        err.content_range = Some(format!("bytes */{total}"));
        err
    }

    fn headers_too_large(message: impl Into<String>) -> Self {
        Self::new(
            431,
            "Request Header Fields Too Large",
            "headers_too_large",
            message,
        )
    }

    fn service_unavailable(message: impl Into<String>) -> Self {
        Self::new(503, "Service Unavailable", "service_unavailable", message)
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(500, "Internal Server Error", "internal_error", message)
    }
}

/// Resolves the bearer token from `--token` or `SPOOL_SERVE_TOKEN`, treating empty/whitespace values as unset.
pub(crate) fn resolve_token(cli_token: Option<&str>) -> Option<String> {
    if let Some(raw) = cli_token {
        let trimmed = raw.trim();
        return if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        };
    }
    std::env::var(TOKEN_ENV_VAR).ok().and_then(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}

/// Enforces the loopback-only safety guard before binding the socket.
pub(crate) fn validate_bind_config(
    bind: SocketAddr,
    allow_remote: bool,
    token: Option<&str>,
) -> Result<Option<String>, OpsError> {
    let normalized = token.and_then(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    });
    if !bind.ip().is_loopback() && (!allow_remote || normalized.is_none()) {
        return Err(OpsError::InvalidArgument(
            "refusing to bind non-loopback address without both --allow-remote and a non-empty bearer token (--token or SPOOL_SERVE_TOKEN)".to_owned(),
        ));
    }
    Ok(normalized)
}

/// Ensures unauthenticated `POST /v1/shutdown` requests originate from loopback.
pub(crate) const fn is_shutdown_peer_allowed(peer_ip: IpAddr, has_token: bool) -> bool {
    has_token || peer_ip.to_canonical().is_loopback()
}

/// Starts the HTTP/1.1 API server and background grab worker pool, returning a joinable handle.
pub(crate) fn start_server(
    paths: SpoolPaths,
    agent: Option<String>,
    config: &ServeConfig,
) -> Result<ServerHandle, OpsError> {
    let token = validate_bind_config(config.bind, config.allow_remote, config.token.as_deref())?;
    let max_workers = config.max_workers.clamp(MIN_MAX_WORKERS, MAX_MAX_WORKERS);

    fs::create_dir_all(&paths.data_dir)?;
    drop(SpoolStore::open(&paths.db_path)?);

    let listener = TcpListener::bind(config.bind)?;
    let local_addr = listener.local_addr()?;

    let doctor = ToolDoctor::standard();
    let fast_tools_ready = doctor.resolve_binary(ToolKind::YtDlp).is_some()
        && doctor.resolve_binary(ToolKind::Ffmpeg).is_some()
        && doctor.resolve_binary(ToolKind::Ffprobe).is_some()
        && doctor.resolve_js_runtime().is_some();

    let source_agent = agent
        .and_then(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        })
        .unwrap_or_else(|| DEFAULT_SOURCE_AGENT.to_owned());

    let db_path = paths.db_path.clone();
    let shutdown = Arc::new(AtomicBool::new(false));
    let tools_ready = Arc::new(AtomicBool::new(fast_tools_ready));
    let queue = Arc::new(QueueCoordinator::new());
    let auto_update_wake = Arc::new((Mutex::new(false), Condvar::new()));
    let state = Arc::new(SharedState {
        paths,
        local_addr,
        source_agent,
        token,
        tools_ready: Arc::clone(&tools_ready),
        in_flight: AtomicUsize::new(0),
        shutdown: Arc::clone(&shutdown),
        queue: Arc::clone(&queue),
        cookies_lock: Mutex::new(()),
        yt_dlp_update_lock: Mutex::new(()),
        auto_update_enabled: config.auto_update_yt_dlp,
        auto_update_wake: Arc::clone(&auto_update_wake),
    });

    let mut worker_threads = Vec::with_capacity(max_workers);
    for idx in 0..max_workers {
        let worker_state = Arc::clone(&state);
        worker_threads.push(spawn_named(
            format!("spool-serve-worker-{idx}"),
            move || {
                worker_loop(&worker_state);
            },
        )?);
    }

    let auto_update_thread = if config.auto_update_yt_dlp {
        let update_state = Arc::clone(&state);
        Some(spawn_named(
            "spool-serve-autoupdate".to_owned(),
            move || {
                auto_update_loop(&update_state);
            },
        )?)
    } else {
        None
    };

    let accept_state = Arc::clone(&state);
    let accept_thread = spawn_named("spool-serve-accept".to_owned(), move || {
        accept_loop(&listener, &accept_state);
    })?;

    Ok(ServerHandle {
        local_addr,
        db_path,
        shutdown,
        stopped: false,
        tools_ready,
        queue,
        auto_update_wake,
        accept_thread: Some(accept_thread),
        worker_threads,
        auto_update_thread,
    })
}

/// Runs the HTTP/1.1 API server until the process exits.
pub(crate) fn serve_blocking(
    paths: &SpoolPaths,
    agent: Option<String>,
    config: &ServeConfig,
) -> Result<(), OpsError> {
    let mut handle = start_server(paths.clone(), agent, config)?;
    let addr = handle.local_addr;
    eprintln!("spool serve listening on http://{addr}");
    // Probe external tools once on startup so GET /v1/health reports an accurate cached status
    // without running subprocesses on every health poll.
    let report = ToolDoctor::standard().probe_all();
    let all_ready = report.all_available();
    handle.tools_ready.store(all_ready, Ordering::Relaxed);
    if let Ok(store) = SpoolStore::open(&paths.db_path) {
        drop(store.record_tool_statuses(&report.tools));
    }
    eprintln!("spool serve tools_ready={all_ready} (refresh via GET /v1/doctor)");
    if let Some(accept_thread) = handle.accept_thread.take() {
        drop(accept_thread.join());
    }
    handle.stop();
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(serve): spawns named server accept, worker, and bounded connection threads owned and joined by ServerHandle"
)]
fn spawn_named<F>(name: String, f: F) -> io::Result<JoinHandle<()>>
where
    F: FnOnce() + Send + 'static,
{
    std::thread::Builder::new().name(name).spawn(f)
}

fn wake_listener(addr: SocketAddr) {
    let connect_addr = if addr.ip().is_unspecified() {
        if addr.is_ipv4() {
            SocketAddr::from(([127, 0, 0, 1], addr.port()))
        } else {
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], addr.port()))
        }
    } else {
        addr
    };
    drop(TcpStream::connect_timeout(
        &connect_addr,
        WAKE_CONNECT_TIMEOUT,
    ));
}

fn accept_loop(listener: &TcpListener, state: &Arc<SharedState>) {
    let mut conn_handles: Vec<JoinHandle<()>> = Vec::new();
    while !state.shutdown.load(Ordering::SeqCst) {
        let Ok((mut stream, peer)) = listener.accept() else {
            continue;
        };
        if state.shutdown.load(Ordering::SeqCst) {
            break;
        }
        prune_finished_handles(&mut conn_handles);

        if !try_acquire_conn_slot(&state.in_flight) {
            drop(stream.set_write_timeout(Some(JSON_IO_TIMEOUT)));
            let err = HttpError::service_unavailable("too many concurrent connections");
            drop(write_error_response(&mut stream, &err, false));
            continue;
        }

        let conn_state = Arc::clone(state);
        match spawn_named("spool-serve-conn".to_owned(), move || {
            let _guard = InFlightGuard {
                counter: &conn_state.in_flight,
            };
            handle_connection(&mut stream, peer, &conn_state);
        }) {
            Ok(handle) => conn_handles.push(handle),
            Err(err) => {
                state.in_flight.fetch_sub(1, Ordering::AcqRel);
                eprintln!("spool serve: failed to spawn connection handler: {err}");
            }
        }
    }

    for handle in conn_handles {
        drop(handle.join());
    }
}

fn prune_finished_handles(handles: &mut Vec<JoinHandle<()>>) {
    let mut idx = 0;
    while idx < handles.len() {
        if handles[idx].is_finished() {
            let finished = handles.swap_remove(idx);
            drop(finished.join());
        } else {
            idx += 1;
        }
    }
}

fn try_acquire_conn_slot(counter: &AtomicUsize) -> bool {
    let mut current = counter.load(Ordering::Acquire);
    loop {
        if current >= MAX_IN_FLIGHT_CONNS {
            return false;
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

fn handle_connection(stream: &mut TcpStream, peer: SocketAddr, state: &SharedState) {
    drop(stream.set_read_timeout(Some(JSON_IO_TIMEOUT)));
    drop(stream.set_write_timeout(Some(JSON_IO_TIMEOUT)));

    let request = match read_request(stream, state.token.as_deref()) {
        Ok(req) => req,
        Err(err) => {
            drop(write_error_response(stream, &err, false));
            return;
        }
    };

    let suppress_body = request.method == "HEAD";
    if let Err(err) = route_request(stream, &request, peer, state) {
        drop(write_error_response(stream, &err, suppress_body));
    }
}

fn read_request(
    stream: &mut TcpStream,
    required_token: Option<&str>,
) -> Result<ParsedRequest, HttpError> {
    let mut raw = Vec::new();
    let mut chunk = [0_u8; HEADER_READ_CHUNK_BYTES];
    let (header_end, delim_len) = loop {
        if let Some(pos) = find_header_end(&raw) {
            break pos;
        }
        if raw.len() >= MAX_HEADER_BYTES {
            return Err(HttpError::headers_too_large(
                "request headers exceed 16 KiB limit",
            ));
        }
        let max_read = (MAX_HEADER_BYTES - raw.len()).min(chunk.len());
        let read = stream
            .read(&mut chunk[..max_read])
            .map_err(|err| HttpError::bad_request(format!("failed to read request: {err}")))?;
        if read == 0 {
            return Err(HttpError::bad_request(
                "connection closed before headers completed",
            ));
        }
        raw.extend_from_slice(&chunk[..read]);
    };

    let head_bytes = &raw[..header_end];
    let leftover = &raw[header_end + delim_len..];
    let head_str = std::str::from_utf8(head_bytes)
        .map_err(|_| HttpError::bad_request("request headers are not valid UTF-8"))?;

    let mut lines = head_str
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line));
    let request_line = lines
        .next()
        .ok_or_else(|| HttpError::bad_request("missing request line"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| HttpError::bad_request("missing HTTP method"))?;
    let target = parts
        .next()
        .ok_or_else(|| HttpError::bad_request("missing HTTP target"))?;
    let version = parts
        .next()
        .ok_or_else(|| HttpError::bad_request("missing HTTP version"))?;
    if parts.next().is_some() {
        return Err(HttpError::bad_request("malformed HTTP request line"));
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(HttpError::new(
            505,
            "HTTP Version Not Supported",
            "http_version_not_supported",
            "only HTTP/1.0 and HTTP/1.1 are supported",
        ));
    }

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (target.to_owned(), String::new()),
    };

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(HttpError::headers_too_large("too many request headers"));
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| HttpError::bad_request("malformed HTTP header line"))?;
        let lower_name = name.trim().to_ascii_lowercase();
        if lower_name.is_empty() {
            return Err(HttpError::bad_request("empty HTTP header name"));
        }
        let trimmed_value = value.trim().to_owned();

        if lower_name == "transfer-encoding" {
            let lower_val = trimmed_value.to_ascii_lowercase();
            if lower_val != "identity" {
                return Err(HttpError::bad_request(
                    "chunked or custom Transfer-Encoding is not supported; send Content-Length",
                ));
            }
        }
        if lower_name == "content-length" {
            let parsed = trimmed_value
                .parse::<usize>()
                .map_err(|_| HttpError::bad_request("invalid Content-Length header"))?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(HttpError::bad_request("conflicting Content-Length headers"));
            }
            content_length = Some(parsed);
        }
        headers.push((lower_name, trimmed_value));
    }

    if let Some(expected) = required_token {
        let auth_header = headers
            .iter()
            .find(|(name, _)| name == "authorization")
            .map(|(_, value)| value.as_str());
        if !verify_bearer_token(auth_header, expected) {
            return Err(HttpError::unauthorized());
        }
    }

    let body_len = match (method, content_length) {
        ("POST", None) => {
            return Err(HttpError::length_required(
                "POST requests require a valid Content-Length header",
            ));
        }
        (_, Some(len)) if len > MAX_BODY_BYTES => {
            return Err(HttpError::payload_too_large(format!(
                "request body exceeds {MAX_BODY_BYTES} byte limit"
            )));
        }
        (_, Some(len)) => len,
        (_, None) => 0,
    };

    let mut body = Vec::with_capacity(body_len);
    if body_len > 0 {
        let copy_len = leftover.len().min(body_len);
        body.extend_from_slice(&leftover[..copy_len]);
        let remaining = body_len - copy_len;
        if remaining > 0 {
            let mut rest = vec![0_u8; remaining];
            stream.read_exact(&mut rest).map_err(|err| {
                HttpError::bad_request(format!("failed to read request body: {err}"))
            })?;
            body.extend_from_slice(&rest);
        }
    }

    let if_none_match = headers
        .iter()
        .find(|(name, _)| name == "if-none-match")
        .map(|(_, value)| value.clone());
    let range = headers
        .iter()
        .find(|(name, _)| name == "range")
        .map(|(_, value)| value.clone());

    Ok(ParsedRequest {
        method: method.to_owned(),
        path,
        query,
        if_none_match,
        range,
        body,
    })
}

fn find_header_end(buf: &[u8]) -> Option<(usize, usize)> {
    for idx in 0..buf.len() {
        if buf[idx..].starts_with(b"\r\n\r\n") {
            return Some((idx, 4));
        }
        if buf[idx..].starts_with(b"\n\n") {
            return Some((idx, 2));
        }
    }
    None
}

fn verify_bearer_token(header: Option<&str>, expected: &str) -> bool {
    let Some(raw) = header else {
        return false;
    };
    let Some((scheme, token)) = raw.trim().split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    constant_time_eq(token.trim().as_bytes(), expected.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let ab = a.get(i).copied().unwrap_or(0);
        let bb = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(ab ^ bb);
    }
    diff == 0
}

fn route_request(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    peer: SocketAddr,
    state: &SharedState,
) -> Result<(), HttpError> {
    let path = req.path.as_str();
    let method = req.method.as_str();

    match (method, path) {
        ("GET", "/v1/health") => handle_health(stream, state),
        ("GET", "/v1/doctor") => handle_doctor(stream, state),
        ("POST", "/v1/doctor/update") => handle_doctor_update(stream, state),
        ("GET", "/v1/cookies") => handle_cookies_get(stream, state),
        ("DELETE", "/v1/cookies") => handle_cookies_delete(stream, peer, state),
        ("POST", "/v1/cookies/import") => handle_cookies_import(stream, req, peer, state),
        ("GET", "/v1/queue") => handle_queue_list(stream, req, state),
        ("POST", "/v1/queue/clear") => handle_queue_clear(stream, state),
        ("POST", "/v1/grab") => handle_grab(stream, req, state),
        ("POST", "/v1/grab/playlist") => handle_grab_playlist(stream, req, state),
        ("POST", "/v1/probe") => handle_probe(stream, req, state),
        ("GET", "/v1/library") => handle_library_list(stream, req, state),
        ("GET", "/v1/events") => handle_events(stream, req, state),
        ("POST", "/v1/shutdown") => handle_shutdown(stream, peer, state),
        _ => {
            if let Some(rest) = path.strip_prefix("/v1/queue/") {
                if let Some(job_id_raw) = rest.strip_suffix("/cancel")
                    && !job_id_raw.contains('/')
                {
                    if method != "POST" {
                        return Err(HttpError::method_not_allowed());
                    }
                    return handle_queue_cancel(stream, job_id_raw, state);
                }
                if let Some(job_id_raw) = rest.strip_suffix("/retry")
                    && !job_id_raw.contains('/')
                {
                    if method != "POST" {
                        return Err(HttpError::method_not_allowed());
                    }
                    return handle_queue_retry(stream, job_id_raw, state);
                }
                if let Some(job_id_raw) = rest.strip_suffix("/thumbnail")
                    && !job_id_raw.contains('/')
                {
                    if method != "GET" && method != "HEAD" {
                        return Err(HttpError::method_not_allowed());
                    }
                    return handle_queue_thumbnail(
                        stream,
                        job_id_raw,
                        method == "HEAD",
                        req.if_none_match.as_deref(),
                        state,
                    );
                }
            } else if let Some(rest) = path.strip_prefix("/v1/library/") {
                if let Some(media_id_raw) = rest.strip_suffix("/transcript")
                    && !media_id_raw.contains('/')
                {
                    if method != "POST" {
                        return Err(HttpError::method_not_allowed());
                    }
                    return handle_library_transcript(stream, media_id_raw, req, state);
                }
                if let Some(media_id_raw) = rest.strip_suffix("/clip")
                    && !media_id_raw.contains('/')
                {
                    if method != "POST" {
                        return Err(HttpError::method_not_allowed());
                    }
                    return handle_library_clip(stream, media_id_raw, req, state);
                }
                if !rest.is_empty() && !rest.contains('/') {
                    return match method {
                        "GET" => handle_library_detail(stream, rest, state),
                        "DELETE" => handle_library_delete(stream, rest, state),
                        _ => Err(HttpError::method_not_allowed()),
                    };
                }
            } else if let Some(rest) = path.strip_prefix("/v1/media/") {
                if let Some(media_id_raw) = rest.strip_suffix("/file")
                    && !media_id_raw.contains('/')
                {
                    if method != "GET" && method != "HEAD" {
                        return Err(HttpError::method_not_allowed());
                    }
                    return handle_media_file(
                        stream,
                        media_id_raw,
                        method == "HEAD",
                        req.range.as_deref(),
                        state,
                    );
                }
                if let Some(media_id_raw) = rest.strip_suffix("/thumbnail")
                    && !media_id_raw.contains('/')
                {
                    if method != "GET" && method != "HEAD" {
                        return Err(HttpError::method_not_allowed());
                    }
                    return handle_media_thumbnail(
                        stream,
                        media_id_raw,
                        method == "HEAD",
                        req.if_none_match.as_deref(),
                        state,
                    );
                }
            } else if let Some(rest) = path.strip_prefix("/v1/clips/") {
                if let Some(clip_id_raw) = rest.strip_suffix("/file")
                    && !clip_id_raw.contains('/')
                {
                    if method != "GET" && method != "HEAD" {
                        return Err(HttpError::method_not_allowed());
                    }
                    return handle_clip_file(
                        stream,
                        clip_id_raw,
                        method == "HEAD",
                        req.range.as_deref(),
                        state,
                    );
                }
                if !rest.is_empty() && !rest.contains('/') {
                    if method != "DELETE" {
                        return Err(HttpError::method_not_allowed());
                    }
                    return handle_clip_delete(stream, rest, state);
                }
            }

            Err(HttpError::not_found(format!(
                "route not found: {method} {path}"
            )))
        }
    }
}

fn open_store(state: &SharedState) -> Result<SpoolStore, HttpError> {
    SpoolStore::open(&state.paths.db_path).map_err(|err| store_err_to_http(&err))
}

fn open_ops(state: &SharedState) -> Result<SpoolOps, HttpError> {
    let store = open_store(state)?;
    Ok(SpoolOps::new(
        store,
        ToolDoctor::standard(),
        state.paths.clone(),
        Some(state.source_agent.clone()),
    ))
}

fn parse_json_body<T: DeserializeOwned>(req: &ParsedRequest) -> Result<T, HttpError> {
    if req.body.is_empty() {
        return Err(HttpError::bad_request("missing JSON request body"));
    }
    serde_json::from_slice(&req.body)
        .map_err(|err| HttpError::bad_request(format!("invalid JSON body: {err}")))
}

fn parse_job_id_param(raw: &str) -> Result<JobId, HttpError> {
    let uuid = Uuid::parse_str(raw.trim())
        .map_err(|_| HttpError::bad_request(format!("invalid job_id UUID '{raw}'")))?;
    Ok(JobId(uuid))
}

fn parse_media_id_param(raw: &str) -> Result<MediaId, HttpError> {
    let uuid = Uuid::parse_str(raw.trim())
        .map_err(|_| HttpError::bad_request(format!("invalid media_id UUID '{raw}'")))?;
    Ok(MediaId(uuid))
}

fn parse_clip_id_param(raw: &str) -> Result<ClipId, HttpError> {
    let uuid = Uuid::parse_str(raw.trim())
        .map_err(|_| HttpError::bad_request(format!("invalid clip_id UUID '{raw}'")))?;
    Ok(ClipId(uuid))
}

fn handle_shutdown(
    stream: &mut TcpStream,
    peer: SocketAddr,
    state: &SharedState,
) -> Result<(), HttpError> {
    if !is_shutdown_peer_allowed(peer.ip(), state.token.is_some()) {
        return Err(HttpError::forbidden(
            "POST /v1/shutdown requires bearer authentication from non-loopback addresses",
        ));
    }
    let payload = ApiShutdownResponse {
        ok: true,
        message: "Shutting down spool serve.".to_owned(),
    };
    write_json_response(stream, 200, "OK", &payload)?;
    state.shutdown.store(true, Ordering::SeqCst);
    notify_auto_update_shutdown(&state.auto_update_wake);
    let drained = state.queue.cancel_all_and_wake();
    cancel_pending_jobs(&state.paths.db_path, &drained);
    wake_listener(state.local_addr);
    Ok(())
}

fn handle_health(stream: &mut TcpStream, state: &SharedState) -> Result<(), HttpError> {
    let store = open_store(state)?;
    let (media_count, _with_transcript) = store
        .library_counts()
        .map_err(|err| store_err_to_http(&err))?;
    let payload = ApiHealthResponse {
        status: "ok".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        api_version: HTTP_API_VERSION,
        tools_ready: state.tools_ready.load(Ordering::Relaxed),
        active_jobs: state.queue.active_count(),
        media_count,
    };
    write_json_response(stream, 200, "OK", &payload)
}

fn handle_doctor(stream: &mut TcpStream, state: &SharedState) -> Result<(), HttpError> {
    let report = ToolDoctor::standard().probe_all();
    let all_available = report.all_available();
    state.tools_ready.store(all_available, Ordering::Relaxed);
    let cookies = open_ops(state).ok().map(|ops| {
        drop(ops.store.record_tool_statuses(&report.tools));
        ops.cookies_status()
    });
    let payload = ApiDoctorResponse {
        all_available,
        tools: report.tools,
        cookies,
    };
    write_json_response(stream, 200, "OK", &payload)
}

fn handle_doctor_update(stream: &mut TcpStream, state: &SharedState) -> Result<(), HttpError> {
    let update_guard = state
        .yt_dlp_update_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ops = open_ops(state)?;
    let attempt_ts = now_ms();
    record_ytdlp_update_attempt(&ops.store, attempt_ts);
    let outcome = ops.doctor(true).map_err(ops_err_to_http)?;
    let all_available = !outcome.tools.is_empty() && outcome.tools.iter().all(|t| t.available);
    state.tools_ready.store(all_available, Ordering::Relaxed);
    let update_ok = outcome.update.as_ref().is_none_or(|u| u.ok);
    if update_ok {
        record_ytdlp_update_ok(&ops.store, now_ms());
    }
    drop(update_guard);
    drop(stream.set_write_timeout(Some(FILE_WRITE_TIMEOUT)));
    let payload = ApiDoctorUpdateResponse {
        ok: update_ok,
        message: outcome.update.as_ref().and_then(|u| u.output.clone()),
        error: outcome.update.as_ref().and_then(|u| u.error.clone()),
        doctor: ApiDoctorResponse {
            all_available,
            tools: outcome.tools,
            cookies: Some(outcome.cookies),
        },
    };
    write_json_response(stream, 200, "OK", &payload)
}

fn read_setting_i64(store: &SpoolStore, key: &str) -> Option<i64> {
    store
        .get_setting(key)
        .ok()
        .flatten()
        .and_then(|raw| raw.trim().parse::<i64>().ok())
}

fn is_auto_update_setting_enabled(store: &SpoolStore) -> bool {
    store
        .get_setting(SETTING_YTDLP_AUTO_UPDATE)
        .ok()
        .flatten()
        .is_none_or(|raw| !is_disabled_flag(&raw))
}

fn record_ytdlp_update_attempt(store: &SpoolStore, ts_ms: i64) {
    drop(store.set_setting(
        SETTING_YTDLP_LAST_UPDATE_ATTEMPT_MS,
        &ts_ms.to_string(),
        ts_ms,
    ));
}

fn record_ytdlp_update_ok(store: &SpoolStore, ts_ms: i64) {
    drop(store.set_setting(SETTING_YTDLP_LAST_UPDATE_OK_MS, &ts_ms.to_string(), ts_ms));
}

/// Pure policy check deciding whether a background periodic `yt-dlp` freshness update should run.
const fn should_run_periodic_ytdlp_update(
    now_ms: i64,
    last_ok_ms: Option<i64>,
    last_attempt_ms: Option<i64>,
    active_jobs: usize,
) -> bool {
    if active_jobs > 0 {
        return false;
    }
    if let Some(ok_ms) = last_ok_ms
        && now_ms.saturating_sub(ok_ms) < AUTO_UPDATE_INTERVAL_MS
    {
        return false;
    }
    if let Some(attempt_ms) = last_attempt_ms
        && now_ms.saturating_sub(attempt_ms) < AUTO_UPDATE_RETRY_BACKOFF_MS
    {
        return false;
    }
    true
}

/// Pure policy check deciding whether a failed grab should trigger an automatic `yt-dlp` update
/// and single retry.
fn should_auto_update_after_failure(
    now_ms: i64,
    last_attempt_ms: Option<i64>,
    error_msg: &str,
) -> bool {
    if !is_ytdlp_stale_error(error_msg) {
        return false;
    }
    if let Some(attempt_ms) = last_attempt_ms
        && now_ms.saturating_sub(attempt_ms) < AUTO_UPDATE_FAILURE_COOLDOWN_MS
    {
        return false;
    }
    true
}

fn auto_update_loop(state: &SharedState) {
    if wait_or_shutdown(&state.auto_update_wake, AUTO_UPDATE_INITIAL_DELAY) {
        return;
    }
    loop {
        if state.shutdown.load(Ordering::SeqCst) {
            return;
        }
        maybe_run_periodic_ytdlp_update(state);
        if wait_or_shutdown(&state.auto_update_wake, AUTO_UPDATE_POLL_INTERVAL) {
            return;
        }
    }
}

fn wait_or_shutdown(wake: &(Mutex<bool>, Condvar), duration: Duration) -> bool {
    let guard = wake
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *guard {
        return true;
    }
    let (guard, _) = wake
        .1
        .wait_timeout(guard, duration)
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard
}

fn maybe_run_periodic_ytdlp_update(state: &SharedState) {
    if !state.auto_update_enabled || state.shutdown.load(Ordering::SeqCst) {
        return;
    }
    let Ok(store) = SpoolStore::open(&state.paths.db_path) else {
        return;
    };
    if !is_auto_update_setting_enabled(&store) {
        return;
    }
    let last_ok = read_setting_i64(&store, SETTING_YTDLP_LAST_UPDATE_OK_MS);
    let last_attempt = read_setting_i64(&store, SETTING_YTDLP_LAST_UPDATE_ATTEMPT_MS);
    if !should_run_periodic_ytdlp_update(
        now_ms(),
        last_ok,
        last_attempt,
        state.queue.active_count(),
    ) {
        return;
    }
    drop(store);

    let Ok(_guard) = state.yt_dlp_update_lock.try_lock() else {
        return;
    };
    if state.shutdown.load(Ordering::SeqCst) || state.queue.active_count() > 0 {
        return;
    }
    let Ok(ops_store) = SpoolStore::open(&state.paths.db_path) else {
        return;
    };
    if !is_auto_update_setting_enabled(&ops_store) {
        return;
    }
    let last_ok = read_setting_i64(&ops_store, SETTING_YTDLP_LAST_UPDATE_OK_MS);
    let last_attempt = read_setting_i64(&ops_store, SETTING_YTDLP_LAST_UPDATE_ATTEMPT_MS);
    if !should_run_periodic_ytdlp_update(
        now_ms(),
        last_ok,
        last_attempt,
        state.queue.active_count(),
    ) {
        return;
    }
    record_ytdlp_update_attempt(&ops_store, now_ms());
    let ops = SpoolOps::new(
        ops_store,
        ToolDoctor::standard(),
        state.paths.clone(),
        Some(state.source_agent.clone()),
    );
    match ops.doctor(true) {
        Ok(outcome) => {
            let all_available =
                !outcome.tools.is_empty() && outcome.tools.iter().all(|t| t.available);
            state.tools_ready.store(all_available, Ordering::Relaxed);
            if outcome.update.as_ref().is_none_or(|u| u.ok) {
                record_ytdlp_update_ok(&ops.store, now_ms());
                eprintln!("spool serve: auto-updated yt-dlp cleanly (tools_ready={all_available})");
            } else if let Some(err) = outcome.update.as_ref().and_then(|u| u.error.as_deref()) {
                eprintln!("spool serve: background yt-dlp auto-update failed: {err}");
            }
        }
        Err(err) => {
            eprintln!("spool serve: background yt-dlp auto-update skipped: {err}");
        }
    }
}

/// Attempts a cooldown-guarded `yt-dlp` update after a stale/403 extractor error.
/// Returns `Some(fresh_yt_dlp_path)` when an update succeeded (or a sibling worker just completed
/// one within the cooldown window) so the caller may perform a single retry.
fn maybe_auto_update_after_grab_failure(
    state: &SharedState,
    store: &SpoolStore,
    error_msg: &str,
    cancel: &AtomicBool,
) -> Option<PathBuf> {
    if !state.auto_update_enabled
        || state.shutdown.load(Ordering::SeqCst)
        || cancel.load(Ordering::Acquire)
        || !is_auto_update_setting_enabled(store)
        || !is_ytdlp_stale_error(error_msg)
    {
        return None;
    }

    let _guard = state
        .yt_dlp_update_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.shutdown.load(Ordering::SeqCst) || cancel.load(Ordering::Acquire) {
        return None;
    }

    let ts = now_ms();
    let last_ok = read_setting_i64(store, SETTING_YTDLP_LAST_UPDATE_OK_MS);
    let last_attempt = read_setting_i64(store, SETTING_YTDLP_LAST_UPDATE_ATTEMPT_MS);

    if !should_auto_update_after_failure(ts, last_attempt, error_msg) {
        // If a sibling worker updated yt-dlp cleanly moments ago, still allow one retry with
        // the newly installed binary.
        if let Some(ok_ms) = last_ok
            && ts.saturating_sub(ok_ms) < AUTO_UPDATE_FAILURE_COOLDOWN_MS
        {
            return ToolDoctor::standard().resolve_binary(ToolKind::YtDlp);
        }
        return None;
    }

    record_ytdlp_update_attempt(store, ts);
    let doctor = ToolDoctor::standard();
    match doctor.update_yt_dlp() {
        Ok(msg) => {
            let report = doctor.probe_all();
            let all_ready = report.all_available();
            state.tools_ready.store(all_ready, Ordering::Relaxed);
            drop(store.record_tool_statuses(&report.tools));
            record_ytdlp_update_ok(store, now_ms());
            eprintln!(
                "spool serve: auto-updated yt-dlp after extractor error ({msg}); retrying job once"
            );
            doctor.resolve_binary(ToolKind::YtDlp)
        }
        Err(err) => {
            eprintln!("spool serve: auto-update after extractor error failed: {err}");
            None
        }
    }
}

fn cookie_report_to_response(report: &CookieHealthReport) -> ApiCookieStatusResponse {
    let configured = report.source.is_configured();
    let valid = configured && report.status.is_ready();
    let summary = match &report.status {
        CookieAccessState::Disabled => "No cookies configured.".to_owned(),
        CookieAccessState::Ready { profiles, .. } => {
            if profiles.is_empty() {
                format!("{} cookies ready.", report.source.label())
            } else {
                format!(
                    "{} cookies ready ({} profile{}).",
                    report.source.label(),
                    profiles.len(),
                    if profiles.len() == 1 { "" } else { "s" }
                )
            }
        }
        CookieAccessState::FileReady {
            cookie_count,
            expired_count,
            domains,
            ..
        } => {
            let domain_suffix = if domains.len() == 1 { "" } else { "s" };
            if *expired_count > 0 {
                format!(
                    "Imported cookies file ready ({cookie_count} entries, {expired_count} expired, {} domain{domain_suffix}).",
                    domains.len()
                )
            } else {
                format!(
                    "Imported cookies file ready ({cookie_count} entries, {} domain{domain_suffix}).",
                    domains.len()
                )
            }
        }
        CookieAccessState::PermissionDenied { .. } => {
            format!(
                "{} cookies configured, but permission is denied.",
                report.source.label()
            )
        }
        CookieAccessState::NotInstalled { .. } => {
            format!(
                "{} cookies configured, but the browser is not installed.",
                report.source.label()
            )
        }
        CookieAccessState::FileMissing { .. } => "Imported cookies file is missing.".to_owned(),
        CookieAccessState::FileInvalid { detail, .. } => {
            format!("Imported cookies file is invalid: {detail}")
        }
    };
    ApiCookieStatusResponse {
        configured,
        valid,
        summary,
    }
}

fn handle_cookies_get(stream: &mut TcpStream, state: &SharedState) -> Result<(), HttpError> {
    let report = {
        let _guard = state
            .cookies_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ops = open_ops(state)?;
        ops.cookies_status()
    };
    write_json_response(stream, 200, "OK", &cookie_report_to_response(&report))
}

fn handle_cookies_import(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    peer: SocketAddr,
    state: &SharedState,
) -> Result<(), HttpError> {
    if !is_shutdown_peer_allowed(peer.ip(), state.token.is_some()) {
        return Err(HttpError::forbidden(
            "POST /v1/cookies/import requires bearer authentication from non-loopback addresses",
        ));
    }
    if req.body.len() > MAX_BODY_BYTES {
        return Err(HttpError::payload_too_large(format!(
            "request body exceeds {MAX_BODY_BYTES} byte limit"
        )));
    }
    let payload: ApiCookieImportRequest = parse_json_body(req)?;
    if payload.cookies_txt.trim().is_empty() {
        return Err(HttpError::bad_request("cookies_txt must not be empty"));
    }

    let report = {
        let _guard = state
            .cookies_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let temp_file =
            TempCookieImportFile::create(&state.paths.data_dir, payload.cookies_txt.as_bytes())
                .map_err(|err| {
                    HttpError::internal(format!("failed to stage cookie import file: {err}"))
                })?;
        let ops = open_ops(state)?;
        ops.cookies_import(temp_file.path(), None)
            .map_err(ops_err_to_http)?
    };
    write_json_response(stream, 200, "OK", &cookie_report_to_response(&report))
}

fn handle_cookies_delete(
    stream: &mut TcpStream,
    peer: SocketAddr,
    state: &SharedState,
) -> Result<(), HttpError> {
    if !is_shutdown_peer_allowed(peer.ip(), state.token.is_some()) {
        return Err(HttpError::forbidden(
            "DELETE /v1/cookies requires bearer authentication from non-loopback addresses",
        ));
    }
    let report = {
        let _guard = state
            .cookies_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ops = open_ops(state)?;
        ops.cookies_clear().map_err(ops_err_to_http)?
    };
    write_json_response(stream, 200, "OK", &cookie_report_to_response(&report))
}

fn handle_queue_list(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    state: &SharedState,
) -> Result<(), HttpError> {
    let limit = parse_limit_param(&req.query, DEFAULT_LIST_LIMIT)?;
    let store = open_store(state)?;
    let jobs = store
        .list_jobs(None, limit)
        .map_err(|err| store_err_to_http(&err))?;
    let progress = state.queue.progress_snapshot();
    write_json_response(stream, 200, "OK", &ApiQueueResponse { jobs, progress })
}

struct EnqueueGrabSpec<'a> {
    url: &'a str,
    preset: Preset,
    quality: Option<VideoQuality>,
    output_format: Option<OutputFormat>,
    auto_transcribe: bool,
    cookies: BrowserCookies,
}

fn enqueue_grab_job(
    state: &SharedState,
    store: &SpoolStore,
    spec: &EnqueueGrabSpec<'_>,
) -> Result<JobRecord, HttpError> {
    if !state.queue.has_capacity() {
        return Err(HttpError::service_unavailable("grab queue is full"));
    }

    let created_at = now_ms();
    let job = JobRecord {
        id: JobId::new(),
        url: spec.url.to_owned(),
        preset: spec.preset,
        quality: spec.quality,
        output_format: spec.output_format,
        cookies: spec.cookies,
        state: JobState::Queued,
        source_agent: Some(state.source_agent.clone()),
        media_id: None,
        output_path: None,
        error: None,
        title: None,
        uploader: None,
        duration_seconds: None,
        thumbnail_path: None,
        created_at_ms: created_at,
        updated_at_ms: created_at,
    };
    store
        .insert_job(&job)
        .map_err(|err| store_err_to_http(&err))?;

    if let Err(reason) = state
        .queue
        .enqueue_with_options(job.id, spec.auto_transcribe)
    {
        drop(store.transition_job(job.id, JobState::Failed, None, None, Some(reason), now_ms()));
        return Err(HttpError::service_unavailable(reason));
    }

    Ok(job)
}

fn handle_grab(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    state: &SharedState,
) -> Result<(), HttpError> {
    let payload: ApiGrabRequest = parse_json_body(req)?;
    let url =
        validate_media_url(&payload.url).map_err(|err| HttpError::bad_request(err.to_string()))?;

    if !state.queue.has_capacity() {
        return Err(HttpError::service_unavailable("grab queue is full"));
    }

    let store = open_store(state)?;
    let cookie_cfg = crate::ops::load_cookie_config(&store, &state.paths.data_dir);
    let job = enqueue_grab_job(
        state,
        &store,
        &EnqueueGrabSpec {
            url: url.as_str(),
            preset: payload.preset.unwrap_or(Preset::Best),
            quality: payload.quality,
            output_format: payload.output_format,
            auto_transcribe: payload.auto_transcribe,
            cookies: cookie_cfg.source.browser(),
        },
    )?;

    drop(store.record_agent_audit(&state.source_agent, "http.grab", url.as_str(), now_ms()));
    notify_desktop(&state.paths);

    write_json_response(stream, 202, "Accepted", &ApiJobResponse { job })
}

fn handle_grab_playlist(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    state: &SharedState,
) -> Result<(), HttpError> {
    let payload: ApiPlaylistGrabRequest = parse_json_body(req)?;
    let url =
        validate_media_url(&payload.url).map_err(|err| HttpError::bad_request(err.to_string()))?;
    let limit = payload
        .limit
        .unwrap_or(DEFAULT_PLAYLIST_LIMIT)
        .clamp(1, MAX_PLAYLIST_LIMIT);

    if !state.queue.has_capacity() {
        return Err(HttpError::service_unavailable("grab queue is full"));
    }

    let doctor = ToolDoctor::standard();
    let Some(yt_dlp) = doctor.resolve_binary(ToolKind::YtDlp) else {
        return Err(HttpError::service_unavailable(
            "yt-dlp not found in search paths; run `spool doctor --update`",
        )
        .with_hint(
            Some(
                "Run `spool doctor --update` or POST /v1/doctor/update to install managed yt-dlp."
                    .to_owned(),
            ),
            Some(true),
        ));
    };

    let store = open_store(state)?;
    let cookie_cfg = crate::ops::load_cookie_config(&store, &state.paths.data_dir);
    let entries = crate::ops::run_with_cookie_retry(
        &store,
        url.as_str(),
        &cookie_cfg.source,
        cookie_cfg.policy,
        &cookie_cfg.auth_domains,
        |cookies| {
            spool_engine::list_playlist_entries_with_cookie_source(
                &yt_dlp, &url, limit, None, cookies, None,
            )
        },
    )
    .map_err(|err| ops_err_to_http(OpsError::Engine(err)))?;

    let total_entries = entries.len();
    let preset = payload.preset.unwrap_or(Preset::Best);
    let browser_cookies = cookie_cfg.source.browser();
    let mut jobs = Vec::with_capacity(total_entries);
    let mut hit_capacity = false;
    let mut last_error: Option<HttpError> = None;

    for entry in entries {
        if !state.queue.has_capacity() {
            hit_capacity = true;
            break;
        }
        let Ok(entry_url) = validate_media_url(&entry.url) else {
            continue;
        };
        match enqueue_grab_job(
            state,
            &store,
            &EnqueueGrabSpec {
                url: entry_url.as_str(),
                preset,
                quality: payload.quality,
                output_format: payload.output_format,
                auto_transcribe: payload.auto_transcribe,
                cookies: browser_cookies,
            },
        ) {
            Ok(job) => jobs.push(job),
            Err(err) if err.status == 503 => {
                hit_capacity = true;
                last_error = Some(err);
                break;
            }
            Err(err) => {
                last_error = Some(err);
            }
        }
    }

    if jobs.is_empty() {
        return if hit_capacity {
            Err(last_error.unwrap_or_else(|| HttpError::service_unavailable("grab queue is full")))
        } else if let Some(err) = last_error {
            Err(err)
        } else if total_entries == 0 {
            Err(HttpError::bad_request(
                "playlist contains no downloadable entries",
            ))
        } else {
            Err(HttpError::bad_request(
                "no valid playlist entry URLs could be queued",
            ))
        };
    }

    drop(store.record_agent_audit(
        &state.source_agent,
        "http.grab.playlist",
        url.as_str(),
        now_ms(),
    ));
    notify_desktop(&state.paths);

    write_json_response(
        stream,
        202,
        "Accepted",
        &ApiPlaylistGrabResponse {
            jobs,
            total_entries,
        },
    )
}

fn handle_queue_cancel(
    stream: &mut TcpStream,
    raw_job_id: &str,
    state: &SharedState,
) -> Result<(), HttpError> {
    let job_id = parse_job_id_param(raw_job_id)?;
    let store = open_store(state)?;
    let existing = store
        .get_job(job_id)
        .map_err(|err| store_err_to_http(&err))?
        .ok_or_else(|| HttpError::not_found(format!("job not found: {job_id}")))?;

    if existing.state.is_terminal() {
        return Err(HttpError::conflict(format!(
            "job {job_id} is already {}",
            existing.state.as_str()
        )));
    }

    match state.queue.request_cancel(job_id) {
        CancelTarget::RemovedPending => {
            let job = store
                .transition_job(job_id, JobState::Cancelled, None, None, None, now_ms())
                .map_err(|err| store_err_to_http(&err))?;
            notify_desktop(&state.paths);
            write_json_response(stream, 200, "OK", &ApiJobResponse { job })
        }
        CancelTarget::NotTracked => {
            if !matches!(existing.state, JobState::Queued | JobState::Paused) {
                return Err(HttpError::conflict(format!(
                    "job {job_id} is actively running in another process and cannot be cancelled via this server"
                )));
            }
            let job = store
                .transition_job(job_id, JobState::Cancelled, None, None, None, now_ms())
                .map_err(|err| store_err_to_http(&err))?;
            notify_desktop(&state.paths);
            write_json_response(stream, 200, "OK", &ApiJobResponse { job })
        }
        CancelTarget::SignalledActive => {
            let job = if matches!(existing.state, JobState::Queued | JobState::Paused) {
                store
                    .transition_job(job_id, JobState::Cancelled, None, None, None, now_ms())
                    .unwrap_or(existing)
            } else {
                existing
            };
            notify_desktop(&state.paths);
            write_json_response(stream, 200, "OK", &ApiJobResponse { job })
        }
    }
}

fn handle_queue_retry(
    stream: &mut TcpStream,
    raw_job_id: &str,
    state: &SharedState,
) -> Result<(), HttpError> {
    let job_id = parse_job_id_param(raw_job_id)?;
    let store = open_store(state)?;
    let existing = store
        .get_job(job_id)
        .map_err(|err| store_err_to_http(&err))?
        .ok_or_else(|| HttpError::not_found(format!("job not found: {job_id}")))?;

    if !matches!(existing.state, JobState::Failed | JobState::Cancelled) {
        return Err(HttpError::conflict(format!(
            "job {job_id} cannot be retried from state {}",
            existing.state.as_str()
        )));
    }

    if state.queue.is_tracked(job_id) {
        return Err(HttpError::conflict(format!(
            "job {job_id} is still cleaning up its previous attempt"
        )));
    }

    if !state.queue.has_capacity() {
        return Err(HttpError::service_unavailable("grab queue is full"));
    }

    let job = store
        .transition_job(job_id, JobState::Queued, None, None, None, now_ms())
        .map_err(|err| store_err_to_http(&err))?;

    if let Err(reason) = state.queue.enqueue(job.id) {
        drop(store.transition_job(job.id, JobState::Failed, None, None, Some(reason), now_ms()));
        let err = if reason.contains("active or pending") {
            HttpError::conflict(reason)
        } else {
            HttpError::service_unavailable(reason)
        };
        return Err(err);
    }

    notify_desktop(&state.paths);
    write_json_response(stream, 202, "Accepted", &ApiJobResponse { job })
}

fn handle_queue_clear(stream: &mut TcpStream, state: &SharedState) -> Result<(), HttpError> {
    let store = open_store(state)?;
    let cleared = store
        .clear_jobs(&[JobState::Completed, JobState::Failed, JobState::Cancelled])
        .map_err(|err| store_err_to_http(&err))?;
    if cleared > 0 {
        for job_id in state.queue.auto_transcribe_ids() {
            if matches!(store.get_job(job_id), Ok(None)) {
                state.queue.remove_auto_transcribe(job_id);
            }
        }
    }
    notify_desktop(&state.paths);
    write_json_response(stream, 200, "OK", &ApiClearQueueResponse { cleared })
}

fn handle_probe(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    state: &SharedState,
) -> Result<(), HttpError> {
    let payload: ApiProbeRequest = parse_json_body(req)?;
    let ops = open_ops(state)?;
    let probe: MediaProbe = ops
        .probe(&payload.url, None, None)
        .map_err(ops_err_to_http)?;
    // Backfill persisted chapters/external_id on any matching legacy media item.
    if (!probe.chapters.is_empty() || probe.id.is_some())
        && let Ok(Some(existing)) = ops
            .store
            .find_media_by_url(payload.url.trim())
            .or_else(|_| ops.store.find_media_by_url(&probe.url))
        && (existing.chapters.is_empty() || existing.external_id.is_none())
    {
        drop(
            ops.store
                .update_media_chapters(existing.id, probe.id.as_deref(), &probe.chapters),
        );
    }
    write_json_response(stream, 200, "OK", &probe)
}

fn handle_library_list(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    state: &SharedState,
) -> Result<(), HttpError> {
    let limit = parse_limit_param(&req.query, DEFAULT_LIST_LIMIT)?;
    let query = parse_query_param(&req.query, "q")?;
    let trimmed_query = query.as_deref().map(str::trim).filter(|s| !s.is_empty());

    let store = open_store(state)?;
    let (media, transcript_hits) = if let Some(q) = trimmed_query {
        search_media(&store, q, limit)?
    } else {
        let items = store
            .list_media(limit)
            .map_err(|err| store_err_to_http(&err))?;
        (items, Vec::new())
    };
    let ids: Vec<MediaId> = media.iter().map(|item| item.id).collect();
    let summaries = store
        .list_media_meta_for_ids(&ids)
        .map_err(|err| store_err_to_http(&err))?;
    write_json_response(
        stream,
        200,
        "OK",
        &ApiLibraryResponse {
            media,
            summaries,
            transcript_hits,
        },
    )
}

fn search_media(
    store: &SpoolStore,
    query: &str,
    limit: usize,
) -> Result<(Vec<MediaRecord>, Vec<ApiTranscriptHit>), HttpError> {
    let mut results = Vec::new();
    let mut seen = Vec::new();
    let mut transcript_hits = Vec::new();

    let hits = store
        .search_library(query, limit)
        .map_err(|err| store_err_to_http(&err))?;
    for hit in hits {
        if hit.match_source.as_deref() != Some("metadata") {
            let timestamp_ms = store
                .get_transcript(hit.media_id, Some(&hit.language))
                .ok()
                .flatten()
                .or_else(|| store.get_transcript(hit.media_id, None).ok().flatten())
                .and_then(|record| {
                    find_matching_timestamp_ms(&record.segments, query, &hit.snippet)
                });
            transcript_hits.push(ApiTranscriptHit {
                media_id: hit.media_id,
                snippet: hit.snippet,
                timestamp_ms,
            });
        }

        if seen.contains(&hit.media_id) {
            continue;
        }
        if let Some(record) = store
            .get_media(hit.media_id)
            .map_err(|err| store_err_to_http(&err))?
        {
            seen.push(hit.media_id);
            results.push(record);
            if results.len() >= limit {
                return Ok((results, transcript_hits));
            }
        }
    }

    let needle = query.to_ascii_lowercase();
    let candidates = store
        .list_media(MAX_LIST_LIMIT)
        .map_err(|err| store_err_to_http(&err))?;
    for record in candidates {
        if seen.contains(&record.id) {
            continue;
        }
        let title_match = record.title.to_ascii_lowercase().contains(&needle);
        let uploader_match = record
            .uploader
            .as_deref()
            .is_some_and(|u| u.to_ascii_lowercase().contains(&needle));
        if title_match || uploader_match {
            seen.push(record.id);
            results.push(record);
            if results.len() >= limit {
                break;
            }
        }
    }
    Ok((results, transcript_hits))
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn contains_word_boundary(haystack_lower: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return false;
    }
    haystack_lower
        .match_indices(needle_lower)
        .any(|(start, _)| {
            let end = start + needle_lower.len();
            let before_ok = haystack_lower[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !is_word_char(c));
            let after_ok = haystack_lower[end..]
                .chars()
                .next()
                .is_none_or(|c| !is_word_char(c));
            before_ok && after_ok
        })
}

fn extract_bracketed_terms(snippet: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut rest = snippet;
    while let Some(open) = rest.find('[') {
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find(']') else {
            break;
        };
        let term = after_open[..close].trim().to_lowercase();
        if !term.is_empty() {
            terms.push(term);
        }
        rest = &after_open[close + 1..];
    }
    terms
}

fn find_matching_timestamp_ms(
    segments: &[TranscriptSegment],
    query: &str,
    snippet: &str,
) -> Option<u64> {
    let phrase = query.trim().to_lowercase();
    if !phrase.is_empty()
        && let Some(seg) = segments
            .iter()
            .find(|seg| contains_word_boundary(&seg.text.to_lowercase(), &phrase))
    {
        return Some(seg.start_ms);
    }

    let bracketed_terms = extract_bracketed_terms(snippet);
    if !bracketed_terms.is_empty() {
        return segments
            .iter()
            .find(|seg| {
                let lower = seg.text.to_lowercase();
                bracketed_terms
                    .iter()
                    .any(|tok| contains_word_boundary(&lower, tok))
            })
            .map(|seg| seg.start_ms);
    }

    let query_tokens: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_' && c != '+')
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .collect();
    if !query_tokens.is_empty()
        && let Some(seg) = segments.iter().find(|seg| {
            let lower = seg.text.to_lowercase();
            query_tokens
                .iter()
                .any(|tok| contains_word_boundary(&lower, tok))
        })
    {
        return Some(seg.start_ms);
    }

    None
}

fn handle_library_detail(
    stream: &mut TcpStream,
    raw_media_id: &str,
    state: &SharedState,
) -> Result<(), HttpError> {
    let media_id = parse_media_id_param(raw_media_id)?;
    let store = open_store(state)?;
    let media = store
        .get_media(media_id)
        .map_err(|err| store_err_to_http(&err))?
        .ok_or_else(|| HttpError::not_found(format!("media item not found: {media_id}")))?;
    let transcript = store
        .get_transcript(media_id, None)
        .map_err(|err| store_err_to_http(&err))?;
    let clips = store
        .list_clips(media_id)
        .map_err(|err| store_err_to_http(&err))?;
    write_json_response(
        stream,
        200,
        "OK",
        &ApiMediaDetailResponse {
            media,
            transcript,
            clips,
        },
    )
}

fn handle_library_transcript(
    stream: &mut TcpStream,
    raw_media_id: &str,
    req: &ParsedRequest,
    state: &SharedState,
) -> Result<(), HttpError> {
    let media_id = parse_media_id_param(raw_media_id)?;
    let payload: ApiTranscriptRequest = if req.body.is_empty() {
        ApiTranscriptRequest::default()
    } else {
        parse_json_body(req)?
    };
    let ops = open_ops(state)?;
    if ops
        .store
        .get_media(media_id)
        .map_err(|err| store_err_to_http(&err))?
        .is_none()
    {
        return Err(HttpError::not_found(format!(
            "media item not found: {media_id}"
        )));
    }
    let language = payload
        .language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("en");
    let target = media_id.to_string();
    let outcome = ops
        .transcript(&TranscriptRequest {
            target: &target,
            language,
            format: TranscriptFormat::Json,
            max_chars: None,
            offset_chars: None,
            after_ms: None,
            range: None,
            chapter: None,
            cookie_override: None,
            refresh: payload.refresh,
            from_audio: false,
            transcriber: None,
        })
        .map_err(ops_err_to_http)?;

    let transcript = ops
        .store
        .get_transcript(media_id, Some(&outcome.language))
        .map_err(|err| store_err_to_http(&err))?
        .or_else(|| ops.store.get_transcript(media_id, None).ok().flatten())
        .unwrap_or_else(|| TranscriptRecord {
            media_id,
            language: outcome.language,
            plain_text: outcome.plain_text,
            segments: outcome.segments,
            created_at_ms: now_ms(),
        });

    write_json_response(stream, 200, "OK", &ApiTranscriptResponse { transcript })
}

fn handle_library_clip(
    stream: &mut TcpStream,
    raw_media_id: &str,
    req: &ParsedRequest,
    state: &SharedState,
) -> Result<(), HttpError> {
    let media_id = parse_media_id_param(raw_media_id)?;
    let payload: ApiClipRequest = parse_json_body(req)?;
    let ops = open_ops(state)?;
    if ops
        .store
        .get_media(media_id)
        .map_err(|err| store_err_to_http(&err))?
        .is_none()
    {
        return Err(HttpError::not_found(format!(
            "media item not found: {media_id}"
        )));
    }
    let target = media_id.to_string();
    let outcome = ops
        .clip(&target, &payload.from, &payload.to, None)
        .map_err(ops_err_to_http)?;
    let clip = ClipRecord {
        id: outcome.id,
        media_id,
        start_seconds: outcome.start_seconds,
        end_seconds: outcome.end_seconds,
        file_path: outcome.file_path,
        created_at_ms: outcome.created_at_ms,
    };
    write_json_response(stream, 201, "Created", &ApiClipResponse { clip })
}

fn handle_events(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    state: &SharedState,
) -> Result<(), HttpError> {
    let after_seq = match parse_query_param(&req.query, "after_seq")? {
        Some(raw) if !raw.trim().is_empty() => {
            let parsed = raw
                .trim()
                .parse::<i64>()
                .map_err(|_| HttpError::bad_request(format!("invalid after_seq '{raw}'")))?;
            if parsed < 0 {
                return Err(HttpError::bad_request("after_seq must be non-negative"));
            }
            parsed
        }
        _ => 0,
    };
    let limit = parse_limit_param(&req.query, DEFAULT_LIST_LIMIT)?;
    let store = open_store(state)?;
    let boot_epoch = store
        .event_boot_epoch()
        .map_err(|err| store_err_to_http(&err))?;
    let current_seq = store
        .latest_event_seq()
        .map_err(|err| store_err_to_http(&err))?;
    let events = store
        .events_after(after_seq, &EventFilter::default(), limit)
        .map_err(|err| store_err_to_http(&err))?;
    write_json_response(
        stream,
        200,
        "OK",
        &ApiEventsResponse {
            boot_epoch,
            current_seq,
            events,
        },
    )
}

fn handle_library_delete(
    stream: &mut TcpStream,
    raw_media_id: &str,
    state: &SharedState,
) -> Result<(), HttpError> {
    let media_id = parse_media_id_param(raw_media_id)?;
    let store = open_store(state)?;
    let media = store
        .get_media(media_id)
        .map_err(|err| store_err_to_http(&err))?
        .ok_or_else(|| HttpError::not_found(format!("media item not found: {media_id}")))?;
    let clips = store
        .list_clips(media_id)
        .map_err(|err| store_err_to_http(&err))?;
    let deleted = store
        .delete_media(media_id)
        .map_err(|err| store_err_to_http(&err))?;

    if deleted {
        let library_roots = canonical_allowed_roots(std::slice::from_ref(&state.paths.library_dir));
        let thumb_roots = canonical_allowed_roots(&[
            state.paths.data_dir.join("thumbnails"),
            state.paths.data_dir.join("thumbs"),
        ]);
        remove_file_if_unreferenced(&store, &media.file_path, &library_roots);
        for clip in &clips {
            remove_file_if_unreferenced(&store, &clip.file_path, &library_roots);
        }
        if let Some(ref thumb_path) = media.thumbnail_path {
            remove_file_if_unreferenced(&store, thumb_path, &thumb_roots);
        }
        notify_desktop(&state.paths);
    }

    let message = if deleted {
        format!("Deleted media {media_id}.")
    } else {
        format!("Media {media_id} was already deleted.")
    };
    write_json_response(
        stream,
        200,
        "OK",
        &ApiDeleteResponse {
            ok: true,
            deleted,
            message,
        },
    )
}

fn handle_clip_delete(
    stream: &mut TcpStream,
    raw_clip_id: &str,
    state: &SharedState,
) -> Result<(), HttpError> {
    let clip_id = parse_clip_id_param(raw_clip_id)?;
    let store = open_store(state)?;
    let clip = store
        .get_clip(clip_id)
        .map_err(|err| store_err_to_http(&err))?
        .ok_or_else(|| HttpError::not_found(format!("clip not found: {clip_id}")))?;
    let deleted = store
        .delete_clip(clip_id)
        .map_err(|err| store_err_to_http(&err))?;

    if deleted {
        let library_roots = canonical_allowed_roots(std::slice::from_ref(&state.paths.library_dir));
        remove_file_if_unreferenced(&store, &clip.file_path, &library_roots);
        notify_desktop(&state.paths);
    }

    let message = if deleted {
        format!("Deleted clip {clip_id}.")
    } else {
        format!("Clip {clip_id} was already deleted.")
    };
    write_json_response(
        stream,
        200,
        "OK",
        &ApiDeleteResponse {
            ok: true,
            deleted,
            message,
        },
    )
}

fn handle_media_thumbnail(
    stream: &mut TcpStream,
    raw_media_id: &str,
    head_only: bool,
    if_none_match: Option<&str>,
    state: &SharedState,
) -> Result<(), HttpError> {
    let media_id = parse_media_id_param(raw_media_id)?;
    let store = open_store(state)?;
    let media = store
        .get_media(media_id)
        .map_err(|err| store_err_to_http(&err))?
        .ok_or_else(|| HttpError::not_found(format!("media item not found: {media_id}")))?;
    let thumb_path = media
        .thumbnail_path
        .as_deref()
        .ok_or_else(|| HttpError::not_found("media thumbnail is unavailable"))?;
    serve_thumbnail_file(stream, thumb_path, head_only, if_none_match, state)
}

fn handle_queue_thumbnail(
    stream: &mut TcpStream,
    raw_job_id: &str,
    head_only: bool,
    if_none_match: Option<&str>,
    state: &SharedState,
) -> Result<(), HttpError> {
    let job_id = parse_job_id_param(raw_job_id)?;
    let store = open_store(state)?;
    let job = store
        .get_job(job_id)
        .map_err(|err| store_err_to_http(&err))?
        .ok_or_else(|| HttpError::not_found(format!("job not found: {job_id}")))?;
    let thumb_path = job
        .thumbnail_path
        .as_deref()
        .ok_or_else(|| HttpError::not_found("job thumbnail is unavailable"))?;
    serve_thumbnail_file(stream, thumb_path, head_only, if_none_match, state)
}

fn canonical_allowed_roots(dirs: &[PathBuf]) -> Vec<PathBuf> {
    dirs.iter()
        .filter_map(|dir| fs::canonicalize(dir).ok())
        .collect()
}

fn remove_file_if_unreferenced(store: &SpoolStore, path_str: &str, allowed_roots: &[PathBuf]) {
    match store.is_file_path_referenced(path_str) {
        Ok(false) => remove_file_if_contained(path_str, allowed_roots),
        Ok(true) => {}
        Err(err) => {
            eprintln!(
                "spool serve: skipping unlink for '{path_str}'; failed to check references: {err}"
            );
        }
    }
}

fn remove_file_if_contained(path_str: &str, allowed_roots: &[PathBuf]) {
    let Ok(canonical_file) = fs::canonicalize(path_str) else {
        return;
    };
    if !allowed_roots
        .iter()
        .any(|root| canonical_file.starts_with(root))
    {
        return;
    }
    if fs::metadata(&canonical_file).is_ok_and(|m| m.is_file())
        && let Err(err) = fs::remove_file(&canonical_file)
        && err.kind() != io::ErrorKind::NotFound
    {
        eprintln!(
            "spool serve: failed to remove '{}': {err}",
            canonical_file.display()
        );
    }
}

fn serve_thumbnail_file(
    stream: &mut TcpStream,
    thumb_path: &str,
    head_only: bool,
    if_none_match: Option<&str>,
    state: &SharedState,
) -> Result<(), HttpError> {
    let canonical_file = fs::canonicalize(thumb_path)
        .map_err(|_| HttpError::not_found("thumbnail file is unavailable"))?;
    let allowed_roots = canonical_allowed_roots(&[
        state.paths.data_dir.join("thumbnails"),
        state.paths.data_dir.join("thumbs"),
        state.paths.library_dir.clone(),
    ]);
    if !allowed_roots
        .iter()
        .any(|root| canonical_file.starts_with(root))
    {
        return Err(HttpError::forbidden(
            "thumbnail path is outside the allowed thumbnail and library directories",
        ));
    }

    let mut file = File::open(&canonical_file)
        .map_err(|_| HttpError::not_found("thumbnail file is unavailable"))?;
    let metadata = file
        .metadata()
        .map_err(|_| HttpError::not_found("thumbnail file metadata is unavailable"))?;
    if !metadata.is_file() {
        return Err(HttpError::forbidden("thumbnail path is not a regular file"));
    }

    let content_length = metadata.len();
    if content_length > MAX_THUMBNAIL_BYTES {
        return Err(HttpError::payload_too_large(format!(
            "thumbnail exceeds {MAX_THUMBNAIL_BYTES} byte limit"
        )));
    }

    let mtime_nanos = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let etag = format!("\"thumb-{content_length}-{mtime_nanos}\"");

    if if_none_match_matches(if_none_match, &etag) {
        let header = format!(
            "HTTP/1.1 304 Not Modified\r\nETag: {etag}\r\nCache-Control: private, max-age=3600\r\nConnection: close\r\n\r\n"
        );
        drop(stream.write_all(header.as_bytes()));
        drop(stream.flush());
        return Ok(());
    }

    let mut sniff_buf = [0_u8; 16];
    let sniff_limit = usize::try_from(content_length).unwrap_or(16).min(16);
    let mut sniff_len = 0;
    while sniff_len < sniff_limit {
        match file.read(&mut sniff_buf[sniff_len..sniff_limit]) {
            Ok(0) => break,
            Ok(n) => sniff_len += n,
            Err(_) => {
                return Err(HttpError::not_found("thumbnail file is unavailable"));
            }
        }
    }
    let content_type = sniff_image_mime(&sniff_buf[..sniff_len], &canonical_file);

    drop(stream.set_write_timeout(Some(FILE_WRITE_TIMEOUT)));
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {content_length}\r\nETag: {etag}\r\nCache-Control: private, max-age=3600\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(header.as_bytes()).is_err() {
        return Ok(());
    }
    if !head_only {
        if stream.write_all(&sniff_buf[..sniff_len]).is_err() {
            return Ok(());
        }
        let remaining = content_length.saturating_sub(sniff_len as u64);
        if remaining > 0 {
            let mut limited = file.take(remaining);
            let mut buf = vec![0_u8; FILE_CHUNK_BYTES];
            while let Ok(read) = limited.read(&mut buf) {
                if read == 0 {
                    break;
                }
                if stream.write_all(&buf[..read]).is_err() {
                    break;
                }
            }
        }
    }
    drop(stream.flush());
    Ok(())
}

fn if_none_match_matches(header: Option<&str>, etag: &str) -> bool {
    let Some(raw) = header else {
        return false;
    };
    raw.split(',').any(|candidate| {
        let trimmed = candidate.trim();
        let unweakened = trimmed.strip_prefix("W/").unwrap_or(trimmed);
        trimmed == "*" || unweakened == etag
    })
}

fn sniff_image_mime(head: &[u8], path: &Path) -> &'static str {
    if head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 && head[2] == 0xFF {
        "image/jpeg"
    } else if head.len() >= 8 && head[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        "image/png"
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        "image/webp"
    } else {
        match path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("png") => "image/png",
            Some("webp") => "image/webp",
            _ => "application/octet-stream",
        }
    }
}

enum ByteRangeParse {
    None,
    Satisfied { start: u64, end: u64 },
    Unsatisfiable,
}

fn parse_byte_range(header: Option<&str>, total: u64) -> ByteRangeParse {
    let Some(raw) = header else {
        return ByteRangeParse::None;
    };
    let Some((unit, spec)) = raw.trim().split_once('=') else {
        return ByteRangeParse::None;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return ByteRangeParse::None;
    }
    let spec = spec.trim();
    if spec.is_empty() || spec.contains(',') {
        return ByteRangeParse::None;
    }
    let Some((raw_start, raw_end)) = spec.split_once('-') else {
        return ByteRangeParse::None;
    };
    let parse_digits = |s: &str| -> Option<u64> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse::<u64>().ok()
    };

    match (raw_start, raw_end) {
        ("", "") => ByteRangeParse::None,
        ("", end_s) => {
            let Some(suffix) = parse_digits(end_s) else {
                return ByteRangeParse::None;
            };
            if total == 0 || suffix == 0 {
                return ByteRangeParse::Unsatisfiable;
            }
            ByteRangeParse::Satisfied {
                start: total.saturating_sub(suffix),
                end: total - 1,
            }
        }
        (start_s, "") => {
            let Some(start) = parse_digits(start_s) else {
                return ByteRangeParse::None;
            };
            if total == 0 || start >= total {
                return ByteRangeParse::Unsatisfiable;
            }
            ByteRangeParse::Satisfied {
                start,
                end: total - 1,
            }
        }
        (start_s, end_s) => {
            let (Some(start), Some(end)) = (parse_digits(start_s), parse_digits(end_s)) else {
                return ByteRangeParse::None;
            };
            if total == 0 || start >= total || start > end {
                return ByteRangeParse::Unsatisfiable;
            }
            ByteRangeParse::Satisfied {
                start,
                end: end.min(total - 1),
            }
        }
    }
}

fn handle_media_file(
    stream: &mut TcpStream,
    raw_media_id: &str,
    head_only: bool,
    range_header: Option<&str>,
    state: &SharedState,
) -> Result<(), HttpError> {
    let media_id = parse_media_id_param(raw_media_id)?;
    let store = open_store(state)?;
    let media = store
        .get_media(media_id)
        .map_err(|err| store_err_to_http(&err))?
        .ok_or_else(|| HttpError::not_found(format!("media item not found: {media_id}")))?;
    stream_library_file(
        stream,
        &media.file_path,
        "media",
        head_only,
        range_header,
        state,
    )
}

fn handle_clip_file(
    stream: &mut TcpStream,
    raw_clip_id: &str,
    head_only: bool,
    range_header: Option<&str>,
    state: &SharedState,
) -> Result<(), HttpError> {
    let clip_id = parse_clip_id_param(raw_clip_id)?;
    let store = open_store(state)?;
    let clip = store
        .get_clip(clip_id)
        .map_err(|err| store_err_to_http(&err))?
        .ok_or_else(|| HttpError::not_found(format!("clip not found: {clip_id}")))?;
    stream_library_file(
        stream,
        &clip.file_path,
        "clip",
        head_only,
        range_header,
        state,
    )
}

fn stream_library_file(
    stream: &mut TcpStream,
    file_path: &str,
    label: &str,
    head_only: bool,
    range_header: Option<&str>,
    state: &SharedState,
) -> Result<(), HttpError> {
    let canonical_library_dir = fs::canonicalize(&state.paths.library_dir)
        .map_err(|_| HttpError::not_found("media library directory is unavailable"))?;
    let canonical_file = fs::canonicalize(file_path)
        .map_err(|_| HttpError::not_found(format!("{label} file is unavailable")))?;

    if !canonical_file.starts_with(&canonical_library_dir) {
        return Err(HttpError::forbidden(format!(
            "{label} file path is outside the library directory"
        )));
    }

    let mut file = File::open(&canonical_file)
        .map_err(|_| HttpError::not_found(format!("{label} file is unavailable")))?;
    let metadata = file
        .metadata()
        .map_err(|_| HttpError::not_found(format!("{label} file metadata is unavailable")))?;
    if !metadata.is_file() {
        return Err(HttpError::forbidden(format!(
            "{label} path is not a regular file"
        )));
    }

    let content_type = mime_type_for_path(&canonical_file);
    let total = metadata.len();

    let (header, stream_len) = match parse_byte_range(range_header, total) {
        ByteRangeParse::None => (
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
            ),
            total,
        ),
        ByteRangeParse::Unsatisfiable => {
            return Err(HttpError::range_not_satisfiable(total));
        }
        ByteRangeParse::Satisfied { start, end } => {
            file.seek(SeekFrom::Start(start)).map_err(|err| {
                HttpError::internal(format!("failed to seek {label} file: {err}"))
            })?;
            let len = end - start + 1;
            (
                format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Type: {content_type}\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
                ),
                len,
            )
        }
    };

    drop(stream.set_write_timeout(Some(FILE_WRITE_TIMEOUT)));
    if stream.write_all(header.as_bytes()).is_err() {
        return Ok(());
    }
    if !head_only {
        let mut limited = file.take(stream_len);
        let mut buf = vec![0_u8; FILE_CHUNK_BYTES];
        while let Ok(read) = limited.read(&mut buf) {
            if read == 0 {
                break;
            }
            if stream.write_all(&buf[..read]).is_err() {
                break;
            }
        }
    }
    drop(stream.flush());
    Ok(())
}

fn mime_type_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("mp4" | "m4v") => "video/mp4",
        Some("mkv") => "video/x-matroska",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("m4a") => "audio/mp4",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("flac") => "audio/flac",
        Some("ogg" | "opus") => "audio/ogg",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        _ => "application/octet-stream",
    }
}

fn parse_limit_param(query: &str, default: usize) -> Result<usize, HttpError> {
    match parse_query_param(query, "limit")? {
        Some(raw) if !raw.trim().is_empty() => {
            let parsed = raw
                .trim()
                .parse::<usize>()
                .map_err(|_| HttpError::bad_request(format!("invalid limit '{raw}'")))?;
            Ok(parsed.clamp(1, MAX_LIST_LIMIT))
        }
        _ => Ok(default),
    }
}

fn parse_query_param(query: &str, key: &str) -> Result<Option<String>, HttpError> {
    if query.is_empty() {
        return Ok(None);
    }
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        let decoded_k = percent_decode(raw_k)?;
        if decoded_k == key {
            return Ok(Some(percent_decode(raw_v)?));
        }
    }
    Ok(None)
}

fn percent_decode(input: &str) -> Result<String, HttpError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        match bytes[idx] {
            b'+' => {
                out.push(b' ');
                idx += 1;
            }
            b'%' => {
                if idx + 2 >= bytes.len() {
                    return Err(HttpError::bad_request(
                        "truncated percent-escape in query string",
                    ));
                }
                let hi = hex_nibble(bytes[idx + 1]).ok_or_else(|| {
                    HttpError::bad_request("invalid percent-escape in query string")
                })?;
                let lo = hex_nibble(bytes[idx + 2]).ok_or_else(|| {
                    HttpError::bad_request("invalid percent-escape in query string")
                })?;
                out.push((hi << 4) | lo);
                idx += 3;
            }
            byte => {
                out.push(byte);
                idx += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| HttpError::bad_request("query parameter is not valid UTF-8"))
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn write_json_response<T: Serialize>(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &T,
) -> Result<(), HttpError> {
    let encoded = serde_json::to_vec(body)
        .map_err(|err| HttpError::internal(format!("failed to encode response JSON: {err}")))?;
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        encoded.len()
    );
    drop(stream.write_all(header.as_bytes()));
    drop(stream.write_all(&encoded));
    drop(stream.flush());
    Ok(())
}

fn write_error_response(
    stream: &mut TcpStream,
    err: &HttpError,
    suppress_body: bool,
) -> io::Result<()> {
    let body = ApiErrorBody {
        error: err.message.clone(),
        code: err.code.to_owned(),
        hint: err.hint.clone(),
        retryable: err.retryable,
    };
    let encoded = serde_json::to_vec(&body)
        .unwrap_or_else(|_| br#"{"error":"internal error","code":"internal_error"}"#.to_vec());
    let auth_line = if err.www_authenticate {
        "WWW-Authenticate: Bearer\r\n"
    } else {
        ""
    };
    let range_line = err
        .content_range
        .as_deref()
        .map_or_else(String::new, |val| {
            format!("Accept-Ranges: bytes\r\nContent-Range: {val}\r\n")
        });
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\n{auth_line}{range_line}Connection: close\r\n\r\n",
        err.status,
        err.reason,
        encoded.len()
    );
    stream.write_all(header.as_bytes())?;
    if !suppress_body {
        stream.write_all(&encoded)?;
    }
    stream.flush()
}

fn store_err_to_http(err: &StoreError) -> HttpError {
    match err {
        StoreError::JobNotFound(id) => HttpError::not_found(format!("job not found: {id}")),
        StoreError::InvalidTransition { from, to } => HttpError::conflict(format!(
            "cannot transition job from {} to {}",
            from.as_str(),
            to.as_str()
        )),
        StoreError::JobInFlight(id) => HttpError::conflict(format!("job is active: {id}")),
        StoreError::Sqlite(_)
        | StoreError::Io(_)
        | StoreError::Json(_)
        | StoreError::InvalidStoredValue { .. } => HttpError::internal(err.to_string()),
    }
}

fn ops_err_to_http(err: OpsError) -> HttpError {
    let structured = err.to_structured();
    let http = match err {
        OpsError::Core(core_err) => HttpError::bad_request(core_err.to_string()),
        OpsError::InvalidArgument(msg) | OpsError::Engine(EngineError::InvalidArgument(msg)) => {
            HttpError::bad_request(msg)
        }
        OpsError::NotFound(msg) => HttpError::not_found(msg),
        OpsError::Store(store_err) => store_err_to_http(&store_err),
        OpsError::Engine(EngineError::InvalidUrl(core_err)) => {
            HttpError::bad_request(core_err.to_string())
        }
        OpsError::Engine(EngineError::ToolUnavailable { detail, .. }) => {
            HttpError::service_unavailable(detail)
        }
        OpsError::Engine(EngineError::Cancelled { .. }) => {
            HttpError::conflict("operation was cancelled")
        }
        OpsError::Engine(engine_err) => HttpError::internal(engine_err.to_string()),
        OpsError::Io(io_err) => HttpError::internal(io_err.to_string()),
    };
    http.with_hint(structured.hint, structured.retryable)
}

fn worker_loop(state: &SharedState) {
    while let Some((job_id, cancel)) = state.queue.pop_next() {
        let _active_guard = ActiveJobGuard {
            queue: &state.queue,
            job_id,
        };
        if state.shutdown.load(Ordering::SeqCst) {
            cancel_pending_jobs(&state.paths.db_path, &[job_id]);
            break;
        }
        run_grab_job(state, job_id, &cancel);
    }
}

fn resolve_job_cookies(
    store: &SpoolStore,
    data_dir: &Path,
    job_cookies: BrowserCookies,
) -> (
    spool_protocol::CookieSource,
    spool_protocol::CookiePolicy,
    Vec<String>,
) {
    let cookie_cfg = crate::ops::load_cookie_config(store, data_dir);
    let has_explicit = crate::ops::has_explicit_cookie_setting(store);
    let (effective_source, effective_policy) = if has_explicit || cookie_cfg.source.is_configured()
    {
        (cookie_cfg.source, cookie_cfg.policy)
    } else if job_cookies != BrowserCookies::None {
        (
            spool_protocol::CookieSource::from_browser(job_cookies, None),
            spool_protocol::CookiePolicy::Always,
        )
    } else {
        (
            spool_protocol::CookieSource::None,
            spool_protocol::CookiePolicy::Auto,
        )
    };
    (effective_source, effective_policy, cookie_cfg.auth_domains)
}

fn run_grab_job(state: &SharedState, job_id: JobId, cancel: &AtomicBool) {
    let Ok(store) = SpoolStore::open(&state.paths.db_path) else {
        return;
    };
    let Ok(Some(job)) = store.get_job(job_id) else {
        state.queue.remove_auto_transcribe(job_id);
        return;
    };
    if job.state != JobState::Queued {
        return;
    }

    let fail_job = |msg: &str| {
        drop(store.transition_job(job_id, JobState::Failed, None, None, Some(msg), now_ms()));
        notify_desktop(&state.paths);
    };
    let cancel_job = || {
        drop(store.transition_job(job_id, JobState::Cancelled, None, None, None, now_ms()));
        notify_desktop(&state.paths);
    };

    if cancel.load(Ordering::SeqCst) {
        cancel_job();
        return;
    }

    let url = match validate_media_url(&job.url) {
        Ok(u) => u,
        Err(err) => {
            fail_job(&err.to_string());
            return;
        }
    };

    let doctor = ToolDoctor::standard();
    let Some(yt_dlp) = doctor.resolve_binary(ToolKind::YtDlp) else {
        fail_job("yt-dlp not found in search paths; run `spool doctor`");
        return;
    };
    let js_runtime = doctor.resolve_js_runtime();
    let ffmpeg_path = doctor.resolve_binary(ToolKind::Ffmpeg);

    if let Err(err) = fs::create_dir_all(&state.paths.library_dir) {
        fail_job(&format!("failed to create library directory: {err}"));
        return;
    }

    let info_dir = match TempInfoDir::create() {
        Ok(dir) => dir,
        Err(err) => {
            fail_job(&format!("failed to create temp info directory: {err}"));
            return;
        }
    };

    if store
        .transition_job(job_id, JobState::Probing, None, None, None, now_ms())
        .is_err()
    {
        return;
    }
    notify_desktop(&state.paths);

    let (effective_cookie_source, effective_policy, auth_domains) =
        resolve_job_cookies(&store, &state.paths.data_dir, job.cookies);

    let mut entered_downloading = false;
    let mut run_grab = |yt_dlp_bin: &Path| {
        crate::ops::run_with_cookie_retry(
            &store,
            url.as_str(),
            &effective_cookie_source,
            effective_policy,
            &auth_domains,
            |cookies| {
                spool_engine::grab_url_single_pass_with_cookie_source(
                    yt_dlp_bin,
                    job_id,
                    &url,
                    job.preset,
                    job.quality,
                    job.output_format,
                    &state.paths.library_dir,
                    None,
                    js_runtime
                        .as_ref()
                        .map(|(tool, path)| (*tool, path.as_path())),
                    ffmpeg_path.as_deref(),
                    None,
                    cookies,
                    Some(info_dir.path()),
                    GRAB_TIMEOUT,
                    Some(cancel),
                    |event| state.queue.update_progress(event),
                    |meta: InlineMediaMeta| {
                        drop(store.update_job_metadata(
                            job_id,
                            meta.title.as_deref(),
                            meta.uploader.as_deref(),
                            meta.duration_seconds,
                            None,
                            now_ms(),
                        ));
                        if !entered_downloading
                            && store
                                .transition_job(
                                    job_id,
                                    JobState::Downloading,
                                    None,
                                    None,
                                    None,
                                    now_ms(),
                                )
                                .is_ok()
                        {
                            entered_downloading = true;
                            notify_desktop(&state.paths);
                        }
                    },
                )
            },
        )
    };

    let mut grab_res = run_grab(&yt_dlp);
    if let Err(ref err) = grab_res
        && !matches!(err, EngineError::Cancelled { .. })
        && let Some(fresh_yt_dlp) =
            maybe_auto_update_after_grab_failure(state, &store, &err.to_string(), cancel)
    {
        grab_res = run_grab(&fresh_yt_dlp);
    }

    let outcome = match grab_res {
        Ok(res) => res,
        Err(EngineError::Cancelled { .. }) => {
            cancel_job();
            return;
        }
        Err(err) => {
            fail_job(&err.to_string());
            return;
        }
    };

    if entered_downloading {
        drop(store.transition_job(job_id, JobState::PostProcessing, None, None, None, now_ms()));
    }

    let thumbs_dir = state.paths.data_dir.join("thumbs");
    let thumbnail_url = outcome
        .probe
        .as_ref()
        .and_then(|p| p.thumbnail_url.as_deref())
        .or_else(|| {
            outcome
                .meta
                .as_ref()
                .and_then(|m| m.thumbnail_url.as_deref())
        });
    let thumbnail_path = thumbnail_url.and_then(|thumb_url| {
        let dest = thumbs_dir.join(format!("{job_id}.img"));
        spool_engine::fetch_thumbnail(thumb_url, &dest)
            .ok()
            .map(|p| p.display().to_string())
    });

    let resolved_title = outcome
        .probe
        .as_ref()
        .map(|p| p.title.as_str())
        .or_else(|| outcome.meta.as_ref().and_then(|m| m.title.as_deref()))
        .unwrap_or(url.as_str());
    let resolved_uploader = outcome
        .probe
        .as_ref()
        .and_then(|p| p.uploader.as_deref())
        .or_else(|| outcome.meta.as_ref().and_then(|m| m.uploader.as_deref()));
    let resolved_duration = outcome
        .probe
        .as_ref()
        .and_then(|p| p.duration_seconds)
        .or_else(|| outcome.meta.as_ref().and_then(|m| m.duration_seconds));

    drop(store.update_job_metadata(
        job_id,
        Some(resolved_title),
        resolved_uploader,
        resolved_duration,
        thumbnail_path.as_deref(),
        now_ms(),
    ));

    if cancel.load(Ordering::Acquire) {
        cancel_job();
        return;
    }

    let file_path_str = outcome.grab.file_path.map(|p| p.display().to_string());
    let media_id = if job.preset == Preset::SubsOnly {
        None
    } else {
        let Some(ref path_str) = file_path_str else {
            fail_job("yt-dlp exited successfully but did not report an output file path");
            return;
        };
        let meta = match fs::metadata(path_str) {
            Ok(m) if m.is_file() => m,
            Ok(_) => {
                fail_job("reported output path is not a regular file");
                return;
            }
            Err(err) => {
                fail_job(&format!("reported output file missing on disk: {err}"));
                return;
            }
        };
        let codec = ffmpeg_path
            .as_deref()
            .and_then(|ffmpeg| spool_engine::probe_media_codec(ffmpeg, Path::new(path_str), None));
        let resolved_external_id = outcome
            .probe
            .as_ref()
            .and_then(|p| p.id.clone())
            .or_else(|| outcome.meta.as_ref().and_then(|m| m.external_id.clone()));
        let resolved_chapters = if outcome.chapters.is_empty() {
            outcome
                .probe
                .as_ref()
                .map_or_else(Vec::new, |p| p.chapters.clone())
        } else {
            outcome.chapters
        };
        let media = MediaRecord {
            id: MediaId::new(),
            url: url.as_str().to_owned(),
            external_id: resolved_external_id,
            title: resolved_title.to_owned(),
            uploader: resolved_uploader.map(str::to_owned),
            duration_seconds: resolved_duration,
            file_path: path_str.clone(),
            codec,
            size_bytes: meta.len(),
            thumbnail_path,
            chapters: resolved_chapters,
            created_at_ms: now_ms(),
        };
        if let Err(err) = store.insert_media(&media) {
            fail_job(&format!("failed to persist media record: {err}"));
            return;
        }
        Some(media.id)
    };

    drop(store.transition_job(
        job_id,
        JobState::Completed,
        file_path_str.as_deref(),
        media_id,
        None,
        now_ms(),
    ));
    notify_desktop(&state.paths);

    let should_auto_transcribe = state.queue.take_auto_transcribe(job_id);
    if let Some(id) = media_id
        && should_auto_transcribe
        && !cancel.load(Ordering::Acquire)
        && let Ok(ops_store) = SpoolStore::open(&state.paths.db_path)
    {
        let ops = SpoolOps::new(
            ops_store,
            ToolDoctor::standard(),
            state.paths.clone(),
            Some(state.source_agent.clone()),
        );
        let target = id.to_string();
        if ops
            .transcript(&TranscriptRequest {
                target: &target,
                language: "en",
                format: TranscriptFormat::Json,
                max_chars: None,
                offset_chars: None,
                after_ms: None,
                range: None,
                chapter: None,
                cookie_override: None,
                refresh: false,
                from_audio: false,
                transcriber: None,
            })
            .is_ok()
        {
            notify_desktop(&state.paths);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spool_protocol::EventKind;

    struct TestServer {
        handle: ServerHandle,
        paths: SpoolPaths,
        _temp: tempfile::TempDir,
    }

    impl TestServer {
        fn start(token: Option<&str>) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let data_dir = temp.path().join("data");
            let library_dir = temp.path().join("library");
            fs::create_dir_all(&data_dir).unwrap();
            fs::create_dir_all(&library_dir).unwrap();
            let paths = SpoolPaths {
                db_path: data_dir.join("spool.sqlite"),
                data_dir,
                library_dir,
            };
            let handle = start_server(
                paths.clone(),
                Some("test-agent".to_owned()),
                &ServeConfig {
                    bind: "127.0.0.1:0".parse().unwrap(),
                    token: token.map(str::to_owned),
                    allow_remote: false,
                    max_workers: 1,
                    auto_update_yt_dlp: false,
                },
            )
            .unwrap();
            Self {
                handle,
                paths,
                _temp: temp,
            }
        }

        fn send_raw(&self, request: &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) {
            let mut stream = TcpStream::connect(self.handle.local_addr()).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream.write_all(request).unwrap();
            stream.flush().unwrap();

            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).unwrap();
            let (head_end, delim_len) = find_header_end(&buf).unwrap();
            let head = std::str::from_utf8(&buf[..head_end]).unwrap();
            let mut lines = head.split("\r\n");
            let status_line = lines.next().unwrap();
            let status: u16 = status_line
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            let headers = lines
                .filter_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    Some((k.trim().to_ascii_lowercase(), v.trim().to_owned()))
                })
                .collect();
            let body = buf[head_end + delim_len..].to_vec();
            (status, headers, body)
        }

        fn get(&self, target: &str, token: Option<&str>) -> (u16, Vec<u8>) {
            let auth = token.map_or_default(|t| format!("Authorization: Bearer {t}\r\n"));
            let req = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n{auth}\r\n");
            let (status, _headers, body) = self.send_raw(req.as_bytes());
            (status, body)
        }

        fn post_json(&self, target: &str, json: &str, token: Option<&str>) -> (u16, Vec<u8>) {
            let auth = token.map_or_default(|t| format!("Authorization: Bearer {t}\r\n"));
            let req = format!(
                "POST {target} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{auth}\r\n{json}",
                json.len()
            );
            let (status, _headers, body) = self.send_raw(req.as_bytes());
            (status, body)
        }

        fn delete(&self, target: &str, token: Option<&str>) -> (u16, Vec<u8>) {
            let auth = token.map_or_default(|t| format!("Authorization: Bearer {t}\r\n"));
            let req = format!("DELETE {target} HTTP/1.1\r\nHost: localhost\r\n{auth}\r\n");
            let (status, _headers, body) = self.send_raw(req.as_bytes());
            (status, body)
        }
    }

    fn sample_media(id: MediaId, title: &str, file_path: &Path) -> MediaRecord {
        MediaRecord {
            id,
            url: format!("https://example.com/watch?v={id}"),
            external_id: None,
            title: title.to_owned(),
            uploader: Some("Channel".to_owned()),
            duration_seconds: Some(120),
            file_path: file_path.display().to_string(),
            codec: Some("h264".to_owned()),
            size_bytes: 11,
            thumbnail_path: None,
            chapters: Vec::new(),
            created_at_ms: now_ms(),
        }
    }

    #[test]
    fn shutdown_peer_guard_blocks_non_loopback_without_token() {
        let v4_loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let v6_loopback: IpAddr = "::1".parse().unwrap();
        let v4_mapped_loopback: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let v4_remote: IpAddr = "192.168.1.42".parse().unwrap();
        let v6_remote: IpAddr = "2001:db8::1".parse().unwrap();
        let v4_mapped_remote: IpAddr = "::ffff:10.0.0.5".parse().unwrap();

        assert!(is_shutdown_peer_allowed(v4_loopback, false));
        assert!(is_shutdown_peer_allowed(v6_loopback, false));
        assert!(is_shutdown_peer_allowed(v4_mapped_loopback, false));
        assert!(!is_shutdown_peer_allowed(v4_remote, false));
        assert!(!is_shutdown_peer_allowed(v6_remote, false));
        assert!(!is_shutdown_peer_allowed(v4_mapped_remote, false));

        assert!(is_shutdown_peer_allowed(v4_remote, true));
        assert!(is_shutdown_peer_allowed(v6_remote, true));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test polls server accept thread termination with a bounded timeout"
    )]
    fn shutdown_endpoint_stops_loopback_server_cleanly() {
        let server = TestServer::start(None);
        let (status, body) = server.post_json("/v1/shutdown", "", None);
        assert_eq!(status, 200);
        let resp: ApiShutdownResponse = serde_json::from_slice(&body).unwrap();
        assert!(resp.ok);
        assert!(!resp.message.is_empty());

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if server
                .handle
                .accept_thread
                .as_ref()
                .is_some_and(JoinHandle::is_finished)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            server
                .handle
                .accept_thread
                .as_ref()
                .is_some_and(JoinHandle::is_finished),
            "accept thread should exit promptly after POST /v1/shutdown"
        );
        server.handle.stop();
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test polls server accept thread termination with a bounded timeout"
    )]
    fn shutdown_endpoint_requires_bearer_token_when_configured() {
        let server = TestServer::start(Some("shutdown-secret"));

        let (status, body) = server.post_json("/v1/shutdown", "", None);
        assert_eq!(status, 401);
        let err: ApiErrorBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.code, "unauthorized");
        assert!(!server.handle.shutdown.load(Ordering::SeqCst));

        // Server remains alive after unauthorized shutdown attempt.
        let (health_status, _body) = server.get("/v1/health", Some("shutdown-secret"));
        assert_eq!(health_status, 200);

        let (status, body) = server.post_json("/v1/shutdown", "", Some("shutdown-secret"));
        assert_eq!(status, 200);
        let resp: ApiShutdownResponse = serde_json::from_slice(&body).unwrap();
        assert!(resp.ok);

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if server
                .handle
                .accept_thread
                .as_ref()
                .is_some_and(JoinHandle::is_finished)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            server
                .handle
                .accept_thread
                .as_ref()
                .is_some_and(JoinHandle::is_finished),
            "accept thread should exit promptly after authenticated POST /v1/shutdown"
        );
        server.handle.stop();
    }

    #[test]
    fn non_loopback_bind_requires_allow_remote_and_token() {
        let remote: SocketAddr = "0.0.0.0:7780".parse().unwrap();
        assert!(validate_bind_config(remote, false, None).is_err());
        assert!(validate_bind_config(remote, true, None).is_err());
        assert!(validate_bind_config(remote, true, Some("   ")).is_err());
        assert!(validate_bind_config(remote, false, Some("secret")).is_err());
        assert_eq!(
            validate_bind_config(remote, true, Some("secret")).unwrap(),
            Some("secret".to_owned())
        );

        let loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
        assert_eq!(validate_bind_config(loopback, false, None).unwrap(), None);
        assert_eq!(
            validate_bind_config(loopback, false, Some("tok")).unwrap(),
            Some("tok".to_owned())
        );
    }

    #[test]
    fn bearer_auth_guards_all_v1_routes() {
        let server = TestServer::start(Some("s3cr3t-token"));

        let (status, body) = server.get("/v1/health", None);
        assert_eq!(status, 401);
        let err: ApiErrorBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.code, "unauthorized");

        let (status, _body) = server.get("/v1/health", Some("wrong-token"));
        assert_eq!(status, 401);

        let (status, body) = server.get("/v1/health", Some("s3cr3t-token"));
        assert_eq!(status, 200);
        let health: ApiHealthResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(health.status, "ok");
        assert_eq!(health.api_version, HTTP_API_VERSION);
        assert_eq!(health.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(health.media_count, 0);
        assert_eq!(health.active_jobs, 0);
    }

    #[test]
    fn queue_and_grab_validation_work() {
        let server = TestServer::start(None);

        let (status, body) = server.get("/v1/queue?limit=10", None);
        assert_eq!(status, 200);
        let queue: ApiQueueResponse = serde_json::from_slice(&body).unwrap();
        assert!(queue.jobs.is_empty());
        assert!(queue.progress.is_empty());

        let (status, body) = server.post_json("/v1/grab", r#"{"url":"file:///etc/passwd"}"#, None);
        assert_eq!(status, 400);
        let err: ApiErrorBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.code, "bad_request");

        let missing = JobId::new();
        let (status, _body) = server.post_json(&format!("/v1/queue/{missing}/cancel"), "{}", None);
        assert_eq!(status, 404);
    }

    #[test]
    fn library_search_detail_and_events_work() {
        let server = TestServer::start(None);
        let store = SpoolStore::open(&server.paths.db_path).unwrap();

        let media_id = MediaId::new();
        let media_file = server.paths.library_dir.join("demo video.mp4");
        spool_store::durable::write_atomic(&media_file, b"hello video").unwrap();
        store
            .insert_media(&sample_media(media_id, "Rust & Systems Talk", &media_file))
            .unwrap();
        store
            .upsert_transcript(&TranscriptRecord {
                media_id,
                language: "en".to_owned(),
                plain_text: "ownership borrowing lifetimes".to_owned(),
                segments: vec![],
                created_at_ms: now_ms(),
            })
            .unwrap();
        store
            .insert_clip(&ClipRecord {
                id: ClipId::new(),
                media_id,
                start_seconds: 5,
                end_seconds: 15,
                file_path: server
                    .paths
                    .library_dir
                    .join("clip.mp4")
                    .display()
                    .to_string(),
                created_at_ms: now_ms(),
            })
            .unwrap();
        store
            .record_event(
                EventKind::Trigger,
                None,
                Some(media_id),
                None,
                Some("test"),
                None,
                Some("ready"),
                now_ms(),
            )
            .unwrap();

        // List all
        let (status, body) = server.get("/v1/library?limit=20", None);
        assert_eq!(status, 200);
        let list: ApiLibraryResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(list.media.len(), 1);
        assert_eq!(list.summaries.len(), 1);
        assert!(list.summaries[0].has_transcript);
        assert_eq!(list.summaries[0].clip_count, 1);

        // Search via percent-encoded title query
        let (status, body) = server.get("/v1/library?q=Rust%20%26%20Systems", None);
        assert_eq!(status, 200);
        let search_title: ApiLibraryResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(search_title.media.len(), 1);

        // Search via FTS5 transcript query
        let (status, body) = server.get("/v1/library?q=borrowing+lifetimes", None);
        assert_eq!(status, 200);
        let search_fts: ApiLibraryResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(search_fts.media.len(), 1);
        assert_eq!(search_fts.transcript_hits.len(), 1);
        assert_eq!(search_fts.transcript_hits[0].media_id, media_id);
        assert!(search_fts.transcript_hits[0].snippet.contains("borrowing"));

        // Detail hit + miss
        let (status, body) = server.get(&format!("/v1/library/{media_id}"), None);
        assert_eq!(status, 200);
        let detail: ApiMediaDetailResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(detail.media.id, media_id);
        assert!(detail.transcript.is_some());
        assert_eq!(detail.clips.len(), 1);

        let (status, _body) = server.get(&format!("/v1/library/{}", MediaId::new()), None);
        assert_eq!(status, 404);

        // Events
        let (status, body) = server.get("/v1/events?after_seq=0&limit=50", None);
        assert_eq!(status, 200);
        let events: ApiEventsResponse = serde_json::from_slice(&body).unwrap();
        assert!(events.current_seq >= 1);
        assert!(!events.events.is_empty());
    }

    #[test]
    fn media_file_streams_and_rejects_traversal() {
        let server = TestServer::start(None);
        let store = SpoolStore::open(&server.paths.db_path).unwrap();

        let good_id = MediaId::new();
        let good_file = server.paths.library_dir.join("clip.mp4");
        let payload = b"mp4-content-bytes-12345";
        spool_store::durable::write_atomic(&good_file, payload).unwrap();
        store
            .insert_media(&sample_media(good_id, "Good", &good_file))
            .unwrap();

        let req = format!("GET /v1/media/{good_id}/file HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let (status, headers, body) = server.send_raw(req.as_bytes());
        assert_eq!(status, 200);
        assert_eq!(body, payload);
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "content-type" && v == "video/mp4")
        );

        let head_req = format!("HEAD /v1/media/{good_id}/file HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let (status, headers, body) = server.send_raw(head_req.as_bytes());
        assert_eq!(status, 200);
        assert!(body.is_empty());
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "content-length" && v == &payload.len().to_string())
        );

        // Escape outside library_dir must return 403.
        let outside_file = server.paths.data_dir.join("secret.txt");
        spool_store::durable::write_atomic(&outside_file, b"secret").unwrap();
        let bad_id = MediaId::new();
        store
            .insert_media(&sample_media(bad_id, "Escape", &outside_file))
            .unwrap();

        let (status, body) = server.get(&format!("/v1/media/{bad_id}/file"), None);
        assert_eq!(status, 403);
        let err: ApiErrorBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.code, "forbidden");
    }

    fn sample_job(id: JobId, url: &str, state: JobState, error: Option<&str>) -> JobRecord {
        let ts = now_ms();
        JobRecord {
            id,
            url: url.to_owned(),
            preset: Preset::Best,
            quality: None,
            output_format: None,
            cookies: BrowserCookies::None,
            state,
            source_agent: Some("test-agent".to_owned()),
            media_id: None,
            output_path: None,
            error: error.map(str::to_owned),
            title: None,
            uploader: None,
            duration_seconds: None,
            thumbnail_path: None,
            created_at_ms: ts,
            updated_at_ms: ts,
        }
    }

    #[test]
    fn queue_retry_transitions_failed_and_cancelled_and_rejects_other_states() {
        let server = TestServer::start(None);
        let store = SpoolStore::open(&server.paths.db_path).unwrap();

        let missing = JobId::new();
        let (status, _body) = server.post_json(&format!("/v1/queue/{missing}/retry"), "", None);
        assert_eq!(status, 404);

        let queued_id = JobId::new();
        store
            .insert_job(&sample_job(
                queued_id,
                "invalid://queued",
                JobState::Queued,
                None,
            ))
            .unwrap();
        let (status, body) = server.post_json(&format!("/v1/queue/{queued_id}/retry"), "", None);
        assert_eq!(status, 409);
        let err: ApiErrorBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.code, "conflict");

        let completed_id = JobId::new();
        store
            .insert_job(&sample_job(
                completed_id,
                "invalid://completed",
                JobState::Completed,
                None,
            ))
            .unwrap();
        let (status, _body) =
            server.post_json(&format!("/v1/queue/{completed_id}/retry"), "", None);
        assert_eq!(status, 409);

        let failed_id = JobId::new();
        store
            .insert_job(&sample_job(
                failed_id,
                "invalid://failed",
                JobState::Failed,
                Some("boom"),
            ))
            .unwrap();
        let (status, body) = server.post_json(&format!("/v1/queue/{failed_id}/retry"), "", None);
        assert_eq!(status, 202);
        let retried: ApiJobResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(retried.job.id, failed_id);
        assert_eq!(retried.job.state, JobState::Queued);
        assert_eq!(retried.job.error, None);

        let cancelled_id = JobId::new();
        store
            .insert_job(&sample_job(
                cancelled_id,
                "invalid://cancelled",
                JobState::Cancelled,
                None,
            ))
            .unwrap();
        let (status, body) = server.post_json(&format!("/v1/queue/{cancelled_id}/retry"), "", None);
        assert_eq!(status, 202);
        let retried: ApiJobResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(retried.job.id, cancelled_id);
        assert_eq!(retried.job.state, JobState::Queued);
    }

    #[test]
    fn queue_clear_removes_only_finished_jobs() {
        let server = TestServer::start(None);
        let store = SpoolStore::open(&server.paths.db_path).unwrap();

        let completed_id = JobId::new();
        let failed_id = JobId::new();
        let cancelled_id = JobId::new();
        let queued_id = JobId::new();
        let active_id = JobId::new();

        for (id, state) in [
            (completed_id, JobState::Completed),
            (failed_id, JobState::Failed),
            (cancelled_id, JobState::Cancelled),
            (queued_id, JobState::Queued),
            (active_id, JobState::Downloading),
        ] {
            store
                .insert_job(&sample_job(id, "invalid://job", state, None))
                .unwrap();
        }

        let (status, body) = server.post_json("/v1/queue/clear", "", None);
        assert_eq!(status, 200);
        let cleared: ApiClearQueueResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(cleared.cleared, 3);

        assert!(store.get_job(completed_id).unwrap().is_none());
        assert!(store.get_job(failed_id).unwrap().is_none());
        assert!(store.get_job(cancelled_id).unwrap().is_none());
        assert!(store.get_job(queued_id).unwrap().is_some());
        assert!(store.get_job(active_id).unwrap().is_some());
    }

    #[test]
    fn clip_file_streams_and_rejects_traversal_and_missing_head() {
        let server = TestServer::start(None);
        let store = SpoolStore::open(&server.paths.db_path).unwrap();

        let media_id = MediaId::new();
        let media_file = server.paths.library_dir.join("source.mp4");
        spool_store::durable::write_atomic(&media_file, b"source-bytes").unwrap();
        store
            .insert_media(&sample_media(media_id, "Source", &media_file))
            .unwrap();

        let good_clip_id = ClipId::new();
        let good_clip_file = server.paths.library_dir.join("segment.mp4");
        let clip_payload = b"clip-content-bytes-67890";
        spool_store::durable::write_atomic(&good_clip_file, clip_payload).unwrap();
        store
            .insert_clip(&ClipRecord {
                id: good_clip_id,
                media_id,
                start_seconds: 10,
                end_seconds: 20,
                file_path: good_clip_file.display().to_string(),
                created_at_ms: now_ms(),
            })
            .unwrap();

        let req = format!("GET /v1/clips/{good_clip_id}/file HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let (status, headers, body) = server.send_raw(req.as_bytes());
        assert_eq!(status, 200);
        assert_eq!(body, clip_payload);
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "content-type" && v == "video/mp4")
        );

        let head_req =
            format!("HEAD /v1/clips/{good_clip_id}/file HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let (status, headers, body) = server.send_raw(head_req.as_bytes());
        assert_eq!(status, 200);
        assert!(body.is_empty());
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "content-length" && v == &clip_payload.len().to_string())
        );

        // Escape outside library_dir must return 403.
        let outside_clip_file = server.paths.data_dir.join("escape-clip.mp4");
        spool_store::durable::write_atomic(&outside_clip_file, b"secret").unwrap();
        let bad_clip_id = ClipId::new();
        store
            .insert_clip(&ClipRecord {
                id: bad_clip_id,
                media_id,
                start_seconds: 0,
                end_seconds: 5,
                file_path: outside_clip_file.display().to_string(),
                created_at_ms: now_ms(),
            })
            .unwrap();

        let (status, body) = server.get(&format!("/v1/clips/{bad_clip_id}/file"), None);
        assert_eq!(status, 403);
        let err: ApiErrorBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.code, "forbidden");

        // HEAD on missing clip returns bodyless 404.
        let missing_clip_id = ClipId::new();
        let missing_head =
            format!("HEAD /v1/clips/{missing_clip_id}/file HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let (status, _headers, body) = server.send_raw(missing_head.as_bytes());
        assert_eq!(status, 404);
        assert!(body.is_empty());

        // Invalid UUID returns 400.
        let (status, _body) = server.get("/v1/clips/not-a-uuid/file", None);
        assert_eq!(status, 400);
    }

    #[test]
    fn oversized_body_chunked_and_missing_content_length_rejected() {
        let server = TestServer::start(None);

        let too_large = format!(
            "POST /v1/probe HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        let (status, body) = server.send_raw(too_large.as_bytes()).pipe_status_body();
        assert_eq!(status, 413);
        let err: ApiErrorBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.code, "payload_too_large");

        let no_len = "POST /v1/probe HTTP/1.1\r\nHost: localhost\r\n\r\n{}";
        let (status, _body) = server.send_raw(no_len.as_bytes()).pipe_status_body();
        assert_eq!(status, 411);

        let chunked = "POST /v1/probe HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        let (status, _body) = server.send_raw(chunked.as_bytes()).pipe_status_body();
        assert_eq!(status, 400);
    }

    #[test]
    fn media_thumbnail_streams_caches_and_rejects_traversal() {
        let server = TestServer::start(None);
        let store = SpoolStore::open(&server.paths.db_path).unwrap();

        let thumbs_dir = server.paths.data_dir.join("thumbnails");
        fs::create_dir_all(&thumbs_dir).unwrap();
        let jpeg_path = thumbs_dir.join("thumb.img");
        let jpeg_bytes = [
            0xFF_u8, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F',
        ];
        spool_store::durable::write_atomic(&jpeg_path, &jpeg_bytes).unwrap();

        let media_file = server.paths.library_dir.join("video.mp4");
        spool_store::durable::write_atomic(&media_file, b"video").unwrap();
        let media_id = MediaId::new();
        let mut media = sample_media(media_id, "ThumbVideo", &media_file);
        media.thumbnail_path = Some(jpeg_path.display().to_string());
        store.insert_media(&media).unwrap();

        let req = format!("GET /v1/media/{media_id}/thumbnail HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let (status, headers, body) = server.send_raw(req.as_bytes());
        assert_eq!(status, 200);
        assert_eq!(body, jpeg_bytes);
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "content-type" && v == "image/jpeg")
        );
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "cache-control" && v == "private, max-age=3600")
        );
        let etag = headers
            .iter()
            .find(|(k, _)| k == "etag")
            .map(|(_, v)| v.clone())
            .unwrap();

        // Matching If-None-Match returns bodyless 304.
        let cond_req = format!(
            "GET /v1/media/{media_id}/thumbnail HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: {etag}\r\n\r\n"
        );
        let (status, _headers, body) = server.send_raw(cond_req.as_bytes());
        assert_eq!(status, 304);
        assert!(body.is_empty());

        // HEAD returns headers with empty body.
        let head_req =
            format!("HEAD /v1/media/{media_id}/thumbnail HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let (status, headers, body) = server.send_raw(head_req.as_bytes());
        assert_eq!(status, 200);
        assert!(body.is_empty());
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "content-type" && v == "image/jpeg")
        );
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "content-length" && v == &jpeg_bytes.len().to_string())
        );

        // Escape outside thumbnail/library dirs must return 403.
        let outside_thumb = server.paths.data_dir.join("secret.jpg");
        spool_store::durable::write_atomic(&outside_thumb, &jpeg_bytes).unwrap();
        let bad_media_id = MediaId::new();
        let mut bad_media = sample_media(bad_media_id, "BadThumb", &media_file);
        bad_media.thumbnail_path = Some(outside_thumb.display().to_string());
        store.insert_media(&bad_media).unwrap();

        let (status, body) = server.get(&format!("/v1/media/{bad_media_id}/thumbnail"), None);
        assert_eq!(status, 403);
        let err: ApiErrorBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.code, "forbidden");

        // Queue thumbnail endpoint serves valid thumbnails from data_dir/thumbs too.
        let real_thumbs_dir = server.paths.data_dir.join("thumbs");
        fs::create_dir_all(&real_thumbs_dir).unwrap();
        let job_thumb = real_thumbs_dir.join("job.img");
        let png_bytes = [
            0x89_u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00,
        ];
        spool_store::durable::write_atomic(&job_thumb, &png_bytes).unwrap();
        let job_id = JobId::new();
        let mut job = sample_job(job_id, "https://example.com/v", JobState::Completed, None);
        job.thumbnail_path = Some(job_thumb.display().to_string());
        store.insert_job(&job).unwrap();

        let qreq = format!("GET /v1/queue/{job_id}/thumbnail HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let (status, headers, body) = server.send_raw(qreq.as_bytes());
        assert_eq!(status, 200);
        assert_eq!(body, png_bytes);
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "content-type" && v == "image/png")
        );
    }

    #[test]
    fn delete_library_and_clip_remove_contained_files_only() {
        let server = TestServer::start(None);
        let store = SpoolStore::open(&server.paths.db_path).unwrap();

        // Missing IDs return 404.
        let (status, _body) = server.delete(&format!("/v1/library/{}", MediaId::new()), None);
        assert_eq!(status, 404);
        let (status, _body) = server.delete(&format!("/v1/clips/{}", ClipId::new()), None);
        assert_eq!(status, 404);

        // Contained media + contained clip + outside clip + contained thumbnail.
        let media_file = server.paths.library_dir.join("delete-me.mp4");
        let contained_clip = server.paths.library_dir.join("delete-clip.mp4");
        let outside_clip = server.paths.data_dir.join("keep-outside.mp4");
        let thumbs_dir = server.paths.data_dir.join("thumbnails");
        fs::create_dir_all(&thumbs_dir).unwrap();
        let thumb_file = thumbs_dir.join("delete-thumb.jpg");

        spool_store::durable::write_atomic(&media_file, b"media").unwrap();
        spool_store::durable::write_atomic(&contained_clip, b"clip").unwrap();
        spool_store::durable::write_atomic(&outside_clip, b"outside").unwrap();
        spool_store::durable::write_atomic(&thumb_file, b"thumb").unwrap();

        let media_id = MediaId::new();
        let mut media = sample_media(media_id, "DeleteMe", &media_file);
        media.thumbnail_path = Some(thumb_file.display().to_string());
        store.insert_media(&media).unwrap();

        let clip_in_id = ClipId::new();
        store
            .insert_clip(&ClipRecord {
                id: clip_in_id,
                media_id,
                start_seconds: 0,
                end_seconds: 5,
                file_path: contained_clip.display().to_string(),
                created_at_ms: now_ms(),
            })
            .unwrap();
        let clip_out_id = ClipId::new();
        store
            .insert_clip(&ClipRecord {
                id: clip_out_id,
                media_id,
                start_seconds: 6,
                end_seconds: 10,
                file_path: outside_clip.display().to_string(),
                created_at_ms: now_ms(),
            })
            .unwrap();

        // DELETE /v1/clips/{id} deletes DB row and contained file.
        let (status, body) = server.delete(&format!("/v1/clips/{clip_in_id}"), None);
        assert_eq!(status, 200);
        let del_clip: ApiDeleteResponse = serde_json::from_slice(&body).unwrap();
        assert!(del_clip.ok && del_clip.deleted);
        assert!(store.get_clip(clip_in_id).unwrap().is_none());
        assert!(!contained_clip.exists());

        // DELETE /v1/library/{id} deletes DB row, contained media & thumb, preserves outside clip.
        let (status, body) = server.delete(&format!("/v1/library/{media_id}"), None);
        assert_eq!(status, 200);
        let del_media: ApiDeleteResponse = serde_json::from_slice(&body).unwrap();
        assert!(del_media.ok && del_media.deleted);
        assert!(store.get_media(media_id).unwrap().is_none());
        assert!(!media_file.exists());
        assert!(!thumb_file.exists());
        assert!(outside_clip.exists());
    }

    #[test]
    fn delete_shared_clip_keeps_file_until_last_reference_is_removed() {
        let server = TestServer::start(None);
        let store = SpoolStore::open(&server.paths.db_path).unwrap();

        let media_file = server.paths.library_dir.join("shared-owner.mp4");
        let shared_clip = server.paths.library_dir.join("shared-clip.mp4");
        spool_store::durable::write_atomic(&media_file, b"media").unwrap();
        spool_store::durable::write_atomic(&shared_clip, b"clip").unwrap();

        let media_id = MediaId::new();
        store
            .insert_media(&sample_media(media_id, "SharedOwner", &media_file))
            .unwrap();

        let clip_a_id = ClipId::new();
        let clip_b_id = ClipId::new();
        for (id, start, end) in [(clip_a_id, 0, 5), (clip_b_id, 6, 11)] {
            store
                .insert_clip(&ClipRecord {
                    id,
                    media_id,
                    start_seconds: start,
                    end_seconds: end,
                    file_path: shared_clip.display().to_string(),
                    created_at_ms: now_ms(),
                })
                .unwrap();
        }

        // Deleting the first clip must keep the shared on-disk file intact.
        let (status, body) = server.delete(&format!("/v1/clips/{clip_a_id}"), None);
        assert_eq!(status, 200);
        let del_a: ApiDeleteResponse = serde_json::from_slice(&body).unwrap();
        assert!(del_a.ok && del_a.deleted);
        assert!(shared_clip.exists());

        // Deleting the second clip removes the last reference and unlinks the file.
        let (status, body) = server.delete(&format!("/v1/clips/{clip_b_id}"), None);
        assert_eq!(status, 200);
        let del_b: ApiDeleteResponse = serde_json::from_slice(&body).unwrap();
        assert!(del_b.ok && del_b.deleted);
        assert!(!shared_clip.exists());
    }

    #[test]
    fn find_matching_timestamp_uses_word_boundaries_and_bracketed_snippet_terms() {
        let segments = vec![
            TranscriptSegment {
                start_ms: 1_000,
                end_ms: 2_000,
                text: "Let us start with the basics".to_owned(),
            },
            TranscriptSegment {
                start_ms: 12_500,
                end_ms: 14_000,
                text: "The art of memory layout".to_owned(),
            },
            TranscriptSegment {
                start_ms: 25_000,
                end_ms: 27_000,
                text: "Arena allocators eliminate fragmentation".to_owned(),
            },
        ];

        // "art" must NOT match "start", and must match standalone "art".
        assert_eq!(
            find_matching_timestamp_ms(&segments, "art", "...The [art] of memory..."),
            Some(12_500)
        );
        assert_eq!(
            find_matching_timestamp_ms(&segments[..1], "art", "Let us start with the basics"),
            None
        );

        // Bracketed snippet terms extract cleanly even when query uses prefix syntax.
        assert_eq!(
            find_matching_timestamp_ms(&segments, "allocat*", "...Arena [allocators] eliminate..."),
            Some(25_000)
        );

        // Unbracketed unrelated context words must not guess a segment.
        assert_eq!(
            find_matching_timestamp_ms(&segments, "nonexistent", "...basics of memory..."),
            None
        );
    }

    #[test]
    fn queue_retry_preserves_auto_transcribe_flag() {
        let queue = QueueCoordinator::new();
        let failed_job = JobId::new();
        queue.enqueue_with_options(failed_job, true).unwrap();

        // Simulate popping the job and failing it (ActiveJobGuard drops -> finish_active).
        let (popped, _cancel) = queue.pop_next().unwrap();
        assert_eq!(popped, failed_job);
        queue.finish_active(failed_job);

        // Retrying preserves the auto_transcribe flag.
        queue.enqueue(failed_job).unwrap();
        let (retried, _cancel) = queue.pop_next().unwrap();
        assert_eq!(retried, failed_job);
        assert!(queue.take_auto_transcribe(failed_job));
        assert!(!queue.take_auto_transcribe(failed_job));

        // Cancelling a pending job also preserves the flag until retry completes.
        let cancelled_job = JobId::new();
        queue.enqueue_with_options(cancelled_job, true).unwrap();
        assert!(matches!(
            queue.request_cancel(cancelled_job),
            CancelTarget::RemovedPending
        ));
        queue.enqueue(cancelled_job).unwrap();
        let (retried_cancel, _cancel) = queue.pop_next().unwrap();
        assert_eq!(retried_cancel, cancelled_job);
        assert!(queue.take_auto_transcribe(cancelled_job));
        queue.finish_active(cancelled_job);

        // Shutdown clears remaining flags.
        let shutdown_job = JobId::new();
        queue.enqueue_with_options(shutdown_job, true).unwrap();
        let drained = queue.cancel_all_and_wake();
        assert_eq!(drained, vec![shutdown_job]);
        assert!(!queue.take_auto_transcribe(shutdown_job));
    }

    #[test]
    fn library_search_returns_transcript_hits_with_timestamps() {
        let server = TestServer::start(None);
        let store = SpoolStore::open(&server.paths.db_path).unwrap();

        let media_id = MediaId::new();
        let media_file = server.paths.library_dir.join("talk.mp4");
        spool_store::durable::write_atomic(&media_file, b"talk").unwrap();
        store
            .insert_media(&sample_media(media_id, "Systems Talk", &media_file))
            .unwrap();
        store
            .upsert_transcript(&TranscriptRecord {
                media_id,
                language: "en".to_owned(),
                plain_text: "intro remarks then zero copy parsing".to_owned(),
                segments: vec![
                    TranscriptSegment {
                        start_ms: 0,
                        end_ms: 4_000,
                        text: "intro remarks".to_owned(),
                    },
                    TranscriptSegment {
                        start_ms: 42_500,
                        end_ms: 47_000,
                        text: "then zero copy parsing".to_owned(),
                    },
                ],
                created_at_ms: now_ms(),
            })
            .unwrap();

        let (status, body) = server.get("/v1/library?q=zero+copy", None);
        assert_eq!(status, 200);
        let resp: ApiLibraryResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(resp.transcript_hits.len(), 1);
        assert_eq!(resp.transcript_hits[0].media_id, media_id);
        assert_eq!(resp.transcript_hits[0].timestamp_ms, Some(42_500));
        assert!(resp.transcript_hits[0].snippet.contains("zero"));

        // Absent query yields empty transcript_hits.
        let (status, body) = server.get("/v1/library", None);
        assert_eq!(status, 200);
        let resp: ApiLibraryResponse = serde_json::from_slice(&body).unwrap();
        assert!(resp.transcript_hits.is_empty());
    }

    #[test]
    fn grab_accepts_optional_auto_transcribe_field() {
        let server = TestServer::start(None);
        // Backwards compatible when omitted (still validates URL).
        let (status, _body) = server.post_json("/v1/grab", r#"{"url":"file:///etc/passwd"}"#, None);
        assert_eq!(status, 400);

        // Parses cleanly with auto_transcribe: true.
        let (status, body) = server.post_json(
            "/v1/grab",
            r#"{"url":"file:///etc/passwd","auto_transcribe":true}"#,
            None,
        );
        assert_eq!(status, 400);
        let err: ApiErrorBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.code, "bad_request");

        // Enqueuing a valid URL with auto_transcribe records the flag in QueueCoordinator.
        let queue = QueueCoordinator::new();
        let job_id = JobId::new();
        queue.enqueue_with_options(job_id, true).unwrap();
        assert!(queue.take_auto_transcribe(job_id));
        assert!(!queue.take_auto_transcribe(job_id));

        let playlist_req: ApiPlaylistGrabRequest = serde_json::from_str(
            r#"{"url":"https://example.com/playlist","limit":15,"auto_transcribe":true}"#,
        )
        .unwrap();
        assert_eq!(playlist_req.limit, Some(15));
        assert!(playlist_req.auto_transcribe);
    }

    #[test]
    fn resolve_job_cookies_respects_explicit_none_setting() {
        let dir = tempfile::tempdir().unwrap();
        let store = SpoolStore::open(dir.path().join("spool.sqlite")).unwrap();

        // When ui.cookies is absent, legacy job.cookies still falls back with Always policy.
        let (src, policy, _) = resolve_job_cookies(&store, dir.path(), BrowserCookies::Firefox);
        assert_eq!(
            src,
            spool_protocol::CookieSource::from_browser(BrowserCookies::Firefox, None)
        );
        assert_eq!(policy, spool_protocol::CookiePolicy::Always);

        // When ui.cookies is explicitly "none" (e.g. after `spool cookies clear`),
        // job.cookies must NOT be reactivated.
        store
            .set_setting(crate::ops::SETTING_UI_COOKIES, "none", now_ms())
            .unwrap();
        let (src, policy, _) = resolve_job_cookies(&store, dir.path(), BrowserCookies::Firefox);
        assert_eq!(src, spool_protocol::CookieSource::None);
        assert_eq!(policy, spool_protocol::CookiePolicy::Auto);

        // Explicit saved browser overrides job.cookies as well.
        store
            .set_setting(crate::ops::SETTING_UI_COOKIES, "brave", now_ms())
            .unwrap();
        store
            .set_setting(crate::ops::SETTING_UI_COOKIE_POLICY, "always", now_ms())
            .unwrap();
        let (src, policy, _) = resolve_job_cookies(&store, dir.path(), BrowserCookies::Firefox);
        assert_eq!(
            src,
            spool_protocol::CookieSource::from_browser(BrowserCookies::Brave, None)
        );
        assert_eq!(policy, spool_protocol::CookiePolicy::Always);
    }

    #[test]
    fn media_and_clip_byte_range_requests_work() {
        let server = TestServer::start(None);
        let store = SpoolStore::open(&server.paths.db_path).unwrap();

        let media_id = MediaId::new();
        let media_file = server.paths.library_dir.join("range.mp4");
        let payload = b"0123456789";
        spool_store::durable::write_atomic(&media_file, payload).unwrap();
        store
            .insert_media(&sample_media(media_id, "Range", &media_file))
            .unwrap();

        let clip_id = ClipId::new();
        store
            .insert_clip(&ClipRecord {
                id: clip_id,
                media_id,
                start_seconds: 0,
                end_seconds: 5,
                file_path: media_file.display().to_string(),
                created_at_ms: now_ms(),
            })
            .unwrap();

        let header_val = |headers: &[(String, String)], key: &str| -> Option<String> {
            headers
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
        };

        // Normal 200 includes Accept-Ranges: bytes.
        let req = format!("GET /v1/media/{media_id}/file HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let (status, headers, body) = server.send_raw(req.as_bytes());
        assert_eq!(status, 200);
        assert_eq!(body, payload);
        assert_eq!(
            header_val(&headers, "accept-ranges").as_deref(),
            Some("bytes")
        );

        // Explicit start-end range.
        let req = format!(
            "GET /v1/media/{media_id}/file HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-3\r\n\r\n"
        );
        let (status, headers, body) = server.send_raw(req.as_bytes());
        assert_eq!(status, 206);
        assert_eq!(body, b"0123");
        assert_eq!(
            header_val(&headers, "accept-ranges").as_deref(),
            Some("bytes")
        );
        assert_eq!(
            header_val(&headers, "content-range").as_deref(),
            Some("bytes 0-3/10")
        );
        assert_eq!(header_val(&headers, "content-length").as_deref(), Some("4"));

        // Case-insensitive unit + clamped end.
        let req = format!(
            "GET /v1/clips/{clip_id}/file HTTP/1.1\r\nHost: localhost\r\nRange: BYTES=7-999\r\n\r\n"
        );
        let (status, headers, body) = server.send_raw(req.as_bytes());
        assert_eq!(status, 206);
        assert_eq!(body, b"789");
        assert_eq!(
            header_val(&headers, "content-range").as_deref(),
            Some("bytes 7-9/10")
        );

        // Open-ended range bytes=5-.
        let req = format!(
            "GET /v1/media/{media_id}/file HTTP/1.1\r\nHost: localhost\r\nRange: bytes=5-\r\n\r\n"
        );
        let (status, headers, body) = server.send_raw(req.as_bytes());
        assert_eq!(status, 206);
        assert_eq!(body, b"56789");
        assert_eq!(
            header_val(&headers, "content-range").as_deref(),
            Some("bytes 5-9/10")
        );

        // Suffix range bytes=-4.
        let req = format!(
            "GET /v1/media/{media_id}/file HTTP/1.1\r\nHost: localhost\r\nRange: bytes=-4\r\n\r\n"
        );
        let (status, headers, body) = server.send_raw(req.as_bytes());
        assert_eq!(status, 206);
        assert_eq!(body, b"6789");
        assert_eq!(
            header_val(&headers, "content-range").as_deref(),
            Some("bytes 6-9/10")
        );

        // HEAD with Range returns 206 headers and empty body.
        let req = format!(
            "HEAD /v1/media/{media_id}/file HTTP/1.1\r\nHost: localhost\r\nRange: bytes=2-5\r\n\r\n"
        );
        let (status, headers, body) = server.send_raw(req.as_bytes());
        assert_eq!(status, 206);
        assert!(body.is_empty());
        assert_eq!(
            header_val(&headers, "content-range").as_deref(),
            Some("bytes 2-5/10")
        );
        assert_eq!(header_val(&headers, "content-length").as_deref(), Some("4"));

        // Unsatisfiable ranges return 416 with Accept-Ranges: bytes and Content-Range: bytes */10.
        for bad_range in ["bytes=999-1000", "bytes=10-", "bytes=5-2", "bytes=-0"] {
            let req = format!(
                "GET /v1/media/{media_id}/file HTTP/1.1\r\nHost: localhost\r\nRange: {bad_range}\r\n\r\n"
            );
            let (status, headers, body) = server.send_raw(req.as_bytes());
            assert_eq!(status, 416, "expected 416 for {bad_range}");
            assert_eq!(
                header_val(&headers, "accept-ranges").as_deref(),
                Some("bytes")
            );
            assert_eq!(
                header_val(&headers, "content-range").as_deref(),
                Some("bytes */10")
            );
            let err: ApiErrorBody = serde_json::from_slice(&body).unwrap();
            assert_eq!(err.code, "range_not_satisfiable");
        }

        // HEAD with unsatisfiable range returns bodyless 416.
        let req = format!(
            "HEAD /v1/media/{media_id}/file HTTP/1.1\r\nHost: localhost\r\nRange: bytes=999-1000\r\n\r\n"
        );
        let (status, headers, body) = server.send_raw(req.as_bytes());
        assert_eq!(status, 416);
        assert!(body.is_empty());
        assert_eq!(
            header_val(&headers, "accept-ranges").as_deref(),
            Some("bytes")
        );
        assert_eq!(
            header_val(&headers, "content-range").as_deref(),
            Some("bytes */10")
        );

        // Multi-range and non-bytes unit fall back cleanly to 200 OK.
        for fallback_range in ["bytes=0-1, 3-4", "items=0-3"] {
            let req = format!(
                "GET /v1/media/{media_id}/file HTTP/1.1\r\nHost: localhost\r\nRange: {fallback_range}\r\n\r\n"
            );
            let (status, headers, body) = server.send_raw(req.as_bytes());
            assert_eq!(status, 200, "expected 200 fallback for {fallback_range}");
            assert_eq!(body, payload);
            assert_eq!(
                header_val(&headers, "accept-ranges").as_deref(),
                Some("bytes")
            );
        }

        // Empty file returns 416 for any valid bytes range.
        let empty_id = MediaId::new();
        let empty_file = server.paths.library_dir.join("empty.mp4");
        spool_store::durable::write_atomic(&empty_file, b"").unwrap();
        store
            .insert_media(&sample_media(empty_id, "Empty", &empty_file))
            .unwrap();
        let req = format!(
            "GET /v1/media/{empty_id}/file HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-0\r\n\r\n"
        );
        let (status, headers, _body) = server.send_raw(req.as_bytes());
        assert_eq!(status, 416);
        assert_eq!(
            header_val(&headers, "accept-ranges").as_deref(),
            Some("bytes")
        );
        assert_eq!(
            header_val(&headers, "content-range").as_deref(),
            Some("bytes */0")
        );
    }

    #[test]
    fn cookies_endpoints_import_status_clear_and_reject_invalid_or_unauth_remote() {
        let server = TestServer::start(None);

        // Initial state is unconfigured.
        let (status, body) = server.get("/v1/cookies", None);
        assert_eq!(status, 200);
        let resp: ApiCookieStatusResponse = serde_json::from_slice(&body).unwrap();
        assert!(!resp.configured);
        assert!(!resp.valid);

        // Empty/whitespace cookies_txt returns 400.
        let (status, body) =
            server.post_json("/v1/cookies/import", r#"{"cookies_txt":"   \n\t "}"#, None);
        assert_eq!(status, 400);
        let err: ApiErrorBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.code, "bad_request");

        // Invalid Netscape format returns 400 and leaves no staged temp file.
        let (status, _body) = server.post_json(
            "/v1/cookies/import",
            r#"{"cookies_txt":"not a netscape cookie file"}"#,
            None,
        );
        assert_eq!(status, 400);
        let staged_after_err: Vec<_> = fs::read_dir(&server.paths.data_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".cookies-import-")
            })
            .collect();
        assert!(staged_after_err.is_empty());

        // Valid Netscape cookies.txt imports cleanly without leaking secret values.
        let secret_value = "super-secret-session-cookie-xyz-987";
        let cookies_txt = format!(
            "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t1999999999\tSAPISID\t{secret_value}\n"
        );
        let req_json = serde_json::to_string(&ApiCookieImportRequest { cookies_txt }).unwrap();
        let (status, body) = server.post_json("/v1/cookies/import", &req_json, None);
        assert_eq!(status, 200);
        let raw_body = std::str::from_utf8(&body).unwrap();
        assert!(!raw_body.contains(secret_value));
        assert!(!raw_body.contains("SAPISID"));
        let imported: ApiCookieStatusResponse = serde_json::from_slice(&body).unwrap();
        assert!(imported.configured);
        assert!(imported.valid);

        let staged_after_ok: Vec<_> = fs::read_dir(&server.paths.data_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".cookies-import-")
            })
            .collect();
        assert!(staged_after_ok.is_empty());

        // GET /v1/cookies reflects configured status without leaking cookie values.
        let (status, body) = server.get("/v1/cookies", None);
        assert_eq!(status, 200);
        let raw_body = std::str::from_utf8(&body).unwrap();
        assert!(!raw_body.contains(secret_value));
        let fetched: ApiCookieStatusResponse = serde_json::from_slice(&body).unwrap();
        assert!(fetched.configured);
        assert!(fetched.valid);

        // DELETE /v1/cookies clears configuration and managed file.
        let (status, body) = server.delete("/v1/cookies", None);
        assert_eq!(status, 200);
        let cleared: ApiCookieStatusResponse = serde_json::from_slice(&body).unwrap();
        assert!(!cleared.configured);
        assert!(!cleared.valid);
        assert!(!server.paths.data_dir.join("cookies.txt").exists());

        // Oversized import body (> 1 MiB) is rejected with 413.
        let oversized = format!(
            "POST /v1/cookies/import HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        let (status, _body) = server.send_raw(oversized.as_bytes()).pipe_status_body();
        assert_eq!(status, 413);

        // Non-loopback unauthenticated POST /v1/cookies/import and DELETE /v1/cookies return 403.
        let remote_peer: SocketAddr = "192.168.1.42:54321".parse().unwrap();
        let unauth_state = SharedState {
            paths: server.paths.clone(),
            local_addr: server.handle.local_addr(),
            source_agent: "test-agent".to_owned(),
            token: None,
            tools_ready: Arc::new(AtomicBool::new(true)),
            in_flight: AtomicUsize::new(0),
            shutdown: Arc::new(AtomicBool::new(false)),
            queue: Arc::new(QueueCoordinator::new()),
            cookies_lock: Mutex::new(()),
            yt_dlp_update_lock: Mutex::new(()),
            auto_update_enabled: false,
            auto_update_wake: Arc::new((Mutex::new(false), Condvar::new())),
        };
        let sink = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(sink.local_addr().unwrap()).unwrap();
        let (mut server_stream, _) = sink.accept().unwrap();

        let import_req = ParsedRequest {
            method: "POST".to_owned(),
            path: "/v1/cookies/import".to_owned(),
            query: String::new(),
            if_none_match: None,
            range: None,
            body: br##"{"cookies_txt":"# Netscape HTTP Cookie File\n"}"##.to_vec(),
        };
        let err = route_request(&mut server_stream, &import_req, remote_peer, &unauth_state)
            .expect_err("non-loopback unauthenticated import must fail");
        assert_eq!(err.status, 403);
        assert_eq!(err.code, "forbidden");

        let delete_req = ParsedRequest {
            method: "DELETE".to_owned(),
            path: "/v1/cookies".to_owned(),
            query: String::new(),
            if_none_match: None,
            range: None,
            body: Vec::new(),
        };
        let err = route_request(&mut server_stream, &delete_req, remote_peer, &unauth_state)
            .expect_err("non-loopback unauthenticated delete must fail");
        assert_eq!(err.status, 403);
        assert_eq!(err.code, "forbidden");
        drop(client);
    }

    #[test]
    fn periodic_and_failure_auto_update_policies_enforce_cooldowns_and_idle_guard() {
        let now = 10_000_000_000_i64;

        // Fresh install with no prior updates and no active jobs is eligible.
        assert!(should_run_periodic_ytdlp_update(now, None, None, 0));
        // Never swap yt-dlp while downloads are active.
        assert!(!should_run_periodic_ytdlp_update(now, None, None, 1));
        // Respect 24h freshness interval after a successful update.
        assert!(!should_run_periodic_ytdlp_update(
            now,
            Some(now - AUTO_UPDATE_INTERVAL_MS + 1_000),
            None,
            0
        ));
        assert!(should_run_periodic_ytdlp_update(
            now,
            Some(now - AUTO_UPDATE_INTERVAL_MS),
            None,
            0
        ));
        // Respect 1h backoff after a failed update attempt.
        assert!(!should_run_periodic_ytdlp_update(
            now,
            None,
            Some(now - AUTO_UPDATE_RETRY_BACKOFF_MS + 1_000),
            0
        ));
        assert!(should_run_periodic_ytdlp_update(
            now,
            None,
            Some(now - AUTO_UPDATE_RETRY_BACKOFF_MS),
            0
        ));

        // Failure auto-update triggers for stale/403 errors outside the 15m cooldown.
        assert!(should_auto_update_after_failure(
            now,
            None,
            "ERROR: unable to download video data: HTTP Error 403: Forbidden"
        ));
        assert!(!should_auto_update_after_failure(
            now,
            Some(now - AUTO_UPDATE_FAILURE_COOLDOWN_MS + 1_000),
            "ERROR: unable to download video data: HTTP Error 403: Forbidden"
        ));
        assert!(should_auto_update_after_failure(
            now,
            Some(now - AUTO_UPDATE_FAILURE_COOLDOWN_MS),
            "ERROR: [youtube] xyz: nsig extraction failed"
        ));
        // Never trigger on DNS/offline or deleted videos.
        assert!(!should_auto_update_after_failure(
            now,
            None,
            "ERROR: <urlopen error [Errno 7] No address associated with hostname>"
        ));
        assert!(!should_auto_update_after_failure(
            now,
            None,
            "ERROR: [youtube] xyz: Private video"
        ));
    }

    #[test]
    fn auto_update_setting_defaults_enabled_and_honours_opt_out() {
        let store = SpoolStore::open_in_memory().unwrap();
        assert!(is_auto_update_setting_enabled(&store));

        store
            .set_setting(SETTING_YTDLP_AUTO_UPDATE, "false", 1)
            .unwrap();
        assert!(!is_auto_update_setting_enabled(&store));

        store
            .set_setting(SETTING_YTDLP_AUTO_UPDATE, "0", 2)
            .unwrap();
        assert!(!is_auto_update_setting_enabled(&store));

        store
            .set_setting(SETTING_YTDLP_AUTO_UPDATE, "true", 3)
            .unwrap();
        assert!(is_auto_update_setting_enabled(&store));
    }

    #[test]
    fn auto_update_thread_shuts_down_promptly_on_server_stop() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("data");
        let library_dir = temp.path().join("library");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&library_dir).unwrap();
        let paths = SpoolPaths {
            db_path: data_dir.join("spool.sqlite"),
            data_dir,
            library_dir,
        };
        let handle = start_server(
            paths,
            Some("test-agent".to_owned()),
            &ServeConfig {
                bind: "127.0.0.1:0".parse().unwrap(),
                token: None,
                allow_remote: false,
                max_workers: 1,
                auto_update_yt_dlp: true,
            },
        )
        .unwrap();
        let started = now_instant();
        handle.stop();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "auto-update thread should wake immediately on shutdown, not block for initial delay"
        );
    }

    trait StatusBodyExt {
        fn pipe_status_body(self) -> (u16, Vec<u8>);
    }

    impl StatusBodyExt for (u16, Vec<(String, String)>, Vec<u8>) {
        fn pipe_status_body(self) -> (u16, Vec<u8>) {
            (self.0, self.2)
        }
    }
}
