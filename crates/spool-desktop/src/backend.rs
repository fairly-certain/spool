//! Background worker thread bridging the UI to `SpoolStore`, `ToolDoctor`, `yt-dlp`,
//! and the local `0600` Unix notification socket (`spool.sock`).
//!
//! All `std::thread::spawn` and `std::time::SystemTime::now` calls in `spool-desktop` are
//! isolated in this module so headless fixture scenes never touch disk, network, or threads.

use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rune::{ColorScheme, Image, ImageCache, Waker};
use spool_core::{
    clean_subtitles, parse_timestamp_seconds, validate_clip_range, validate_media_url,
};
use spool_engine::{
    EngineError, ToolDoctor, clip_media, fetch_subtitles_with_cookies, fetch_thumbnail,
    grab_url_with_cookies, list_playlist_entries, probe_url_with_options,
};
use spool_protocol::{
    BrowserCookies, ClipId, ClipRecord, JobId, JobRecord, JobState, MediaId, MediaRecord,
    MediaSummaryMeta, OutputFormat, Preset, ProgressEvent, SubscriptionId, SubscriptionRecord,
    ToolKind, ToolStatus, TranscriptRecord, VideoQuality,
};
use spool_store::{SpoolStore, StoreError};

const DEFAULT_GRAB_TIMEOUT: Duration = Duration::from_secs(60 * 30);
const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_CLIP_TIMEOUT: Duration = Duration::from_secs(60 * 10);
const DEFAULT_SUBSCRIPTION_POLL_LIMIT: usize = 25;
const MAX_LIST_ROWS: usize = 200;
const MAX_CONCURRENT_DOWNLOADS: usize = 3;
const SOCKET_READ_TIMEOUT: Duration = Duration::from_millis(500);
const SOCKET_MAX_READ_BYTES: usize = 256;

const STOP_NONE: u8 = 0;
const STOP_PAUSE: u8 = 1;
const STOP_CANCEL: u8 = 2;

pub(crate) const SETTING_COOKIES: &str = "ui.cookies";
pub(crate) const SETTING_QUALITY: &str = "ui.quality";
pub(crate) const SETTING_FORMAT: &str = "ui.format";
pub(crate) const SETTING_APPEARANCE: &str = "ui.appearance";

type CancelMap = Arc<std::sync::Mutex<HashMap<JobId, Arc<AtomicBool>>>>;
type StopModeMap = Arc<std::sync::Mutex<HashMap<JobId, Arc<AtomicU8>>>>;
type SharedWaker = Arc<std::sync::Mutex<Option<Waker>>>;
type SharedFfmpegPath = Arc<std::sync::Mutex<Option<PathBuf>>>;

fn emit(evt_tx: &Sender<BackendEvent>, waker: &SharedWaker, event: BackendEvent) {
    if evt_tx.send(event).is_err() {
        return;
    }
    let maybe_waker = waker.lock().ok().and_then(|guard| guard.clone());
    if let Some(w) = maybe_waker {
        w();
    }
}

fn send_coord(coord_tx: &Sender<BackendCommand>, shutdown: &AtomicBool, cmd: BackendCommand) {
    if let Err(err) = coord_tx.send(cmd)
        && !shutdown.load(Ordering::Acquire)
    {
        eprintln!("spool-desktop: failed to notify coordinator: {err}");
    }
}

fn report_store_err(
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
    context: &str,
    err: &StoreError,
) {
    let msg = format!("{context}: {err}");
    eprintln!("spool-desktop: {msg}");
    emit(evt_tx, waker, BackendEvent::Error(msg));
}

fn transition_job_logged(
    store: &SpoolStore,
    job_id: JobId,
    next: JobState,
    output_path: Option<&str>,
    media_id: Option<MediaId>,
    error: Option<&str>,
) -> Result<JobRecord, StoreError> {
    let res = store.transition_job(job_id, next, output_path, media_id, error, now_ms());
    if let Err(ref err) = res {
        eprintln!("spool-desktop: failed to transition job {job_id} to {next:?}: {err}");
    }
    res
}

fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Resolved standard filesystem locations for Spool Desktop.
#[derive(Debug, Clone)]
pub(crate) struct SpoolPaths {
    pub(crate) data_dir: PathBuf,
    pub(crate) db_path: PathBuf,
    pub(crate) library_dir: PathBuf,
    pub(crate) socket_path: PathBuf,
}

impl SpoolPaths {
    pub(crate) fn resolve() -> Self {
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
#[derive(Debug, Clone, Default)]
pub(crate) struct PersistedSettings {
    pub(crate) cookies: Option<BrowserCookies>,
    pub(crate) quality: Option<VideoQuality>,
    pub(crate) format: Option<OutputFormat>,
    pub(crate) appearance: Option<ColorScheme>,
}

/// Complete store snapshot sent to the UI after load or reload.
#[derive(Debug, Clone)]
pub(crate) struct StoreSnapshot {
    pub(crate) seq: u64,
    pub(crate) loaded_at_ms: i64,
    pub(crate) jobs: Vec<JobRecord>,
    pub(crate) media: Vec<MediaRecord>,
    pub(crate) media_meta: HashMap<MediaId, MediaSummaryMeta>,
    pub(crate) subscriptions: Vec<SubscriptionRecord>,
    pub(crate) tools: Vec<ToolStatus>,
    pub(crate) thumbnails: HashMap<String, Image>,
}

/// Commands dispatched from the UI thread (or internal workers) to the coordinator.
#[derive(Debug)]
pub(crate) enum BackendCommand {
    ReloadAll,
    LoadMediaDetails(MediaId),
    MediaUpdated(MediaId),
    CopyTranscript(MediaId),
    SaveSetting {
        key: String,
        value: String,
    },
    Grab {
        url: String,
        preset: Preset,
        quality: VideoQuality,
        output_format: OutputFormat,
        cookies: BrowserCookies,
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
        cookies: BrowserCookies,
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
        cookies: BrowserCookies,
    },
    OpenPath(String),
    RevealPath(String),
    RefreshTools,
    UpdateYtDlp,
    Shutdown,
}

/// Events pushed from the background worker to the UI thread.
#[derive(Debug)]
pub(crate) enum BackendEvent {
    SettingsLoaded(PersistedSettings),
    Loaded(StoreSnapshot),
    MediaDetailsLoaded {
        media_id: MediaId,
        transcript: Option<TranscriptRecord>,
        clips: Vec<ClipRecord>,
    },
    ClipboardCopy {
        text: String,
        notice: String,
    },
    ToolsUpdated(Vec<ToolStatus>),
    Progress(ProgressEvent),
    Notice(String),
    Error(String),
}

/// Work item dispatched from the coordinator to the bounded worker pool.
#[derive(Debug)]
enum WorkerWork {
    Download(DownloadWork),
    FetchTranscript {
        media_id: MediaId,
        language: String,
        cookies: BrowserCookies,
    },
    CreateClip {
        media_id: MediaId,
        from: String,
        to: String,
    },
    PollSubscriptions {
        grab: bool,
        cookies: BrowserCookies,
    },
}

#[derive(Debug)]
struct DownloadWork {
    job_id: JobId,
    url: String,
    preset: Preset,
    quality: Option<VideoQuality>,
    output_format: Option<OutputFormat>,
    cookies: BrowserCookies,
}

/// RAII guard ensuring active job cancellation entries are always removed on exit.
struct ActiveJobGuard<'a> {
    cancel_flags: &'a CancelMap,
    stop_modes: &'a StopModeMap,
    job_id: Option<JobId>,
}

impl ActiveJobGuard<'_> {
    fn set(&mut self, job_id: JobId) {
        self.job_id = Some(job_id);
    }
}

impl Drop for ActiveJobGuard<'_> {
    fn drop(&mut self) {
        if let Some(job_id) = self.job_id {
            cleanup_cancel_state(self.cancel_flags, self.stop_modes, job_id);
        }
    }
}

/// Non-blocking handle owned by `AppState` in live desktop mode.
pub(crate) struct BackendHandle {
    tx: Sender<BackendCommand>,
    rx: Receiver<BackendEvent>,
    cancel_flags: CancelMap,
    stop_modes: StopModeMap,
    waker: SharedWaker,
    shutdown: Arc<AtomicBool>,
    socket_path: PathBuf,
    worker: Option<JoinHandle<()>>,
    socket_worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for BackendHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let has_waker = self.waker.lock().is_ok_and(|g| g.is_some());
        f.debug_struct("BackendHandle")
            .field("has_waker", &has_waker)
            .field("shutdown", &self.shutdown)
            .finish_non_exhaustive()
    }
}

impl BackendHandle {
    #[expect(
        clippy::disallowed_methods,
        reason = "home(desktop-backend): BackendHandle owns and joins coordinator, download pool, and socket threads on Drop"
    )]
    pub(crate) fn spawn() -> Self {
        let paths = SpoolPaths::resolve();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel();
        let (dl_tx, dl_rx) = mpsc::channel::<WorkerWork>();
        let dl_rx = Arc::new(std::sync::Mutex::new(dl_rx));
        let cancel_flags: CancelMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let stop_modes: StopModeMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let waker: SharedWaker = Arc::new(std::sync::Mutex::new(None));
        let ffmpeg_cache: SharedFfmpegPath = Arc::new(std::sync::Mutex::new(None));
        let shutdown = Arc::new(AtomicBool::new(false));

        let mut dl_workers = Vec::with_capacity(MAX_CONCURRENT_DOWNLOADS);
        for idx in 0..MAX_CONCURRENT_DOWNLOADS {
            let dl_paths = paths.clone();
            let dl_rx = Arc::clone(&dl_rx);
            let dl_tx_worker = dl_tx.clone();
            let dl_coord_tx = cmd_tx.clone();
            let dl_evt = evt_tx.clone();
            let dl_cancels = Arc::clone(&cancel_flags);
            let dl_stop_modes = Arc::clone(&stop_modes);
            let dl_waker = Arc::clone(&waker);
            let dl_ffmpeg = Arc::clone(&ffmpeg_cache);
            let dl_shutdown = Arc::clone(&shutdown);
            match std::thread::Builder::new()
                .name(format!("spool-dl-{idx}"))
                .spawn(move || {
                    run_download_worker(
                        dl_paths,
                        dl_rx,
                        dl_tx_worker,
                        dl_coord_tx,
                        dl_evt,
                        dl_cancels,
                        dl_stop_modes,
                        dl_waker,
                        dl_ffmpeg,
                        dl_shutdown,
                    );
                }) {
                Ok(handle) => dl_workers.push(handle),
                Err(err) => {
                    eprintln!("spool-desktop: failed to spawn download worker {idx}: {err}");
                }
            }
        }

        let worker_paths = paths.clone();
        let worker_evt = evt_tx;
        let worker_cancels = Arc::clone(&cancel_flags);
        let worker_stop_modes = Arc::clone(&stop_modes);
        let worker_waker = Arc::clone(&waker);
        let worker_ffmpeg = Arc::clone(&ffmpeg_cache);
        let worker_shutdown = Arc::clone(&shutdown);
        let worker = std::thread::spawn(move || {
            run_worker(
                worker_paths,
                cmd_rx,
                dl_tx,
                dl_workers,
                worker_evt,
                worker_cancels,
                worker_stop_modes,
                worker_waker,
                worker_ffmpeg,
                worker_shutdown,
            );
        });

        let sock_cmd_tx = cmd_tx.clone();
        let sock_shutdown = Arc::clone(&shutdown);
        let sock_path = paths.socket_path.clone();
        let socket_worker = std::thread::spawn(move || {
            run_notify_socket(&sock_path, &sock_cmd_tx, &sock_shutdown);
        });

        // Kick off initial load immediately.
        send_coord(&cmd_tx, &shutdown, BackendCommand::ReloadAll);
        send_coord(&cmd_tx, &shutdown, BackendCommand::RefreshTools);

        Self {
            tx: cmd_tx,
            rx: evt_rx,
            cancel_flags,
            stop_modes,
            waker,
            shutdown,
            socket_path: paths.socket_path,
            worker: Some(worker),
            socket_worker: Some(socket_worker),
        }
    }

    pub(crate) fn set_waker(&self, waker: Waker) {
        if let Ok(mut guard) = self.waker.lock() {
            *guard = Some(waker);
        }
    }

    pub(crate) fn pause_job(&self, job_id: JobId) {
        set_stop_state(&self.cancel_flags, &self.stop_modes, job_id, STOP_PAUSE);
    }

    pub(crate) fn send(&self, cmd: BackendCommand) {
        if let BackendCommand::CancelJob(job_id) = cmd {
            set_stop_state(&self.cancel_flags, &self.stop_modes, job_id, STOP_CANCEL);
        }
        send_coord(&self.tx, &self.shutdown, cmd);
    }

    pub(crate) fn try_recv(&self) -> Option<BackendEvent> {
        self.rx.try_recv().ok()
    }
}

impl Drop for BackendHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        drop(self.tx.send(BackendCommand::Shutdown));
        wake_notify_socket(&self.socket_path);
        if let Some(handle) = self.worker.take()
            && handle.join().is_err()
        {
            eprintln!("spool-desktop: coordinator thread panicked on shutdown");
        }
        if let Some(handle) = self.socket_worker.take()
            && handle.join().is_err()
        {
            eprintln!("spool-desktop: notify socket thread panicked on shutdown");
        }
    }
}

fn register_cancel_state(cancel_flags: &CancelMap, stop_modes: &StopModeMap, job_id: JobId) {
    if let Ok(mut flags) = cancel_flags.lock() {
        flags.insert(job_id, Arc::new(AtomicBool::new(false)));
    }
    if let Ok(mut modes) = stop_modes.lock() {
        modes.insert(job_id, Arc::new(AtomicU8::new(STOP_NONE)));
    }
}

fn cleanup_cancel_state(cancel_flags: &CancelMap, stop_modes: &StopModeMap, job_id: JobId) {
    if let Ok(mut flags) = cancel_flags.lock() {
        flags.remove(&job_id);
    }
    if let Ok(mut modes) = stop_modes.lock() {
        modes.remove(&job_id);
    }
}

fn set_stop_state(cancel_flags: &CancelMap, stop_modes: &StopModeMap, job_id: JobId, mode: u8) {
    if let Ok(modes) = stop_modes.lock()
        && let Some(entry) = modes.get(&job_id)
    {
        entry.store(mode, Ordering::Release);
    }
    if let Ok(flags) = cancel_flags.lock()
        && let Some(flag) = flags.get(&job_id)
    {
        flag.store(true, Ordering::Release);
    }
}

fn pause_all_active_downloads(cancel_flags: &CancelMap, stop_modes: &StopModeMap) {
    if let Ok(modes) = stop_modes.lock() {
        for mode in modes.values() {
            mode.store(STOP_PAUSE, Ordering::Release);
        }
    }
    if let Ok(flags) = cancel_flags.lock() {
        for flag in flags.values() {
            flag.store(true, Ordering::Release);
        }
    }
}

fn check_queued_work_stopped(
    store: &SpoolStore,
    job_id: JobId,
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
) -> Option<u8> {
    let flag_set = cancel_flags
        .lock()
        .ok()
        .and_then(|flags| flags.get(&job_id).map(|f| f.load(Ordering::Acquire)))
        .unwrap_or(false);
    if flag_set {
        let mode = stop_modes
            .lock()
            .ok()
            .and_then(|modes| modes.get(&job_id).map(|m| m.load(Ordering::Acquire)))
            .unwrap_or(STOP_CANCEL);
        return Some(mode);
    }
    match store.get_job(job_id) {
        Ok(Some(job)) if job.state == JobState::Queued => None,
        Ok(Some(_) | None) => Some(STOP_CANCEL),
        Err(err) => {
            eprintln!("spool-desktop: failed to check queued job {job_id}: {err}");
            None
        }
    }
}

fn update_ffmpeg_cache(ffmpeg_cache: &SharedFfmpegPath, tools: &[ToolStatus]) {
    let path = tools
        .iter()
        .find(|t| t.tool == ToolKind::Ffmpeg && t.available)
        .and_then(|t| t.path.as_deref())
        .map(PathBuf::from);
    if let Ok(mut guard) = ffmpeg_cache.lock() {
        *guard = path;
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "download worker receives store paths, shared queues, cancel maps, waker, cached ffmpeg path, and shutdown flag"
)]
fn run_download_worker(
    paths: SpoolPaths,
    dl_rx: Arc<std::sync::Mutex<Receiver<WorkerWork>>>,
    dl_tx: Sender<WorkerWork>,
    coord_tx: Sender<BackendCommand>,
    evt_tx: Sender<BackendEvent>,
    cancel_flags: CancelMap,
    stop_modes: StopModeMap,
    waker: SharedWaker,
    ffmpeg_cache: SharedFfmpegPath,
    shutdown: Arc<AtomicBool>,
) {
    let store = match SpoolStore::open(&paths.db_path) {
        Ok(store) => store,
        Err(err) => {
            emit(
                &evt_tx,
                &waker,
                BackendEvent::Error(format!("Download worker failed to open database: {err}")),
            );
            return;
        }
    };
    let doctor = ToolDoctor::standard();

    loop {
        let work = {
            let Ok(rx) = dl_rx.lock() else {
                break;
            };
            rx.recv()
        };
        let Ok(work) = work else {
            break;
        };

        let work = match work {
            WorkerWork::Download(dl) => dl,
            WorkerWork::FetchTranscript {
                media_id,
                language,
                cookies,
            } => {
                handle_fetch_transcript(
                    &store, &doctor, &paths, media_id, &language, cookies, &coord_tx, &evt_tx,
                    &waker, &shutdown,
                );
                continue;
            }
            WorkerWork::CreateClip { media_id, from, to } => {
                handle_create_clip(
                    &store,
                    &doctor,
                    &paths,
                    media_id,
                    &from,
                    &to,
                    &coord_tx,
                    &evt_tx,
                    &waker,
                    &ffmpeg_cache,
                    &shutdown,
                );
                continue;
            }
            WorkerWork::PollSubscriptions { grab, cookies } => {
                handle_poll_subscriptions(
                    &store,
                    &doctor,
                    &dl_tx,
                    &coord_tx,
                    grab,
                    cookies,
                    &cancel_flags,
                    &stop_modes,
                    &evt_tx,
                    &waker,
                    &shutdown,
                );
                continue;
            }
        };

        if let Some(mode) =
            check_queued_work_stopped(&store, work.job_id, &cancel_flags, &stop_modes)
        {
            cleanup_cancel_state(&cancel_flags, &stop_modes, work.job_id);
            if mode == STOP_PAUSE {
                if let Err(err) =
                    transition_job_logged(&store, work.job_id, JobState::Paused, None, None, None)
                {
                    report_store_err(&evt_tx, &waker, "Failed to pause queued job", &err);
                } else {
                    emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Notice(
                            "Download paused. Click Resume to continue.".to_owned(),
                        ),
                    );
                }
                send_coord(&coord_tx, &shutdown, BackendCommand::ReloadAll);
            }
            continue;
        }

        handle_grab(
            &store,
            &doctor,
            &paths,
            GrabRequest {
                existing_job_id: Some(work.job_id),
                raw_url: &work.url,
                preset: work.preset,
                quality: work.quality,
                output_format: work.output_format,
                cookies: work.cookies,
            },
            &coord_tx,
            &evt_tx,
            &waker,
            &cancel_flags,
            &stop_modes,
            &ffmpeg_cache,
            &shutdown,
        );
    }
}

fn load_persisted_settings(store: &SpoolStore) -> PersistedSettings {
    let read = |key: &str| match store.get_setting(key) {
        Ok(val) => val,
        Err(err) => {
            eprintln!("spool-desktop: failed to read setting '{key}': {err}");
            None
        }
    };
    let cookies = read(SETTING_COOKIES).and_then(|v| BrowserCookies::parse(&v));
    let quality = read(SETTING_QUALITY).and_then(|v| VideoQuality::parse(&v));
    let format = read(SETTING_FORMAT).and_then(|v| OutputFormat::parse(&v));
    let appearance = read(SETTING_APPEARANCE).and_then(|v| match v.as_str() {
        "dark" => Some(ColorScheme::Dark),
        "light" => Some(ColorScheme::Light),
        "system" => Some(ColorScheme::System),
        _ => None,
    });
    PersistedSettings {
        cookies,
        quality,
        format,
        appearance,
    }
}

fn record_tool_statuses(
    store: &SpoolStore,
    tools: &[ToolStatus],
    ffmpeg_cache: &SharedFfmpegPath,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
) {
    let now = now_ms();
    for status in tools {
        if let Err(err) = store.record_tool_status(status, now) {
            eprintln!(
                "spool-desktop: failed to persist tool status for {}: {err}",
                status.tool.binary_name()
            );
        }
    }
    update_ffmpeg_cache(ffmpeg_cache, tools);
    emit(evt_tx, waker, BackendEvent::ToolsUpdated(tools.to_vec()));
}

fn emit_snapshot(
    store: &SpoolStore,
    image_cache: &ImageCache,
    thumb_cache: &mut HashMap<String, Image>,
    next_seq: &mut u64,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
) {
    let seq = *next_seq;
    *next_seq = next_seq.saturating_add(1);
    match load_snapshot(store, seq, image_cache, thumb_cache) {
        Ok(snapshot) => emit(evt_tx, waker, BackendEvent::Loaded(snapshot)),
        Err(err) => report_store_err(evt_tx, waker, "Failed to load library", &err),
    }
}

fn emit_media_details(
    store: &SpoolStore,
    media_id: MediaId,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
) {
    match load_media_details(store, media_id) {
        Ok((transcript, clips)) => emit(
            evt_tx,
            waker,
            BackendEvent::MediaDetailsLoaded {
                media_id,
                transcript,
                clips,
            },
        ),
        Err(err) => report_store_err(evt_tx, waker, "Failed to load media details", &err),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "coordinator owns store, channels, worker handles, cancellation maps, cached ffmpeg path, UI waker, and shutdown flag"
)]
fn run_worker(
    paths: SpoolPaths,
    cmd_rx: Receiver<BackendCommand>,
    dl_tx: Sender<WorkerWork>,
    dl_workers: Vec<JoinHandle<()>>,
    evt_tx: Sender<BackendEvent>,
    cancel_flags: CancelMap,
    stop_modes: StopModeMap,
    waker: SharedWaker,
    ffmpeg_cache: SharedFfmpegPath,
    shutdown: Arc<AtomicBool>,
) {
    if let Err(err) = ensure_private_dir(&paths.data_dir) {
        emit(
            &evt_tx,
            &waker,
            BackendEvent::Error(format!("Failed to create data directory: {err}")),
        );
        return;
    }
    if let Err(err) = std::fs::create_dir_all(&paths.library_dir) {
        emit(
            &evt_tx,
            &waker,
            BackendEvent::Error(format!("Failed to create library directory: {err}")),
        );
    }

    let store = match SpoolStore::open(&paths.db_path) {
        Ok(store) => store,
        Err(err) => {
            emit(
                &evt_tx,
                &waker,
                BackendEvent::Error(format!("Failed to open Spool database: {err}")),
            );
            return;
        }
    };

    // Recover any jobs left active or queued by a crashed/killed session.
    match store.recover_interrupted_jobs(now_ms()) {
        Ok(0) => {}
        Ok(n) => {
            let noun = if n == 1 { "job" } else { "jobs" };
            emit(
                &evt_tx,
                &waker,
                BackendEvent::Notice(format!("Recovered {n} interrupted {noun}.")),
            );
        }
        Err(err) => {
            report_store_err(&evt_tx, &waker, "Failed to recover interrupted jobs", &err);
        }
    }

    // Load persisted UI settings once at startup so later reloads never overwrite active choices.
    let settings = load_persisted_settings(&store);
    emit(&evt_tx, &waker, BackendEvent::SettingsLoaded(settings));

    let doctor = ToolDoctor::standard();
    let image_cache = ImageCache::new(Arc::new(|| {}));
    let mut thumb_cache: HashMap<String, Image> = HashMap::new();
    let mut next_seq: u64 = 1;
    let mut pending: VecDeque<BackendCommand> = VecDeque::new();

    loop {
        let cmd = match pending.pop_front() {
            Some(c) => c,
            None => match cmd_rx.recv() {
                Ok(c) => c,
                Err(_) => break,
            },
        };

        match cmd {
            BackendCommand::ReloadAll => {
                // Coalesce consecutive queued ReloadAll requests into one snapshot query.
                let mut should_reload = true;
                while let Ok(next) = cmd_rx.try_recv() {
                    match next {
                        BackendCommand::ReloadAll => {}
                        BackendCommand::Shutdown => {
                            pending.push_front(BackendCommand::Shutdown);
                            should_reload = false;
                            break;
                        }
                        other => {
                            pending.push_back(other);
                            break;
                        }
                    }
                }
                if should_reload {
                    emit_snapshot(
                        &store,
                        &image_cache,
                        &mut thumb_cache,
                        &mut next_seq,
                        &evt_tx,
                        &waker,
                    );
                }
            }
            BackendCommand::LoadMediaDetails(media_id) => {
                emit_media_details(&store, media_id, &evt_tx, &waker);
            }
            BackendCommand::MediaUpdated(media_id) => {
                emit_snapshot(
                    &store,
                    &image_cache,
                    &mut thumb_cache,
                    &mut next_seq,
                    &evt_tx,
                    &waker,
                );
                emit_media_details(&store, media_id, &evt_tx, &waker);
            }
            BackendCommand::CopyTranscript(media_id) => {
                match store.get_transcript(media_id, None) {
                    Ok(Some(tr)) => emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::ClipboardCopy {
                            text: tr.plain_text,
                            notice: "Transcript copied to clipboard.".to_owned(),
                        },
                    ),
                    Ok(None) => emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Error("No transcript cached for this item.".to_owned()),
                    ),
                    Err(err) => {
                        report_store_err(&evt_tx, &waker, "Could not load transcript", &err)
                    }
                }
            }
            BackendCommand::SaveSetting { key, value } => {
                if let Err(err) = store.set_setting(&key, &value, now_ms()) {
                    report_store_err(
                        &evt_tx,
                        &waker,
                        &format!("Failed to save setting '{key}'"),
                        &err,
                    );
                }
            }
            BackendCommand::RefreshTools => {
                let report = doctor.probe_all();
                record_tool_statuses(&store, &report.tools, &ffmpeg_cache, &evt_tx, &waker);
            }
            BackendCommand::UpdateYtDlp => match doctor.update_yt_dlp() {
                Ok(msg) => {
                    emit(&evt_tx, &waker, BackendEvent::Notice(msg));
                    let report = doctor.probe_all();
                    record_tool_statuses(&store, &report.tools, &ffmpeg_cache, &evt_tx, &waker);
                }
                Err(err) => {
                    emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Error(format!("yt-dlp update failed: {err}")),
                    );
                }
            },
            BackendCommand::Grab {
                url,
                preset,
                quality,
                output_format,
                cookies,
            } => {
                let validated_url = match validate_media_url(&url) {
                    Ok(url) => url,
                    Err(err) => {
                        emit(
                            &evt_tx,
                            &waker,
                            BackendEvent::Error(format!("Invalid URL: {err}")),
                        );
                        continue;
                    }
                };
                let now = now_ms();
                let job_id = JobId::new();
                let job = JobRecord {
                    id: job_id,
                    url: validated_url.as_str().to_owned(),
                    preset,
                    quality: Some(quality),
                    output_format: Some(output_format),
                    cookies,
                    state: JobState::Queued,
                    source_agent: None,
                    media_id: None,
                    output_path: None,
                    error: None,
                    title: None,
                    uploader: None,
                    duration_seconds: None,
                    thumbnail_path: None,
                    created_at_ms: now,
                    updated_at_ms: now,
                };
                if let Err(err) = store.insert_job(&job) {
                    report_store_err(&evt_tx, &waker, "Failed to queue job", &err);
                    continue;
                }
                register_cancel_state(&cancel_flags, &stop_modes, job_id);
                emit_snapshot(
                    &store,
                    &image_cache,
                    &mut thumb_cache,
                    &mut next_seq,
                    &evt_tx,
                    &waker,
                );
                if let Err(err) = dl_tx.send(WorkerWork::Download(DownloadWork {
                    job_id,
                    url: validated_url.as_str().to_owned(),
                    preset,
                    quality: Some(quality),
                    output_format: Some(output_format),
                    cookies,
                })) {
                    cleanup_cancel_state(&cancel_flags, &stop_modes, job_id);
                    emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Error(format!("Download pool unavailable: {err}")),
                    );
                }
            }
            BackendCommand::CancelJob(job_id) => {
                set_stop_state(&cancel_flags, &stop_modes, job_id, STOP_CANCEL);
                match transition_job_logged(&store, job_id, JobState::Cancelled, None, None, None) {
                    Ok(_) => {
                        emit_snapshot(
                            &store,
                            &image_cache,
                            &mut thumb_cache,
                            &mut next_seq,
                            &evt_tx,
                            &waker,
                        );
                        emit(
                            &evt_tx,
                            &waker,
                            BackendEvent::Notice("Job cancelled.".to_owned()),
                        );
                    }
                    Err(err) => {
                        report_store_err(&evt_tx, &waker, "Could not cancel job", &err);
                    }
                }
            }
            BackendCommand::ResumeJob(job_id) => match store.get_job(job_id) {
                Ok(Some(job)) if job.state == JobState::Paused => {
                    match transition_job_logged(&store, job_id, JobState::Queued, None, None, None)
                    {
                        Ok(_) => {
                            register_cancel_state(&cancel_flags, &stop_modes, job_id);
                            emit_snapshot(
                                &store,
                                &image_cache,
                                &mut thumb_cache,
                                &mut next_seq,
                                &evt_tx,
                                &waker,
                            );
                            if let Err(err) = dl_tx.send(WorkerWork::Download(DownloadWork {
                                job_id,
                                url: job.url,
                                preset: job.preset,
                                quality: job.quality,
                                output_format: job.output_format,
                                cookies: job.cookies,
                            })) {
                                cleanup_cancel_state(&cancel_flags, &stop_modes, job_id);
                                emit(
                                    &evt_tx,
                                    &waker,
                                    BackendEvent::Error(format!(
                                        "Download pool unavailable: {err}"
                                    )),
                                );
                            }
                        }
                        Err(err) => {
                            report_store_err(&evt_tx, &waker, "Could not resume job", &err);
                        }
                    }
                }
                Ok(Some(_)) => {
                    emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Notice("Job is not paused.".to_owned()),
                    );
                }
                Ok(None) => {
                    emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Error("Job not found.".to_owned()),
                    );
                }
                Err(err) => report_store_err(&evt_tx, &waker, "Could not load job", &err),
            },
            BackendCommand::RetryJob(job_id) => match store.get_job(job_id) {
                Ok(Some(job)) => {
                    match transition_job_logged(&store, job_id, JobState::Queued, None, None, None)
                    {
                        Ok(_) => {
                            register_cancel_state(&cancel_flags, &stop_modes, job_id);
                            emit_snapshot(
                                &store,
                                &image_cache,
                                &mut thumb_cache,
                                &mut next_seq,
                                &evt_tx,
                                &waker,
                            );
                            if let Err(err) = dl_tx.send(WorkerWork::Download(DownloadWork {
                                job_id,
                                url: job.url,
                                preset: job.preset,
                                quality: job.quality,
                                output_format: job.output_format,
                                cookies: job.cookies,
                            })) {
                                cleanup_cancel_state(&cancel_flags, &stop_modes, job_id);
                                emit(
                                    &evt_tx,
                                    &waker,
                                    BackendEvent::Error(format!(
                                        "Download pool unavailable: {err}"
                                    )),
                                );
                            }
                        }
                        Err(err) => {
                            report_store_err(&evt_tx, &waker, "Could not retry job", &err);
                        }
                    }
                }
                Ok(None) => {
                    emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Error("Job not found.".to_owned()),
                    );
                }
                Err(err) => report_store_err(&evt_tx, &waker, "Could not load job", &err),
            },
            BackendCommand::DeleteJob(job_id) => match store.delete_job(job_id) {
                Ok(deleted) => {
                    emit_snapshot(
                        &store,
                        &image_cache,
                        &mut thumb_cache,
                        &mut next_seq,
                        &evt_tx,
                        &waker,
                    );
                    let msg = if deleted {
                        "Removed job from queue."
                    } else {
                        "Job was not found."
                    };
                    emit(&evt_tx, &waker, BackendEvent::Notice(msg.to_owned()));
                }
                Err(StoreError::JobInFlight(_)) => {
                    emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Error(
                            "Cannot remove an active job. Cancel or pause it first.".to_owned(),
                        ),
                    );
                }
                Err(err) => report_store_err(&evt_tx, &waker, "Could not remove job", &err),
            },
            BackendCommand::ClearJobs(states) => match store.clear_jobs(&states) {
                Ok(cleared) => {
                    emit_snapshot(
                        &store,
                        &image_cache,
                        &mut thumb_cache,
                        &mut next_seq,
                        &evt_tx,
                        &waker,
                    );
                    let msg = format_cleared_notice(cleared, &states);
                    emit(&evt_tx, &waker, BackendEvent::Notice(msg));
                }
                Err(err) => report_store_err(&evt_tx, &waker, "Could not clear jobs", &err),
            },
            BackendCommand::DeleteMedia(media_id) => match store.delete_media(media_id) {
                Ok(deleted) => {
                    emit_snapshot(
                        &store,
                        &image_cache,
                        &mut thumb_cache,
                        &mut next_seq,
                        &evt_tx,
                        &waker,
                    );
                    let msg = if deleted {
                        "Removed item from library."
                    } else {
                        "Media item was not found."
                    };
                    emit(&evt_tx, &waker, BackendEvent::Notice(msg.to_owned()));
                }
                Err(err) => report_store_err(&evt_tx, &waker, "Could not delete media item", &err),
            },
            BackendCommand::FetchTranscript {
                media_id,
                language,
                cookies,
            } => {
                emit(
                    &evt_tx,
                    &waker,
                    BackendEvent::Notice("Fetching transcript...".to_owned()),
                );
                if let Err(err) = dl_tx.send(WorkerWork::FetchTranscript {
                    media_id,
                    language,
                    cookies,
                }) {
                    emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Error(format!("Worker pool unavailable: {err}")),
                    );
                }
            }
            BackendCommand::CreateClip { media_id, from, to } => {
                emit(
                    &evt_tx,
                    &waker,
                    BackendEvent::Notice("Creating clip...".to_owned()),
                );
                if let Err(err) = dl_tx.send(WorkerWork::CreateClip { media_id, from, to }) {
                    emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Error(format!("Worker pool unavailable: {err}")),
                    );
                }
            }
            BackendCommand::AddSubscription { url, preset } => {
                let validated_url = match validate_media_url(&url) {
                    Ok(url) => url,
                    Err(err) => {
                        emit(
                            &evt_tx,
                            &waker,
                            BackendEvent::Error(format!("Invalid subscription URL: {err}")),
                        );
                        continue;
                    }
                };
                let sub = SubscriptionRecord {
                    id: SubscriptionId::new(),
                    url: validated_url.as_str().to_owned(),
                    title: None,
                    preset,
                    last_checked_ms: None,
                    created_at_ms: now_ms(),
                };
                match store.insert_subscription(&sub) {
                    Ok(()) => {
                        emit_snapshot(
                            &store,
                            &image_cache,
                            &mut thumb_cache,
                            &mut next_seq,
                            &evt_tx,
                            &waker,
                        );
                        emit(
                            &evt_tx,
                            &waker,
                            BackendEvent::Notice("Added subscription.".to_owned()),
                        );
                    }
                    Err(err) => {
                        report_store_err(&evt_tx, &waker, "Failed to add subscription", &err);
                    }
                }
            }
            BackendCommand::DeleteSubscription(sub_id) => match store.delete_subscription(sub_id) {
                Ok(deleted) => {
                    emit_snapshot(
                        &store,
                        &image_cache,
                        &mut thumb_cache,
                        &mut next_seq,
                        &evt_tx,
                        &waker,
                    );
                    let msg = if deleted {
                        "Removed subscription."
                    } else {
                        "Subscription was not found."
                    };
                    emit(&evt_tx, &waker, BackendEvent::Notice(msg.to_owned()));
                }
                Err(err) => {
                    report_store_err(&evt_tx, &waker, "Could not remove subscription", &err)
                }
            },
            BackendCommand::PollSubscriptions { grab, cookies } => {
                let msg = if grab {
                    "Polling subscriptions and queueing new items..."
                } else {
                    "Polling subscriptions..."
                };
                emit(&evt_tx, &waker, BackendEvent::Notice(msg.to_owned()));
                if let Err(err) = dl_tx.send(WorkerWork::PollSubscriptions { grab, cookies }) {
                    emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Error(format!("Worker pool unavailable: {err}")),
                    );
                }
            }
            BackendCommand::OpenPath(path) => {
                open_or_reveal_path(&path, false, &evt_tx, &waker);
            }
            BackendCommand::RevealPath(path) => {
                open_or_reveal_path(&path, true, &evt_tx, &waker);
            }
            BackendCommand::Shutdown => break,
        }
    }

    // Signal active downloads and subprocesses to stop cleanly, close the queue, and join workers.
    shutdown.store(true, Ordering::Release);
    pause_all_active_downloads(&cancel_flags, &stop_modes);
    drop(dl_tx);
    for handle in dl_workers {
        if handle.join().is_err() {
            eprintln!("spool-desktop: download worker thread panicked on shutdown");
        }
    }
}

fn format_cleared_notice(cleared: usize, states: &[JobState]) -> String {
    if cleared == 0 {
        return "No matching jobs to clear.".to_owned();
    }
    let noun = if cleared == 1 { "job" } else { "jobs" };
    let label = if states == [JobState::Completed] {
        "completed "
    } else if states
        .iter()
        .any(|s| matches!(s, JobState::Failed | JobState::Cancelled))
    {
        "failed "
    } else {
        ""
    };
    format!("Cleared {cleared} {label}{noun}.")
}

struct GrabRequest<'a> {
    existing_job_id: Option<JobId>,
    raw_url: &'a str,
    preset: Preset,
    quality: Option<VideoQuality>,
    output_format: Option<OutputFormat>,
    cookies: BrowserCookies,
}

fn fail_existing_job(
    store: &SpoolStore,
    job_id: Option<JobId>,
    message: &str,
    coord_tx: &Sender<BackendCommand>,
    shutdown: &AtomicBool,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
) {
    if let Some(id) = job_id {
        if let Err(err) =
            transition_job_logged(store, id, JobState::Failed, None, None, Some(message))
        {
            eprintln!("spool-desktop: failed to mark job {id} failed: {err}");
        }
        send_coord(coord_tx, shutdown, BackendCommand::ReloadAll);
    }
    emit(evt_tx, waker, BackendEvent::Error(message.to_owned()));
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker grab handler passes shared store, tool doctor, paths, channels, cancel maps, cached ffmpeg path, and shutdown flag"
)]
fn handle_grab(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    paths: &SpoolPaths,
    req: GrabRequest<'_>,
    coord_tx: &Sender<BackendCommand>,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    ffmpeg_cache: &SharedFfmpegPath,
    shutdown: &AtomicBool,
) {
    let GrabRequest {
        existing_job_id,
        raw_url,
        preset,
        quality,
        output_format,
        cookies,
    } = req;

    // Install RAII cleanup immediately when an existing job ID was already registered.
    let mut guard = ActiveJobGuard {
        cancel_flags,
        stop_modes,
        job_id: existing_job_id,
    };

    let url = match validate_media_url(raw_url) {
        Ok(url) => url,
        Err(err) => {
            fail_existing_job(
                store,
                existing_job_id,
                &format!("Invalid URL: {err}"),
                coord_tx,
                shutdown,
                evt_tx,
                waker,
            );
            return;
        }
    };

    let Some(yt_dlp) = doctor.resolve_binary(ToolKind::YtDlp) else {
        fail_existing_job(
            store,
            existing_job_id,
            "yt-dlp is not installed. Open Tools to update or install it.",
            coord_tx,
            shutdown,
            evt_tx,
            waker,
        );
        return;
    };
    let js_runtime = doctor.resolve_js_runtime();
    let ffmpeg_path = ffmpeg_cache
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .or_else(|| doctor.resolve_binary(ToolKind::Ffmpeg));

    let (job_id, existing_job) = if let Some(id) = existing_job_id {
        let existing = match store.get_job(id) {
            Ok(job) => job,
            Err(err) => {
                eprintln!("spool-desktop: failed to read job {id}: {err}");
                None
            }
        };
        (id, existing)
    } else {
        let now = now_ms();
        let id = JobId::new();
        let job = JobRecord {
            id,
            url: url.as_str().to_owned(),
            preset,
            quality,
            output_format,
            cookies,
            state: JobState::Queued,
            source_agent: None,
            media_id: None,
            output_path: None,
            error: None,
            title: None,
            uploader: None,
            duration_seconds: None,
            thumbnail_path: None,
            created_at_ms: now,
            updated_at_ms: now,
        };
        if let Err(err) = store.insert_job(&job) {
            report_store_err(evt_tx, waker, "Failed to queue job", &err);
            return;
        }
        register_cancel_state(cancel_flags, stop_modes, id);
        guard.set(id);
        (id, None)
    };

    let cancel_flag = cancel_flags
        .lock()
        .ok()
        .map(|mut flags| {
            Arc::clone(
                flags
                    .entry(job_id)
                    .or_insert_with(|| Arc::new(AtomicBool::new(false))),
            )
        })
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let stop_mode = stop_modes
        .lock()
        .ok()
        .map(|mut modes| {
            Arc::clone(
                modes
                    .entry(job_id)
                    .or_insert_with(|| Arc::new(AtomicU8::new(STOP_NONE))),
            )
        })
        .unwrap_or_else(|| Arc::new(AtomicU8::new(STOP_NONE)));

    if cancel_flag.load(Ordering::Acquire) {
        if stop_mode.load(Ordering::Acquire) == STOP_PAUSE {
            if let Err(err) =
                transition_job_logged(store, job_id, JobState::Paused, None, None, None)
            {
                report_store_err(evt_tx, waker, "Failed to pause job", &err);
            } else {
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::Notice("Download paused. Click Resume to continue.".to_owned()),
                );
            }
            send_coord(coord_tx, shutdown, BackendCommand::ReloadAll);
        }
        return;
    }

    if let Err(err) = transition_job_logged(store, job_id, JobState::Probing, None, None, None) {
        report_store_err(evt_tx, waker, "Failed to start probing job", &err);
        send_coord(coord_tx, shutdown, BackendCommand::ReloadAll);
        return;
    }
    send_coord(coord_tx, shutdown, BackendCommand::ReloadAll);
    emit(
        evt_tx,
        waker,
        BackendEvent::Progress(ProgressEvent {
            job_id,
            state: JobState::Probing,
            percent: None,
            bytes_downloaded: 0,
            total_bytes: None,
            speed_bytes_per_sec: None,
            eta_seconds: None,
            message: Some("Fetching metadata...".to_owned()),
        }),
    );

    let has_existing_meta = existing_job
        .as_ref()
        .is_some_and(|j| j.title.as_deref().is_some_and(|t| !t.trim().is_empty()));
    let probe = if has_existing_meta {
        None
    } else {
        match probe_url_with_options(
            &yt_dlp,
            &url,
            None,
            cookies,
            DEFAULT_PROBE_TIMEOUT,
            Some(&cancel_flag),
        ) {
            Ok(p) => Some(p),
            Err(EngineError::Cancelled { .. }) => None,
            Err(err) => {
                eprintln!("spool-desktop: metadata probe failed for job {job_id}: {err}");
                None
            }
        }
    };

    let mut thumbnail_path: Option<String> =
        existing_job.as_ref().and_then(|j| j.thumbnail_path.clone());
    if let Some(ref p) = probe {
        if let Some(ref thumb_url) = p.thumbnail_url {
            let thumb_dest = paths.data_dir.join("thumbs").join(format!("{job_id}.img"));
            match fetch_thumbnail(thumb_url, &thumb_dest) {
                Ok(saved) => thumbnail_path = Some(saved.display().to_string()),
                Err(err) => {
                    eprintln!("spool-desktop: thumbnail fetch failed for job {job_id}: {err}");
                }
            }
        }
        let title = Some(p.title.trim()).filter(|t| !t.is_empty());
        if let Err(err) = store.update_job_metadata(
            job_id,
            title,
            p.uploader.as_deref(),
            p.duration_seconds,
            thumbnail_path.as_deref(),
            now_ms(),
        ) {
            eprintln!("spool-desktop: failed to update metadata for job {job_id}: {err}");
        }
    }

    if cancel_flag.load(Ordering::Acquire) {
        if stop_mode.load(Ordering::Acquire) == STOP_PAUSE {
            if let Err(err) =
                transition_job_logged(store, job_id, JobState::Paused, None, None, None)
            {
                report_store_err(evt_tx, waker, "Failed to pause job", &err);
            } else {
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::Notice("Download paused. Click Resume to continue.".to_owned()),
                );
            }
        } else if let Err(err) = transition_job_logged(
            store,
            job_id,
            JobState::Cancelled,
            None,
            None,
            Some("Cancelled while probing"),
        ) {
            eprintln!("spool-desktop: failed to mark job {job_id} cancelled while probing: {err}");
        }
        send_coord(coord_tx, shutdown, BackendCommand::ReloadAll);
        return;
    }

    if let Err(err) = transition_job_logged(store, job_id, JobState::Downloading, None, None, None)
    {
        report_store_err(evt_tx, waker, "Failed to start downloading job", &err);
        send_coord(coord_tx, shutdown, BackendCommand::ReloadAll);
        return;
    }
    send_coord(coord_tx, shutdown, BackendCommand::ReloadAll);
    emit(
        evt_tx,
        waker,
        BackendEvent::Progress(ProgressEvent {
            job_id,
            state: JobState::Downloading,
            percent: None,
            bytes_downloaded: 0,
            total_bytes: None,
            speed_bytes_per_sec: None,
            eta_seconds: None,
            message: Some("Starting download...".to_owned()),
        }),
    );

    let progress_tx = evt_tx.clone();
    let progress_waker = Arc::clone(waker);
    let result = grab_url_with_cookies(
        &yt_dlp,
        job_id,
        &url,
        preset,
        quality,
        output_format,
        &paths.library_dir,
        None,
        js_runtime
            .as_ref()
            .map(|(tool, path)| (*tool, path.as_path())),
        ffmpeg_path.as_deref(),
        None,
        cookies,
        DEFAULT_GRAB_TIMEOUT,
        Some(&cancel_flag),
        |event| {
            emit(&progress_tx, &progress_waker, BackendEvent::Progress(event));
        },
    );

    let mode = stop_mode.load(Ordering::Acquire);

    match result {
        Ok(grab) => {
            // Guard PostProcessing -> Completed race against late pause/cancel.
            if cancel_flag.load(Ordering::Acquire) {
                if mode == STOP_PAUSE {
                    if let Err(err) =
                        transition_job_logged(store, job_id, JobState::Paused, None, None, None)
                    {
                        report_store_err(evt_tx, waker, "Failed to pause job", &err);
                    } else {
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Notice(
                                "Download paused. Click Resume to continue.".to_owned(),
                            ),
                        );
                    }
                } else {
                    if let Err(err) = transition_job_logged(
                        store,
                        job_id,
                        JobState::Cancelled,
                        None,
                        None,
                        Some("Cancelled before completion"),
                    ) {
                        eprintln!(
                            "spool-desktop: failed to mark job {job_id} cancelled before completion: {err}"
                        );
                    }
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice("Job cancelled.".to_owned()),
                    );
                }
                send_coord(coord_tx, shutdown, BackendCommand::ReloadAll);
                return;
            }

            let output_path = grab.file_path.as_ref().map(|p| p.display().to_string());
            let media_id = if preset == Preset::SubsOnly {
                None
            } else if let Some(ref file_path) = grab.file_path {
                let path_str = file_path.display().to_string();
                let size_bytes = std::fs::metadata(file_path).map(|m| m.len()).unwrap_or(0);
                let title = probe
                    .as_ref()
                    .map(|p| p.title.trim())
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        existing_job
                            .as_ref()
                            .and_then(|j| j.title.as_deref())
                            .map(str::trim)
                            .filter(|t| !t.is_empty())
                            .map(str::to_owned)
                    })
                    .or_else(|| {
                        file_path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "Untitled".to_owned());
                let uploader = probe
                    .as_ref()
                    .and_then(|p| p.uploader.clone())
                    .or_else(|| existing_job.as_ref().and_then(|j| j.uploader.clone()));
                let duration_seconds = probe
                    .as_ref()
                    .and_then(|p| p.duration_seconds)
                    .or_else(|| existing_job.as_ref().and_then(|j| j.duration_seconds));
                let media_record = MediaRecord {
                    id: MediaId::new(),
                    url: url.as_str().to_owned(),
                    title,
                    uploader,
                    duration_seconds,
                    file_path: path_str,
                    codec: None,
                    size_bytes,
                    thumbnail_path,
                    created_at_ms: now_ms(),
                };
                match store.insert_media(&media_record) {
                    Ok(()) => Some(media_record.id),
                    Err(err) => {
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Notice(format!(
                                "Download saved, but failed to index in library: {err}"
                            )),
                        );
                        None
                    }
                }
            } else {
                None
            };

            match transition_job_logged(
                store,
                job_id,
                JobState::Completed,
                output_path.as_deref(),
                media_id,
                None,
            ) {
                Ok(_) => {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice("Download completed.".to_owned()),
                    );
                }
                Err(StoreError::InvalidTransition { from, .. }) => {
                    // Concurrent cancel/pause won the race; remove the orphan media record.
                    if let Some(id) = media_id
                        && let Err(err) = store.delete_media(id)
                    {
                        eprintln!("spool-desktop: failed to roll back media {id}: {err}");
                    }
                    eprintln!(
                        "spool-desktop: skipped completing job {job_id} because it is now {from:?}"
                    );
                }
                Err(err) => {
                    if let Some(id) = media_id
                        && let Err(del_err) = store.delete_media(id)
                    {
                        eprintln!("spool-desktop: failed to roll back media {id}: {del_err}");
                    }
                    report_store_err(evt_tx, waker, "Failed to finalize completed job", &err);
                }
            }
        }
        Err(err) => {
            let cancelled =
                matches!(err, EngineError::Cancelled { .. }) || cancel_flag.load(Ordering::Acquire);
            if cancelled && mode == STOP_PAUSE {
                if let Err(store_err) =
                    transition_job_logged(store, job_id, JobState::Paused, None, None, None)
                {
                    report_store_err(evt_tx, waker, "Failed to pause job", &store_err);
                } else {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice(
                            "Download paused. Click Resume to continue.".to_owned(),
                        ),
                    );
                }
            } else if cancelled {
                let msg = err.to_string();
                if let Err(store_err) = transition_job_logged(
                    store,
                    job_id,
                    JobState::Cancelled,
                    None,
                    None,
                    Some(&msg),
                ) {
                    eprintln!("spool-desktop: failed to mark job {job_id} cancelled: {store_err}");
                }
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::Notice("Job cancelled.".to_owned()),
                );
            } else {
                let msg = err.to_string();
                if let Err(store_err) =
                    transition_job_logged(store, job_id, JobState::Failed, None, None, Some(&msg))
                {
                    eprintln!("spool-desktop: failed to mark job {job_id} failed: {store_err}");
                }
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::Error(format!("Grab failed: {msg}")),
                );
            }
        }
    }

    send_coord(coord_tx, shutdown, BackendCommand::ReloadAll);
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker transcript handler passes shared store, tool doctor, paths, coordinator sender, channels, and shutdown flag"
)]
fn handle_fetch_transcript(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    paths: &SpoolPaths,
    media_id: MediaId,
    language: &str,
    cookies: BrowserCookies,
    coord_tx: &Sender<BackendCommand>,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
    shutdown: &AtomicBool,
) {
    let media = match store.get_media(media_id) {
        Ok(Some(item)) => item,
        Ok(None) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error("Media item was not found.".to_owned()),
            );
            return;
        }
        Err(err) => {
            report_store_err(evt_tx, waker, "Could not load media item", &err);
            return;
        }
    };

    let url = match validate_media_url(&media.url) {
        Ok(url) => url,
        Err(err) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Invalid media URL: {err}")),
            );
            return;
        }
    };

    let Some(yt_dlp) = doctor.resolve_binary(ToolKind::YtDlp) else {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(
                "yt-dlp is not installed. Open Tools to update or install it.".to_owned(),
            ),
        );
        return;
    };
    let js_runtime = doctor.resolve_js_runtime();

    let work_dir = paths
        .data_dir
        .join("tmp-subs")
        .join(format!("{media_id}-{}", now_ms()));
    if let Err(err) = std::fs::create_dir_all(&work_dir) {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(format!("Failed to create subtitle work directory: {err}")),
        );
        return;
    }

    let result = fetch_subtitles_with_cookies(
        &yt_dlp,
        &url,
        language,
        &work_dir,
        js_runtime
            .as_ref()
            .map(|(tool, path)| (*tool, path.as_path())),
        cookies,
        Some(shutdown),
    );
    if let Err(err) = std::fs::remove_dir_all(&work_dir) {
        eprintln!(
            "spool-desktop: failed to clean subtitle temp dir '{}': {err}",
            work_dir.display()
        );
    }

    let fetched = match result {
        Ok(fetched) => fetched,
        Err(EngineError::Cancelled { .. }) if shutdown.load(Ordering::Acquire) => return,
        Err(err) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Transcript fetch failed: {err}")),
            );
            return;
        }
    };

    let (segments, plain_text) = clean_subtitles(&fetched.raw);
    if segments.is_empty() && plain_text.trim().is_empty() {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error("No subtitles available for this item.".to_owned()),
        );
        return;
    }

    let record = TranscriptRecord {
        media_id,
        language: fetched.language,
        plain_text,
        segments,
        created_at_ms: now_ms(),
    };
    if let Err(err) = store.upsert_transcript(&record) {
        report_store_err(evt_tx, waker, "Failed to save transcript", &err);
        return;
    }

    send_coord(coord_tx, shutdown, BackendCommand::MediaUpdated(media_id));
    emit(
        evt_tx,
        waker,
        BackendEvent::Notice("Transcript fetched and indexed.".to_owned()),
    );
}

fn build_clip_output_path(
    library_dir: &Path,
    input_path: &Path,
    start_sec: u64,
    end_sec: u64,
) -> PathBuf {
    let stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("clip");
    let ext = input_path
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("mp4");
    library_dir.join(format!("{stem}-clip-{start_sec}-{end_sec}.{ext}"))
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker clip handler passes shared store, tool doctor, paths, coordinator sender, channels, cached ffmpeg path, and shutdown flag"
)]
fn handle_create_clip(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    paths: &SpoolPaths,
    media_id: MediaId,
    from: &str,
    to: &str,
    coord_tx: &Sender<BackendCommand>,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
    ffmpeg_cache: &SharedFfmpegPath,
    shutdown: &AtomicBool,
) {
    let media = match store.get_media(media_id) {
        Ok(Some(item)) => item,
        Ok(None) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error("Media item was not found.".to_owned()),
            );
            return;
        }
        Err(err) => {
            report_store_err(evt_tx, waker, "Could not load media item", &err);
            return;
        }
    };

    let start_sec = match parse_timestamp_seconds(from) {
        Ok(s) => s,
        Err(err) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Invalid start timestamp: {err}")),
            );
            return;
        }
    };
    let end_sec = match parse_timestamp_seconds(to) {
        Ok(s) => s,
        Err(err) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Invalid end timestamp: {err}")),
            );
            return;
        }
    };
    if let Err(err) = validate_clip_range(start_sec, end_sec, media.duration_seconds) {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(format!("Invalid clip range: {err}")),
        );
        return;
    }

    let Some(ffmpeg) = ffmpeg_cache
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .or_else(|| doctor.resolve_binary(ToolKind::Ffmpeg))
    else {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(
                "ffmpeg is not installed. Open Tools to check its status.".to_owned(),
            ),
        );
        return;
    };

    let input_path = Path::new(&media.file_path);
    let output_path = build_clip_output_path(&paths.library_dir, input_path, start_sec, end_sec);
    if let Err(err) = clip_media(
        &ffmpeg,
        input_path,
        &output_path,
        start_sec,
        end_sec,
        DEFAULT_CLIP_TIMEOUT,
        Some(shutdown),
    ) {
        if matches!(err, EngineError::Cancelled { .. }) && shutdown.load(Ordering::Acquire) {
            return;
        }
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(format!("Failed to create clip: {err}")),
        );
        return;
    }

    let clip = ClipRecord {
        id: ClipId::new(),
        media_id,
        start_seconds: start_sec,
        end_seconds: end_sec,
        file_path: output_path.display().to_string(),
        created_at_ms: now_ms(),
    };
    if let Err(err) = store.insert_clip(&clip) {
        report_store_err(
            evt_tx,
            waker,
            "Clip saved, but failed to index in library",
            &err,
        );
        return;
    }

    send_coord(coord_tx, shutdown, BackendCommand::MediaUpdated(media_id));
    emit(
        evt_tx,
        waker,
        BackendEvent::Notice("Clip saved.".to_owned()),
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(desktop-open): launch Finder or default media player and reap child on helper thread"
)]
fn open_or_reveal_path(
    path: &str,
    reveal: bool,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
) {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        if reveal {
            c.arg("-R");
        }
        c.arg(path);
        c
    };

    #[cfg(not(target_os = "macos"))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        if reveal {
            let target = Path::new(path)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new(path));
            c.arg(target);
        } else {
            c.arg(path);
        }
        c
    };

    let verb = if reveal { "reveal" } else { "open" };
    match cmd.spawn() {
        Ok(mut child) => {
            let owned_path = path.to_owned();
            if let Err(err) = std::thread::Builder::new()
                .name("spool-reap-open".to_owned())
                .spawn(move || match child.wait() {
                    Ok(status) if !status.success() => {
                        eprintln!(
                            "spool-desktop: {verb} '{owned_path}' exited with status {status}"
                        );
                    }
                    Ok(_) => {}
                    Err(err) => {
                        eprintln!("spool-desktop: failed waiting on {verb} '{owned_path}': {err}");
                    }
                })
            {
                eprintln!("spool-desktop: failed to spawn reaper thread for {verb}: {err}");
            }
        }
        Err(err) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Notice(format!("Failed to {verb} '{path}': {err}")),
            );
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker subscription poll handler passes shared store, doctor, queues, cancel maps, channels, and shutdown flag"
)]
fn handle_poll_subscriptions(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    dl_tx: &Sender<WorkerWork>,
    coord_tx: &Sender<BackendCommand>,
    grab: bool,
    cookies: BrowserCookies,
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
    shutdown: &AtomicBool,
) {
    let subs = match store.list_subscriptions() {
        Ok(subs) => subs,
        Err(err) => {
            report_store_err(evt_tx, waker, "Failed to load subscriptions", &err);
            return;
        }
    };
    if subs.is_empty() {
        emit(
            evt_tx,
            waker,
            BackendEvent::Notice("No subscriptions to poll.".to_owned()),
        );
        return;
    }
    let Some(yt_dlp) = doctor.resolve_binary(ToolKind::YtDlp) else {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(
                "yt-dlp is not installed. Open Tools to update or install it.".to_owned(),
            ),
        );
        return;
    };

    let mut new_count = 0usize;
    let mut queued_count = 0usize;
    let mut failed_subs = 0usize;
    let mut last_error: Option<String> = None;

    for sub in subs {
        if shutdown.load(Ordering::Acquire) {
            return;
        }
        let url = match validate_media_url(&sub.url) {
            Ok(url) => url,
            Err(err) => {
                failed_subs += 1;
                last_error = Some(format!("Invalid subscription URL '{}': {err}", sub.url));
                continue;
            }
        };
        let entries = match list_playlist_entries(
            &yt_dlp,
            &url,
            DEFAULT_SUBSCRIPTION_POLL_LIMIT,
            None,
            Some(shutdown),
        ) {
            Ok(entries) => entries,
            Err(EngineError::Cancelled { .. }) if shutdown.load(Ordering::Acquire) => return,
            Err(err) => {
                failed_subs += 1;
                last_error = Some(format!("Failed to poll '{}': {err}", sub.url));
                continue;
            }
        };
        for entry in entries {
            match store.has_media_url(&entry.url) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    eprintln!(
                        "spool-desktop: failed to check media URL '{}': {err}",
                        entry.url
                    );
                    continue;
                }
            }
            new_count += 1;
            if !grab {
                continue;
            }
            let Ok(entry_url) = validate_media_url(&entry.url) else {
                continue;
            };
            let now = now_ms();
            let job_id = JobId::new();
            let title = (!entry.title.trim().is_empty()).then(|| entry.title.trim().to_owned());
            let job = JobRecord {
                id: job_id,
                url: entry_url.as_str().to_owned(),
                preset: sub.preset,
                quality: None,
                output_format: None,
                cookies,
                state: JobState::Queued,
                source_agent: None,
                media_id: None,
                output_path: None,
                error: None,
                title,
                uploader: None,
                duration_seconds: None,
                thumbnail_path: None,
                created_at_ms: now,
                updated_at_ms: now,
            };
            match store.insert_job(&job) {
                Ok(()) => {
                    register_cancel_state(cancel_flags, stop_modes, job_id);
                    if let Err(err) = dl_tx.send(WorkerWork::Download(DownloadWork {
                        job_id,
                        url: entry_url.as_str().to_owned(),
                        preset: sub.preset,
                        quality: None,
                        output_format: None,
                        cookies,
                    })) {
                        cleanup_cancel_state(cancel_flags, stop_modes, job_id);
                        eprintln!("spool-desktop: failed to dispatch subscription job: {err}");
                    } else {
                        queued_count += 1;
                    }
                }
                Err(err) => {
                    eprintln!("spool-desktop: failed to insert subscription job: {err}");
                }
            }
        }
        if let Err(err) = store.mark_subscription_checked(sub.id, now_ms()) {
            eprintln!(
                "spool-desktop: failed to mark subscription {} checked: {err}",
                sub.id
            );
        }
    }

    send_coord(coord_tx, shutdown, BackendCommand::ReloadAll);

    if failed_subs > 0 && new_count == 0 {
        let msg = last_error.unwrap_or_else(|| "Failed to poll subscriptions.".to_owned());
        emit(evt_tx, waker, BackendEvent::Error(msg));
    } else if grab {
        let noun = if queued_count == 1 { "item" } else { "items" };
        emit(
            evt_tx,
            waker,
            BackendEvent::Notice(format!(
                "Poll complete: {new_count} new, queued {queued_count} {noun}."
            )),
        );
    } else {
        let noun = if new_count == 1 { "item" } else { "items" };
        emit(
            evt_tx,
            waker,
            BackendEvent::Notice(format!("Poll complete: {new_count} new {noun}.")),
        );
    }
}

fn load_snapshot(
    store: &SpoolStore,
    seq: u64,
    image_cache: &ImageCache,
    thumb_cache: &mut HashMap<String, Image>,
) -> Result<StoreSnapshot, StoreError> {
    let jobs = store.list_jobs(None, MAX_LIST_ROWS)?;
    let media = store.list_media(MAX_LIST_ROWS)?;
    let media_meta: HashMap<MediaId, MediaSummaryMeta> = store
        .list_media_meta()?
        .into_iter()
        .map(|meta| (meta.media_id, meta))
        .collect();
    let subscriptions = store.list_subscriptions()?;
    let tools = store.list_tool_statuses()?;

    let mut active_paths: HashSet<String> = HashSet::new();
    for path in jobs
        .iter()
        .filter_map(|j| j.thumbnail_path.as_deref())
        .chain(media.iter().filter_map(|m| m.thumbnail_path.as_deref()))
    {
        if !active_paths.insert(path.to_owned()) {
            continue;
        }
        if thumb_cache.contains_key(path) {
            continue;
        }
        if let Ok(bytes) = std::fs::read(path)
            && !bytes.is_empty()
        {
            let img = image_cache.load(Arc::<[u8]>::from(bytes));
            thumb_cache.insert(path.to_owned(), img);
        }
    }
    thumb_cache.retain(|path, _| active_paths.contains(path));

    Ok(StoreSnapshot {
        seq,
        loaded_at_ms: now_ms(),
        jobs,
        media,
        media_meta,
        subscriptions,
        tools,
        thumbnails: thumb_cache.clone(),
    })
}

fn load_media_details(
    store: &SpoolStore,
    media_id: MediaId,
) -> Result<(Option<TranscriptRecord>, Vec<ClipRecord>), StoreError> {
    let transcript = store.get_transcript(media_id, None)?;
    let clips = store.list_clips(media_id)?;
    Ok((transcript, clips))
}

#[cfg(unix)]
fn wake_notify_socket(socket_path: &Path) {
    use std::os::unix::net::UnixStream;
    if let Err(err) = UnixStream::connect(socket_path)
        && !matches!(
            err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
        )
    {
        eprintln!(
            "spool-desktop: failed to wake notify socket '{}': {err}",
            socket_path.display()
        );
    }
}

#[cfg(not(unix))]
fn wake_notify_socket(_socket_path: &Path) {}

#[cfg(unix)]
fn run_notify_socket(socket_path: &Path, cmd_tx: &Sender<BackendCommand>, shutdown: &AtomicBool) {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    if let Some(parent) = socket_path.parent()
        && let Err(err) = ensure_private_dir(parent)
    {
        eprintln!(
            "spool-desktop: failed to prepare socket dir '{}': {err}",
            parent.display()
        );
        return;
    }

    if let Err(err) = std::fs::remove_file(socket_path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!(
            "spool-desktop: failed to remove stale socket '{}': {err}",
            socket_path.display()
        );
    }

    let listener = match UnixListener::bind(socket_path) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!(
                "spool-desktop: failed to bind notify socket '{}': {err}",
                socket_path.display()
            );
            return;
        }
    };

    if let Err(err) = std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))
    {
        eprintln!(
            "spool-desktop: failed to set 0600 mode on socket '{}': {err}",
            socket_path.display()
        );
    }

    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                if let Err(err) = stream.set_read_timeout(Some(SOCKET_READ_TIMEOUT)) {
                    eprintln!("spool-desktop: failed to set socket read timeout: {err}");
                }
                let mut buf = [0_u8; SOCKET_MAX_READ_BYTES];
                let mut total = 0usize;
                while total < buf.len() {
                    match stream.read(&mut buf[total..]) {
                        Ok(0) => break,
                        Ok(n) => total += n,
                        Err(err)
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::WouldBlock
                                    | std::io::ErrorKind::TimedOut
                                    | std::io::ErrorKind::Interrupted
                            ) =>
                        {
                            break;
                        }
                        Err(err) => {
                            eprintln!("spool-desktop: notify socket read error: {err}");
                            break;
                        }
                    }
                }
                if total > 0 && !shutdown.load(Ordering::Acquire) {
                    send_coord(cmd_tx, shutdown, BackendCommand::ReloadAll);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                if !shutdown.load(Ordering::Acquire) {
                    eprintln!("spool-desktop: notify socket accept error: {err}");
                }
                break;
            }
        }
    }

    if let Err(err) = std::fs::remove_file(socket_path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!(
            "spool-desktop: failed to remove socket '{}' on exit: {err}",
            socket_path.display()
        );
    }
}

#[cfg(not(unix))]
fn run_notify_socket(
    _socket_path: &Path,
    _cmd_tx: &Sender<BackendCommand>,
    _shutdown: &AtomicBool,
) {
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(backend-clock): wall-clock timestamp only used for live store writes"
)]
fn now_ms() -> i64 {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_queued_job(id: JobId) -> JobRecord {
        JobRecord {
            id,
            url: "https://example.com/watch?v=1".to_owned(),
            preset: Preset::Best,
            quality: Some(VideoQuality::Fhd1080p),
            output_format: Some(OutputFormat::Mkv),
            cookies: BrowserCookies::Firefox,
            state: JobState::Queued,
            source_agent: None,
            media_id: None,
            output_path: None,
            error: None,
            title: None,
            uploader: None,
            duration_seconds: None,
            thumbnail_path: None,
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        }
    }

    #[test]
    fn download_pool_constant_and_queued_cancel_state() {
        assert_eq!(MAX_CONCURRENT_DOWNLOADS, 3);

        let store = SpoolStore::open_in_memory().unwrap();
        let cancel_flags: CancelMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let stop_modes: StopModeMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let (dl_tx, dl_rx) = mpsc::channel::<WorkerWork>();
        let dl_rx = Arc::new(std::sync::Mutex::new(dl_rx));

        let active_id = JobId::new();
        let cancelled_id = JobId::new();
        store.insert_job(&sample_queued_job(active_id)).unwrap();
        store.insert_job(&sample_queued_job(cancelled_id)).unwrap();
        register_cancel_state(&cancel_flags, &stop_modes, active_id);
        register_cancel_state(&cancel_flags, &stop_modes, cancelled_id);

        dl_tx
            .send(WorkerWork::Download(DownloadWork {
                job_id: active_id,
                url: "https://example.com/watch?v=1".to_owned(),
                preset: Preset::Best,
                quality: Some(VideoQuality::Best),
                output_format: Some(OutputFormat::Mp4),
                cookies: BrowserCookies::None,
            }))
            .unwrap();
        dl_tx
            .send(WorkerWork::Download(DownloadWork {
                job_id: cancelled_id,
                url: "https://example.com/watch?v=2".to_owned(),
                preset: Preset::Best,
                quality: Some(VideoQuality::Best),
                output_format: Some(OutputFormat::Mp4),
                cookies: BrowserCookies::None,
            }))
            .unwrap();

        // Cancel second job while still queued.
        set_stop_state(&cancel_flags, &stop_modes, cancelled_id, STOP_CANCEL);
        store
            .transition_job(cancelled_id, JobState::Cancelled, None, None, None, 2_000)
            .unwrap();

        let WorkerWork::Download(first) = dl_rx.lock().unwrap().recv().unwrap() else {
            panic!("expected download work");
        };
        assert_eq!(first.job_id, active_id);
        assert_eq!(
            check_queued_work_stopped(&store, first.job_id, &cancel_flags, &stop_modes),
            None
        );

        let WorkerWork::Download(second) = dl_rx.lock().unwrap().recv().unwrap() else {
            panic!("expected download work");
        };
        assert_eq!(second.job_id, cancelled_id);
        assert_eq!(
            check_queued_work_stopped(&store, second.job_id, &cancel_flags, &stop_modes),
            Some(STOP_CANCEL)
        );

        {
            let _g1 = ActiveJobGuard {
                cancel_flags: &cancel_flags,
                stop_modes: &stop_modes,
                job_id: Some(active_id),
            };
            let _g2 = ActiveJobGuard {
                cancel_flags: &cancel_flags,
                stop_modes: &stop_modes,
                job_id: Some(cancelled_id),
            };
        }
        assert!(cancel_flags.lock().unwrap().is_empty());
        assert!(stop_modes.lock().unwrap().is_empty());
    }

    #[test]
    fn job_record_preserves_quality_format_and_cookies_across_recovery() {
        let store = SpoolStore::open_in_memory().unwrap();
        let id = JobId::new();
        let job = sample_queued_job(id);
        store.insert_job(&job).unwrap();

        let recovered = store.recover_interrupted_jobs(2_000).unwrap();
        assert_eq!(recovered, 1);

        let stored = store.get_job(id).unwrap().unwrap();
        assert_eq!(stored.state, JobState::Paused);
        assert_eq!(stored.quality, Some(VideoQuality::Fhd1080p));
        assert_eq!(stored.output_format, Some(OutputFormat::Mkv));
        assert_eq!(stored.cookies, BrowserCookies::Firefox);
    }

    #[test]
    fn persisted_settings_round_trip() {
        let store = SpoolStore::open_in_memory().unwrap();
        store
            .set_setting(SETTING_COOKIES, BrowserCookies::Brave.as_str(), 100)
            .unwrap();
        store
            .set_setting(SETTING_QUALITY, VideoQuality::Uhd4k.as_str(), 100)
            .unwrap();
        store
            .set_setting(SETTING_FORMAT, OutputFormat::Webm.as_str(), 100)
            .unwrap();
        store.set_setting(SETTING_APPEARANCE, "dark", 100).unwrap();

        let loaded = load_persisted_settings(&store);
        assert_eq!(loaded.cookies, Some(BrowserCookies::Brave));
        assert_eq!(loaded.quality, Some(VideoQuality::Uhd4k));
        assert_eq!(loaded.format, Some(OutputFormat::Webm));
        assert_eq!(loaded.appearance, Some(ColorScheme::Dark));
    }

    #[test]
    fn clip_output_path_preserves_stem_and_extension() {
        let out = build_clip_output_path(
            Path::new("/library"),
            Path::new("/library/my-video.mp4"),
            10,
            45,
        );
        assert_eq!(out, PathBuf::from("/library/my-video-clip-10-45.mp4"));
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test spawns and joins the notify socket thread and polls briefly for bind"
    )]
    fn notify_socket_blocks_and_wakes_cleanly_on_shutdown() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixStream;

        let dir = PathBuf::from(format!("/tmp/sp-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        let sock_path = dir.join("spool.sock");
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));

        let thread_sock = sock_path.clone();
        let thread_shutdown = Arc::clone(&shutdown);
        let handle = std::thread::spawn(move || {
            run_notify_socket(&thread_sock, &cmd_tx, &thread_shutdown);
        });

        // Wait briefly for bind.
        let mut bound = false;
        for _ in 0..50 {
            if sock_path.exists() {
                bound = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(bound, "notify socket was not created");

        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut client = UnixStream::connect(&sock_path).unwrap();
        client.write_all(b"reload\n").unwrap();
        drop(client);

        let cmd = cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(cmd, BackendCommand::ReloadAll));

        shutdown.store(true, Ordering::Release);
        wake_notify_socket(&sock_path);
        handle.join().unwrap();
        assert!(!sock_path.exists());
        drop(std::fs::remove_dir_all(&dir));
    }
}
