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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rune::{Image, ImageCache};
use spool_core::validate_media_url;
use spool_engine::{ToolDoctor, fetch_thumbnail, grab_url_full, probe_url_routed};
use spool_protocol::{
    ClipRecord, JobId, JobRecord, JobState, MediaId, MediaRecord, OutputFormat, Preset,
    ProgressEvent, ToolKind, ToolStatus, TranscriptRecord, VideoQuality,
};
use spool_store::SpoolStore;

const DEFAULT_GRAB_TIMEOUT: Duration = Duration::from_secs(60 * 30);
const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_LIST_ROWS: usize = 200;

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
    },
    CancelJob(JobId),
    RetryJob(JobId),
    DeleteJob(JobId),
    ClearJobs(Vec<JobState>),
    DeleteMedia(MediaId),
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

/// Non-blocking handle owned by `AppState` in live desktop mode.
#[derive(Debug)]
pub(crate) struct BackendHandle {
    tx: Sender<BackendCommand>,
    rx: Receiver<BackendEvent>,
    cancel_flags: Arc<std::sync::Mutex<HashMap<JobId, Arc<AtomicBool>>>>,
    shutdown: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    socket_worker: Option<JoinHandle<()>>,
}

impl BackendHandle {
    #[expect(
        clippy::disallowed_methods,
        reason = "home(backend-worker): BackendHandle owns and joins worker threads on Drop"
    )]
    pub(crate) fn spawn() -> Self {
        let paths = SpoolPaths::resolve();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel();
        let cancel_flags: Arc<std::sync::Mutex<HashMap<JobId, Arc<AtomicBool>>>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        let shutdown = Arc::new(AtomicBool::new(false));

        let worker_paths = paths.clone();
        let worker_evt = evt_tx;
        let worker_cancels = Arc::clone(&cancel_flags);
        let worker = std::thread::spawn(move || {
            run_worker(worker_paths, cmd_rx, worker_evt, worker_cancels);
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
            shutdown,
            worker: Some(worker),
            socket_worker: Some(socket_worker),
        }
    }

    pub(crate) fn send(&self, cmd: BackendCommand) {
        if let BackendCommand::CancelJob(job_id) = cmd
            && let Ok(flags) = self.cancel_flags.lock()
            && let Some(flag) = flags.get(&job_id)
        {
            flag.store(true, Ordering::SeqCst);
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

fn run_worker(
    paths: SpoolPaths,
    cmd_rx: Receiver<BackendCommand>,
    evt_tx: Sender<BackendEvent>,
    cancel_flags: Arc<std::sync::Mutex<HashMap<JobId, Arc<AtomicBool>>>>,
) {
    if let Err(err) = std::fs::create_dir_all(&paths.data_dir) {
        drop(evt_tx.send(BackendEvent::Error(format!(
            "Failed to create data directory: {err}"
        ))));
        return;
    }
    if let Err(err) = std::fs::create_dir_all(&paths.library_dir) {
        drop(evt_tx.send(BackendEvent::Error(format!(
            "Failed to create library directory: {err}"
        ))));
    }

    let store = match SpoolStore::open(&paths.db_path) {
        Ok(store) => store,
        Err(err) => {
            drop(evt_tx.send(BackendEvent::Error(format!(
                "Failed to open Spool database: {err}"
            ))));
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
                    Ok(snapshot) => drop(evt_tx.send(BackendEvent::Loaded(snapshot))),
                    Err(err) => drop(evt_tx.send(BackendEvent::Error(format!(
                        "Failed to load library: {err}"
                    )))),
                }
            }
            BackendCommand::RefreshTools => {
                let report = doctor.probe_all();
                let now = now_ms();
                for status in &report.tools {
                    drop(store.record_tool_status(status, now));
                }
                drop(evt_tx.send(BackendEvent::ToolsUpdated(report.tools)));
            }
            BackendCommand::UpdateYtDlp => match doctor.update_yt_dlp() {
                Ok(msg) => {
                    drop(evt_tx.send(BackendEvent::Notice(msg)));
                    let report = doctor.probe_all();
                    let now = now_ms();
                    for status in &report.tools {
                        drop(store.record_tool_status(status, now));
                    }
                    drop(evt_tx.send(BackendEvent::ToolsUpdated(report.tools)));
                }
                Err(err) => {
                    drop(evt_tx.send(BackendEvent::Error(format!("yt-dlp update failed: {err}"))));
                }
            },
            BackendCommand::Grab {
                url,
                preset,
                quality,
                output_format,
            } => {
                handle_grab(
                    &store,
                    &doctor,
                    &paths,
                    GrabRequest {
                        raw_url: &url,
                        preset,
                        quality: Some(quality),
                        output_format: Some(output_format),
                    },
                    &evt_tx,
                    &cancel_flags,
                    &image_cache,
                    &mut thumb_cache,
                );
            }
            BackendCommand::CancelJob(job_id) => {
                let now = now_ms();
                match store.transition_job(job_id, JobState::Cancelled, None, None, None, now) {
                    Ok(_) => {
                        if let Ok(snapshot) = load_snapshot(&store, &image_cache, &mut thumb_cache)
                        {
                            drop(evt_tx.send(BackendEvent::Loaded(snapshot)));
                        }
                        drop(evt_tx.send(BackendEvent::Notice("Job cancelled.".to_owned())));
                    }
                    Err(err) => {
                        drop(
                            evt_tx
                                .send(BackendEvent::Error(format!("Could not cancel job: {err}"))),
                        );
                    }
                }
            }
            BackendCommand::RetryJob(job_id) => {
                let now = now_ms();
                match store.get_job(job_id) {
                    Ok(Some(job)) => {
                        if store
                            .transition_job(job_id, JobState::Queued, None, None, None, now)
                            .is_ok()
                        {
                            handle_grab(
                                &store,
                                &doctor,
                                &paths,
                                GrabRequest {
                                    raw_url: &job.url,
                                    preset: job.preset,
                                    quality: None,
                                    output_format: None,
                                },
                                &evt_tx,
                                &cancel_flags,
                                &image_cache,
                                &mut thumb_cache,
                            );
                        }
                    }
                    Ok(None) => {
                        drop(evt_tx.send(BackendEvent::Error("Job not found.".to_owned())));
                    }
                    Err(err) => {
                        drop(
                            evt_tx.send(BackendEvent::Error(format!("Could not load job: {err}"))),
                        );
                    }
                }
            }
            BackendCommand::DeleteJob(job_id) => match store.delete_job(job_id) {
                Ok(deleted) => {
                    if let Ok(snapshot) = load_snapshot(&store, &image_cache, &mut thumb_cache) {
                        drop(evt_tx.send(BackendEvent::Loaded(snapshot)));
                    }
                    let msg = if deleted {
                        "Removed job from queue."
                    } else {
                        "Job was not found."
                    };
                    drop(evt_tx.send(BackendEvent::Notice(msg.to_owned())));
                }
                Err(err) => {
                    drop(evt_tx.send(BackendEvent::Error(format!("Could not remove job: {err}"))));
                }
            },
            BackendCommand::ClearJobs(states) => match store.clear_jobs(&states) {
                Ok(cleared) => {
                    if let Ok(snapshot) = load_snapshot(&store, &image_cache, &mut thumb_cache) {
                        drop(evt_tx.send(BackendEvent::Loaded(snapshot)));
                    }
                    let msg = format_cleared_notice(cleared, &states);
                    drop(evt_tx.send(BackendEvent::Notice(msg)));
                }
                Err(err) => {
                    drop(evt_tx.send(BackendEvent::Error(format!("Could not clear jobs: {err}"))));
                }
            },
            BackendCommand::DeleteMedia(media_id) => match store.delete_media(media_id) {
                Ok(deleted) => {
                    if let Ok(snapshot) = load_snapshot(&store, &image_cache, &mut thumb_cache) {
                        drop(evt_tx.send(BackendEvent::Loaded(snapshot)));
                    }
                    let msg = if deleted {
                        "Removed item from library."
                    } else {
                        "Media item was not found."
                    };
                    drop(evt_tx.send(BackendEvent::Notice(msg.to_owned())));
                }
                Err(err) => {
                    drop(evt_tx.send(BackendEvent::Error(format!(
                        "Could not delete media item: {err}"
                    ))));
                }
            },
            BackendCommand::OpenPath(path) => {
                open_or_reveal_path(&path, false, &evt_tx);
            }
            BackendCommand::RevealPath(path) => {
                open_or_reveal_path(&path, true, &evt_tx);
            }
            BackendCommand::Shutdown => break,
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
    raw_url: &'a str,
    preset: Preset,
    quality: Option<VideoQuality>,
    output_format: Option<OutputFormat>,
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
    cancel_flags: &Arc<std::sync::Mutex<HashMap<JobId, Arc<AtomicBool>>>>,
    image_cache: &ImageCache,
    thumb_cache: &mut HashMap<String, Image>,
) {
    let GrabRequest {
        raw_url,
        preset,
        quality,
        output_format,
    } = req;
    let url = match validate_media_url(raw_url) {
        Ok(url) => url,
        Err(err) => {
            drop(evt_tx.send(BackendEvent::Error(format!("Invalid URL: {err}"))));
            return;
        }
    };

    let Some(yt_dlp) = doctor.resolve_binary(ToolKind::YtDlp) else {
        drop(evt_tx.send(BackendEvent::Error(
            "yt-dlp is not installed. Open Tools to update or install it.".to_owned(),
        )));
        return;
    };
    let js_runtime = doctor.resolve_js_runtime();
    let ffmpeg_status = doctor.probe_one(ToolKind::Ffmpeg);
    let ffmpeg_path = ffmpeg_status
        .available
        .then_some(ffmpeg_status.path)
        .flatten()
        .map(PathBuf::from);

    let now = now_ms();
    let job_id = JobId::new();
    let job = JobRecord {
        id: job_id,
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
        drop(evt_tx.send(BackendEvent::Error(format!("Failed to queue job: {err}"))));
        return;
    }

    let cancel_flag = Arc::new(AtomicBool::new(false));
    if let Ok(mut flags) = cancel_flags.lock() {
        flags.insert(job_id, Arc::clone(&cancel_flag));
    }

    drop(store.transition_job(job_id, JobState::Probing, None, None, None, now_ms()));
    if let Ok(snapshot) = load_snapshot(store, image_cache, thumb_cache) {
        drop(evt_tx.send(BackendEvent::Loaded(snapshot)));
    }

    let probe = probe_url_routed(
        &yt_dlp,
        &url,
        None,
        DEFAULT_PROBE_TIMEOUT,
        Some(&cancel_flag),
    )
    .ok();

    let mut thumbnail_path: Option<String> = None;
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
        if let Ok(mut flags) = cancel_flags.lock() {
            flags.remove(&job_id);
        }
        drop(store.transition_job(
            job_id,
            JobState::Cancelled,
            None,
            None,
            Some("Cancelled while probing"),
            now_ms(),
        ));
        if let Ok(snapshot) = load_snapshot(store, image_cache, thumb_cache) {
            drop(evt_tx.send(BackendEvent::Loaded(snapshot)));
        }
        return;
    }

    drop(store.transition_job(job_id, JobState::Downloading, None, None, None, now_ms()));
    if let Ok(snapshot) = load_snapshot(store, image_cache, thumb_cache) {
        drop(evt_tx.send(BackendEvent::Loaded(snapshot)));
    }
    let progress_tx = evt_tx.clone();
    let result = grab_url_full(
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
        DEFAULT_GRAB_TIMEOUT,
        Some(&cancel_flag),
        |event| {
            drop(progress_tx.send(BackendEvent::Progress(event)));
        },
    );

    if let Ok(mut flags) = cancel_flags.lock() {
        flags.remove(&job_id);
    }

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
                        file_path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "Untitled".to_owned());
                let media_record = MediaRecord {
                    id: MediaId::new(),
                    url: url.as_str().to_owned(),
                    title,
                    uploader: probe.as_ref().and_then(|p| p.uploader.clone()),
                    duration_seconds: probe.as_ref().and_then(|p| p.duration_seconds),
                    file_path: path_str,
                    codec: None,
                    size_bytes,
                    thumbnail_path,
                    created_at_ms: now_ms(),
                };
                match store.insert_media(&media_record) {
                    Ok(()) => Some(media_record.id),
                    Err(err) => {
                        drop(evt_tx.send(BackendEvent::Notice(format!(
                            "Download saved, but failed to index in library: {err}"
                        ))));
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
            drop(evt_tx.send(BackendEvent::Notice("Download completed.".to_owned())));
        }
        Err(err) => {
            let msg = err.to_string();
            let target_state = if cancel_flag.load(Ordering::SeqCst) {
                JobState::Cancelled
            } else {
                JobState::Failed
            };
            drop(store.transition_job(job_id, target_state, None, None, Some(&msg), now_ms()));
            drop(evt_tx.send(BackendEvent::Error(format!("Grab failed: {msg}"))));
        }
    }

    if let Ok(snapshot) = load_snapshot(store, image_cache, thumb_cache) {
        drop(evt_tx.send(BackendEvent::Loaded(snapshot)));
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(desktop-open): launch Finder or default media player"
)]
fn open_or_reveal_path(path: &str, reveal: bool, evt_tx: &Sender<BackendEvent>) {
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
        drop(evt_tx.send(BackendEvent::Notice(format!(
            "Failed to {verb} '{path}': {err}"
        ))));
    }
}

fn load_snapshot(
    store: &SpoolStore,
    image_cache: &ImageCache,
    thumb_cache: &mut HashMap<String, Image>,
) -> Result<StoreSnapshot, spool_store::StoreError> {
    let jobs = store.list_jobs(None, MAX_LIST_ROWS)?;
    let media = store.list_media(MAX_LIST_ROWS)?;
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
