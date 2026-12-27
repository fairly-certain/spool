//! Background worker thread bridging the UI to `SpoolStore`, `ToolDoctor`, `yt-dlp`,
//! and the local `0600` Unix notification socket (`spool.sock`).
//!
//! All `std::thread::spawn` and `std::time::SystemTime::now` calls in `spool-desktop` are
//! isolated in this module so headless fixture scenes never touch disk, network, or threads.

use std::collections::HashMap;
use std::env;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rune::{Image, ImageCache, Waker};
use spool_core::{
    clean_subtitles, parse_timestamp_seconds, validate_clip_range, validate_media_url,
};
use spool_engine::{
    EngineError, ToolDoctor, clip_media, fetch_subtitles_with_cookies, fetch_thumbnail,
    grab_url_with_cookies, list_playlist_entries, probe_url_with_options,
};
use spool_protocol::{
    BrowserCookies, ClipId, ClipRecord, JobId, JobRecord, JobState, MediaId, MediaRecord,
    OutputFormat, Preset, ProgressEvent, SubscriptionId, SubscriptionRecord, ToolKind, ToolStatus,
    TranscriptRecord, VideoQuality,
};
use spool_store::SpoolStore;

const DEFAULT_GRAB_TIMEOUT: Duration = Duration::from_secs(60 * 30);
const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_CLIP_TIMEOUT: Duration = Duration::from_secs(60 * 10);
const DEFAULT_SUBSCRIPTION_POLL_LIMIT: usize = 25;
const MAX_LIST_ROWS: usize = 200;
const MAX_CONCURRENT_DOWNLOADS: usize = 3;

const STOP_NONE: u8 = 0;
const STOP_PAUSE: u8 = 1;
const STOP_CANCEL: u8 = 2;

type CancelMap = Arc<std::sync::Mutex<HashMap<JobId, Arc<AtomicBool>>>>;
type StopModeMap = Arc<std::sync::Mutex<HashMap<JobId, Arc<AtomicU8>>>>;
type SharedWaker = Arc<std::sync::Mutex<Option<Waker>>>;

fn emit(evt_tx: &Sender<BackendEvent>, waker: &SharedWaker, event: BackendEvent) {
    drop(evt_tx.send(event));
    if let Ok(guard) = waker.lock()
        && let Some(w) = guard.as_ref()
    {
        w();
    }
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

/// Complete store snapshot sent to the UI after load or reload.
#[derive(Debug, Clone)]
pub(crate) struct StoreSnapshot {
    pub(crate) jobs: Vec<JobRecord>,
    pub(crate) media: Vec<MediaRecord>,
    pub(crate) subscriptions: Vec<SubscriptionRecord>,
    pub(crate) transcripts: HashMap<MediaId, TranscriptRecord>,
    pub(crate) clips: HashMap<MediaId, Vec<ClipRecord>>,
    pub(crate) tools: Vec<ToolStatus>,
    pub(crate) thumbnails: HashMap<String, Image>,
}

/// Commands dispatched from the UI thread to the background worker.
#[derive(Debug)]
pub(crate) enum BackendCommand {
    ReloadAll,
    Grab {
        url: String,
        preset: Preset,
        quality: VideoQuality,
        output_format: OutputFormat,
        cookies: BrowserCookies,
    },
    CancelJob(JobId),
    ResumeJob {
        job_id: JobId,
        quality: VideoQuality,
        output_format: OutputFormat,
        cookies: BrowserCookies,
    },
    RetryJob {
        job_id: JobId,
        cookies: BrowserCookies,
    },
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
    Loaded(StoreSnapshot),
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

/// Non-blocking handle owned by `AppState` in live desktop mode.
pub(crate) struct BackendHandle {
    tx: Sender<BackendCommand>,
    rx: Receiver<BackendEvent>,
    cancel_flags: CancelMap,
    stop_modes: StopModeMap,
    waker: SharedWaker,
    shutdown: Arc<AtomicBool>,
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
        let shutdown = Arc::new(AtomicBool::new(false));

        let mut dl_workers = Vec::with_capacity(MAX_CONCURRENT_DOWNLOADS);
        for idx in 0..MAX_CONCURRENT_DOWNLOADS {
            let dl_paths = paths.clone();
            let dl_rx = Arc::clone(&dl_rx);
            let dl_tx_worker = dl_tx.clone();
            let dl_evt = evt_tx.clone();
            let dl_cancels = Arc::clone(&cancel_flags);
            let dl_stop_modes = Arc::clone(&stop_modes);
            let dl_waker = Arc::clone(&waker);
            if let Ok(handle) = std::thread::Builder::new()
                .name(format!("spool-dl-{idx}"))
                .spawn(move || {
                    run_download_worker(
                        dl_paths,
                        dl_rx,
                        dl_tx_worker,
                        dl_evt,
                        dl_cancels,
                        dl_stop_modes,
                        dl_waker,
                    );
                })
            {
                dl_workers.push(handle);
            }
        }

        let worker_paths = paths.clone();
        let worker_evt = evt_tx;
        let worker_cancels = Arc::clone(&cancel_flags);
        let worker_stop_modes = Arc::clone(&stop_modes);
        let worker_waker = Arc::clone(&waker);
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
            );
        });

        let sock_cmd_tx = cmd_tx.clone();
        let sock_shutdown = Arc::clone(&shutdown);
        let sock_path = paths.socket_path;
        let socket_worker = std::thread::spawn(move || {
            run_notify_socket(&sock_path, &sock_cmd_tx, &sock_shutdown);
        });

        // Kick off initial load immediately.
        drop(cmd_tx.send(BackendCommand::ReloadAll));
        drop(cmd_tx.send(BackendCommand::RefreshTools));

        Self {
            tx: cmd_tx,
            rx: evt_rx,
            cancel_flags,
            stop_modes,
            waker,
            shutdown,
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
        drop(self.tx.send(cmd));
    }

    pub(crate) fn try_recv(&self) -> Option<BackendEvent> {
        self.rx.try_recv().ok()
    }
}

impl Drop for BackendHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        drop(self.tx.send(BackendCommand::Shutdown));
        if let Some(handle) = self.worker.take() {
            drop(handle.join());
        }
        if let Some(handle) = self.socket_worker.take() {
            drop(handle.join());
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
        entry.store(mode, Ordering::SeqCst);
    }
    if let Ok(flags) = cancel_flags.lock()
        && let Some(flag) = flags.get(&job_id)
    {
        flag.store(true, Ordering::SeqCst);
    }
}

fn pause_all_active_downloads(cancel_flags: &CancelMap, stop_modes: &StopModeMap) {
    if let Ok(modes) = stop_modes.lock() {
        for mode in modes.values() {
            mode.store(STOP_PAUSE, Ordering::SeqCst);
        }
    }
    if let Ok(flags) = cancel_flags.lock() {
        for flag in flags.values() {
            flag.store(true, Ordering::SeqCst);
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
        .and_then(|flags| flags.get(&job_id).map(|f| f.load(Ordering::SeqCst)))
        .unwrap_or(false);
    if flag_set {
        let mode = stop_modes
            .lock()
            .ok()
            .and_then(|modes| modes.get(&job_id).map(|m| m.load(Ordering::SeqCst)))
            .unwrap_or(STOP_CANCEL);
        return Some(mode);
    }
    match store.get_job(job_id) {
        Ok(Some(job)) if job.state == JobState::Queued => None,
        Ok(Some(_) | None) => Some(STOP_CANCEL),
        Err(_) => None,
    }
}

fn run_download_worker(
    paths: SpoolPaths,
    dl_rx: Arc<std::sync::Mutex<Receiver<WorkerWork>>>,
    dl_tx: Sender<WorkerWork>,
    evt_tx: Sender<BackendEvent>,
    cancel_flags: CancelMap,
    stop_modes: StopModeMap,
    waker: SharedWaker,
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
    let image_cache = ImageCache::new(Arc::new(|| {}));
    let mut thumb_cache: HashMap<String, Image> = HashMap::new();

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
                    &store,
                    &doctor,
                    &paths,
                    media_id,
                    &language,
                    cookies,
                    &evt_tx,
                    &waker,
                    &image_cache,
                    &mut thumb_cache,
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
                    &evt_tx,
                    &waker,
                    &image_cache,
                    &mut thumb_cache,
                );
                continue;
            }
            WorkerWork::PollSubscriptions { grab, cookies } => {
                handle_poll_subscriptions(
                    &store,
                    &doctor,
                    &dl_tx,
                    grab,
                    cookies,
                    &cancel_flags,
                    &stop_modes,
                    &evt_tx,
                    &waker,
                    &image_cache,
                    &mut thumb_cache,
                );
                continue;
            }
        };

        if let Some(mode) =
            check_queued_work_stopped(&store, work.job_id, &cancel_flags, &stop_modes)
        {
            cleanup_cancel_state(&cancel_flags, &stop_modes, work.job_id);
            if mode == STOP_PAUSE {
                drop(store.transition_job(
                    work.job_id,
                    JobState::Paused,
                    None,
                    None,
                    None,
                    now_ms(),
                ));
                if let Ok(snapshot) = load_snapshot(&store, &image_cache, &mut thumb_cache) {
                    emit(&evt_tx, &waker, BackendEvent::Loaded(snapshot));
                }
                emit(
                    &evt_tx,
                    &waker,
                    BackendEvent::Notice("Download paused. Click Resume to continue.".to_owned()),
                );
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
            &evt_tx,
            &waker,
            &cancel_flags,
            &stop_modes,
            &image_cache,
            &mut thumb_cache,
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "coordinator owns store, channels, worker handles, cancellation maps, and UI waker"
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
) {
    if let Err(err) = std::fs::create_dir_all(&paths.data_dir) {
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

    let doctor = ToolDoctor::standard();
    let image_cache = ImageCache::new(Arc::new(|| {}));
    let mut thumb_cache: HashMap<String, Image> = HashMap::new();

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            BackendCommand::ReloadAll => {
                match load_snapshot(&store, &image_cache, &mut thumb_cache) {
                    Ok(snapshot) => emit(&evt_tx, &waker, BackendEvent::Loaded(snapshot)),
                    Err(err) => emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Error(format!("Failed to load library: {err}")),
                    ),
                }
            }
            BackendCommand::RefreshTools => {
                let report = doctor.probe_all();
                let now = now_ms();
                for status in &report.tools {
                    drop(store.record_tool_status(status, now));
                }
                emit(&evt_tx, &waker, BackendEvent::ToolsUpdated(report.tools));
            }
            BackendCommand::UpdateYtDlp => match doctor.update_yt_dlp() {
                Ok(msg) => {
                    emit(&evt_tx, &waker, BackendEvent::Notice(msg));
                    let report = doctor.probe_all();
                    let now = now_ms();
                    for status in &report.tools {
                        drop(store.record_tool_status(status, now));
                    }
                    emit(&evt_tx, &waker, BackendEvent::ToolsUpdated(report.tools));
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
                    emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Error(format!("Failed to queue job: {err}")),
                    );
                    continue;
                }
                register_cancel_state(&cancel_flags, &stop_modes, job_id);
                if let Ok(snapshot) = load_snapshot(&store, &image_cache, &mut thumb_cache) {
                    emit(&evt_tx, &waker, BackendEvent::Loaded(snapshot));
                }
                drop(dl_tx.send(WorkerWork::Download(DownloadWork {
                    job_id,
                    url: validated_url.as_str().to_owned(),
                    preset,
                    quality: Some(quality),
                    output_format: Some(output_format),
                    cookies,
                })));
            }
            BackendCommand::CancelJob(job_id) => {
                set_stop_state(&cancel_flags, &stop_modes, job_id, STOP_CANCEL);
                let now = now_ms();
                match store.transition_job(job_id, JobState::Cancelled, None, None, None, now) {
                    Ok(_) => {
                        if let Ok(snapshot) = load_snapshot(&store, &image_cache, &mut thumb_cache)
                        {
                            emit(&evt_tx, &waker, BackendEvent::Loaded(snapshot));
                        }
                        emit(
                            &evt_tx,
                            &waker,
                            BackendEvent::Notice("Job cancelled.".to_owned()),
                        );
                    }
                    Err(err) => {
                        emit(
                            &evt_tx,
                            &waker,
                            BackendEvent::Error(format!("Could not cancel job: {err}")),
                        );
                    }
                }
            }
            BackendCommand::ResumeJob {
                job_id,
                quality,
                output_format,
                cookies,
            } => {
                let now = now_ms();
                match store.get_job(job_id) {
                    Ok(Some(job)) if job.state == JobState::Paused => {
                        match store.transition_job(job_id, JobState::Queued, None, None, None, now)
                        {
                            Ok(_) => {
                                register_cancel_state(&cancel_flags, &stop_modes, job_id);
                                if let Ok(snapshot) =
                                    load_snapshot(&store, &image_cache, &mut thumb_cache)
                                {
                                    emit(&evt_tx, &waker, BackendEvent::Loaded(snapshot));
                                }
                                drop(dl_tx.send(WorkerWork::Download(DownloadWork {
                                    job_id,
                                    url: job.url,
                                    preset: job.preset,
                                    quality: Some(quality),
                                    output_format: Some(output_format),
                                    cookies,
                                })));
                            }
                            Err(err) => {
                                emit(
                                    &evt_tx,
                                    &waker,
                                    BackendEvent::Error(format!("Could not resume job: {err}")),
                                );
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
                    Err(err) => {
                        emit(
                            &evt_tx,
                            &waker,
                            BackendEvent::Error(format!("Could not load job: {err}")),
                        );
                    }
                }
            }
            BackendCommand::RetryJob { job_id, cookies } => {
                let now = now_ms();
                match store.get_job(job_id) {
                    Ok(Some(job)) => {
                        if store
                            .transition_job(job_id, JobState::Queued, None, None, None, now)
                            .is_ok()
                        {
                            register_cancel_state(&cancel_flags, &stop_modes, job_id);
                            if let Ok(snapshot) =
                                load_snapshot(&store, &image_cache, &mut thumb_cache)
                            {
                                emit(&evt_tx, &waker, BackendEvent::Loaded(snapshot));
                            }
                            drop(dl_tx.send(WorkerWork::Download(DownloadWork {
                                job_id,
                                url: job.url,
                                preset: job.preset,
                                quality: None,
                                output_format: None,
                                cookies,
                            })));
                        }
                    }
                    Ok(None) => {
                        emit(
                            &evt_tx,
                            &waker,
                            BackendEvent::Error("Job not found.".to_owned()),
                        );
                    }
                    Err(err) => {
                        emit(
                            &evt_tx,
                            &waker,
                            BackendEvent::Error(format!("Could not load job: {err}")),
                        );
                    }
                }
            }
            BackendCommand::DeleteJob(job_id) => match store.delete_job(job_id) {
                Ok(deleted) => {
                    if let Ok(snapshot) = load_snapshot(&store, &image_cache, &mut thumb_cache) {
                        emit(&evt_tx, &waker, BackendEvent::Loaded(snapshot));
                    }
                    let msg = if deleted {
                        "Removed job from queue."
                    } else {
                        "Job was not found."
                    };
                    emit(&evt_tx, &waker, BackendEvent::Notice(msg.to_owned()));
                }
                Err(err) => {
                    emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Error(format!("Could not remove job: {err}")),
                    );
                }
            },
            BackendCommand::ClearJobs(states) => match store.clear_jobs(&states) {
                Ok(cleared) => {
                    if let Ok(snapshot) = load_snapshot(&store, &image_cache, &mut thumb_cache) {
                        emit(&evt_tx, &waker, BackendEvent::Loaded(snapshot));
                    }
                    let msg = format_cleared_notice(cleared, &states);
                    emit(&evt_tx, &waker, BackendEvent::Notice(msg));
                }
                Err(err) => {
                    emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Error(format!("Could not clear jobs: {err}")),
                    );
                }
            },
            BackendCommand::DeleteMedia(media_id) => match store.delete_media(media_id) {
                Ok(deleted) => {
                    if let Ok(snapshot) = load_snapshot(&store, &image_cache, &mut thumb_cache) {
                        emit(&evt_tx, &waker, BackendEvent::Loaded(snapshot));
                    }
                    let msg = if deleted {
                        "Removed item from library."
                    } else {
                        "Media item was not found."
                    };
                    emit(&evt_tx, &waker, BackendEvent::Notice(msg.to_owned()));
                }
                Err(err) => {
                    emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Error(format!("Could not delete media item: {err}")),
                    );
                }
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
                drop(dl_tx.send(WorkerWork::FetchTranscript {
                    media_id,
                    language,
                    cookies,
                }));
            }
            BackendCommand::CreateClip { media_id, from, to } => {
                emit(
                    &evt_tx,
                    &waker,
                    BackendEvent::Notice("Creating clip...".to_owned()),
                );
                drop(dl_tx.send(WorkerWork::CreateClip { media_id, from, to }));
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
                        if let Ok(snapshot) = load_snapshot(&store, &image_cache, &mut thumb_cache)
                        {
                            emit(&evt_tx, &waker, BackendEvent::Loaded(snapshot));
                        }
                        emit(
                            &evt_tx,
                            &waker,
                            BackendEvent::Notice("Added subscription.".to_owned()),
                        );
                    }
                    Err(err) => {
                        emit(
                            &evt_tx,
                            &waker,
                            BackendEvent::Error(format!("Failed to add subscription: {err}")),
                        );
                    }
                }
            }
            BackendCommand::DeleteSubscription(sub_id) => match store.delete_subscription(sub_id) {
                Ok(deleted) => {
                    if let Ok(snapshot) = load_snapshot(&store, &image_cache, &mut thumb_cache) {
                        emit(&evt_tx, &waker, BackendEvent::Loaded(snapshot));
                    }
                    let msg = if deleted {
                        "Removed subscription."
                    } else {
                        "Subscription was not found."
                    };
                    emit(&evt_tx, &waker, BackendEvent::Notice(msg.to_owned()));
                }
                Err(err) => {
                    emit(
                        &evt_tx,
                        &waker,
                        BackendEvent::Error(format!("Could not remove subscription: {err}")),
                    );
                }
            },
            BackendCommand::PollSubscriptions { grab, cookies } => {
                let msg = if grab {
                    "Polling subscriptions and queueing new items..."
                } else {
                    "Polling subscriptions..."
                };
                emit(&evt_tx, &waker, BackendEvent::Notice(msg.to_owned()));
                drop(dl_tx.send(WorkerWork::PollSubscriptions { grab, cookies }));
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

    // Signal active downloads to pause cleanly, close the work queue, and join workers.
    pause_all_active_downloads(&cancel_flags, &stop_modes);
    drop(dl_tx);
    for handle in dl_workers {
        drop(handle.join());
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

#[expect(
    clippy::too_many_arguments,
    reason = "worker grab handler passes shared store, tool doctor, paths, channels, and thumbnail cache"
)]
fn handle_grab(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    paths: &SpoolPaths,
    req: GrabRequest<'_>,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    image_cache: &ImageCache,
    thumb_cache: &mut HashMap<String, Image>,
) {
    let GrabRequest {
        existing_job_id,
        raw_url,
        preset,
        quality,
        output_format,
        cookies,
    } = req;
    let url = match validate_media_url(raw_url) {
        Ok(url) => url,
        Err(err) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Invalid URL: {err}")),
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
    let ffmpeg_status = doctor.probe_one(ToolKind::Ffmpeg);
    let ffmpeg_path = ffmpeg_status
        .available
        .then_some(ffmpeg_status.path)
        .flatten()
        .map(PathBuf::from);

    let (job_id, existing_job) = if let Some(id) = existing_job_id {
        (id, store.get_job(id).ok().flatten())
    } else {
        let now = now_ms();
        let id = JobId::new();
        let job = JobRecord {
            id,
            url: url.as_str().to_owned(),
            preset,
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
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Failed to queue job: {err}")),
            );
            return;
        }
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

    if cancel_flag.load(Ordering::SeqCst) {
        let mode = stop_mode.load(Ordering::SeqCst);
        cleanup_cancel_state(cancel_flags, stop_modes, job_id);
        if mode == STOP_PAUSE {
            drop(store.transition_job(job_id, JobState::Paused, None, None, None, now_ms()));
            emit(
                evt_tx,
                waker,
                BackendEvent::Notice("Download paused. Click Resume to continue.".to_owned()),
            );
            if let Ok(snapshot) = load_snapshot(store, image_cache, thumb_cache) {
                emit(evt_tx, waker, BackendEvent::Loaded(snapshot));
            }
        }
        return;
    }

    drop(store.transition_job(job_id, JobState::Probing, None, None, None, now_ms()));
    if let Ok(snapshot) = load_snapshot(store, image_cache, thumb_cache) {
        emit(evt_tx, waker, BackendEvent::Loaded(snapshot));
    }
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
        probe_url_with_options(
            &yt_dlp,
            &url,
            None,
            cookies,
            DEFAULT_PROBE_TIMEOUT,
            Some(&cancel_flag),
        )
        .ok()
    };

    let mut thumbnail_path: Option<String> =
        existing_job.as_ref().and_then(|j| j.thumbnail_path.clone());
    if let Some(ref p) = probe {
        if let Some(ref thumb_url) = p.thumbnail_url {
            let thumb_dest = paths.data_dir.join("thumbs").join(format!("{job_id}.img"));
            if let Ok(saved) = fetch_thumbnail(thumb_url, &thumb_dest) {
                thumbnail_path = Some(saved.display().to_string());
            }
        }
        let title = Some(p.title.trim()).filter(|t| !t.is_empty());
        drop(store.update_job_metadata(
            job_id,
            title,
            p.uploader.as_deref(),
            p.duration_seconds,
            thumbnail_path.as_deref(),
            now_ms(),
        ));
    }

    if cancel_flag.load(Ordering::SeqCst) {
        let mode = stop_mode.load(Ordering::SeqCst);
        cleanup_cancel_state(cancel_flags, stop_modes, job_id);
        if mode == STOP_PAUSE {
            drop(store.transition_job(job_id, JobState::Paused, None, None, None, now_ms()));
            emit(
                evt_tx,
                waker,
                BackendEvent::Notice("Download paused. Click Resume to continue.".to_owned()),
            );
        } else {
            drop(store.transition_job(
                job_id,
                JobState::Cancelled,
                None,
                None,
                Some("Cancelled while probing"),
                now_ms(),
            ));
        }
        if let Ok(snapshot) = load_snapshot(store, image_cache, thumb_cache) {
            emit(evt_tx, waker, BackendEvent::Loaded(snapshot));
        }
        return;
    }

    drop(store.transition_job(job_id, JobState::Downloading, None, None, None, now_ms()));
    if let Ok(snapshot) = load_snapshot(store, image_cache, thumb_cache) {
        emit(evt_tx, waker, BackendEvent::Loaded(snapshot));
    }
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

    let mode = stop_mode.load(Ordering::SeqCst);
    cleanup_cancel_state(cancel_flags, stop_modes, job_id);

    match result {
        Ok(grab) => {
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
            drop(store.transition_job(
                job_id,
                JobState::Completed,
                output_path.as_deref(),
                media_id,
                None,
                now_ms(),
            ));
            emit(
                evt_tx,
                waker,
                BackendEvent::Notice("Download completed.".to_owned()),
            );
        }
        Err(err) => {
            let cancelled =
                matches!(err, EngineError::Cancelled { .. }) || cancel_flag.load(Ordering::SeqCst);
            if cancelled && mode == STOP_PAUSE {
                drop(store.transition_job(job_id, JobState::Paused, None, None, None, now_ms()));
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::Notice("Download paused. Click Resume to continue.".to_owned()),
                );
            } else if cancelled {
                let msg = err.to_string();
                drop(store.transition_job(
                    job_id,
                    JobState::Cancelled,
                    None,
                    None,
                    Some(&msg),
                    now_ms(),
                ));
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::Notice("Job cancelled.".to_owned()),
                );
            } else {
                let msg = err.to_string();
                drop(store.transition_job(
                    job_id,
                    JobState::Failed,
                    None,
                    None,
                    Some(&msg),
                    now_ms(),
                ));
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::Error(format!("Grab failed: {msg}")),
                );
            }
        }
    }

    if let Ok(snapshot) = load_snapshot(store, image_cache, thumb_cache) {
        emit(evt_tx, waker, BackendEvent::Loaded(snapshot));
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker transcript handler passes shared store, tool doctor, paths, channels, and thumbnail cache"
)]
fn handle_fetch_transcript(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    paths: &SpoolPaths,
    media_id: MediaId,
    language: &str,
    cookies: BrowserCookies,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
    image_cache: &ImageCache,
    thumb_cache: &mut HashMap<String, Image>,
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
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Could not load media item: {err}")),
            );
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
        None,
    );
    drop(std::fs::remove_dir_all(&work_dir));

    let fetched = match result {
        Ok(fetched) => fetched,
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
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(format!("Failed to save transcript: {err}")),
        );
        return;
    }

    if let Ok(snapshot) = load_snapshot(store, image_cache, thumb_cache) {
        emit(evt_tx, waker, BackendEvent::Loaded(snapshot));
    }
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
    reason = "worker clip handler passes shared store, tool doctor, paths, channels, and thumbnail cache"
)]
fn handle_create_clip(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    paths: &SpoolPaths,
    media_id: MediaId,
    from: &str,
    to: &str,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
    image_cache: &ImageCache,
    thumb_cache: &mut HashMap<String, Image>,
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
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Could not load media item: {err}")),
            );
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

    let Some(ffmpeg) = doctor.resolve_binary(ToolKind::Ffmpeg) else {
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
        None,
    ) {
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
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(format!("Clip saved, but failed to index in library: {err}")),
        );
        return;
    }

    if let Ok(snapshot) = load_snapshot(store, image_cache, thumb_cache) {
        emit(evt_tx, waker, BackendEvent::Loaded(snapshot));
    }
    emit(
        evt_tx,
        waker,
        BackendEvent::Notice("Clip saved.".to_owned()),
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(desktop-open): launch Finder or default media player"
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

    if let Err(err) = cmd.spawn() {
        let verb = if reveal { "reveal" } else { "open" };
        emit(
            evt_tx,
            waker,
            BackendEvent::Notice(format!("Failed to {verb} '{path}': {err}")),
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker subscription poll handler passes shared store, doctor, download sender, cancel maps, channels, and thumbnail cache"
)]
fn handle_poll_subscriptions(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    dl_tx: &Sender<WorkerWork>,
    grab: bool,
    cookies: BrowserCookies,
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
    image_cache: &ImageCache,
    thumb_cache: &mut HashMap<String, Image>,
) {
    let subs = match store.list_subscriptions() {
        Ok(subs) => subs,
        Err(err) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Failed to load subscriptions: {err}")),
            );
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
        let url = match validate_media_url(&sub.url) {
            Ok(url) => url,
            Err(err) => {
                failed_subs += 1;
                last_error = Some(format!("Invalid subscription URL '{}': {err}", sub.url));
                continue;
            }
        };
        let entries =
            match list_playlist_entries(&yt_dlp, &url, DEFAULT_SUBSCRIPTION_POLL_LIMIT, None, None)
            {
                Ok(entries) => entries,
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
                Err(_) => continue,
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
            if store.insert_job(&job).is_ok() {
                register_cancel_state(cancel_flags, stop_modes, job_id);
                drop(dl_tx.send(WorkerWork::Download(DownloadWork {
                    job_id,
                    url: entry_url.as_str().to_owned(),
                    preset: sub.preset,
                    quality: None,
                    output_format: None,
                    cookies,
                })));
                queued_count += 1;
            }
        }
        drop(store.mark_subscription_checked(sub.id, now_ms()));
    }

    if let Ok(snapshot) = load_snapshot(store, image_cache, thumb_cache) {
        emit(evt_tx, waker, BackendEvent::Loaded(snapshot));
    }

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
    image_cache: &ImageCache,
    thumb_cache: &mut HashMap<String, Image>,
) -> Result<StoreSnapshot, spool_store::StoreError> {
    let jobs = store.list_jobs(None, MAX_LIST_ROWS)?;
    let media = store.list_media(MAX_LIST_ROWS)?;
    let subscriptions = store.list_subscriptions()?;
    let mut transcripts = HashMap::new();
    let mut clips = HashMap::new();
    for item in &media {
        if let Some(tr) = store.get_transcript(item.id, None)? {
            transcripts.insert(item.id, tr);
        }
        let item_clips = store.list_clips(item.id)?;
        if !item_clips.is_empty() {
            clips.insert(item.id, item_clips);
        }
    }
    let tools = store.list_tool_statuses()?;

    let mut active_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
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
        jobs,
        media,
        subscriptions,
        transcripts,
        clips,
        tools,
        thumbnails: thumb_cache.clone(),
    })
}

#[cfg(unix)]
fn run_notify_socket(socket_path: &Path, cmd_tx: &Sender<BackendCommand>, shutdown: &AtomicBool) {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    if let Some(parent) = socket_path.parent() {
        drop(std::fs::create_dir_all(parent));
    }
    drop(std::fs::remove_file(socket_path));

    let Ok(listener) = UnixListener::bind(socket_path) else {
        return;
    };
    drop(std::fs::set_permissions(
        socket_path,
        std::fs::Permissions::from_mode(0o600),
    ));
    drop(listener.set_nonblocking(true));

    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let mut buf = [0_u8; 64];
                if let Ok(n) = stream.read(&mut buf)
                    && n > 0
                {
                    drop(cmd_tx.send(BackendCommand::ReloadAll));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                // Non-blocking listener parked briefly without pulling in disallowed sleep.
                std::thread::yield_now();
            }
            Err(_) => break,
        }
    }

    drop(std::fs::remove_file(socket_path));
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

        cleanup_cancel_state(&cancel_flags, &stop_modes, active_id);
        cleanup_cancel_state(&cancel_flags, &stop_modes, cancelled_id);
        assert!(cancel_flags.lock().unwrap().is_empty());
        assert!(stop_modes.lock().unwrap().is_empty());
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
}
