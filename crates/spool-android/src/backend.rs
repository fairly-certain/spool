//! Owned background worker thread polling `spool serve` off the UI thread.

use std::collections::VecDeque;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use rune::{Image, ImageCache, ImageLimits, SurfaceFit, Waker};
use spool_protocol::{
    ApiClearQueueResponse, ApiClipRequest, ApiClipResponse, ApiCookieStatusResponse,
    ApiDeleteResponse, ApiDoctorResponse, ApiDoctorUpdateResponse, ApiGrabRequest,
    ApiHealthResponse, ApiLibraryResponse, ApiMediaDetailResponse, ApiPlaylistGrabRequest,
    ApiPlaylistGrabResponse, ApiQueueResponse, ApiShutdownResponse, ApiTranscriptRequest,
    ApiTranscriptResponse, Chapter, ClipId, JobId, JobRecord, JobState, MediaId, MediaProbe,
};

use crate::client::{ClientError, SpoolClient};
use crate::config::{
    MAX_EXPORTED_FILES, SandboxConfig, build_export_path, cleanup_stale_export_temps,
    prune_export_dir, save_config,
};
use crate::host::{HostStatus, host_status_stamp, load_host_status};
use crate::theme::METRICS;

const QUEUE_LIMIT: usize = 100;
const LIBRARY_LIMIT: usize = 100;
const POLL_ACTIVE: Duration = Duration::from_secs(2);
const POLL_OFFLINE: Duration = Duration::from_secs(5);
const POLL_IDLE: Duration = Duration::from_secs(8);
const POLL_HOST_STATUS: Duration = Duration::from_millis(300);
const MAX_THUMB_DECODE_SIDE: u32 = 1_024;
const MAX_THUMB_ENCODED_BYTES: u64 = 8 * 1024 * 1024;

type SharedWaker = Arc<Mutex<Option<Waker>>>;

/// Action to dispatch to Android once an exported media or clip file is ready locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExportAction {
    Share,
    SaveToDevice,
    OpenWith,
}

/// Identifies which library media item or clip an export transfer belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ExportTarget {
    Media(MediaId),
    Clip(ClipId),
}

/// Source used to fetch and decode a thumbnail image off the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ThumbnailSource {
    Media(MediaId),
    Job(JobId),
    Remote(String),
}

/// Distinguishes cookie status checks from explicit import/clear mutations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CookieOpKind {
    Fetch,
    Import,
    Clear,
}

/// Commands sent from the UI thread to the background HTTP worker.
pub(crate) enum BackendCommand {
    Configure {
        generation: u64,
        config: SandboxConfig,
        persist: bool,
    },
    SaveConfig(SandboxConfig),
    CheckDoctor,
    UpdateDoctor,
    RefreshLibrary {
        query: Option<String>,
    },
    ProbeUrl {
        seq: u64,
        url: String,
    },
    ProbeDetail {
        generation: u64,
        media_id: MediaId,
        url: String,
    },
    FetchCookies {
        generation: u64,
        request_seq: u64,
    },
    ImportCookies {
        generation: u64,
        request_seq: u64,
        cookies_txt: String,
    },
    ClearCookies {
        generation: u64,
        request_seq: u64,
    },
    Grab(ApiGrabRequest),
    GrabPlaylist(ApiPlaylistGrabRequest),
    CancelJob(JobId),
    RetryJob(JobId),
    ClearQueue,
    LoadMediaDetail(MediaId),
    DeleteMedia(MediaId),
    DeleteClip {
        media_id: MediaId,
        clip_id: ClipId,
    },
    FetchTranscript {
        id: MediaId,
        refresh: bool,
    },
    CreateClip {
        id: MediaId,
        req: ApiClipRequest,
    },
    FetchThumbnail {
        key: String,
        source: ThumbnailSource,
    },
    ExportMedia {
        id: MediaId,
        title: String,
        file_path: String,
        mime: String,
        action: ExportAction,
    },
    ExportClip {
        id: ClipId,
        title: String,
        file_path: String,
        mime: String,
        action: ExportAction,
    },
    ShutdownSandbox,
    Shutdown,
}

impl fmt::Debug for BackendCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configure {
                generation,
                config,
                persist,
            } => f
                .debug_struct("Configure")
                .field("generation", generation)
                .field("config", config)
                .field("persist", persist)
                .finish(),
            Self::SaveConfig(config) => f.debug_tuple("SaveConfig").field(config).finish(),
            Self::CheckDoctor => f.write_str("CheckDoctor"),
            Self::UpdateDoctor => f.write_str("UpdateDoctor"),
            Self::RefreshLibrary { query } => f
                .debug_struct("RefreshLibrary")
                .field("query", query)
                .finish(),
            Self::ProbeUrl { seq, url } => f
                .debug_struct("ProbeUrl")
                .field("seq", seq)
                .field("url", url)
                .finish(),
            Self::ProbeDetail {
                generation,
                media_id,
                url,
            } => f
                .debug_struct("ProbeDetail")
                .field("generation", generation)
                .field("media_id", media_id)
                .field("url", url)
                .finish(),
            Self::FetchCookies {
                generation,
                request_seq,
            } => f
                .debug_struct("FetchCookies")
                .field("generation", generation)
                .field("request_seq", request_seq)
                .finish(),
            Self::ImportCookies {
                generation,
                request_seq,
                cookies_txt,
            } => f
                .debug_struct("ImportCookies")
                .field("generation", generation)
                .field("request_seq", request_seq)
                .field("cookies_txt", &"<redacted>")
                .field("cookies_len", &cookies_txt.len())
                .finish(),
            Self::ClearCookies {
                generation,
                request_seq,
            } => f
                .debug_struct("ClearCookies")
                .field("generation", generation)
                .field("request_seq", request_seq)
                .finish(),
            Self::Grab(req) => f.debug_tuple("Grab").field(req).finish(),
            Self::GrabPlaylist(req) => f.debug_tuple("GrabPlaylist").field(req).finish(),
            Self::CancelJob(id) => f.debug_tuple("CancelJob").field(id).finish(),
            Self::RetryJob(id) => f.debug_tuple("RetryJob").field(id).finish(),
            Self::ClearQueue => f.write_str("ClearQueue"),
            Self::LoadMediaDetail(id) => f.debug_tuple("LoadMediaDetail").field(id).finish(),
            Self::DeleteMedia(id) => f.debug_tuple("DeleteMedia").field(id).finish(),
            Self::DeleteClip { media_id, clip_id } => f
                .debug_struct("DeleteClip")
                .field("media_id", media_id)
                .field("clip_id", clip_id)
                .finish(),
            Self::FetchTranscript { id, refresh } => f
                .debug_struct("FetchTranscript")
                .field("id", id)
                .field("refresh", refresh)
                .finish(),
            Self::CreateClip { id, req } => f
                .debug_struct("CreateClip")
                .field("id", id)
                .field("req", req)
                .finish(),
            Self::FetchThumbnail { key, source } => f
                .debug_struct("FetchThumbnail")
                .field("key", key)
                .field("source", source)
                .finish(),
            Self::ExportMedia {
                id,
                title,
                file_path,
                mime,
                action,
            } => f
                .debug_struct("ExportMedia")
                .field("id", id)
                .field("title", title)
                .field("file_path", file_path)
                .field("mime", mime)
                .field("action", action)
                .finish(),
            Self::ExportClip {
                id,
                title,
                file_path,
                mime,
                action,
            } => f
                .debug_struct("ExportClip")
                .field("id", id)
                .field("title", title)
                .field("file_path", file_path)
                .field("mime", mime)
                .field("action", action)
                .finish(),
            Self::ShutdownSandbox => f.write_str("ShutdownSandbox"),
            Self::Shutdown => f.write_str("Shutdown"),
        }
    }
}

/// Generation-tagged event envelope so stale responses from a previous sandbox are discarded.
#[derive(Debug)]
pub(crate) struct BackendMessage {
    pub(crate) generation: u64,
    pub(crate) event: BackendEvent,
}

/// Results pushed from the background HTTP worker back to the UI thread.
#[derive(Debug)]
pub(crate) enum BackendEvent {
    HealthUpdated(Result<ApiHealthResponse, String>),
    DoctorUpdated(Result<ApiDoctorResponse, String>),
    DoctorUpdateFinished(Result<ApiDoctorUpdateResponse, String>),
    QueueUpdated(Result<ApiQueueResponse, String>),
    LibraryUpdated(Result<ApiLibraryResponse, String>),
    ProbeFinished {
        seq: u64,
        url: String,
        result: Result<MediaProbe, String>,
    },
    DetailChaptersLoaded {
        media_id: MediaId,
        chapters: Vec<Chapter>,
    },
    CookiesLoaded {
        generation: u64,
        request_seq: u64,
        op: CookieOpKind,
        result: Result<ApiCookieStatusResponse, String>,
    },
    GrabFinished(Result<JobRecord, String>),
    PlaylistGrabFinished(Result<ApiPlaylistGrabResponse, String>),
    CancelFinished {
        job_id: JobId,
        result: Result<JobRecord, String>,
    },
    RetryFinished {
        job_id: JobId,
        result: Result<JobRecord, String>,
    },
    QueueCleared(Result<ApiClearQueueResponse, String>),
    MediaDetailLoaded {
        media_id: MediaId,
        result: Result<ApiMediaDetailResponse, String>,
    },
    MediaDeleted {
        media_id: MediaId,
        result: Result<ApiDeleteResponse, String>,
    },
    ClipDeleted {
        media_id: MediaId,
        clip_id: ClipId,
        result: Result<ApiDeleteResponse, String>,
    },
    TranscriptFinished {
        media_id: MediaId,
        result: Result<ApiTranscriptResponse, String>,
    },
    ClipFinished {
        media_id: MediaId,
        result: Result<ApiClipResponse, String>,
    },
    ThumbnailLoaded {
        key: String,
        image: Option<Image>,
    },
    ExportFinished {
        target: ExportTarget,
        title: String,
        mime: String,
        action: ExportAction,
        result: Result<PathBuf, String>,
    },
    SandboxShutdownFinished(Result<ApiShutdownResponse, String>),
    HostStatusUpdated(HostStatus),
    ConfigPersistError(String),
}

/// Internal commands sent to the dedicated thumbnail worker thread.
#[derive(Debug)]
enum ThumbCommand {
    Configure {
        generation: u64,
        config: SandboxConfig,
    },
    Fetch {
        generation: u64,
        key: String,
        source: ThumbnailSource,
    },
    Shutdown,
}

/// Single-slot latest-wins queue for isolated chapter probes so slow external probes never
/// block control commands (`Grab`, `Cancel`, `Delete`, `Save & Connect`).
struct ProbeQueue {
    generation: u64,
    config: Option<SandboxConfig>,
    pending: Option<(u64, MediaId, String)>,
    shutdown: bool,
}

type SharedProbeQueue = Arc<(Mutex<ProbeQueue>, Condvar)>;
type SharedHostShutdown = Arc<(Mutex<bool>, Condvar)>;

/// Handle owning the background HTTP, thumbnail, chapter-probe, and host-status watcher threads.
pub(crate) struct BackendHandle {
    tx: Sender<BackendCommand>,
    thumb_tx: Sender<ThumbCommand>,
    probe_queue: SharedProbeQueue,
    host_shutdown: SharedHostShutdown,
    rx: Receiver<BackendMessage>,
    waker: SharedWaker,
    shutdown: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
    thumb_worker: Option<JoinHandle<()>>,
    probe_worker: Option<JoinHandle<()>>,
    host_worker: Option<JoinHandle<()>>,
}

impl fmt::Debug for BackendHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackendHandle")
            .field("running", &self.worker.is_some())
            .field("thumb_running", &self.thumb_worker.is_some())
            .field("probe_running", &self.probe_worker.is_some())
            .field("host_running", &self.host_worker.is_some())
            .finish()
    }
}

impl BackendHandle {
    /// Spawns the owned worker threads configured with `initial_config`.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(android-backend): BackendHandle owns background HTTP, thumbnail, probe, and host-status threads and signals shutdown via AtomicBool/Condvar on Drop"
    )]
    pub(crate) fn spawn(
        initial_config: SandboxConfig,
        config_path: Option<PathBuf>,
        export_dir: Option<PathBuf>,
        host_status_path: Option<PathBuf>,
        initial_generation: u64,
    ) -> Result<Self, String> {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (thumb_tx, thumb_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel();
        let waker: SharedWaker = Arc::new(Mutex::new(None));
        let worker_waker = Arc::clone(&waker);
        let thumb_waker = Arc::clone(&waker);
        let probe_waker = Arc::clone(&waker);
        let host_waker = Arc::clone(&waker);
        let shutdown = Arc::new(AtomicBool::new(false));
        let worker_shutdown = Arc::clone(&shutdown);
        let thumb_shutdown = Arc::clone(&shutdown);
        let generation = Arc::new(AtomicU64::new(initial_generation));
        let thumb_generation = Arc::clone(&generation);
        let probe_generation = Arc::clone(&generation);
        let host_generation = Arc::clone(&generation);
        let thumb_evt_tx = evt_tx.clone();
        let probe_evt_tx = evt_tx.clone();
        let host_evt_tx = evt_tx.clone();
        let thumb_initial_config = initial_config.clone();
        let probe_initial_config = initial_config.clone();

        let probe_queue: SharedProbeQueue = Arc::new((
            Mutex::new(ProbeQueue {
                generation: initial_generation,
                config: None,
                pending: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let probe_queue_worker = Arc::clone(&probe_queue);

        let host_shutdown: SharedHostShutdown = Arc::new((Mutex::new(false), Condvar::new()));
        let host_shutdown_worker = Arc::clone(&host_shutdown);

        let worker = std::thread::Builder::new()
            .name("spool-android-net".to_owned())
            .spawn(move || {
                let paths = WorkerPaths {
                    config_path: config_path.as_deref(),
                    export_dir: export_dir.as_deref(),
                };
                worker_loop(
                    &initial_config,
                    &paths,
                    initial_generation,
                    &worker_shutdown,
                    &cmd_rx,
                    &evt_tx,
                    &worker_waker,
                );
            })
            .map_err(|err| format!("Failed to spawn background worker: {err}"))?;

        let thumb_worker = match std::thread::Builder::new()
            .name("spool-android-thumbs".to_owned())
            .spawn(move || {
                thumb_worker_loop(
                    &thumb_initial_config,
                    initial_generation,
                    &thumb_generation,
                    &thumb_shutdown,
                    &thumb_rx,
                    &thumb_evt_tx,
                    &thumb_waker,
                );
            }) {
            Ok(handle) => handle,
            Err(err) => {
                shutdown.store(true, Ordering::Release);
                drop(cmd_tx.send(BackendCommand::Shutdown));
                drop(worker);
                return Err(format!("Failed to spawn thumbnail worker: {err}"));
            }
        };

        let probe_worker = match std::thread::Builder::new()
            .name("spool-android-probe".to_owned())
            .spawn(move || {
                probe_worker_loop(
                    &probe_initial_config,
                    &probe_generation,
                    &probe_queue_worker,
                    &probe_evt_tx,
                    &probe_waker,
                );
            }) {
            Ok(handle) => handle,
            Err(err) => {
                shutdown.store(true, Ordering::Release);
                drop(cmd_tx.send(BackendCommand::Shutdown));
                drop(thumb_tx.send(ThumbCommand::Shutdown));
                drop(worker);
                drop(thumb_worker);
                return Err(format!("Failed to spawn chapter probe worker: {err}"));
            }
        };

        let host_worker = host_status_path.and_then(|path| {
            std::thread::Builder::new()
                .name("spool-android-host".to_owned())
                .spawn(move || {
                    host_status_watcher_loop(
                        &path,
                        &host_generation,
                        &host_shutdown_worker,
                        &host_evt_tx,
                        &host_waker,
                    );
                })
                .ok()
        });

        Ok(Self {
            tx: cmd_tx,
            thumb_tx,
            probe_queue,
            host_shutdown,
            rx: evt_rx,
            waker,
            shutdown,
            generation,
            worker: Some(worker),
            thumb_worker: Some(thumb_worker),
            probe_worker: Some(probe_worker),
            host_worker,
        })
    }

    pub(crate) fn set_waker(&self, waker: Waker) {
        if let Ok(mut guard) = self.waker.lock() {
            *guard = Some(waker);
        }
    }

    pub(crate) fn send(&self, cmd: BackendCommand) {
        match cmd {
            BackendCommand::Configure {
                generation,
                config,
                persist,
            } => {
                self.generation.store(generation, Ordering::Release);
                if let Ok(mut q) = self.probe_queue.0.lock() {
                    q.generation = generation;
                    q.config = Some(config.clone());
                    q.pending = None;
                    self.probe_queue.1.notify_all();
                }
                drop(self.thumb_tx.send(ThumbCommand::Configure {
                    generation,
                    config: config.clone(),
                }));
                drop(self.tx.send(BackendCommand::Configure {
                    generation,
                    config,
                    persist,
                }));
            }
            BackendCommand::FetchThumbnail { key, source } => {
                let generation = self.generation.load(Ordering::Acquire);
                drop(self.thumb_tx.send(ThumbCommand::Fetch {
                    generation,
                    key,
                    source,
                }));
            }
            BackendCommand::ProbeDetail {
                generation,
                media_id,
                url,
            } => {
                if let Ok(mut q) = self.probe_queue.0.lock()
                    && generation == q.generation
                {
                    q.pending = Some((generation, media_id, url));
                    self.probe_queue.1.notify_one();
                }
            }
            other @ (BackendCommand::SaveConfig(_)
            | BackendCommand::CheckDoctor
            | BackendCommand::UpdateDoctor
            | BackendCommand::RefreshLibrary { .. }
            | BackendCommand::ProbeUrl { .. }
            | BackendCommand::FetchCookies { .. }
            | BackendCommand::ImportCookies { .. }
            | BackendCommand::ClearCookies { .. }
            | BackendCommand::Grab(_)
            | BackendCommand::GrabPlaylist(_)
            | BackendCommand::CancelJob(_)
            | BackendCommand::RetryJob(_)
            | BackendCommand::ClearQueue
            | BackendCommand::LoadMediaDetail(_)
            | BackendCommand::DeleteMedia(_)
            | BackendCommand::DeleteClip { .. }
            | BackendCommand::FetchTranscript { .. }
            | BackendCommand::CreateClip { .. }
            | BackendCommand::ExportMedia { .. }
            | BackendCommand::ExportClip { .. }
            | BackendCommand::ShutdownSandbox
            | BackendCommand::Shutdown) => {
                if self.tx.send(other).is_err() {
                    // Worker already stopped; shutdown path handles teardown.
                }
            }
        }
    }

    pub(crate) fn drain(&self) -> Vec<BackendMessage> {
        let mut events = Vec::new();
        while let Ok(evt) = self.rx.try_recv() {
            events.push(evt);
        }
        events
    }
}

impl Drop for BackendHandle {
    fn drop(&mut self) {
        // Never block Android's UI thread in Activity.onDestroy() waiting on an in-flight HTTP
        // socket timeout; signal shutdown asynchronously so the workers exit at their next boundary.
        self.shutdown.store(true, Ordering::Release);
        drop(self.tx.send(BackendCommand::Shutdown));
        drop(self.thumb_tx.send(ThumbCommand::Shutdown));
        if let Ok(mut q) = self.probe_queue.0.lock() {
            q.shutdown = true;
            q.pending = None;
            self.probe_queue.1.notify_all();
        }
        if let Ok(mut stop) = self.host_shutdown.0.lock() {
            *stop = true;
            self.host_shutdown.1.notify_all();
        }
        if let Ok(mut guard) = self.waker.lock() {
            *guard = None;
        }
        drop(self.worker.take());
        drop(self.thumb_worker.take());
        drop(self.probe_worker.take());
        drop(self.host_worker.take());
    }
}

fn emit(
    evt_tx: &Sender<BackendMessage>,
    waker: &SharedWaker,
    generation: u64,
    event: BackendEvent,
) {
    drop(evt_tx.send(BackendMessage { generation, event }));
    if let Ok(guard) = waker.lock()
        && let Some(w) = guard.as_ref()
    {
        w();
    }
}

struct WorkerState {
    generation: u64,
    client: Result<SpoolClient, ClientError>,
    last_query: Option<String>,
    last_media_count: Option<usize>,
    has_active_jobs: bool,
    connected: bool,
}

impl WorkerState {
    fn new(config: &SandboxConfig, generation: u64) -> Self {
        Self {
            generation,
            client: SpoolClient::new(config),
            last_query: None,
            last_media_count: None,
            has_active_jobs: false,
            connected: false,
        }
    }

    fn run_scheduled_poll(&mut self, evt_tx: &Sender<BackendMessage>, waker: &SharedWaker) {
        if self.connected {
            if self.refresh_health(evt_tx, waker) {
                self.refresh_queue(evt_tx, waker);
            }
        } else {
            self.refresh_all(true, evt_tx, waker);
        }
    }

    const fn poll_interval(&self) -> Duration {
        if !self.connected {
            POLL_OFFLINE
        } else if self.has_active_jobs {
            POLL_ACTIVE
        } else {
            POLL_IDLE
        }
    }

    fn refresh_health(&mut self, evt_tx: &Sender<BackendMessage>, waker: &SharedWaker) -> bool {
        let client = match &self.client {
            Ok(c) => c,
            Err(err) => {
                self.connected = false;
                emit(
                    evt_tx,
                    waker,
                    self.generation,
                    BackendEvent::HealthUpdated(Err(err.to_string())),
                );
                return false;
            }
        };
        match client.health() {
            Ok(health) => {
                let media_changed = self
                    .last_media_count
                    .is_some_and(|prev| prev != health.media_count);
                self.last_media_count = Some(health.media_count);
                self.connected = true;
                self.has_active_jobs = health.active_jobs > 0;
                emit(
                    evt_tx,
                    waker,
                    self.generation,
                    BackendEvent::HealthUpdated(Ok(health)),
                );
                if media_changed {
                    let query = self.last_query.clone();
                    self.refresh_library(query.as_deref(), evt_tx, waker);
                }
                true
            }
            Err(err) => {
                self.connected = false;
                emit(
                    evt_tx,
                    waker,
                    self.generation,
                    BackendEvent::HealthUpdated(Err(err.to_string())),
                );
                false
            }
        }
    }

    fn refresh_queue(&mut self, evt_tx: &Sender<BackendMessage>, waker: &SharedWaker) {
        let Ok(client) = &self.client else {
            return;
        };
        match client.queue(QUEUE_LIMIT) {
            Ok(queue) => {
                let was_active = self.has_active_jobs;
                self.has_active_jobs = queue.jobs.iter().any(|j| is_active_state(j.state));
                emit(
                    evt_tx,
                    waker,
                    self.generation,
                    BackendEvent::QueueUpdated(Ok(queue)),
                );
                if was_active && !self.has_active_jobs {
                    let query = self.last_query.clone();
                    self.refresh_library(query.as_deref(), evt_tx, waker);
                }
            }
            Err(err) => {
                emit(
                    evt_tx,
                    waker,
                    self.generation,
                    BackendEvent::QueueUpdated(Err(err.to_string())),
                );
            }
        }
    }

    fn refresh_library(
        &mut self,
        query: Option<&str>,
        evt_tx: &Sender<BackendMessage>,
        waker: &SharedWaker,
    ) {
        self.last_query = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_owned);
        let Ok(client) = &self.client else {
            return;
        };
        let res = client
            .library(self.last_query.as_deref(), LIBRARY_LIMIT)
            .map_err(|err| err.to_string());
        emit(
            evt_tx,
            waker,
            self.generation,
            BackendEvent::LibraryUpdated(res),
        );
    }

    fn check_doctor(&self, evt_tx: &Sender<BackendMessage>, waker: &SharedWaker) {
        let res = match &self.client {
            Ok(client) => client.doctor().map_err(|err| err.to_string()),
            Err(err) => Err(err.to_string()),
        };
        emit(
            evt_tx,
            waker,
            self.generation,
            BackendEvent::DoctorUpdated(res),
        );
    }

    fn refresh_all(
        &mut self,
        include_doctor: bool,
        evt_tx: &Sender<BackendMessage>,
        waker: &SharedWaker,
    ) {
        if self.refresh_health(evt_tx, waker) {
            self.refresh_queue(evt_tx, waker);
            let query = self.last_query.clone();
            self.refresh_library(query.as_deref(), evt_tx, waker);
            if include_doctor {
                self.check_doctor(evt_tx, waker);
            }
        }
    }
}

const fn is_active_state(state: JobState) -> bool {
    matches!(
        state,
        JobState::Queued | JobState::Probing | JobState::Downloading | JobState::PostProcessing
    )
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(android-backend): monotonic deadline scheduling for background HTTP poll loop"
)]
fn monotonic_now() -> Instant {
    Instant::now()
}

struct WorkerPaths<'a> {
    config_path: Option<&'a Path>,
    export_dir: Option<&'a Path>,
}

fn host_status_watcher_loop(
    path: &Path,
    shared_generation: &AtomicU64,
    shutdown: &SharedHostShutdown,
    evt_tx: &Sender<BackendMessage>,
    waker: &SharedWaker,
) {
    let mut last_stamp: Option<(Option<SystemTime>, u64)> = None;
    loop {
        if let Some(stamp) = host_status_stamp(path)
            && last_stamp != Some(stamp)
            && let Some(status) = load_host_status(path)
        {
            last_stamp = Some(stamp);
            let generation = shared_generation.load(Ordering::Acquire);
            emit(
                evt_tx,
                waker,
                generation,
                BackendEvent::HostStatusUpdated(status),
            );
        }
        let Ok(guard) = shutdown.0.lock() else {
            break;
        };
        if *guard {
            break;
        }
        let Ok((guard, _)) = shutdown.1.wait_timeout(guard, POLL_HOST_STATUS) else {
            break;
        };
        if *guard {
            break;
        }
    }
}

fn probe_worker_loop(
    initial_config: &SandboxConfig,
    shared_generation: &AtomicU64,
    queue: &SharedProbeQueue,
    evt_tx: &Sender<BackendMessage>,
    waker: &SharedWaker,
) {
    let mut client = SpoolClient::new(initial_config);
    loop {
        let (req_gen, media_id, url, next_cfg) = {
            let Ok(mut guard) = queue.0.lock() else {
                break;
            };
            while !guard.shutdown && guard.pending.is_none() {
                match queue.1.wait(guard) {
                    Ok(g) => guard = g,
                    Err(_) => return,
                }
            }
            if guard.shutdown {
                break;
            }
            let cfg = guard.config.take();
            let Some((req_gen, media_id, url)) = guard.pending.take() else {
                continue;
            };
            (req_gen, media_id, url, cfg)
        };
        if let Some(cfg) = next_cfg {
            client = SpoolClient::new(&cfg);
        }
        if req_gen != shared_generation.load(Ordering::Acquire) {
            continue;
        }
        if let Ok(c) = &client
            && let Ok(probe) = c.probe(&url)
            && !probe.chapters.is_empty()
            && req_gen == shared_generation.load(Ordering::Acquire)
        {
            emit(
                evt_tx,
                waker,
                req_gen,
                BackendEvent::DetailChaptersLoaded {
                    media_id,
                    chapters: probe.chapters,
                },
            );
        }
    }
}

fn thumb_worker_loop(
    initial_config: &SandboxConfig,
    initial_generation: u64,
    shared_generation: &AtomicU64,
    shutdown: &AtomicBool,
    cmd_rx: &Receiver<ThumbCommand>,
    evt_tx: &Sender<BackendMessage>,
    waker: &SharedWaker,
) {
    let thumb_waker = Arc::clone(waker);
    let image_cache = ImageCache::new(Arc::new(move || {
        if let Ok(guard) = thumb_waker.lock()
            && let Some(w) = guard.as_ref()
        {
            w();
        }
    }));
    let mut generation = initial_generation;
    let mut client = SpoolClient::new(initial_config);

    while !shutdown.load(Ordering::Acquire) {
        let Ok(cmd) = cmd_rx.recv() else {
            break;
        };
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        match cmd {
            ThumbCommand::Shutdown => break,
            ThumbCommand::Configure {
                generation: next_gen,
                config,
            } => {
                generation = next_gen;
                client = SpoolClient::new(&config);
            }
            ThumbCommand::Fetch {
                generation: req_gen,
                key,
                source,
            } => {
                if req_gen != generation || req_gen != shared_generation.load(Ordering::Acquire) {
                    continue;
                }
                let bytes = client.as_ref().ok().and_then(|c| {
                    match &source {
                        ThumbnailSource::Media(id) => c.fetch_media_thumbnail(*id),
                        ThumbnailSource::Job(id) => c.fetch_job_thumbnail(*id),
                        ThumbnailSource::Remote(url) => c.fetch_remote_thumbnail(url),
                    }
                    .ok()
                });
                if shutdown.load(Ordering::Acquire)
                    || req_gen != shared_generation.load(Ordering::Acquire)
                {
                    continue;
                }
                let image = bytes
                    .filter(|b| !b.is_empty())
                    .and_then(|raw| decode_thumbnail_off_ui(&image_cache, raw));
                if req_gen != shared_generation.load(Ordering::Acquire) {
                    continue;
                }
                emit(
                    evt_tx,
                    waker,
                    req_gen,
                    BackendEvent::ThumbnailLoaded { key, image },
                );
            }
        }
    }
}

fn worker_loop(
    initial_config: &SandboxConfig,
    paths: &WorkerPaths<'_>,
    initial_generation: u64,
    shutdown: &AtomicBool,
    cmd_rx: &Receiver<BackendCommand>,
    evt_tx: &Sender<BackendMessage>,
    waker: &SharedWaker,
) {
    let mut state = WorkerState::new(initial_config, initial_generation);
    if let Some(export_dir) = paths.export_dir {
        cleanup_stale_export_temps(export_dir);
    }
    let mut pending: VecDeque<BackendCommand> = VecDeque::new();
    if !shutdown.load(Ordering::Acquire) {
        state.refresh_all(true, evt_tx, waker);
    }
    let mut next_poll_at = monotonic_now() + state.poll_interval();

    while !shutdown.load(Ordering::Acquire) {
        if pending.is_empty() {
            let now = monotonic_now();
            let wait = next_poll_at.saturating_duration_since(now);
            match cmd_rx.recv_timeout(wait) {
                Ok(BackendCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    state.run_scheduled_poll(evt_tx, waker);
                    next_poll_at = monotonic_now() + state.poll_interval();
                    continue;
                }
                Ok(cmd) => pending.push_back(cmd),
            }
        }

        // Drain any additional queued commands so rapid duplicate searches or superseded
        // configurations coalesce cleanly.
        while let Ok(extra) = cmd_rx.try_recv() {
            if matches!(extra, BackendCommand::Shutdown) {
                return;
            }
            if matches!(extra, BackendCommand::Configure { .. }) {
                pending.clear();
            } else if matches!(extra, BackendCommand::RefreshLibrary { .. })
                && matches!(pending.back(), Some(BackendCommand::RefreshLibrary { .. }))
            {
                let _: Option<BackendCommand> = pending.pop_back();
            } else if matches!(extra, BackendCommand::ProbeUrl { .. }) {
                pending.retain(|item| !matches!(item, BackendCommand::ProbeUrl { .. }));
            }
            pending.push_back(extra);
        }

        let Some(cmd) = pending.pop_front() else {
            continue;
        };
        if shutdown.load(Ordering::Acquire) || matches!(cmd, BackendCommand::Shutdown) {
            break;
        }
        let resets_poll = matches!(
            cmd,
            BackendCommand::Configure { .. } | BackendCommand::ShutdownSandbox
        );
        handle_command(&mut state, paths, cmd, evt_tx, waker);
        let after = monotonic_now();
        if resets_poll {
            next_poll_at = after + state.poll_interval();
        } else if after >= next_poll_at {
            state.run_scheduled_poll(evt_tx, waker);
            next_poll_at = monotonic_now() + state.poll_interval();
        }
    }
}

fn handle_command(
    state: &mut WorkerState,
    paths: &WorkerPaths<'_>,
    cmd: BackendCommand,
    evt_tx: &Sender<BackendMessage>,
    waker: &SharedWaker,
) {
    let config_path = paths.config_path;
    let export_dir = paths.export_dir;
    match cmd {
        BackendCommand::Configure {
            generation,
            config,
            persist,
        } => {
            state.generation = generation;
            if persist
                && let Some(path) = config_path
                && let Err(err) = save_config(path, &config)
            {
                emit(
                    evt_tx,
                    waker,
                    state.generation,
                    BackendEvent::ConfigPersistError(err),
                );
            }
            state.client = SpoolClient::new(&config);
            state.connected = false;
            state.has_active_jobs = false;
            state.last_media_count = None;
            state.last_query = None;
            state.refresh_all(true, evt_tx, waker);
        }
        BackendCommand::SaveConfig(config) => {
            if let Some(path) = config_path
                && let Err(err) = save_config(path, &config)
            {
                emit(
                    evt_tx,
                    waker,
                    state.generation,
                    BackendEvent::ConfigPersistError(err),
                );
            }
        }
        BackendCommand::CheckDoctor => {
            state.check_doctor(evt_tx, waker);
        }
        BackendCommand::UpdateDoctor => {
            let res = match &state.client {
                Ok(client) => client.update_doctor().map_err(|err| err.to_string()),
                Err(err) => Err(err.to_string()),
            };
            let ok = res.is_ok();
            emit(
                evt_tx,
                waker,
                state.generation,
                BackendEvent::DoctorUpdateFinished(res),
            );
            if ok {
                state.refresh_health(evt_tx, waker);
            }
        }
        BackendCommand::RefreshLibrary { query } => {
            state.refresh_library(query.as_deref(), evt_tx, waker);
        }
        BackendCommand::ProbeUrl { seq, url } => {
            let res = match &state.client {
                Ok(client) => client.probe(&url).map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            emit(
                evt_tx,
                waker,
                state.generation,
                BackendEvent::ProbeFinished {
                    seq,
                    url,
                    result: res,
                },
            );
        }
        BackendCommand::ProbeDetail { .. }
        | BackendCommand::FetchThumbnail { .. }
        | BackendCommand::Shutdown => {
            // ProbeDetail runs on spool-android-probe; FetchThumbnail runs on spool-android-thumbs;
            // Shutdown exits in worker_loop.
        }
        BackendCommand::FetchCookies {
            generation,
            request_seq,
        } => {
            if generation != state.generation {
                return;
            }
            let res = match &state.client {
                Ok(client) => client.cookies_status().map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            emit(
                evt_tx,
                waker,
                generation,
                BackendEvent::CookiesLoaded {
                    generation,
                    request_seq,
                    op: CookieOpKind::Fetch,
                    result: res,
                },
            );
        }
        BackendCommand::ImportCookies {
            generation,
            request_seq,
            cookies_txt,
        } => {
            if generation != state.generation {
                return;
            }
            let res = match &state.client {
                Ok(client) => client
                    .import_cookies(&cookies_txt)
                    .map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            emit(
                evt_tx,
                waker,
                generation,
                BackendEvent::CookiesLoaded {
                    generation,
                    request_seq,
                    op: CookieOpKind::Import,
                    result: res,
                },
            );
        }
        BackendCommand::ClearCookies {
            generation,
            request_seq,
        } => {
            if generation != state.generation {
                return;
            }
            let res = match &state.client {
                Ok(client) => client.clear_cookies().map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            emit(
                evt_tx,
                waker,
                generation,
                BackendEvent::CookiesLoaded {
                    generation,
                    request_seq,
                    op: CookieOpKind::Clear,
                    result: res,
                },
            );
        }
        BackendCommand::Grab(req) => {
            let res = match &state.client {
                Ok(client) => client.grab(&req).map(|r| r.job).map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            let ok = res.is_ok();
            emit(
                evt_tx,
                waker,
                state.generation,
                BackendEvent::GrabFinished(res),
            );
            if ok {
                state.has_active_jobs = true;
                state.refresh_queue(evt_tx, waker);
            }
        }
        BackendCommand::GrabPlaylist(req) => {
            let res = match &state.client {
                Ok(client) => client.grab_playlist(&req).map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            let ok = res.is_ok();
            emit(
                evt_tx,
                waker,
                state.generation,
                BackendEvent::PlaylistGrabFinished(res),
            );
            if ok {
                state.has_active_jobs = true;
                state.refresh_queue(evt_tx, waker);
            }
        }
        BackendCommand::CancelJob(job_id) => {
            let res = match &state.client {
                Ok(client) => client
                    .cancel_job(job_id)
                    .map(|r| r.job)
                    .map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            let ok = res.is_ok();
            emit(
                evt_tx,
                waker,
                state.generation,
                BackendEvent::CancelFinished {
                    job_id,
                    result: res,
                },
            );
            if ok {
                state.refresh_queue(evt_tx, waker);
            }
        }
        BackendCommand::RetryJob(job_id) => {
            let res = match &state.client {
                Ok(client) => client
                    .retry_job(job_id)
                    .map(|r| r.job)
                    .map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            let ok = res.is_ok();
            emit(
                evt_tx,
                waker,
                state.generation,
                BackendEvent::RetryFinished {
                    job_id,
                    result: res,
                },
            );
            if ok {
                state.has_active_jobs = true;
                state.refresh_queue(evt_tx, waker);
            }
        }
        BackendCommand::ClearQueue => {
            let res = match &state.client {
                Ok(client) => client.clear_queue().map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            let ok = res.is_ok();
            emit(
                evt_tx,
                waker,
                state.generation,
                BackendEvent::QueueCleared(res),
            );
            if ok {
                state.refresh_queue(evt_tx, waker);
            }
        }
        BackendCommand::LoadMediaDetail(media_id) => {
            let res = match &state.client {
                Ok(client) => client.media_detail(media_id).map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            emit(
                evt_tx,
                waker,
                state.generation,
                BackendEvent::MediaDetailLoaded {
                    media_id,
                    result: res,
                },
            );
        }
        BackendCommand::DeleteMedia(media_id) => {
            let res = match &state.client {
                Ok(client) => client.delete_media(media_id).map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            let ok = res.is_ok();
            emit(
                evt_tx,
                waker,
                state.generation,
                BackendEvent::MediaDeleted {
                    media_id,
                    result: res,
                },
            );
            if ok {
                let query = state.last_query.clone();
                state.refresh_library(query.as_deref(), evt_tx, waker);
            }
        }
        BackendCommand::DeleteClip { media_id, clip_id } => {
            let res = match &state.client {
                Ok(client) => client.delete_clip(clip_id).map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            let ok = res.is_ok();
            emit(
                evt_tx,
                waker,
                state.generation,
                BackendEvent::ClipDeleted {
                    media_id,
                    clip_id,
                    result: res,
                },
            );
            if ok {
                let query = state.last_query.clone();
                state.refresh_library(query.as_deref(), evt_tx, waker);
            }
        }
        BackendCommand::FetchTranscript { id, refresh } => {
            let req = ApiTranscriptRequest {
                language: None,
                refresh,
            };
            let res = match &state.client {
                Ok(client) => client.fetch_transcript(id, &req).map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            let ok = res.is_ok();
            emit(
                evt_tx,
                waker,
                state.generation,
                BackendEvent::TranscriptFinished {
                    media_id: id,
                    result: res,
                },
            );
            if ok {
                let query = state.last_query.clone();
                state.refresh_library(query.as_deref(), evt_tx, waker);
            }
        }
        BackendCommand::CreateClip { id, req } => {
            let res = match &state.client {
                Ok(client) => client.create_clip(id, &req).map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            let ok = res.is_ok();
            emit(
                evt_tx,
                waker,
                state.generation,
                BackendEvent::ClipFinished {
                    media_id: id,
                    result: res,
                },
            );
            if ok {
                let query = state.last_query.clone();
                state.refresh_library(query.as_deref(), evt_tx, waker);
            }
        }
        BackendCommand::ExportMedia {
            id,
            title,
            file_path,
            mime,
            action,
        } => {
            let result = export_file(export_dir, &title, &file_path, |dest| match &state.client {
                Ok(client) => client
                    .download_media_file(id, dest)
                    .map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            });
            emit(
                evt_tx,
                waker,
                state.generation,
                BackendEvent::ExportFinished {
                    target: ExportTarget::Media(id),
                    title,
                    mime,
                    action,
                    result,
                },
            );
        }
        BackendCommand::ExportClip {
            id,
            title,
            file_path,
            mime,
            action,
        } => {
            let result = export_file(export_dir, &title, &file_path, |dest| match &state.client {
                Ok(client) => client
                    .download_clip_file(id, dest)
                    .map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            });
            emit(
                evt_tx,
                waker,
                state.generation,
                BackendEvent::ExportFinished {
                    target: ExportTarget::Clip(id),
                    title,
                    mime,
                    action,
                    result,
                },
            );
        }
        BackendCommand::ShutdownSandbox => {
            let res = match &state.client {
                Ok(client) => client.shutdown().map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            if res.is_ok() {
                state.connected = false;
                state.has_active_jobs = false;
            }
            emit(
                evt_tx,
                waker,
                state.generation,
                BackendEvent::SandboxShutdownFinished(res),
            );
        }
    }
}

fn decode_thumbnail_off_ui(image_cache: &ImageCache, bytes: Vec<u8>) -> Option<Image> {
    let limits = ImageLimits::new()
        .with_max_side(MAX_THUMB_DECODE_SIDE)
        .with_max_encoded_bytes(MAX_THUMB_ENCODED_BYTES)
        .with_first_frame_only(true);
    let image = image_cache.load_resized_with_limits(
        bytes,
        [METRICS.thumb_decode_w, METRICS.thumb_decode_h],
        METRICS.thumb_decode_scale,
        SurfaceFit::Fill,
        limits,
    );
    if image.wait().is_ok() {
        Some(image)
    } else {
        let _: bool = image_cache.evict(image.id());
        None
    }
}

fn export_file(
    export_dir: Option<&Path>,
    title: &str,
    file_path: &str,
    download: impl FnOnce(&Path) -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    let Some(dir) = export_dir else {
        return Err("File export directory is not available on this platform.".to_owned());
    };
    let dest = build_export_path(dir, title, file_path);
    let saved = download(&dest)?;
    prune_export_dir(dir, MAX_EXPORTED_FILES, Some(&saved));
    Ok(saved)
}
