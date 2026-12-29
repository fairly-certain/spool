#![expect(
    clippy::redundant_pub_crate,
    reason = "workspace enables unreachable_pub, so private library modules use pub(crate)"
)]

//! Rune-free background backend for Spool Desktop.
//!
//! Owns the coordinator thread, bounded download worker pool, reactive hook runner,
//! local `0600` Unix notification socket (`spool.sock`), persisted UI settings, and
//! generic thumbnail metadata caching. Host UI crates inject a [`WakeFn`], a [`LogFn`],
//! and a [`ThumbDecoder`].

mod cookies;
mod coordinator;
mod downloads;
mod hooks;
mod ipc;
mod media;
#[cfg(test)]
mod tests;
mod thumbs;

use std::collections::{HashMap, HashSet};
use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use spool_protocol::{
    AppearanceMode, BrowserCookies, ClipRecord, CookieAccessState, CookieHealthReport,
    CookiePolicy, CookieSource, EventKind, HookId, HookRecord, JobId, JobRecord, JobState, MediaId,
    MediaRecord, MediaSummaryMeta, OutputFormat, Preset, ProgressEvent, SpoolEvent, SubscriptionId,
    SubscriptionRecord, ToolStatus, TranscriptRecord, VideoQuality,
};
use spool_store::{SpoolStore, StoreError};

use crate::coordinator::run_worker;
use crate::downloads::{
    CancelMap, MAX_CONCURRENT_DOWNLOADS, STOP_CANCEL, STOP_PAUSE, SharedFfmpegPath,
    SharedJsRuntime, SharedYtDlpPath, StopModeMap, WorkerWork, run_download_worker, set_stop_state,
};
use crate::hooks::{HookQueueItem, run_hook_worker};
use crate::ipc::{EventPushHub, run_notify_socket, wake_notify_socket};

pub use crate::thumbs::{ThumbCache, ThumbDecoder};

const HOOK_CHANNEL_CAPACITY: usize = 64;

pub const SETTING_COOKIES: &str = "ui.cookies";
pub const SETTING_COOKIE_PROFILE: &str = "ui.cookie_profile";
pub const SETTING_COOKIE_FILE: &str = "ui.cookie_file";
pub const SETTING_COOKIE_POLICY: &str = "ui.cookie_policy";
pub const SETTING_COOKIE_AUTH_DOMAINS: &str = "ui.cookie_auth_domains";
pub const SETTING_QUALITY: &str = "ui.quality";
pub const SETTING_FORMAT: &str = "ui.format";
pub const SETTING_APPEARANCE: &str = "ui.appearance";
pub const SETTING_TRANSCRIBER: &str = "ui.transcriber";

/// Host-supplied wake callback invoked after backend events are queued for the UI thread.
pub type WakeFn = Arc<dyn Fn() + Send + Sync>;

/// Host-supplied diagnostic logger callback keeping this library crate stderr-free.
pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

pub(crate) type SharedWaker = Arc<std::sync::Mutex<Option<WakeFn>>>;
pub(crate) type SharedLog = LogFn;
pub(crate) type SharedTranscriber = Arc<RwLock<LocalTranscriber>>;

/// Local audio transcription fallback engine configured in Tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LocalTranscriber {
    #[default]
    Off,
    Hex,
    WhisperKit,
}

impl LocalTranscriber {
    pub const ALL: [Self; 3] = [Self::Off, Self::Hex, Self::WhisperKit];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Hex => "hex",
            Self::WhisperKit => "whisperkit",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Captions only",
            Self::Hex => "Hex (local)",
            Self::WhisperKit => "WhisperKit (local)",
        }
    }

    #[must_use]
    pub const fn spec(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Hex => Some("hex"),
            Self::WhisperKit => Some("whisperkit"),
        }
    }

    #[must_use]
    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hex" => Self::Hex,
            "whisperkit" | "whisperkit-cli" => Self::WhisperKit,
            _ => Self::Off,
        }
    }
}

/// Resolved standard filesystem locations for Spool Desktop.
#[derive(Debug, Clone)]
pub struct SpoolPaths {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub library_dir: PathBuf,
    pub socket_path: PathBuf,
}

impl SpoolPaths {
    #[must_use]
    pub fn resolve() -> Self {
        let data_dir = non_empty_env_path("SPOOL_DATA_DIR").unwrap_or_else(default_data_dir);
        let db_path = data_dir.join("spool.sqlite");
        let library_dir =
            non_empty_env_path("SPOOL_LIBRARY_DIR").unwrap_or_else(default_library_dir);
        let socket_path = data_dir.join("spool.sock");
        Self {
            data_dir,
            db_path,
            library_dir,
            socket_path,
        }
    }
}

/// Persisted UI preferences loaded once at startup from `SpoolStore`.
#[derive(Debug, Clone)]
pub struct PersistedSettings {
    pub cookies: Option<BrowserCookies>,
    pub cookie_source: CookieSource,
    pub cookie_policy: CookiePolicy,
    pub cookie_health: CookieHealthReport,
    pub quality: Option<VideoQuality>,
    pub format: Option<OutputFormat>,
    pub appearance: Option<AppearanceMode>,
    pub transcriber: Option<LocalTranscriber>,
}

impl Default for PersistedSettings {
    fn default() -> Self {
        Self {
            cookies: None,
            cookie_source: CookieSource::None,
            cookie_policy: CookiePolicy::Auto,
            cookie_health: CookieHealthReport {
                source: CookieSource::None,
                policy: CookiePolicy::Auto,
                status: CookieAccessState::Disabled,
                ad_hoc_signed: false,
            },
            quality: None,
            format: None,
            appearance: None,
            transcriber: None,
        }
    }
}

/// Complete store snapshot sent to the UI after load or reload.
#[derive(Debug, Clone)]
pub struct StoreSnapshot<Img> {
    pub seq: u64,
    pub loaded_at_ms: i64,
    pub jobs: Vec<JobRecord>,
    pub media: Vec<MediaRecord>,
    pub media_meta: HashMap<MediaId, MediaSummaryMeta>,
    pub missing_media: HashSet<MediaId>,
    pub missing_job_outputs: HashSet<JobId>,
    pub total_media_count: usize,
    pub total_transcript_count: usize,
    pub subscriptions: Vec<SubscriptionRecord>,
    pub hooks: Vec<HookRecord>,
    pub recent_events: Vec<SpoolEvent>,
    pub tools: Vec<ToolStatus>,
    pub thumbnails: Arc<HashMap<String, Img>>,
}

/// Commands dispatched from the UI thread (or internal workers) to the coordinator.
#[derive(Debug)]
pub enum BackendCommand {
    ReloadAll,
    ReloadInternal,
    CheckFilesExist,
    LoadMediaDetails(MediaId),
    MediaUpdated(MediaId),
    CopyTranscript(MediaId),
    SearchTranscripts {
        seq: u64,
        query: String,
    },
    SaveSetting {
        key: String,
        value: String,
    },
    CheckCookieAccess {
        source: CookieSource,
        policy: CookiePolicy,
    },
    OpenFullDiskAccessSettings,
    ImportCookieFile {
        src_path: PathBuf,
    },
    ClearCookieFile,
    Grab {
        url: String,
        preset: Preset,
        quality: VideoQuality,
        output_format: OutputFormat,
    },
    CancelJob(JobId),
    ResumeJob(JobId),
    RetryJob(JobId),
    DeleteJob(JobId),
    ClearJobs(Vec<JobState>),
    DeleteMedia(MediaId),
    FetchTranscript {
        media_id: MediaId,
        language: String,
        from_audio: bool,
    },
    CreateClip {
        media_id: MediaId,
        from: String,
        to: String,
    },
    AddSubscription {
        url: String,
        preset: Preset,
    },
    DeleteSubscription(SubscriptionId),
    PollSubscriptions {
        grab: bool,
    },
    AddHook {
        name: String,
        event_kind: EventKind,
        command: String,
    },
    ToggleHook {
        hook_id: HookId,
        enabled: bool,
    },
    DeleteHook(HookId),
    TestHook(HookId),
    EmitTrigger {
        source: String,
        detail: String,
    },
    PruneEvents,
    ClearEvents,
    OpenPath(String),
    RevealPath(String),
    RefreshTools,
    UpdateYtDlp,
    Shutdown,
}

/// Events pushed from the background worker to the UI thread.
#[derive(Debug)]
pub enum BackendEvent<Img> {
    SettingsLoaded(PersistedSettings),
    Loaded(StoreSnapshot<Img>),
    JobsUpdated(Vec<JobRecord>),
    JobUpdated(JobRecord),
    SubscriptionsUpdated(Vec<SubscriptionRecord>),
    HooksUpdated(Vec<HookRecord>),
    EventsUpdated(Vec<SpoolEvent>),
    FileStatusChanged {
        path: String,
        exists: bool,
    },
    FileExistenceChecked {
        missing_media: HashSet<MediaId>,
        missing_job_outputs: HashSet<JobId>,
    },
    MediaDetailsLoaded {
        media_id: MediaId,
        transcript: Option<TranscriptRecord>,
        clips: Vec<ClipRecord>,
    },
    TranscriptSearchHits {
        seq: u64,
        media_ids: HashSet<MediaId>,
    },
    ClipboardCopy {
        text: String,
        notice: String,
    },
    ToolsRefreshStarted,
    ToolsRefreshFinished,
    YtDlpUpdateStarted,
    YtDlpUpdateFinished,
    SubsPollStarted,
    SubsPollFinished,
    ToolsUpdated(Vec<ToolStatus>),
    CookieHealth(CookieHealthReport),
    Progress(ProgressEvent),
    Notice(String),
    Error(String),
}

/// RAII guard resetting an `AtomicBool` busy flag and emitting a completion event on exit.
pub(crate) struct BusyFlagGuard<'a, Img> {
    pub(crate) flag: &'a AtomicBool,
    pub(crate) evt_tx: &'a Sender<BackendEvent<Img>>,
    pub(crate) waker: &'a SharedWaker,
    pub(crate) finished_event: fn() -> BackendEvent<Img>,
}

impl<Img> Drop for BusyFlagGuard<'_, Img> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
        emit(self.evt_tx, self.waker, (self.finished_event)());
    }
}

pub(crate) fn log_line(log: &SharedLog, args: std::fmt::Arguments<'_>) {
    let msg = args.to_string();
    log(&msg);
}

pub(crate) fn emit<Img>(
    evt_tx: &Sender<BackendEvent<Img>>,
    waker: &SharedWaker,
    event: BackendEvent<Img>,
) {
    if evt_tx.send(event).is_err() {
        return;
    }
    let maybe_waker = waker.lock().ok().and_then(|guard| guard.clone());
    if let Some(w) = maybe_waker {
        w();
    }
}

pub(crate) fn send_coord(
    coord_tx: &Sender<BackendCommand>,
    shutdown: &AtomicBool,
    cmd: BackendCommand,
    log: &SharedLog,
) {
    if let Err(err) = coord_tx.send(cmd)
        && !shutdown.load(Ordering::Acquire)
    {
        log_line(
            log,
            format_args!("spool-desktop: failed to notify coordinator: {err}"),
        );
    }
}

pub(crate) fn report_store_err<Img>(
    evt_tx: &Sender<BackendEvent<Img>>,
    waker: &SharedWaker,
    log: &SharedLog,
    context: &str,
    err: &StoreError,
) {
    let msg = format!("{context}: {err}");
    log_line(log, format_args!("spool-desktop: {msg}"));
    emit(evt_tx, waker, BackendEvent::Error(msg));
}

pub(crate) fn transition_job_logged(
    store: &SpoolStore,
    job_id: JobId,
    next: JobState,
    output_path: Option<&str>,
    media_id: Option<MediaId>,
    error: Option<&str>,
    log: &SharedLog,
) -> Result<JobRecord, StoreError> {
    let res = store.transition_job(job_id, next, output_path, media_id, error, now_ms());
    if let Err(ref err) = res {
        log_line(
            log,
            format_args!("spool-desktop: failed to transition job {job_id} to {next:?}: {err}"),
        );
    }
    res
}

pub(crate) fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub(crate) fn reap_finished_threads(handles: &mut Vec<JoinHandle<()>>, log: &SharedLog) {
    let mut i = 0;
    while i < handles.len() {
        if handles[i].is_finished() {
            let h = handles.swap_remove(i);
            if h.join().is_err() {
                log_line(
                    log,
                    format_args!("spool-desktop: background task thread panicked"),
                );
            }
        } else {
            i += 1;
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(desktop-bg-threads): spawned handles are pushed to coordinator bg_threads and joined on reap/shutdown"
)]
pub(crate) fn spawn_bg_thread(
    name: &'static str,
    f: impl FnOnce() + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name(name.to_owned()).spawn(f)
}

/// Non-blocking handle owned by the UI host in live desktop mode.
pub struct BackendHandle<Img> {
    tx: Sender<BackendCommand>,
    rx: Receiver<BackendEvent<Img>>,
    cancel_flags: CancelMap,
    stop_modes: StopModeMap,
    push_hub: Arc<EventPushHub>,
    waker: SharedWaker,
    log: SharedLog,
    shutdown: Arc<AtomicBool>,
    socket_path: PathBuf,
    worker: Option<JoinHandle<()>>,
    socket_worker: Option<JoinHandle<()>>,
    hook_worker: Option<JoinHandle<()>>,
}

impl<Img> std::fmt::Debug for BackendHandle<Img> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let has_waker = self.waker.lock().is_ok_and(|g| g.is_some());
        f.debug_struct("BackendHandle")
            .field("has_waker", &has_waker)
            .field("shutdown", &self.shutdown)
            .finish_non_exhaustive()
    }
}

impl<Img: Clone + Send + Sync + 'static> BackendHandle<Img> {
    /// Creates an unconnected handle backed by raw channels for UI unit tests.
    #[must_use]
    pub fn mock() -> (Self, Receiver<BackendCommand>, Sender<BackendEvent<Img>>) {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel();
        let handle = Self {
            tx: cmd_tx,
            rx: evt_rx,
            cancel_flags: Arc::new(std::sync::Mutex::new(HashMap::new())),
            stop_modes: Arc::new(std::sync::Mutex::new(HashMap::new())),
            push_hub: Arc::new(EventPushHub::new(0)),
            waker: Arc::new(std::sync::Mutex::new(None)),
            log: Arc::new(|_| {}),
            shutdown: Arc::new(AtomicBool::new(false)),
            socket_path: PathBuf::new(),
            worker: None,
            socket_worker: None,
            hook_worker: None,
        };
        (handle, cmd_rx, evt_tx)
    }

    /// Spawns the coordinator, download pool, hook runner, and notification socket threads.
    ///
    /// `decoder_factory` receives a [`WakeFn`] that forwards asynchronously decoded thumbnail
    /// notifications to the UI waker installed via [`Self::set_waker`].
    #[expect(
        clippy::disallowed_methods,
        reason = "home(desktop-backend): BackendHandle owns and joins coordinator, download pool, hook runner, and socket threads on Drop"
    )]
    pub fn spawn<D>(decoder_factory: impl FnOnce(WakeFn) -> D, log: LogFn) -> Self
    where
        D: ThumbDecoder<Image = Img>,
    {
        let paths = SpoolPaths::resolve();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel();
        let (dl_tx, dl_rx) = mpsc::channel::<WorkerWork>();
        let dl_rx = Arc::new(std::sync::Mutex::new(dl_rx));
        let (hook_tx, hook_rx) = mpsc::sync_channel::<HookQueueItem>(HOOK_CHANNEL_CAPACITY);
        let cancel_flags: CancelMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let stop_modes: StopModeMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let push_hub = Arc::new(EventPushHub::new(0));
        let waker: SharedWaker = Arc::new(std::sync::Mutex::new(None));
        let yt_dlp_cache: SharedYtDlpPath = Arc::new(RwLock::new(None));
        let ffmpeg_cache: SharedFfmpegPath = Arc::new(std::sync::Mutex::new(None));
        let js_runtime_cache: SharedJsRuntime = Arc::new(RwLock::new(None));
        let transcriber_cache: SharedTranscriber = Arc::new(RwLock::new(LocalTranscriber::Off));
        let shutdown = Arc::new(AtomicBool::new(false));

        let thumb_waker = Arc::clone(&waker);
        let decoder = decoder_factory(Arc::new(move || {
            let maybe_waker = thumb_waker.lock().ok().and_then(|guard| guard.clone());
            if let Some(w) = maybe_waker {
                w();
            }
        }));

        let hook_paths = paths.clone();
        let hook_evt = evt_tx.clone();
        let hook_waker = Arc::clone(&waker);
        let hook_log = Arc::clone(&log);
        let hook_shutdown = Arc::clone(&shutdown);
        let hook_worker = std::thread::Builder::new()
            .name("spool-hooks".to_owned())
            .spawn(move || {
                run_hook_worker(
                    &hook_paths,
                    &hook_rx,
                    &hook_evt,
                    &hook_waker,
                    &hook_log,
                    &hook_shutdown,
                );
            })
            .map_err(|err| {
                log_line(
                    &log,
                    format_args!("spool-desktop: failed to spawn hook worker: {err}"),
                );
            })
            .ok();

        let mut dl_workers = Vec::with_capacity(MAX_CONCURRENT_DOWNLOADS);
        for idx in 0..MAX_CONCURRENT_DOWNLOADS {
            let dl_paths = paths.clone();
            let dl_rx = Arc::clone(&dl_rx);
            let dl_coord_tx = cmd_tx.clone();
            let dl_hook_tx = hook_tx.clone();
            let dl_evt = evt_tx.clone();
            let dl_cancels = Arc::clone(&cancel_flags);
            let dl_stop_modes = Arc::clone(&stop_modes);
            let dl_push_hub = Arc::clone(&push_hub);
            let dl_waker = Arc::clone(&waker);
            let dl_log = Arc::clone(&log);
            let dl_yt_dlp = Arc::clone(&yt_dlp_cache);
            let dl_ffmpeg = Arc::clone(&ffmpeg_cache);
            let dl_js = Arc::clone(&js_runtime_cache);
            let dl_transcriber = Arc::clone(&transcriber_cache);
            let dl_shutdown = Arc::clone(&shutdown);
            match std::thread::Builder::new()
                .name(format!("spool-dl-{idx}"))
                .spawn(move || {
                    run_download_worker(
                        &dl_paths,
                        &dl_rx,
                        &dl_coord_tx,
                        &dl_hook_tx,
                        &dl_evt,
                        &dl_cancels,
                        &dl_stop_modes,
                        &dl_push_hub,
                        &dl_waker,
                        &dl_log,
                        &dl_yt_dlp,
                        &dl_ffmpeg,
                        &dl_js,
                        &dl_transcriber,
                        &dl_shutdown,
                    );
                }) {
                Ok(handle) => dl_workers.push(handle),
                Err(err) => {
                    log_line(
                        &log,
                        format_args!("spool-desktop: failed to spawn download worker {idx}: {err}"),
                    );
                }
            }
        }

        let worker_paths = paths.clone();
        let worker_cmd_tx = cmd_tx.clone();
        let worker_hook_tx = hook_tx;
        let worker_evt = evt_tx;
        let worker_cancels = Arc::clone(&cancel_flags);
        let worker_stop_modes = Arc::clone(&stop_modes);
        let worker_push_hub = Arc::clone(&push_hub);
        let worker_waker = Arc::clone(&waker);
        let worker_log = Arc::clone(&log);
        let worker_yt_dlp = Arc::clone(&yt_dlp_cache);
        let worker_ffmpeg = Arc::clone(&ffmpeg_cache);
        let worker_js = Arc::clone(&js_runtime_cache);
        let worker_transcriber = Arc::clone(&transcriber_cache);
        let worker_shutdown = Arc::clone(&shutdown);
        let worker = std::thread::spawn(move || {
            run_worker(
                &worker_paths,
                &decoder,
                &cmd_rx,
                &worker_cmd_tx,
                dl_tx,
                dl_workers,
                &worker_hook_tx,
                &worker_evt,
                &worker_cancels,
                &worker_stop_modes,
                &worker_push_hub,
                &worker_waker,
                &worker_log,
                &worker_yt_dlp,
                &worker_ffmpeg,
                &worker_js,
                &worker_transcriber,
                &worker_shutdown,
            );
        });

        let sock_cmd_tx = cmd_tx.clone();
        let sock_log = Arc::clone(&log);
        let sock_shutdown = Arc::clone(&shutdown);
        let sock_path = paths.socket_path.clone();
        let sock_db_path = paths.db_path.clone();
        let sock_push_hub = Arc::clone(&push_hub);
        let socket_worker = std::thread::spawn(move || {
            run_notify_socket(
                &sock_path,
                &sock_db_path,
                &sock_push_hub,
                &sock_cmd_tx,
                &sock_log,
                &sock_shutdown,
            );
        });

        // Kick off initial load immediately.
        send_coord(&cmd_tx, &shutdown, BackendCommand::ReloadAll, &log);
        send_coord(&cmd_tx, &shutdown, BackendCommand::RefreshTools, &log);

        Self {
            tx: cmd_tx,
            rx: evt_rx,
            cancel_flags,
            stop_modes,
            push_hub,
            waker,
            log,
            shutdown,
            socket_path: paths.socket_path,
            worker: Some(worker),
            socket_worker: Some(socket_worker),
            hook_worker,
        }
    }

    pub fn set_waker(&self, waker: WakeFn) {
        if let Ok(mut guard) = self.waker.lock() {
            *guard = Some(waker);
        }
    }

    pub fn pause_job(&self, job_id: JobId) {
        set_stop_state(&self.cancel_flags, &self.stop_modes, job_id, STOP_PAUSE);
    }

    pub fn send(&self, cmd: BackendCommand) {
        if let BackendCommand::CancelJob(job_id) = cmd {
            set_stop_state(&self.cancel_flags, &self.stop_modes, job_id, STOP_CANCEL);
        }
        send_coord(&self.tx, &self.shutdown, cmd, &self.log);
    }

    #[must_use]
    pub fn try_recv(&self) -> Option<BackendEvent<Img>> {
        self.rx.try_recv().ok()
    }
}

impl<Img> Drop for BackendHandle<Img> {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.push_hub.close_all();
        drop(self.tx.send(BackendCommand::Shutdown));
        if self.socket_worker.is_some() {
            wake_notify_socket(&self.socket_path, &self.log);
        }
        if let Some(handle) = self.worker.take()
            && handle.join().is_err()
        {
            log_line(
                &self.log,
                format_args!("spool-desktop: coordinator thread panicked on shutdown"),
            );
        }
        if let Some(handle) = self.hook_worker.take()
            && handle.join().is_err()
        {
            log_line(
                &self.log,
                format_args!("spool-desktop: hook worker thread panicked on shutdown"),
            );
        }
        if let Some(handle) = self.socket_worker.take()
            && handle.join().is_err()
        {
            log_line(
                &self.log,
                format_args!("spool-desktop: notify socket thread panicked on shutdown"),
            );
        }
    }
}

/// Returns a monotonic instant for live progress throttling and lazy file-check debouncing.
#[expect(
    clippy::disallowed_methods,
    reason = "home(backend-clock): monotonic instant used only for live progress event throttling and lazy file-check debouncing"
)]
#[must_use]
pub fn now_instant() -> Instant {
    Instant::now()
}

/// Returns wall-clock milliseconds since the Unix epoch for live store writes.
#[expect(
    clippy::disallowed_methods,
    reason = "home(backend-clock): wall-clock timestamp only used for live store writes and subscription freshness"
)]
#[must_use]
pub fn now_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    i64::try_from(millis).unwrap_or(i64::MAX)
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
