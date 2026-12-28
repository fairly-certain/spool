//! Background worker thread bridging the UI to `SpoolStore`, `ToolDoctor`, `yt-dlp`,
//! and the local `0600` Unix notification socket (`spool.sock`).
//!
//! All `std::thread::spawn` and `std::time::SystemTime::now` calls in `spool-desktop` are
//! isolated in this module so headless fixture scenes never touch disk, network, or threads.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rune::{ColorScheme, Image, ImageCache, ImageLimits, SurfaceFit, Waker};
use spool_core::{
    clean_subtitles, cookie_domain_for_url, parse_cookie_auth_domains, parse_timestamp_seconds,
    parse_transcript_text, validate_clip_range, validate_media_url,
};
use spool_engine::{
    AudioExtractFormat, DEFAULT_HOOK_TIMEOUT, EngineError, HookContext, InlineMediaMeta,
    ToolDoctor, check_cookie_access, clear_cookie_file, clip_media, extract_audio,
    fetch_subtitles_with_cookie_source, fetch_thumbnail, grab_url_single_pass_with_cookie_source,
    import_cookie_file, is_current_app_ad_hoc_signed, list_playlist_entries_with_cookie_source,
    open_full_disk_access_settings, probe_media_codec, run_external_transcriber, run_hook_command,
    validate_hook_command,
};
use spool_protocol::{
    BrowserCookies, ClipId, ClipRecord, CookieAccessState, CookieHealthReport, CookiePolicy,
    CookieSource, EventKind, HookId, HookRecord, JobId, JobRecord, JobState, MediaId, MediaRecord,
    MediaSummaryMeta, OutputFormat, Preset, ProgressEvent, PushFrame, SpoolEvent, SubscriptionId,
    SubscriptionRecord, ToolKind, ToolStatus, TranscriptRecord, TranscriptSegment, VideoQuality,
};
use spool_store::{EventFilter, SpoolStore, StoreError};

use crate::state::LocalTranscriber;
use crate::theme::METRICS;

const DEFAULT_GRAB_TIMEOUT: Duration = Duration::from_mins(30);
const DEFAULT_CLIP_TIMEOUT: Duration = Duration::from_mins(10);
const DEFAULT_TRANSCRIBE_TIMEOUT: Duration = Duration::from_mins(10);
const DEFAULT_SUBSCRIPTION_POLL_LIMIT: usize = 25;
const MAX_LIST_ROWS: usize = 200;
const RECENT_EVENTS_LIMIT: usize = 50;
const MAX_CONCURRENT_DOWNLOADS: usize = 3;
const MAX_SUBSCRIPTION_POLL_WORKERS: usize = 4;
const PROGRESS_THROTTLE_INTERVAL: Duration = Duration::from_millis(90);
const TRANSCRIPT_SEARCH_LIMIT: usize = 200;
const HOOK_CHANNEL_CAPACITY: usize = 64;
const SOCKET_READ_TIMEOUT: Duration = Duration::from_millis(500);
const SOCKET_WRITE_TIMEOUT: Duration = Duration::from_millis(50);
const SOCKET_SUB_RECV_TIMEOUT: Duration = Duration::from_millis(200);
const SOCKET_MAX_READ_BYTES: usize = 4096;
const MAX_SUBSCRIBERS: usize = 16;
const SUBSCRIBER_CHANNEL_CAPACITY: usize = 64;
const PUSH_REPLAY_LIMIT: usize = 256;
const THUMB_SCALE: f32 = if cfg!(target_os = "macos") { 2.0 } else { 1.0 };

const STOP_NONE: u8 = 0;
const STOP_PAUSE: u8 = 1;
const STOP_CANCEL: u8 = 2;

pub(crate) const SETTING_COOKIES: &str = "ui.cookies";
pub(crate) const SETTING_COOKIE_PROFILE: &str = "ui.cookie_profile";
pub(crate) const SETTING_COOKIE_FILE: &str = "ui.cookie_file";
pub(crate) const SETTING_COOKIE_POLICY: &str = "ui.cookie_policy";
pub(crate) const SETTING_COOKIE_AUTH_DOMAINS: &str = "ui.cookie_auth_domains";
pub(crate) const SETTING_QUALITY: &str = "ui.quality";
pub(crate) const SETTING_FORMAT: &str = "ui.format";
pub(crate) const SETTING_APPEARANCE: &str = "ui.appearance";
pub(crate) const SETTING_TRANSCRIBER: &str = "ui.transcriber";

type CancelMap = Arc<std::sync::Mutex<HashMap<JobId, Arc<AtomicBool>>>>;
type StopModeMap = Arc<std::sync::Mutex<HashMap<JobId, Arc<AtomicU8>>>>;
type SharedWaker = Arc<std::sync::Mutex<Option<Waker>>>;
type SharedYtDlpPath = Arc<RwLock<Option<PathBuf>>>;
type SharedFfmpegPath = Arc<std::sync::Mutex<Option<PathBuf>>>;
type SharedJsRuntime = Arc<RwLock<Option<(ToolKind, PathBuf)>>>;
type SharedTranscriber = Arc<RwLock<LocalTranscriber>>;
type HookQueueItem = (HookRecord, HookContext);
type HookQueueTx = SyncSender<HookQueueItem>;

struct ThumbEntry {
    mtime: Option<SystemTime>,
    len: u64,
    image: Option<Image>,
}

struct ThumbCache {
    entries: HashMap<String, ThumbEntry>,
    snapshot: Arc<HashMap<String, Image>>,
}

impl ThumbCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            snapshot: Arc::new(HashMap::new()),
        }
    }

    fn sync(
        &mut self,
        jobs: &[JobRecord],
        media: &[MediaRecord],
        image_cache: &ImageCache,
        recheck_existing: bool,
    ) -> Arc<HashMap<String, Image>> {
        let mut active_paths: HashSet<&str> = HashSet::new();
        let mut dirty = false;

        for path in jobs
            .iter()
            .filter_map(|j| j.thumbnail_path.as_deref())
            .chain(media.iter().filter_map(|m| m.thumbnail_path.as_deref()))
        {
            if !active_paths.insert(path) {
                continue;
            }
            if !recheck_existing && self.entries.contains_key(path) {
                continue;
            }
            let stamp = std::fs::metadata(path)
                .ok()
                .map(|m| (m.modified().ok(), m.len()));
            let (mtime, len) = stamp.unwrap_or((None, 0));

            if let Some(existing) = self.entries.get(path)
                && existing.mtime == mtime
                && existing.len == len
            {
                continue;
            }

            // Invalidate previous GPU handle when file metadata changed or vanished.
            if let Some(prev) = self.entries.remove(path)
                && let Some(old_img) = prev.image
            {
                image_cache.evict(old_img.id());
                dirty = true;
            }

            let image = if len > 0 {
                Some(image_cache.file_resized(
                    path,
                    [METRICS.thumb_w, METRICS.thumb_h],
                    THUMB_SCALE,
                    SurfaceFit::Fill,
                ))
            } else {
                None
            };
            if image.is_some() {
                dirty = true;
            }
            self.entries
                .insert(path.to_owned(), ThumbEntry { mtime, len, image });
        }

        let before_len = self.entries.len();
        self.entries.retain(|path, entry| {
            let keep = active_paths.contains(path.as_str());
            if !keep && entry.image.is_some() {
                dirty = true;
            }
            keep
        });
        if self.entries.len() != before_len {
            dirty = true;
        }

        if dirty {
            let next: HashMap<String, Image> = self
                .entries
                .iter()
                .filter_map(|(k, v)| v.image.as_ref().map(|img| (k.clone(), img.clone())))
                .collect();
            self.snapshot = Arc::new(next);
        }
        Arc::clone(&self.snapshot)
    }
}

/// RAII guard resetting an `AtomicBool` busy flag and emitting a completion event on exit.
struct BusyFlagGuard<'a> {
    flag: &'a AtomicBool,
    evt_tx: &'a Sender<BackendEvent>,
    waker: &'a SharedWaker,
    finished_event: fn() -> BackendEvent,
}

impl Drop for BusyFlagGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
        emit(self.evt_tx, self.waker, (self.finished_event)());
    }
}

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
#[derive(Debug, Clone)]
pub(crate) struct PersistedSettings {
    pub(crate) cookies: Option<BrowserCookies>,
    pub(crate) cookie_source: CookieSource,
    pub(crate) cookie_policy: CookiePolicy,
    pub(crate) cookie_health: CookieHealthReport,
    pub(crate) quality: Option<VideoQuality>,
    pub(crate) format: Option<OutputFormat>,
    pub(crate) appearance: Option<ColorScheme>,
    pub(crate) transcriber: Option<LocalTranscriber>,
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
pub(crate) struct StoreSnapshot {
    pub(crate) seq: u64,
    pub(crate) loaded_at_ms: i64,
    pub(crate) jobs: Vec<JobRecord>,
    pub(crate) media: Vec<MediaRecord>,
    pub(crate) media_meta: HashMap<MediaId, MediaSummaryMeta>,
    pub(crate) missing_media: HashSet<MediaId>,
    pub(crate) missing_job_outputs: HashSet<JobId>,
    pub(crate) total_media_count: usize,
    pub(crate) total_transcript_count: usize,
    pub(crate) subscriptions: Vec<SubscriptionRecord>,
    pub(crate) hooks: Vec<HookRecord>,
    pub(crate) recent_events: Vec<SpoolEvent>,
    pub(crate) tools: Vec<ToolStatus>,
    pub(crate) thumbnails: Arc<HashMap<String, Image>>,
}

/// Commands dispatched from the UI thread (or internal workers) to the coordinator.
#[derive(Debug)]
pub(crate) enum BackendCommand {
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
pub(crate) enum BackendEvent {
    SettingsLoaded(PersistedSettings),
    Loaded(StoreSnapshot),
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

/// Work item dispatched from the coordinator to the bounded worker pool.
#[derive(Debug)]
enum WorkerWork {
    Download(DownloadWork),
    FetchTranscript {
        media_id: MediaId,
        language: String,
        cookie_source: CookieSource,
        cookie_policy: CookiePolicy,
        from_audio: bool,
    },
    CreateClip {
        media_id: MediaId,
        from: String,
        to: String,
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
    cookie_source: CookieSource,
    cookie_policy: CookiePolicy,
}

/// RAII guard ensuring active job cancellation entries are always removed on exit.
struct ActiveJobGuard<'a> {
    cancel_flags: &'a CancelMap,
    stop_modes: &'a StopModeMap,
    job_id: Option<JobId>,
}

impl ActiveJobGuard<'_> {
    const fn set(&mut self, job_id: JobId) {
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

/// Parsed client subscription filter received over `spool.sock`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct WireSubscribeFilter {
    after_seq: Option<i64>,
    boot_epoch: Option<u64>,
    kind: Option<EventKind>,
    source: Option<String>,
    job_id: Option<String>,
    media_id: Option<String>,
    label: Option<String>,
}

impl WireSubscribeFilter {
    fn matches(&self, event: &SpoolEvent) -> bool {
        if self.kind.is_some_and(|k| event.kind != k) {
            return false;
        }
        if self
            .source
            .as_deref()
            .is_some_and(|src| event.source.as_deref() != Some(src))
        {
            return false;
        }
        if let Some(ref want_job) = self.job_id
            && !event
                .job_id
                .is_some_and(|id| id.to_string().eq_ignore_ascii_case(want_job))
        {
            return false;
        }
        if let Some(ref want_media) = self.media_id
            && !event
                .media_id
                .is_some_and(|id| id.to_string().eq_ignore_ascii_case(want_media))
        {
            return false;
        }
        true
    }
}

struct SubscriberEntry {
    id: u64,
    filter: WireSubscribeFilter,
    tx: SyncSender<PushFrame>,
}

/// Bounded fan-out hub for reactive `spool.sock` push subscribers.
///
/// Mirrors `shelf`'s non-blocking design: stalled or disconnected subscribers are dropped
/// immediately via `try_send` so external listeners can never block the desktop UI or workers.
struct EventPushHub {
    subscribers: std::sync::Mutex<Vec<SubscriberEntry>>,
    next_id: AtomicU64,
    /// Serializes `events_after` queries and broadcasts so live delivery stays strictly monotonic.
    last_broadcast_seq: std::sync::Mutex<i64>,
}

impl EventPushHub {
    const fn new(initial_seq: i64) -> Self {
        Self {
            subscribers: std::sync::Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            last_broadcast_seq: std::sync::Mutex::new(initial_seq),
        }
    }

    fn sync_initial_seq(&self, seq: i64) {
        let mut last = self
            .last_broadcast_seq
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seq > *last {
            *last = seq;
        }
    }

    fn subscriber_count(&self) -> usize {
        self.subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    fn try_subscribe(&self, filter: WireSubscribeFilter) -> Option<(u64, Receiver<PushFrame>)> {
        let mut subs = self
            .subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if subs.len() >= MAX_SUBSCRIBERS {
            return None;
        }
        let (tx, rx) = mpsc::sync_channel(SUBSCRIBER_CHANNEL_CAPACITY);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        subs.push(SubscriberEntry { id, filter, tx });
        drop(subs);
        Some((id, rx))
    }

    fn unsubscribe(&self, id: u64) {
        self.subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|entry| entry.id != id);
    }

    fn close_all(&self) {
        self.subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    fn broadcast(&self, events: &[SpoolEvent]) {
        if events.is_empty() {
            return;
        }
        let mut subs = self
            .subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        subs.retain(|entry| {
            for event in events {
                if !entry.filter.matches(event) {
                    continue;
                }
                if entry
                    .tx
                    .try_send(PushFrame::Item {
                        event: event.clone(),
                    })
                    .is_err()
                {
                    return false;
                }
            }
            true
        });
    }

    fn broadcast_new_from_store(&self, store: &SpoolStore) -> Vec<SpoolEvent> {
        let mut last_seq = self
            .last_broadcast_seq
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let filter = EventFilter::default();
        let mut emitted = Vec::new();
        loop {
            let batch = match store.events_after(*last_seq, &filter, PUSH_REPLAY_LIMIT) {
                Ok(events) => events,
                Err(err) => {
                    eprintln!("spool-desktop: failed to read new events for push hub: {err}");
                    break;
                }
            };
            let Some(last) = batch.last() else {
                break;
            };
            *last_seq = last.seq;
            let more = batch.len() == PUSH_REPLAY_LIMIT;
            if self.subscriber_count() > 0 {
                self.broadcast(&batch);
            }
            emitted.extend(batch);
            if !more {
                break;
            }
        }
        emitted
    }
}

fn build_hook_context(store: &SpoolStore, event: &SpoolEvent) -> HookContext {
    let mut file_path = String::new();
    let mut url = String::new();
    if let Some(media_id) = event.media_id
        && let Ok(Some(media)) = store.get_media(media_id)
    {
        file_path = media.file_path;
        url = media.url;
    }
    let mut event_json = String::with_capacity(192);
    encode_spool_event(&mut event_json, event);
    HookContext {
        seq: event.seq,
        kind: event.kind.as_str().to_owned(),
        job_id: event.job_id.map_or_default(|id| id.to_string()),
        media_id: event.media_id.map_or_default(|id| id.to_string()),
        file_path,
        url,
        source: event.source.clone().unwrap_or_default(),
        detail: event.detail.clone().unwrap_or_default(),
        event_json,
    }
}

fn dispatch_hooks_for_events(store: &SpoolStore, hook_tx: &HookQueueTx, events: &[SpoolEvent]) {
    for event in events {
        let hooks = match store.list_enabled_hooks_for_kind(event.kind) {
            Ok(hooks) => hooks,
            Err(err) => {
                eprintln!(
                    "spool-desktop: failed to query enabled hooks for {}: {err}",
                    event.kind
                );
                continue;
            }
        };
        if hooks.is_empty() {
            continue;
        }
        let ctx = build_hook_context(store, event);
        for hook in hooks {
            if let Err(err) = hook_tx.try_send((hook, ctx.clone())) {
                eprintln!("spool-desktop: failed to enqueue hook execution: {err}");
            }
        }
    }
}

fn broadcast_and_dispatch(push_hub: &EventPushHub, hook_tx: &HookQueueTx, store: &SpoolStore) {
    let new_events = push_hub.broadcast_new_from_store(store);
    if !new_events.is_empty() {
        dispatch_hooks_for_events(store, hook_tx, &new_events);
    }
}

fn run_hook_worker(
    paths: &SpoolPaths,
    hook_rx: &Receiver<HookQueueItem>,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
    shutdown: &AtomicBool,
) {
    let store = match SpoolStore::open(&paths.db_path) {
        Ok(store) => store,
        Err(err) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Hook worker failed to open database: {err}")),
            );
            return;
        }
    };

    while let Ok((hook, ctx)) = hook_rx.recv() {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let (status, err_msg) =
            match run_hook_command(&hook.command, &ctx, DEFAULT_HOOK_TIMEOUT, Some(shutdown)) {
                Ok(_) => ("ok", None),
                Err(err) => ("error", Some(err.to_string())),
            };
        if let Err(err) = store.record_hook_run(hook.id, now_ms(), status, err_msg.as_deref()) {
            eprintln!(
                "spool-desktop: failed to record hook run for {}: {err}",
                hook.id
            );
        }
        emit_hooks(&store, evt_tx, waker);
    }
}

struct SubscriberGuard<'a> {
    hub: &'a EventPushHub,
    id: u64,
}

impl Drop for SubscriberGuard<'_> {
    fn drop(&mut self) {
        self.hub.unsubscribe(self.id);
    }
}

/// Non-blocking handle owned by `AppState` in live desktop mode.
pub(crate) struct BackendHandle {
    tx: Sender<BackendCommand>,
    rx: Receiver<BackendEvent>,
    cancel_flags: CancelMap,
    stop_modes: StopModeMap,
    push_hub: Arc<EventPushHub>,
    waker: SharedWaker,
    shutdown: Arc<AtomicBool>,
    socket_path: PathBuf,
    worker: Option<JoinHandle<()>>,
    socket_worker: Option<JoinHandle<()>>,
    hook_worker: Option<JoinHandle<()>>,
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
    #[cfg(test)]
    pub(crate) fn mock() -> (Self, Receiver<BackendCommand>, Sender<BackendEvent>) {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel();
        let handle = Self {
            tx: cmd_tx,
            rx: evt_rx,
            cancel_flags: Arc::new(std::sync::Mutex::new(HashMap::new())),
            stop_modes: Arc::new(std::sync::Mutex::new(HashMap::new())),
            push_hub: Arc::new(EventPushHub::new(0)),
            waker: Arc::new(std::sync::Mutex::new(None)),
            shutdown: Arc::new(AtomicBool::new(false)),
            socket_path: PathBuf::new(),
            worker: None,
            socket_worker: None,
            hook_worker: None,
        };
        (handle, cmd_rx, evt_tx)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "home(desktop-backend): BackendHandle owns and joins coordinator, download pool, hook runner, and socket threads on Drop"
    )]
    pub(crate) fn spawn() -> Self {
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

        let hook_paths = paths.clone();
        let hook_evt = evt_tx.clone();
        let hook_waker = Arc::clone(&waker);
        let hook_shutdown = Arc::clone(&shutdown);
        let hook_worker = std::thread::Builder::new()
            .name("spool-hooks".to_owned())
            .spawn(move || {
                run_hook_worker(
                    &hook_paths,
                    &hook_rx,
                    &hook_evt,
                    &hook_waker,
                    &hook_shutdown,
                );
            })
            .map_err(|err| eprintln!("spool-desktop: failed to spawn hook worker: {err}"))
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
                        &dl_yt_dlp,
                        &dl_ffmpeg,
                        &dl_js,
                        &dl_transcriber,
                        &dl_shutdown,
                    );
                }) {
                Ok(handle) => dl_workers.push(handle),
                Err(err) => {
                    eprintln!("spool-desktop: failed to spawn download worker {idx}: {err}");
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
        let worker_yt_dlp = Arc::clone(&yt_dlp_cache);
        let worker_ffmpeg = Arc::clone(&ffmpeg_cache);
        let worker_js = Arc::clone(&js_runtime_cache);
        let worker_transcriber = Arc::clone(&transcriber_cache);
        let worker_shutdown = Arc::clone(&shutdown);
        let worker = std::thread::spawn(move || {
            run_worker(
                &worker_paths,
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
                &worker_yt_dlp,
                &worker_ffmpeg,
                &worker_js,
                &worker_transcriber,
                &worker_shutdown,
            );
        });

        let sock_cmd_tx = cmd_tx.clone();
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
                &sock_shutdown,
            );
        });

        // Kick off initial load immediately.
        send_coord(&cmd_tx, &shutdown, BackendCommand::ReloadAll);
        send_coord(&cmd_tx, &shutdown, BackendCommand::RefreshTools);

        Self {
            tx: cmd_tx,
            rx: evt_rx,
            cancel_flags,
            stop_modes,
            push_hub,
            waker,
            shutdown,
            socket_path: paths.socket_path,
            worker: Some(worker),
            socket_worker: Some(socket_worker),
            hook_worker,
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
        self.push_hub.close_all();
        drop(self.tx.send(BackendCommand::Shutdown));
        if self.socket_worker.is_some() {
            wake_notify_socket(&self.socket_path);
        }
        if let Some(handle) = self.worker.take()
            && handle.join().is_err()
        {
            eprintln!("spool-desktop: coordinator thread panicked on shutdown");
        }
        if let Some(handle) = self.hook_worker.take()
            && handle.join().is_err()
        {
            eprintln!("spool-desktop: hook worker thread panicked on shutdown");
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

fn update_tool_caches(
    yt_dlp_cache: &SharedYtDlpPath,
    ffmpeg_cache: &SharedFfmpegPath,
    js_runtime_cache: &SharedJsRuntime,
    doctor: &ToolDoctor,
    tools: &[ToolStatus],
) {
    let yt_dlp_path = tools
        .iter()
        .find(|t| t.tool == ToolKind::YtDlp && t.available)
        .and_then(|t| t.path.as_deref())
        .map(PathBuf::from);
    if let Ok(mut guard) = yt_dlp_cache.write() {
        *guard = yt_dlp_path;
    }
    let path = tools
        .iter()
        .find(|t| t.tool == ToolKind::Ffmpeg && t.available)
        .and_then(|t| t.path.as_deref())
        .map(PathBuf::from);
    if let Ok(mut guard) = ffmpeg_cache.lock() {
        *guard = path;
    }
    let js_runtime = [ToolKind::Deno, ToolKind::Bun, ToolKind::Node]
        .into_iter()
        .find_map(|kind| {
            tools
                .iter()
                .find(|t| t.tool == kind && t.available)
                .and_then(|t| t.path.as_deref())
                .map(|p| (kind, PathBuf::from(p)))
        })
        .or_else(|| doctor.resolve_js_runtime());
    if let Ok(mut guard) = js_runtime_cache.write() {
        *guard = js_runtime;
    }
}

fn get_or_resolve_yt_dlp(yt_dlp_cache: &SharedYtDlpPath, doctor: &ToolDoctor) -> Option<PathBuf> {
    if let Ok(guard) = yt_dlp_cache.read()
        && let Some(cached) = guard.as_ref()
    {
        return Some(cached.clone());
    }
    let resolved = doctor.resolve_binary(ToolKind::YtDlp);
    if let Some(ref path) = resolved
        && let Ok(mut guard) = yt_dlp_cache.write()
    {
        *guard = Some(path.clone());
    }
    resolved
}

fn get_or_resolve_js_runtime(
    js_runtime_cache: &SharedJsRuntime,
    doctor: &ToolDoctor,
) -> Option<(ToolKind, PathBuf)> {
    if let Ok(guard) = js_runtime_cache.read()
        && let Some(cached) = guard.as_ref()
    {
        return Some(cached.clone());
    }
    let resolved = doctor.resolve_js_runtime();
    if let Some(ref pair) = resolved
        && let Ok(mut guard) = js_runtime_cache.write()
    {
        *guard = Some(pair.clone());
    }
    resolved
}

fn reap_finished_threads(handles: &mut Vec<JoinHandle<()>>) {
    let mut i = 0;
    while i < handles.len() {
        if handles[i].is_finished() {
            let h = handles.swap_remove(i);
            if h.join().is_err() {
                eprintln!("spool-desktop: background task thread panicked");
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
fn spawn_bg_thread(
    name: &'static str,
    f: impl FnOnce() + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name(name.to_owned()).spawn(f)
}

#[expect(
    clippy::too_many_arguments,
    reason = "download worker receives store paths, shared queue, cancel maps, waker, cached tool paths, and shutdown flag"
)]
fn run_download_worker(
    paths: &SpoolPaths,
    dl_rx: &Arc<std::sync::Mutex<Receiver<WorkerWork>>>,
    coord_tx: &Sender<BackendCommand>,
    hook_tx: &HookQueueTx,
    evt_tx: &Sender<BackendEvent>,
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    push_hub: &EventPushHub,
    waker: &SharedWaker,
    yt_dlp_cache: &SharedYtDlpPath,
    ffmpeg_cache: &SharedFfmpegPath,
    js_runtime_cache: &SharedJsRuntime,
    transcriber_cache: &SharedTranscriber,
    shutdown: &Arc<AtomicBool>,
) {
    let store = match SpoolStore::open(&paths.db_path) {
        Ok(store) => store,
        Err(err) => {
            emit(
                evt_tx,
                waker,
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
                cookie_source,
                cookie_policy,
                from_audio,
            } => {
                handle_fetch_transcript(
                    &store,
                    &doctor,
                    paths,
                    media_id,
                    &language,
                    &cookie_source,
                    cookie_policy,
                    from_audio,
                    coord_tx,
                    hook_tx,
                    evt_tx,
                    push_hub,
                    waker,
                    yt_dlp_cache,
                    ffmpeg_cache,
                    js_runtime_cache,
                    transcriber_cache,
                    shutdown,
                );
                continue;
            }
            WorkerWork::CreateClip { media_id, from, to } => {
                handle_create_clip(
                    &store,
                    &doctor,
                    paths,
                    media_id,
                    &from,
                    &to,
                    coord_tx,
                    hook_tx,
                    evt_tx,
                    push_hub,
                    waker,
                    ffmpeg_cache,
                    shutdown,
                );
                continue;
            }
        };

        if let Some(mode) = check_queued_work_stopped(&store, work.job_id, cancel_flags, stop_modes)
        {
            cleanup_cancel_state(cancel_flags, stop_modes, work.job_id);
            if mode == STOP_PAUSE {
                match transition_job_logged(&store, work.job_id, JobState::Paused, None, None, None)
                {
                    Ok(job) => {
                        broadcast_and_dispatch(push_hub, hook_tx, &store);
                        emit(evt_tx, waker, BackendEvent::JobUpdated(job));
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Notice(
                                "Download paused. Click Resume to continue.".to_owned(),
                            ),
                        );
                    }
                    Err(err) => {
                        report_store_err(evt_tx, waker, "Failed to pause queued job", &err);
                    }
                }
            }
            continue;
        }

        handle_grab(
            &store,
            &doctor,
            paths,
            &GrabRequest {
                existing_job_id: Some(work.job_id),
                raw_url: &work.url,
                preset: work.preset,
                quality: work.quality,
                output_format: work.output_format,
                cookies: work.cookies,
                cookie_source: &work.cookie_source,
                cookie_policy: work.cookie_policy,
            },
            coord_tx,
            hook_tx,
            evt_tx,
            push_hub,
            waker,
            cancel_flags,
            stop_modes,
            yt_dlp_cache,
            ffmpeg_cache,
            js_runtime_cache,
            shutdown,
        );
    }
}

fn managed_cookie_file_path(paths: &SpoolPaths) -> PathBuf {
    paths.data_dir.join("cookies.txt")
}

fn is_cookie_setting_key(key: &str) -> bool {
    matches!(
        key,
        SETTING_COOKIES
            | SETTING_COOKIE_PROFILE
            | SETTING_COOKIE_FILE
            | SETTING_COOKIE_POLICY
            | SETTING_COOKIE_AUTH_DOMAINS
    )
}

fn read_setting_logged(store: &SpoolStore, key: &str) -> Option<String> {
    match store.get_setting(key) {
        Ok(val) => val,
        Err(err) => {
            eprintln!("spool-desktop: failed to read setting '{key}': {err}");
            None
        }
    }
}

fn load_cookie_config(store: &SpoolStore, paths: &SpoolPaths) -> (CookieSource, CookiePolicy) {
    let raw_cookies = read_setting_logged(store, SETTING_COOKIES);
    let raw_profile = read_setting_logged(store, SETTING_COOKIE_PROFILE);
    let raw_file = read_setting_logged(store, SETTING_COOKIE_FILE);
    let raw_policy = read_setting_logged(store, SETTING_COOKIE_POLICY);

    let source = match raw_cookies
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("file") => {
            let file_path = raw_file
                .map(|p| p.trim().to_owned())
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| managed_cookie_file_path(paths).display().to_string());
            CookieSource::from_file(file_path)
        }
        Some(other) => {
            let browser = BrowserCookies::parse(other).unwrap_or(BrowserCookies::None);
            CookieSource::from_browser(browser, raw_profile)
        }
        None => CookieSource::None,
    };

    let policy = raw_policy
        .as_deref()
        .and_then(CookiePolicy::parse)
        .unwrap_or(CookiePolicy::Auto);

    (source, policy)
}

fn load_cookie_auth_domains(store: &SpoolStore) -> Vec<String> {
    read_setting_logged(store, SETTING_COOKIE_AUTH_DOMAINS)
        .map_or_else(Vec::new, |raw| parse_cookie_auth_domains(&raw))
}

fn domain_for_url_str(raw_url: &str) -> Option<String> {
    validate_media_url(raw_url)
        .ok()
        .and_then(|parsed| cookie_domain_for_url(&parsed))
}

fn remember_cookie_auth_domain(store: &SpoolStore, raw_url: &str) {
    let Some(domain) = domain_for_url_str(raw_url) else {
        return;
    };
    if let Err(err) = store.add_setting_csv_item(SETTING_COOKIE_AUTH_DOMAINS, &domain, now_ms()) {
        eprintln!("spool-desktop: failed to save cookie auth domain: {err}");
    }
}

fn should_send_cookies_first(
    store: &SpoolStore,
    source: &CookieSource,
    policy: CookiePolicy,
    raw_url: &str,
) -> bool {
    if !source.is_configured() {
        return false;
    }
    if policy == CookiePolicy::Always {
        return true;
    }
    let Some(domain) = domain_for_url_str(raw_url) else {
        return false;
    };
    load_cookie_auth_domains(store)
        .iter()
        .any(|saved| saved == &domain)
}

fn emit_cookie_health_for_store(
    store: &SpoolStore,
    paths: &SpoolPaths,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
) {
    let (source, policy) = load_cookie_config(store, paths);
    let report = check_cookie_access(&source, policy);
    emit(evt_tx, waker, BackendEvent::CookieHealth(report));
}

fn prepare_job_requeue(
    store: &SpoolStore,
    paths: &SpoolPaths,
    job_id: JobId,
) -> Result<(CookieSource, CookiePolicy), StoreError> {
    let (cookie_source, cookie_policy) = load_cookie_config(store, paths);
    store.update_job_cookies(job_id, cookie_source.browser(), now_ms())?;
    Ok((cookie_source, cookie_policy))
}

fn load_persisted_settings(store: &SpoolStore, paths: &SpoolPaths) -> PersistedSettings {
    let (cookie_source, cookie_policy) = load_cookie_config(store, paths);
    let cookie_health = check_cookie_access(&cookie_source, cookie_policy);
    let cookies = Some(cookie_source.browser());
    let quality = read_setting_logged(store, SETTING_QUALITY).and_then(|v| VideoQuality::parse(&v));
    let format = read_setting_logged(store, SETTING_FORMAT).and_then(|v| OutputFormat::parse(&v));
    let appearance =
        read_setting_logged(store, SETTING_APPEARANCE).and_then(|v| match v.as_str() {
            "dark" => Some(ColorScheme::Dark),
            "light" => Some(ColorScheme::Light),
            "system" => Some(ColorScheme::System),
            _ => None,
        });
    let transcriber = read_setting_logged(store, SETTING_TRANSCRIBER)
        .map(|v| LocalTranscriber::from_str_lossy(&v));
    PersistedSettings {
        cookies,
        cookie_source,
        cookie_policy,
        cookie_health,
        quality,
        format,
        appearance,
        transcriber,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "tool status persistence passes store, doctor, tool list, shared caches, event channel, and waker"
)]
fn record_tool_statuses(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    tools: &[ToolStatus],
    yt_dlp_cache: &SharedYtDlpPath,
    ffmpeg_cache: &SharedFfmpegPath,
    js_runtime_cache: &SharedJsRuntime,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
) {
    if let Err(err) = store.record_tool_statuses(tools) {
        eprintln!("spool-desktop: failed to persist tool statuses: {err}");
    }
    update_tool_caches(yt_dlp_cache, ffmpeg_cache, js_runtime_cache, doctor, tools);
    emit(evt_tx, waker, BackendEvent::ToolsUpdated(tools.to_vec()));
}

fn emit_snapshot(
    store: &SpoolStore,
    image_cache: &ImageCache,
    thumb_cache: &mut ThumbCache,
    next_seq: &mut u64,
    recheck_existing: bool,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
) {
    let seq = *next_seq;
    *next_seq = next_seq.saturating_add(1);
    match load_snapshot(store, seq, image_cache, thumb_cache, recheck_existing) {
        Ok(snapshot) => emit(evt_tx, waker, BackendEvent::Loaded(snapshot)),
        Err(err) => report_store_err(evt_tx, waker, "Failed to load library", &err),
    }
}

fn emit_jobs(store: &SpoolStore, evt_tx: &Sender<BackendEvent>, waker: &SharedWaker) {
    match store.list_jobs(None, MAX_LIST_ROWS) {
        Ok(jobs) => emit(evt_tx, waker, BackendEvent::JobsUpdated(jobs)),
        Err(err) => report_store_err(evt_tx, waker, "Failed to load jobs", &err),
    }
}

fn emit_subscriptions(store: &SpoolStore, evt_tx: &Sender<BackendEvent>, waker: &SharedWaker) {
    match store.list_subscriptions() {
        Ok(subs) => emit(evt_tx, waker, BackendEvent::SubscriptionsUpdated(subs)),
        Err(err) => report_store_err(evt_tx, waker, "Failed to load subscriptions", &err),
    }
}

fn emit_hooks(store: &SpoolStore, evt_tx: &Sender<BackendEvent>, waker: &SharedWaker) {
    match store.list_hooks() {
        Ok(hooks) => emit(evt_tx, waker, BackendEvent::HooksUpdated(hooks)),
        Err(err) => report_store_err(evt_tx, waker, "Failed to load hooks", &err),
    }
}

fn emit_events(store: &SpoolStore, evt_tx: &Sender<BackendEvent>, waker: &SharedWaker) {
    match store.recent_events(&EventFilter::default(), RECENT_EVENTS_LIMIT) {
        Ok(events) => emit(evt_tx, waker, BackendEvent::EventsUpdated(events)),
        Err(err) => report_store_err(evt_tx, waker, "Failed to load recent events", &err),
    }
}

fn compute_missing_files(
    media: &[MediaRecord],
    jobs: &[JobRecord],
) -> (HashSet<MediaId>, HashSet<JobId>) {
    let missing_media = media
        .iter()
        .filter(|m| !Path::new(&m.file_path).exists())
        .map(|m| m.id)
        .collect();
    let missing_job_outputs = jobs
        .iter()
        .filter(|j| j.state == JobState::Completed)
        .filter(|j| {
            j.output_path
                .as_deref()
                .is_some_and(|p| !Path::new(p).exists())
        })
        .map(|j| j.id)
        .collect();
    (missing_media, missing_job_outputs)
}

fn emit_file_existence(store: &SpoolStore, evt_tx: &Sender<BackendEvent>, waker: &SharedWaker) {
    let media = match store.list_media(MAX_LIST_ROWS) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("spool-desktop: failed to list media for file check: {err}");
            return;
        }
    };
    let jobs = match store.list_jobs(None, MAX_LIST_ROWS) {
        Ok(j) => j,
        Err(err) => {
            eprintln!("spool-desktop: failed to list jobs for file check: {err}");
            return;
        }
    };
    let (missing_media, missing_job_outputs) = compute_missing_files(&media, &jobs);
    emit(
        evt_tx,
        waker,
        BackendEvent::FileExistenceChecked {
            missing_media,
            missing_job_outputs,
        },
    );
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
    reason = "coordinator owns store, channels, worker handles, cancellation maps, cached tool paths, UI waker, and shutdown flag"
)]
fn run_worker(
    paths: &SpoolPaths,
    cmd_rx: &Receiver<BackendCommand>,
    coord_tx: &Sender<BackendCommand>,
    dl_tx: Sender<WorkerWork>,
    dl_workers: Vec<JoinHandle<()>>,
    hook_tx: &HookQueueTx,
    evt_tx: &Sender<BackendEvent>,
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    push_hub: &Arc<EventPushHub>,
    waker: &SharedWaker,
    yt_dlp_cache: &SharedYtDlpPath,
    ffmpeg_cache: &SharedFfmpegPath,
    js_runtime_cache: &SharedJsRuntime,
    transcriber_cache: &SharedTranscriber,
    shutdown: &Arc<AtomicBool>,
) {
    if let Err(err) = ensure_private_dir(&paths.data_dir) {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(format!("Failed to create data directory: {err}")),
        );
        return;
    }
    if let Err(err) = std::fs::create_dir_all(&paths.library_dir) {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(format!("Failed to create library directory: {err}")),
        );
    }

    let store = match SpoolStore::open(&paths.db_path) {
        Ok(store) => store,
        Err(err) => {
            emit(
                evt_tx,
                waker,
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
                evt_tx,
                waker,
                BackendEvent::Notice(format!("Recovered {n} interrupted {noun}.")),
            );
        }
        Err(err) => {
            report_store_err(evt_tx, waker, "Failed to recover interrupted jobs", &err);
        }
    }

    if let Err(err) = store.prune_events_default(now_ms()) {
        eprintln!("spool-desktop: failed to prune durable events on startup: {err}");
    }

    if let Ok(latest_seq) = store.latest_event_seq() {
        push_hub.sync_initial_seq(latest_seq);
    }
    let _: Vec<SpoolEvent> = push_hub.broadcast_new_from_store(&store);

    // Load persisted UI settings once at startup so later reloads never overwrite active choices.
    let settings = load_persisted_settings(&store, paths);
    if let Some(transcriber) = settings.transcriber
        && let Ok(mut guard) = transcriber_cache.write()
    {
        *guard = transcriber;
    }
    emit(evt_tx, waker, BackendEvent::SettingsLoaded(settings));

    let img_waker = Arc::clone(waker);
    let thumb_limits = ImageLimits::new()
        .with_gpu_only(true)
        .with_first_frame_only(true);
    let image_cache = ImageCache::new(Arc::new(move || {
        let maybe_waker = img_waker.lock().ok().and_then(|guard| guard.clone());
        if let Some(w) = maybe_waker {
            w();
        }
    }))
    .with_default_limits(thumb_limits);
    let mut thumb_cache = ThumbCache::new();
    let mut next_seq: u64 = 1;
    let mut pending: VecDeque<BackendCommand> = VecDeque::new();
    let mut bg_threads: Vec<JoinHandle<()>> = Vec::new();
    let tools_refreshing = Arc::new(AtomicBool::new(false));
    let yt_dlp_updating = Arc::new(AtomicBool::new(false));
    let subs_polling = Arc::new(AtomicBool::new(false));

    loop {
        let cmd = match pending.pop_front() {
            Some(c) => c,
            None => match cmd_rx.recv() {
                Ok(c) => c,
                Err(_) => break,
            },
        };

        match cmd {
            BackendCommand::ReloadAll | BackendCommand::ReloadInternal => {
                // Coalesce consecutive queued reload requests into one snapshot query,
                // preserving full metadata rechecks if any coalesced command was ReloadAll.
                let mut should_reload = true;
                let mut recheck_existing = matches!(cmd, BackendCommand::ReloadAll);
                while let Ok(next) = cmd_rx.try_recv() {
                    match next {
                        BackendCommand::ReloadAll => {
                            recheck_existing = true;
                        }
                        BackendCommand::ReloadInternal => {}
                        BackendCommand::Shutdown => {
                            pending.push_front(BackendCommand::Shutdown);
                            should_reload = false;
                            break;
                        }
                        BackendCommand::CheckFilesExist
                        | BackendCommand::LoadMediaDetails(_)
                        | BackendCommand::MediaUpdated(_)
                        | BackendCommand::CopyTranscript(_)
                        | BackendCommand::SearchTranscripts { .. }
                        | BackendCommand::SaveSetting { .. }
                        | BackendCommand::CheckCookieAccess { .. }
                        | BackendCommand::OpenFullDiskAccessSettings
                        | BackendCommand::ImportCookieFile { .. }
                        | BackendCommand::ClearCookieFile
                        | BackendCommand::Grab { .. }
                        | BackendCommand::CancelJob(_)
                        | BackendCommand::ResumeJob(_)
                        | BackendCommand::RetryJob(_)
                        | BackendCommand::DeleteJob(_)
                        | BackendCommand::ClearJobs(_)
                        | BackendCommand::DeleteMedia(_)
                        | BackendCommand::FetchTranscript { .. }
                        | BackendCommand::CreateClip { .. }
                        | BackendCommand::AddSubscription { .. }
                        | BackendCommand::DeleteSubscription(_)
                        | BackendCommand::PollSubscriptions { .. }
                        | BackendCommand::AddHook { .. }
                        | BackendCommand::ToggleHook { .. }
                        | BackendCommand::DeleteHook(_)
                        | BackendCommand::TestHook(_)
                        | BackendCommand::EmitTrigger { .. }
                        | BackendCommand::PruneEvents
                        | BackendCommand::ClearEvents
                        | BackendCommand::OpenPath(_)
                        | BackendCommand::RevealPath(_)
                        | BackendCommand::RefreshTools
                        | BackendCommand::UpdateYtDlp => {
                            pending.push_back(next);
                            break;
                        }
                    }
                }
                if should_reload {
                    broadcast_and_dispatch(push_hub, hook_tx, &store);
                    emit_cookie_health_for_store(&store, paths, evt_tx, waker);
                    emit_snapshot(
                        &store,
                        &image_cache,
                        &mut thumb_cache,
                        &mut next_seq,
                        recheck_existing,
                        evt_tx,
                        waker,
                    );
                }
            }
            BackendCommand::CheckFilesExist => {
                emit_file_existence(&store, evt_tx, waker);
            }
            BackendCommand::LoadMediaDetails(media_id) => {
                emit_media_details(&store, media_id, evt_tx, waker);
            }
            BackendCommand::MediaUpdated(media_id) => {
                emit_snapshot(
                    &store,
                    &image_cache,
                    &mut thumb_cache,
                    &mut next_seq,
                    false,
                    evt_tx,
                    waker,
                );
                emit_media_details(&store, media_id, evt_tx, waker);
            }
            BackendCommand::CopyTranscript(media_id) => {
                match store.get_transcript(media_id, None) {
                    Ok(Some(tr)) => emit(
                        evt_tx,
                        waker,
                        BackendEvent::ClipboardCopy {
                            text: tr.plain_text,
                            notice: "Transcript copied to clipboard.".to_owned(),
                        },
                    ),
                    Ok(None) => emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error("No transcript cached for this item.".to_owned()),
                    ),
                    Err(err) => {
                        report_store_err(evt_tx, waker, "Could not load transcript", &err);
                    }
                }
            }
            BackendCommand::SearchTranscripts { seq, query } => {
                // Coalesce consecutive queued search requests so only the latest hits FTS5.
                let mut latest_seq = seq;
                let mut latest_query = query;
                while let Ok(next) = cmd_rx.try_recv() {
                    match next {
                        BackendCommand::SearchTranscripts {
                            seq: nseq,
                            query: nq,
                        } => {
                            if nseq >= latest_seq {
                                latest_seq = nseq;
                                latest_query = nq;
                            }
                        }
                        BackendCommand::Shutdown => {
                            pending.push_front(BackendCommand::Shutdown);
                            break;
                        }
                        BackendCommand::ReloadAll
                        | BackendCommand::ReloadInternal
                        | BackendCommand::CheckFilesExist
                        | BackendCommand::LoadMediaDetails(_)
                        | BackendCommand::MediaUpdated(_)
                        | BackendCommand::CopyTranscript(_)
                        | BackendCommand::SaveSetting { .. }
                        | BackendCommand::CheckCookieAccess { .. }
                        | BackendCommand::OpenFullDiskAccessSettings
                        | BackendCommand::ImportCookieFile { .. }
                        | BackendCommand::ClearCookieFile
                        | BackendCommand::Grab { .. }
                        | BackendCommand::CancelJob(_)
                        | BackendCommand::ResumeJob(_)
                        | BackendCommand::RetryJob(_)
                        | BackendCommand::DeleteJob(_)
                        | BackendCommand::ClearJobs(_)
                        | BackendCommand::DeleteMedia(_)
                        | BackendCommand::FetchTranscript { .. }
                        | BackendCommand::CreateClip { .. }
                        | BackendCommand::AddSubscription { .. }
                        | BackendCommand::DeleteSubscription(_)
                        | BackendCommand::PollSubscriptions { .. }
                        | BackendCommand::AddHook { .. }
                        | BackendCommand::ToggleHook { .. }
                        | BackendCommand::DeleteHook(_)
                        | BackendCommand::TestHook(_)
                        | BackendCommand::EmitTrigger { .. }
                        | BackendCommand::PruneEvents
                        | BackendCommand::ClearEvents
                        | BackendCommand::OpenPath(_)
                        | BackendCommand::RevealPath(_)
                        | BackendCommand::RefreshTools
                        | BackendCommand::UpdateYtDlp => {
                            pending.push_back(next);
                            break;
                        }
                    }
                }
                let trimmed = latest_query.trim();
                let media_ids = if trimmed.is_empty() {
                    HashSet::new()
                } else {
                    match store.search_transcripts(trimmed, TRANSCRIPT_SEARCH_LIMIT) {
                        Ok(hits) => hits.into_iter().map(|h| h.media_id).collect(),
                        Err(err) => {
                            eprintln!("spool-desktop: transcript search failed: {err}");
                            HashSet::new()
                        }
                    }
                };
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::TranscriptSearchHits {
                        seq: latest_seq,
                        media_ids,
                    },
                );
            }
            BackendCommand::SaveSetting { key, value } => {
                if key == SETTING_TRANSCRIBER
                    && let Ok(mut guard) = transcriber_cache.write()
                {
                    *guard = LocalTranscriber::from_str_lossy(&value);
                }
                if let Err(err) = store.set_setting(&key, &value, now_ms()) {
                    report_store_err(
                        evt_tx,
                        waker,
                        &format!("Failed to save setting '{key}'"),
                        &err,
                    );
                }
                if is_cookie_setting_key(&key) {
                    emit_cookie_health_for_store(&store, paths, evt_tx, waker);
                }
            }
            BackendCommand::CheckCookieAccess { source, policy } => {
                let report = check_cookie_access(&source, policy);
                emit(evt_tx, waker, BackendEvent::CookieHealth(report));
            }
            BackendCommand::OpenFullDiskAccessSettings => match open_full_disk_access_settings() {
                Ok(()) => emit(
                    evt_tx,
                    waker,
                    BackendEvent::Notice("Opened System Settings -> Full Disk Access.".to_owned()),
                ),
                Err(err) => emit(
                    evt_tx,
                    waker,
                    BackendEvent::Error(format!("Could not open Full Disk Access settings: {err}")),
                ),
            },
            BackendCommand::ImportCookieFile { src_path } => {
                let dest = managed_cookie_file_path(paths);
                match import_cookie_file(&src_path, &dest) {
                    Ok(status) => {
                        let dest_str = dest.display().to_string();
                        let now = now_ms();
                        let mut save_ok = true;
                        for (k, v) in [
                            (SETTING_COOKIE_PROFILE, ""),
                            (SETTING_COOKIE_FILE, dest_str.as_str()),
                            (SETTING_COOKIES, "file"),
                        ] {
                            if let Err(err) = store.set_setting(k, v, now) {
                                save_ok = false;
                                report_store_err(
                                    evt_tx,
                                    waker,
                                    &format!("Failed to save setting '{k}'"),
                                    &err,
                                );
                            }
                        }
                        if save_ok {
                            let (_, persisted_policy) = load_cookie_config(&store, paths);
                            let report = CookieHealthReport {
                                source: CookieSource::from_file(dest_str.clone()),
                                policy: persisted_policy,
                                status,
                                ad_hoc_signed: is_current_app_ad_hoc_signed(),
                            };
                            emit(evt_tx, waker, BackendEvent::CookieHealth(report));
                            emit(
                                evt_tx,
                                waker,
                                BackendEvent::Notice(format!("Imported cookies to {dest_str}.")),
                            );
                        } else {
                            emit_cookie_health_for_store(&store, paths, evt_tx, waker);
                        }
                    }
                    Err(err) => {
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Error(format!("Failed to import cookie file: {err}")),
                        );
                        emit_cookie_health_for_store(&store, paths, evt_tx, waker);
                    }
                }
            }
            BackendCommand::ClearCookieFile => {
                let dest = managed_cookie_file_path(paths);
                match clear_cookie_file(&dest) {
                    Ok(removed) => {
                        let now = now_ms();
                        let mut save_ok = true;
                        for (k, v) in [
                            (SETTING_COOKIES, "none"),
                            (SETTING_COOKIE_PROFILE, ""),
                            (SETTING_COOKIE_FILE, ""),
                        ] {
                            if let Err(err) = store.set_setting(k, v, now) {
                                save_ok = false;
                                report_store_err(
                                    evt_tx,
                                    waker,
                                    &format!("Failed to save setting '{k}'"),
                                    &err,
                                );
                            }
                        }
                        emit_cookie_health_for_store(&store, paths, evt_tx, waker);
                        if save_ok {
                            let msg = if removed {
                                "Cleared imported cookie file."
                            } else {
                                "Cookie file setting cleared."
                            };
                            emit(evt_tx, waker, BackendEvent::Notice(msg.to_owned()));
                        }
                    }
                    Err(err) => {
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Error(format!("Failed to clear cookie file: {err}")),
                        );
                        emit_cookie_health_for_store(&store, paths, evt_tx, waker);
                    }
                }
            }
            BackendCommand::RefreshTools => {
                reap_finished_threads(&mut bg_threads);
                if tools_refreshing
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    continue;
                }
                let bg_paths = paths.clone();
                let flag = Arc::clone(&tools_refreshing);
                let yt_dlp = Arc::clone(yt_dlp_cache);
                let ffmpeg = Arc::clone(ffmpeg_cache);
                let js_rt = Arc::clone(js_runtime_cache);
                let tx = evt_tx.clone();
                let wk = Arc::clone(waker);
                match spawn_bg_thread("spool-tools-refresh", move || {
                    let _guard = BusyFlagGuard {
                        flag: &flag,
                        evt_tx: &tx,
                        waker: &wk,
                        finished_event: || BackendEvent::ToolsRefreshFinished,
                    };
                    emit(&tx, &wk, BackendEvent::ToolsRefreshStarted);
                    let doctor = ToolDoctor::standard();
                    let report = doctor.probe_all();
                    match SpoolStore::open(&bg_paths.db_path) {
                        Ok(bg_store) => {
                            record_tool_statuses(
                                &bg_store,
                                &doctor,
                                &report.tools,
                                &yt_dlp,
                                &ffmpeg,
                                &js_rt,
                                &tx,
                                &wk,
                            );
                            emit_cookie_health_for_store(&bg_store, &bg_paths, &tx, &wk);
                        }
                        Err(err) => {
                            update_tool_caches(&yt_dlp, &ffmpeg, &js_rt, &doctor, &report.tools);
                            emit(&tx, &wk, BackendEvent::ToolsUpdated(report.tools));
                            report_store_err(&tx, &wk, "Failed to persist tool statuses", &err);
                        }
                    }
                }) {
                    Ok(handle) => bg_threads.push(handle),
                    Err(err) => {
                        tools_refreshing.store(false, Ordering::Release);
                        emit(evt_tx, waker, BackendEvent::ToolsRefreshFinished);
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Error(format!("Failed to start tool check: {err}")),
                        );
                    }
                }
            }
            BackendCommand::UpdateYtDlp => {
                reap_finished_threads(&mut bg_threads);
                if yt_dlp_updating
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice("yt-dlp update is already running.".to_owned()),
                    );
                    continue;
                }
                let db_path = paths.db_path.clone();
                let flag = Arc::clone(&yt_dlp_updating);
                let refresh_flag = Arc::clone(&tools_refreshing);
                let yt_dlp = Arc::clone(yt_dlp_cache);
                let ffmpeg = Arc::clone(ffmpeg_cache);
                let js_rt = Arc::clone(js_runtime_cache);
                let tx = evt_tx.clone();
                let wk = Arc::clone(waker);
                match spawn_bg_thread("spool-ytdlp-update", move || {
                    let _guard = BusyFlagGuard {
                        flag: &flag,
                        evt_tx: &tx,
                        waker: &wk,
                        finished_event: || BackendEvent::YtDlpUpdateFinished,
                    };
                    emit(&tx, &wk, BackendEvent::YtDlpUpdateStarted);
                    let doctor = ToolDoctor::standard();
                    match doctor.update_yt_dlp() {
                        Ok(msg) => {
                            emit(&tx, &wk, BackendEvent::Notice(msg));
                            let acquired_refresh = refresh_flag
                                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                                .is_ok();
                            let _refresh_guard = acquired_refresh.then(|| {
                                emit(&tx, &wk, BackendEvent::ToolsRefreshStarted);
                                BusyFlagGuard {
                                    flag: &refresh_flag,
                                    evt_tx: &tx,
                                    waker: &wk,
                                    finished_event: || BackendEvent::ToolsRefreshFinished,
                                }
                            });
                            let report = doctor.probe_all();
                            match SpoolStore::open(&db_path) {
                                Ok(bg_store) => {
                                    record_tool_statuses(
                                        &bg_store,
                                        &doctor,
                                        &report.tools,
                                        &yt_dlp,
                                        &ffmpeg,
                                        &js_rt,
                                        &tx,
                                        &wk,
                                    );
                                }
                                Err(err) => {
                                    update_tool_caches(
                                        &yt_dlp,
                                        &ffmpeg,
                                        &js_rt,
                                        &doctor,
                                        &report.tools,
                                    );
                                    emit(&tx, &wk, BackendEvent::ToolsUpdated(report.tools));
                                    report_store_err(
                                        &tx,
                                        &wk,
                                        "Failed to persist tool statuses",
                                        &err,
                                    );
                                }
                            }
                        }
                        Err(err) => {
                            emit(
                                &tx,
                                &wk,
                                BackendEvent::Error(format!("yt-dlp update failed: {err}")),
                            );
                        }
                    }
                }) {
                    Ok(handle) => bg_threads.push(handle),
                    Err(err) => {
                        yt_dlp_updating.store(false, Ordering::Release);
                        emit(evt_tx, waker, BackendEvent::YtDlpUpdateFinished);
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Error(format!("Failed to start yt-dlp update: {err}")),
                        );
                    }
                }
            }
            BackendCommand::Grab {
                url,
                preset,
                quality,
                output_format,
            } => {
                let validated_url = match validate_media_url(&url) {
                    Ok(url) => url,
                    Err(err) => {
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Error(format!("Invalid URL: {err}")),
                        );
                        continue;
                    }
                };
                let (cookie_source, cookie_policy) = load_cookie_config(&store, paths);
                let cookies = cookie_source.browser();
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
                    report_store_err(evt_tx, waker, "Failed to queue job", &err);
                    continue;
                }
                broadcast_and_dispatch(push_hub, hook_tx, &store);
                register_cancel_state(cancel_flags, stop_modes, job_id);
                emit_snapshot(
                    &store,
                    &image_cache,
                    &mut thumb_cache,
                    &mut next_seq,
                    false,
                    evt_tx,
                    waker,
                );
                if let Err(err) = dl_tx.send(WorkerWork::Download(DownloadWork {
                    job_id,
                    url: validated_url.as_str().to_owned(),
                    preset,
                    quality: Some(quality),
                    output_format: Some(output_format),
                    cookies,
                    cookie_source,
                    cookie_policy,
                })) {
                    cleanup_cancel_state(cancel_flags, stop_modes, job_id);
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error(format!("Download pool unavailable: {err}")),
                    );
                }
            }
            BackendCommand::CancelJob(job_id) => {
                set_stop_state(cancel_flags, stop_modes, job_id, STOP_CANCEL);
                match transition_job_logged(&store, job_id, JobState::Cancelled, None, None, None) {
                    Ok(_) => {
                        broadcast_and_dispatch(push_hub, hook_tx, &store);
                        emit_jobs(&store, evt_tx, waker);
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Notice("Job cancelled.".to_owned()),
                        );
                    }
                    Err(err) => {
                        report_store_err(evt_tx, waker, "Could not cancel job", &err);
                    }
                }
            }
            BackendCommand::ResumeJob(job_id) => match store.get_job(job_id) {
                Ok(Some(job)) if job.state == JobState::Paused => {
                    let (cookie_source, cookie_policy) =
                        match prepare_job_requeue(&store, paths, job_id) {
                            Ok(cfg) => cfg,
                            Err(err) => {
                                report_store_err(
                                    evt_tx,
                                    waker,
                                    "Could not update job cookies",
                                    &err,
                                );
                                continue;
                            }
                        };
                    let cookies = cookie_source.browser();
                    match transition_job_logged(&store, job_id, JobState::Queued, None, None, None)
                    {
                        Ok(_) => {
                            broadcast_and_dispatch(push_hub, hook_tx, &store);
                            register_cancel_state(cancel_flags, stop_modes, job_id);
                            emit_snapshot(
                                &store,
                                &image_cache,
                                &mut thumb_cache,
                                &mut next_seq,
                                false,
                                evt_tx,
                                waker,
                            );
                            if let Err(err) = dl_tx.send(WorkerWork::Download(DownloadWork {
                                job_id,
                                url: job.url,
                                preset: job.preset,
                                quality: job.quality,
                                output_format: job.output_format,
                                cookies,
                                cookie_source,
                                cookie_policy,
                            })) {
                                cleanup_cancel_state(cancel_flags, stop_modes, job_id);
                                emit(
                                    evt_tx,
                                    waker,
                                    BackendEvent::Error(format!(
                                        "Download pool unavailable: {err}"
                                    )),
                                );
                            }
                        }
                        Err(err) => {
                            report_store_err(evt_tx, waker, "Could not resume job", &err);
                        }
                    }
                }
                Ok(Some(_)) => {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice("Job is not paused.".to_owned()),
                    );
                }
                Ok(None) => {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error("Job not found.".to_owned()),
                    );
                }
                Err(err) => report_store_err(evt_tx, waker, "Could not load job", &err),
            },
            BackendCommand::RetryJob(job_id) => match store.get_job(job_id) {
                Ok(Some(job)) => {
                    let (cookie_source, cookie_policy) =
                        match prepare_job_requeue(&store, paths, job_id) {
                            Ok(cfg) => cfg,
                            Err(err) => {
                                report_store_err(
                                    evt_tx,
                                    waker,
                                    "Could not update job cookies",
                                    &err,
                                );
                                continue;
                            }
                        };
                    let cookies = cookie_source.browser();
                    match transition_job_logged(&store, job_id, JobState::Queued, None, None, None)
                    {
                        Ok(_) => {
                            broadcast_and_dispatch(push_hub, hook_tx, &store);
                            register_cancel_state(cancel_flags, stop_modes, job_id);
                            emit_snapshot(
                                &store,
                                &image_cache,
                                &mut thumb_cache,
                                &mut next_seq,
                                false,
                                evt_tx,
                                waker,
                            );
                            if let Err(err) = dl_tx.send(WorkerWork::Download(DownloadWork {
                                job_id,
                                url: job.url,
                                preset: job.preset,
                                quality: job.quality,
                                output_format: job.output_format,
                                cookies,
                                cookie_source,
                                cookie_policy,
                            })) {
                                cleanup_cancel_state(cancel_flags, stop_modes, job_id);
                                emit(
                                    evt_tx,
                                    waker,
                                    BackendEvent::Error(format!(
                                        "Download pool unavailable: {err}"
                                    )),
                                );
                            }
                        }
                        Err(err) => {
                            report_store_err(evt_tx, waker, "Could not retry job", &err);
                        }
                    }
                }
                Ok(None) => {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error("Job not found.".to_owned()),
                    );
                }
                Err(err) => report_store_err(evt_tx, waker, "Could not load job", &err),
            },
            BackendCommand::DeleteJob(job_id) => match store.delete_job(job_id) {
                Ok(deleted) => {
                    broadcast_and_dispatch(push_hub, hook_tx, &store);
                    emit_jobs(&store, evt_tx, waker);
                    let msg = if deleted {
                        "Removed job from queue."
                    } else {
                        "Job was not found."
                    };
                    emit(evt_tx, waker, BackendEvent::Notice(msg.to_owned()));
                }
                Err(StoreError::JobInFlight(_)) => {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error(
                            "Cannot remove an active job. Cancel or pause it first.".to_owned(),
                        ),
                    );
                }
                Err(err) => report_store_err(evt_tx, waker, "Could not remove job", &err),
            },
            BackendCommand::ClearJobs(states) => match store.clear_jobs(&states) {
                Ok(cleared) => {
                    broadcast_and_dispatch(push_hub, hook_tx, &store);
                    emit_jobs(&store, evt_tx, waker);
                    let msg = format_cleared_notice(cleared, &states);
                    emit(evt_tx, waker, BackendEvent::Notice(msg));
                }
                Err(err) => report_store_err(evt_tx, waker, "Could not clear jobs", &err),
            },
            BackendCommand::DeleteMedia(media_id) => match store.delete_media(media_id) {
                Ok(deleted) => {
                    if deleted {
                        broadcast_and_dispatch(push_hub, hook_tx, &store);
                    }
                    emit_snapshot(
                        &store,
                        &image_cache,
                        &mut thumb_cache,
                        &mut next_seq,
                        false,
                        evt_tx,
                        waker,
                    );
                    let msg = if deleted {
                        "Removed item from library."
                    } else {
                        "Media item was not found."
                    };
                    emit(evt_tx, waker, BackendEvent::Notice(msg.to_owned()));
                }
                Err(err) => report_store_err(evt_tx, waker, "Could not delete media item", &err),
            },
            BackendCommand::FetchTranscript {
                media_id,
                language,
                from_audio,
            } => {
                let (cookie_source, cookie_policy) = load_cookie_config(&store, paths);
                let notice = if from_audio {
                    "Transcribing local audio..."
                } else {
                    "Fetching transcript..."
                };
                emit(evt_tx, waker, BackendEvent::Notice(notice.to_owned()));
                if let Err(err) = dl_tx.send(WorkerWork::FetchTranscript {
                    media_id,
                    language,
                    cookie_source,
                    cookie_policy,
                    from_audio,
                }) {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error(format!("Worker pool unavailable: {err}")),
                    );
                }
            }
            BackendCommand::CreateClip { media_id, from, to } => {
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::Notice("Creating clip...".to_owned()),
                );
                if let Err(err) = dl_tx.send(WorkerWork::CreateClip { media_id, from, to }) {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error(format!("Worker pool unavailable: {err}")),
                    );
                }
            }
            BackendCommand::AddSubscription { url, preset } => {
                let validated_url = match validate_media_url(&url) {
                    Ok(url) => url,
                    Err(err) => {
                        emit(
                            evt_tx,
                            waker,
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
                        emit_subscriptions(&store, evt_tx, waker);
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Notice("Added subscription.".to_owned()),
                        );
                    }
                    Err(err) => {
                        report_store_err(evt_tx, waker, "Failed to add subscription", &err);
                    }
                }
            }
            BackendCommand::DeleteSubscription(sub_id) => match store.delete_subscription(sub_id) {
                Ok(deleted) => {
                    emit_subscriptions(&store, evt_tx, waker);
                    let msg = if deleted {
                        "Removed subscription."
                    } else {
                        "Subscription was not found."
                    };
                    emit(evt_tx, waker, BackendEvent::Notice(msg.to_owned()));
                }
                Err(err) => {
                    report_store_err(evt_tx, waker, "Could not remove subscription", &err);
                }
            },
            BackendCommand::PollSubscriptions { grab } => {
                reap_finished_threads(&mut bg_threads);
                if subs_polling
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice("Subscription poll is already running.".to_owned()),
                    );
                    continue;
                }
                let (cookie_source, cookie_policy) = load_cookie_config(&store, paths);
                let db_path = paths.db_path.clone();
                let flag = Arc::clone(&subs_polling);
                let poll_dl_tx = dl_tx.clone();
                let poll_coord_tx = coord_tx.clone();
                let poll_cancels = Arc::clone(cancel_flags);
                let poll_stop_modes = Arc::clone(stop_modes);
                let poll_push_hub = Arc::clone(push_hub);
                let poll_hook_tx = hook_tx.clone();
                let poll_yt_dlp = Arc::clone(yt_dlp_cache);
                let tx = evt_tx.clone();
                let wk = Arc::clone(waker);
                let poll_shutdown = Arc::clone(shutdown);
                match spawn_bg_thread("spool-subs-poll", move || {
                    let _guard = BusyFlagGuard {
                        flag: &flag,
                        evt_tx: &tx,
                        waker: &wk,
                        finished_event: || BackendEvent::SubsPollFinished,
                    };
                    emit(&tx, &wk, BackendEvent::SubsPollStarted);
                    let msg = if grab {
                        "Polling subscriptions and queueing new items..."
                    } else {
                        "Polling subscriptions..."
                    };
                    emit(&tx, &wk, BackendEvent::Notice(msg.to_owned()));
                    let bg_store = match SpoolStore::open(&db_path) {
                        Ok(s) => s,
                        Err(err) => {
                            report_store_err(
                                &tx,
                                &wk,
                                "Failed to open database for subscription poll",
                                &err,
                            );
                            return;
                        }
                    };
                    let doctor = ToolDoctor::standard();
                    handle_poll_subscriptions(
                        &bg_store,
                        &doctor,
                        &poll_dl_tx,
                        &poll_coord_tx,
                        &poll_hook_tx,
                        grab,
                        &cookie_source,
                        cookie_policy,
                        &poll_cancels,
                        &poll_stop_modes,
                        &poll_push_hub,
                        &poll_yt_dlp,
                        &tx,
                        &wk,
                        &poll_shutdown,
                    );
                }) {
                    Ok(handle) => bg_threads.push(handle),
                    Err(err) => {
                        subs_polling.store(false, Ordering::Release);
                        emit(evt_tx, waker, BackendEvent::SubsPollFinished);
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Error(format!(
                                "Failed to start subscription poll: {err}"
                            )),
                        );
                    }
                }
            }
            BackendCommand::AddHook {
                name,
                event_kind,
                command,
            } => {
                if let Err(err) = validate_hook_command(&command) {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error(format!("Invalid hook command: {err}")),
                    );
                    continue;
                }
                let trimmed_cmd = command.trim().to_owned();
                let trimmed_name = name.trim();
                let hook_name = if trimmed_name.is_empty() {
                    format!("{} hook", event_kind.as_str())
                } else {
                    trimmed_name.to_owned()
                };
                let hook = HookRecord {
                    id: HookId::new(),
                    name: hook_name,
                    event_kind,
                    command: trimmed_cmd,
                    enabled: true,
                    last_run_at_ms: None,
                    last_status: None,
                    last_error: None,
                    created_at_ms: now_ms(),
                };
                match store.insert_hook(&hook) {
                    Ok(()) => {
                        emit_hooks(&store, evt_tx, waker);
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Notice("Hook added.".to_owned()),
                        );
                    }
                    Err(err) => report_store_err(evt_tx, waker, "Failed to add hook", &err),
                }
            }
            BackendCommand::ToggleHook { hook_id, enabled } => {
                match store.set_hook_enabled(hook_id, enabled) {
                    Ok(_) => emit_hooks(&store, evt_tx, waker),
                    Err(err) => report_store_err(evt_tx, waker, "Failed to update hook", &err),
                }
            }
            BackendCommand::DeleteHook(hook_id) => match store.delete_hook(hook_id) {
                Ok(deleted) => {
                    emit_hooks(&store, evt_tx, waker);
                    let msg = if deleted {
                        "Hook removed."
                    } else {
                        "Hook was not found."
                    };
                    emit(evt_tx, waker, BackendEvent::Notice(msg.to_owned()));
                }
                Err(err) => report_store_err(evt_tx, waker, "Failed to delete hook", &err),
            },
            BackendCommand::TestHook(hook_id) => {
                let hooks = match store.list_hooks() {
                    Ok(h) => h,
                    Err(err) => {
                        report_store_err(evt_tx, waker, "Failed to load hooks", &err);
                        continue;
                    }
                };
                let Some(hook) = hooks.into_iter().find(|h| h.id == hook_id) else {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error("Hook was not found.".to_owned()),
                    );
                    continue;
                };
                let sample_filter = EventFilter {
                    kind: Some(hook.event_kind),
                    ..EventFilter::default()
                };
                let sample_event = store
                    .recent_events(&sample_filter, 1)
                    .ok()
                    .and_then(|mut list| list.pop())
                    .unwrap_or_else(|| SpoolEvent {
                        seq: 0,
                        event_id: "test".to_owned(),
                        at_ms: now_ms(),
                        kind: hook.event_kind,
                        job_id: None,
                        media_id: None,
                        clip_id: None,
                        source: Some("test".to_owned()),
                        actor_name: None,
                        detail: Some("manual test".to_owned()),
                    });
                let ctx = build_hook_context(&store, &sample_event);
                match hook_tx.try_send((hook, ctx)) {
                    Ok(()) => emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice("Running hook test...".to_owned()),
                    ),
                    Err(err) => emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error(format!("Hook queue full or unavailable: {err}")),
                    ),
                }
            }
            BackendCommand::EmitTrigger { source, detail } => {
                let src = source.trim();
                let src = if src.is_empty() { "ui" } else { src };
                let det = detail.trim();
                let det = (!det.is_empty()).then_some(det);
                match store.record_event(
                    EventKind::Trigger,
                    None,
                    None,
                    None,
                    Some(src),
                    None,
                    det,
                    now_ms(),
                ) {
                    Ok(_) => {
                        broadcast_and_dispatch(push_hub, hook_tx, &store);
                        emit_events(&store, evt_tx, waker);
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Notice("Trigger event emitted.".to_owned()),
                        );
                    }
                    Err(err) => {
                        report_store_err(evt_tx, waker, "Failed to emit trigger event", &err);
                    }
                }
            }
            BackendCommand::PruneEvents => match store.prune_events_default(now_ms()) {
                Ok(outcome) => {
                    emit_events(&store, evt_tx, waker);
                    let deleted = outcome.deleted;
                    let msg = if deleted == 0 {
                        "No old events to prune.".to_owned()
                    } else {
                        let noun = if deleted == 1 { "event" } else { "events" };
                        format!("Pruned {deleted} {noun}.")
                    };
                    emit(evt_tx, waker, BackendEvent::Notice(msg));
                }
                Err(err) => report_store_err(evt_tx, waker, "Failed to prune events", &err),
            },
            BackendCommand::ClearEvents => match store.clear_events() {
                Ok(deleted) => {
                    emit_events(&store, evt_tx, waker);
                    let msg = if deleted == 0 {
                        "Event log is already empty.".to_owned()
                    } else {
                        let noun = if deleted == 1 { "event" } else { "events" };
                        format!("Cleared {deleted} {noun}.")
                    };
                    emit(evt_tx, waker, BackendEvent::Notice(msg));
                }
                Err(err) => report_store_err(evt_tx, waker, "Failed to clear events", &err),
            },
            BackendCommand::OpenPath(path) => {
                open_or_reveal_path(&path, false, &paths.library_dir, evt_tx, waker);
            }
            BackendCommand::RevealPath(path) => {
                open_or_reveal_path(&path, true, &paths.library_dir, evt_tx, waker);
            }
            BackendCommand::Shutdown => break,
        }
    }

    // Signal active downloads and subprocesses to stop cleanly, close the queue, and join workers.
    shutdown.store(true, Ordering::Release);
    push_hub.close_all();
    pause_all_active_downloads(cancel_flags, stop_modes);
    drop(dl_tx);
    for handle in dl_workers {
        if handle.join().is_err() {
            eprintln!("spool-desktop: download worker thread panicked on shutdown");
        }
    }
    for handle in bg_threads {
        if handle.join().is_err() {
            eprintln!("spool-desktop: background task thread panicked on shutdown");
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
    cookie_source: &'a CookieSource,
    cookie_policy: CookiePolicy,
}

#[expect(
    clippy::too_many_arguments,
    reason = "helper transitions a failed job, broadcasts the event, triggers reload, and reports the error to the UI"
)]
fn fail_existing_job(
    store: &SpoolStore,
    job_id: Option<JobId>,
    message: &str,
    coord_tx: &Sender<BackendCommand>,
    push_hub: &EventPushHub,
    hook_tx: &HookQueueTx,
    shutdown: &AtomicBool,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
) {
    if let Some(id) = job_id {
        if let Err(err) =
            transition_job_logged(store, id, JobState::Failed, None, None, Some(message))
        {
            eprintln!("spool-desktop: failed to mark job {id} failed: {err}");
        } else {
            broadcast_and_dispatch(push_hub, hook_tx, store);
        }
        send_coord(coord_tx, shutdown, BackendCommand::ReloadInternal);
    }
    emit(evt_tx, waker, BackendEvent::Error(message.to_owned()));
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker grab handler passes shared store, tool doctor, paths, channels, cancel maps, push hub, hook queue, cached tool paths, and shutdown flag"
)]
fn handle_grab(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    paths: &SpoolPaths,
    req: &GrabRequest<'_>,
    coord_tx: &Sender<BackendCommand>,
    hook_tx: &HookQueueTx,
    evt_tx: &Sender<BackendEvent>,
    push_hub: &EventPushHub,
    waker: &SharedWaker,
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    yt_dlp_cache: &SharedYtDlpPath,
    ffmpeg_cache: &SharedFfmpegPath,
    js_runtime_cache: &SharedJsRuntime,
    shutdown: &AtomicBool,
) {
    let GrabRequest {
        existing_job_id,
        raw_url,
        preset,
        quality,
        output_format,
        cookies,
        cookie_source,
        cookie_policy,
    } = *req;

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
                push_hub,
                hook_tx,
                shutdown,
                evt_tx,
                waker,
            );
            return;
        }
    };

    let Some(yt_dlp) = get_or_resolve_yt_dlp(yt_dlp_cache, doctor) else {
        fail_existing_job(
            store,
            existing_job_id,
            "yt-dlp is not installed. Open Tools to update or install it.",
            coord_tx,
            push_hub,
            hook_tx,
            shutdown,
            evt_tx,
            waker,
        );
        return;
    };
    let js_runtime = get_or_resolve_js_runtime(js_runtime_cache, doctor);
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
        broadcast_and_dispatch(push_hub, hook_tx, store);
        register_cancel_state(cancel_flags, stop_modes, id);
        guard.set(id);
        (id, Some(job))
    };

    let cancel_flag = cancel_flags.lock().ok().map_or_else(
        || Arc::new(AtomicBool::new(false)),
        |mut flags| {
            Arc::clone(
                flags
                    .entry(job_id)
                    .or_insert_with(|| Arc::new(AtomicBool::new(false))),
            )
        },
    );
    let stop_mode = stop_modes.lock().ok().map_or_else(
        || Arc::new(AtomicU8::new(STOP_NONE)),
        |mut modes| {
            Arc::clone(
                modes
                    .entry(job_id)
                    .or_insert_with(|| Arc::new(AtomicU8::new(STOP_NONE))),
            )
        },
    );

    if cancel_flag.load(Ordering::Acquire) {
        if stop_mode.load(Ordering::Acquire) == STOP_PAUSE {
            match transition_job_logged(store, job_id, JobState::Paused, None, None, None) {
                Ok(job) => {
                    broadcast_and_dispatch(push_hub, hook_tx, store);
                    emit(evt_tx, waker, BackendEvent::JobUpdated(job));
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice(
                            "Download paused. Click Resume to continue.".to_owned(),
                        ),
                    );
                }
                Err(err) => {
                    report_store_err(evt_tx, waker, "Failed to pause job", &err);
                }
            }
        }
        return;
    }

    let probing_job =
        match transition_job_logged(store, job_id, JobState::Probing, None, None, None) {
            Ok(job) => {
                broadcast_and_dispatch(push_hub, hook_tx, store);
                job
            }
            Err(err) => {
                report_store_err(evt_tx, waker, "Failed to start probing job", &err);
                send_coord(coord_tx, shutdown, BackendCommand::ReloadInternal);
                return;
            }
        };
    emit(evt_tx, waker, BackendEvent::JobUpdated(probing_job.clone()));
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

    let initial_thumb_path = existing_job.as_ref().and_then(|j| j.thumbnail_path.clone());
    let current_job = RefCell::new(probing_job);
    let inline_meta: RefCell<Option<InlineMediaMeta>> = RefCell::new(None);
    let thumb_handle: RefCell<Option<JoinHandle<Option<String>>>> = RefCell::new(None);
    let mut last_progress_emit: Option<Instant> = None;
    let mut last_progress_state: Option<JobState> = Some(JobState::Probing);

    let progress_tx = evt_tx.clone();
    let progress_waker = Arc::clone(waker);
    let meta_tx = evt_tx.clone();
    let meta_waker = Arc::clone(waker);
    let thumb_dest = paths.data_dir.join("thumbs").join(format!("{job_id}.img"));

    let try_with_cookies =
        should_send_cookies_first(store, cookie_source, cookie_policy, url.as_str());
    let initial_source = if try_with_cookies {
        cookie_source
    } else {
        &CookieSource::None
    };

    let mut run_grab = |active_cookies: &CookieSource| {
        grab_url_single_pass_with_cookie_source(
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
            active_cookies,
            None,
            DEFAULT_GRAB_TIMEOUT,
            Some(&cancel_flag),
            |event| {
                let state_changed = last_progress_state != Some(event.state);
                if state_changed {
                    let current_state = current_job.borrow().state;
                    let should_transition = matches!(
                        (current_state, event.state),
                        (
                            JobState::Probing | JobState::PostProcessing,
                            JobState::Downloading
                        ) | (JobState::Downloading, JobState::PostProcessing)
                    );
                    if should_transition
                        && let Ok(updated) =
                            transition_job_logged(store, job_id, event.state, None, None, None)
                    {
                        broadcast_and_dispatch(push_hub, hook_tx, store);
                        *current_job.borrow_mut() = updated.clone();
                        emit(
                            &progress_tx,
                            &progress_waker,
                            BackendEvent::JobUpdated(updated),
                        );
                    }
                }

                let is_complete = event.percent == Some(100);
                let throttle_elapsed = last_progress_emit
                    .is_none_or(|prev| prev.elapsed() >= PROGRESS_THROTTLE_INTERVAL);
                if state_changed || is_complete || throttle_elapsed {
                    last_progress_emit = Some(now_instant());
                    last_progress_state = Some(event.state);
                    emit(&progress_tx, &progress_waker, BackendEvent::Progress(event));
                }
            },
            |meta| {
                let mut job_ref = current_job.borrow_mut();
                let title_owned = meta
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned)
                    .or_else(|| job_ref.title.clone());
                let uploader_owned = meta.uploader.clone().or_else(|| job_ref.uploader.clone());
                let duration_seconds = meta.duration_seconds.or(job_ref.duration_seconds);

                if let Err(err) = store.update_job_metadata(
                    job_id,
                    title_owned.as_deref(),
                    uploader_owned.as_deref(),
                    duration_seconds,
                    job_ref.thumbnail_path.as_deref(),
                    now_ms(),
                ) {
                    eprintln!("spool-desktop: failed to update metadata for job {job_id}: {err}");
                } else {
                    job_ref.title = title_owned;
                    job_ref.uploader = uploader_owned;
                    job_ref.duration_seconds = duration_seconds;
                    emit(
                        &meta_tx,
                        &meta_waker,
                        BackendEvent::JobUpdated(job_ref.clone()),
                    );
                }

                if initial_thumb_path.is_none()
                    && job_ref.thumbnail_path.is_none()
                    && thumb_handle.borrow().is_none()
                    && let Some(ref thumb_url) = meta.thumbnail_url
                {
                    let url_owned = thumb_url.clone();
                    let dest = thumb_dest.clone();
                    match spawn_thumb_thread(job_id, url_owned, dest) {
                        Ok(handle) => {
                            *thumb_handle.borrow_mut() = Some(handle);
                        }
                        Err(err) => {
                            eprintln!(
                                "spool-desktop: failed to spawn thumbnail fetch for job {job_id}: {err}"
                            );
                        }
                    }
                }

                *inline_meta.borrow_mut() = Some(meta);
            },
        )
    };

    let mut result = run_grab(initial_source);
    let mut retried_with_cookies = false;
    if !try_with_cookies
        && cookie_source.is_configured()
        && !cancel_flag.load(Ordering::Acquire)
        && matches!(result, Err(EngineError::AuthRequired { .. }))
    {
        retried_with_cookies = true;
        emit(
            evt_tx,
            waker,
            BackendEvent::Notice("Authentication required; retrying with cookies...".to_owned()),
        );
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
                message: Some("Authentication required; retrying with cookies...".to_owned()),
            }),
        );
        result = run_grab(cookie_source);
    }
    if retried_with_cookies && result.is_ok() {
        remember_cookie_auth_domain(store, url.as_str());
    }

    let mode = stop_mode.load(Ordering::Acquire);
    let mut thumbnail_path = initial_thumb_path;
    if let Some(handle) = thumb_handle.into_inner() {
        match handle.join() {
            Ok(Some(saved)) => {
                thumbnail_path = Some(saved);
            }
            Ok(None) => {}
            Err(_) => {
                eprintln!("spool-desktop: thumbnail fetch thread panicked for job {job_id}");
            }
        }
    }

    let final_meta = inline_meta.into_inner();
    let job_snapshot = current_job.into_inner();

    if let Some(ref thumb) = thumbnail_path
        && job_snapshot.thumbnail_path.as_deref() != Some(thumb.as_str())
        && let Err(err) = store.update_job_metadata(
            job_id,
            job_snapshot.title.as_deref(),
            job_snapshot.uploader.as_deref(),
            job_snapshot.duration_seconds,
            Some(thumb.as_str()),
            now_ms(),
        )
    {
        eprintln!("spool-desktop: failed to update thumbnail for job {job_id}: {err}");
    }

    match result {
        Ok(outcome) => {
            let grab = outcome.grab;
            // Guard PostProcessing -> Completed race against late pause/cancel.
            if cancel_flag.load(Ordering::Acquire) {
                if mode == STOP_PAUSE && job_snapshot.state != JobState::PostProcessing {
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
                send_coord(coord_tx, shutdown, BackendCommand::ReloadInternal);
                return;
            }

            let output_path = grab.file_path.as_ref().map(|p| p.display().to_string());
            let media_id = if preset == Preset::SubsOnly {
                None
            } else if let Some(ref file_path) = grab.file_path {
                let path_str = file_path.display().to_string();
                let size_bytes = std::fs::metadata(file_path).map_or(0, |m| m.len());
                let title = final_meta
                    .as_ref()
                    .and_then(|m| m.title.as_deref())
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        job_snapshot
                            .title
                            .as_deref()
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
                let uploader = final_meta
                    .as_ref()
                    .and_then(|m| m.uploader.clone())
                    .or_else(|| job_snapshot.uploader.clone());
                let duration_seconds = final_meta
                    .as_ref()
                    .and_then(|m| m.duration_seconds)
                    .or(job_snapshot.duration_seconds);
                let codec = ffmpeg_path
                    .as_deref()
                    .and_then(|ffmpeg| probe_media_codec(ffmpeg, file_path, Some(&cancel_flag)));
                let media_record = MediaRecord {
                    id: MediaId::new(),
                    url: url.as_str().to_owned(),
                    title,
                    uploader,
                    duration_seconds,
                    file_path: path_str,
                    codec,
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
            if cancelled && mode == STOP_PAUSE && job_snapshot.state != JobState::PostProcessing {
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

    broadcast_and_dispatch(push_hub, hook_tx, store);
    send_coord(coord_tx, shutdown, BackendCommand::ReloadInternal);
}

fn parse_transcriber_output(raw: &str) -> (String, Vec<TranscriptSegment>) {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        let mut cursor = JsonCursor::new(trimmed);
        if let Some(text) = cursor.parse_text_field() {
            return parse_transcript_text(&text);
        }
    }
    parse_transcript_text(raw)
}

fn transcribe_local_audio(
    media: &MediaRecord,
    language: &str,
    transcriber: LocalTranscriber,
    paths: &SpoolPaths,
    doctor: &ToolDoctor,
    ffmpeg_cache: &SharedFfmpegPath,
    shutdown: &AtomicBool,
) -> Result<(String, Vec<TranscriptSegment>), String> {
    let Some(spec) = transcriber.spec() else {
        return Err("No local transcriber is enabled.".to_owned());
    };
    let input_path = Path::new(&media.file_path);
    if !input_path.is_file() {
        return Err("Media file is missing on disk.".to_owned());
    }

    let raw = if spec == "hex" {
        run_external_transcriber(
            spec,
            input_path,
            Some(language),
            DEFAULT_TRANSCRIBE_TIMEOUT,
            Some(shutdown),
        )
        .map_err(|err| err.to_string())?
    } else {
        let Some(ffmpeg) = ffmpeg_cache
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .or_else(|| doctor.resolve_binary(ToolKind::Ffmpeg))
        else {
            return Err("ffmpeg is required for WhisperKit audio extraction.".to_owned());
        };
        let work_dir = paths
            .data_dir
            .join("tmp-audio")
            .join(format!("{}-{}", media.id, now_ms()));
        let wav_path = work_dir.join("audio-16k.wav");
        let extracted = extract_audio(
            &ffmpeg,
            input_path,
            &wav_path,
            AudioExtractFormat::Wav,
            true,
            DEFAULT_TRANSCRIBE_TIMEOUT,
            Some(shutdown),
        )
        .map_err(|err| err.to_string());
        let res = extracted.and_then(|path| {
            run_external_transcriber(
                spec,
                &path,
                Some(language),
                DEFAULT_TRANSCRIBE_TIMEOUT,
                Some(shutdown),
            )
            .map_err(|err| err.to_string())
        });
        if let Err(err) = std::fs::remove_dir_all(&work_dir)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "spool-desktop: failed to clean audio temp dir '{}': {err}",
                work_dir.display()
            );
        }
        res?
    };

    let (plain_text, segments) = parse_transcriber_output(&raw);
    if plain_text.trim().is_empty() || segments.is_empty() {
        return Err("Local transcriber produced an empty transcript.".to_owned());
    }
    Ok((plain_text, segments))
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker transcript handler passes shared store, tool doctor, paths, coordinator sender, hook queue, channels, push hub, cached tool paths, transcriber, and shutdown flag"
)]
fn handle_fetch_transcript(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    paths: &SpoolPaths,
    media_id: MediaId,
    language: &str,
    cookie_source: &CookieSource,
    cookie_policy: CookiePolicy,
    from_audio: bool,
    coord_tx: &Sender<BackendCommand>,
    hook_tx: &HookQueueTx,
    evt_tx: &Sender<BackendEvent>,
    push_hub: &EventPushHub,
    waker: &SharedWaker,
    yt_dlp_cache: &SharedYtDlpPath,
    ffmpeg_cache: &SharedFfmpegPath,
    js_runtime_cache: &SharedJsRuntime,
    transcriber_cache: &SharedTranscriber,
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

    let transcriber = transcriber_cache
        .read()
        .ok()
        .map_or(LocalTranscriber::Off, |g| *g);

    if from_audio {
        if transcriber == LocalTranscriber::Off {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error("Enable a local transcriber in Tools first.".to_owned()),
            );
            return;
        }
        let (plain_text, segments) = match transcribe_local_audio(
            &media,
            language,
            transcriber,
            paths,
            doctor,
            ffmpeg_cache,
            shutdown,
        ) {
            Ok(res) => res,
            Err(err) => {
                if shutdown.load(Ordering::Acquire) {
                    return;
                }
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::Error(format!("Local transcription failed: {err}")),
                );
                return;
            }
        };
        let record = TranscriptRecord {
            media_id,
            language: language.to_owned(),
            plain_text,
            segments,
            created_at_ms: now_ms(),
        };
        if let Err(err) = store.upsert_transcript(&record) {
            report_store_err(evt_tx, waker, "Failed to save transcript", &err);
            return;
        }
        broadcast_and_dispatch(push_hub, hook_tx, store);
        send_coord(coord_tx, shutdown, BackendCommand::MediaUpdated(media_id));
        emit(
            evt_tx,
            waker,
            BackendEvent::Notice("Transcript created from local audio.".to_owned()),
        );
        return;
    }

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

    let Some(yt_dlp) = get_or_resolve_yt_dlp(yt_dlp_cache, doctor) else {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(
                "yt-dlp is not installed. Open Tools to update or install it.".to_owned(),
            ),
        );
        return;
    };
    let js_runtime = get_or_resolve_js_runtime(js_runtime_cache, doctor);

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

    let try_with_cookies =
        should_send_cookies_first(store, cookie_source, cookie_policy, url.as_str());
    let initial_source = if try_with_cookies {
        cookie_source
    } else {
        &CookieSource::None
    };
    let mut result = fetch_subtitles_with_cookie_source(
        &yt_dlp,
        &url,
        language,
        &work_dir,
        js_runtime
            .as_ref()
            .map(|(tool, path)| (*tool, path.as_path())),
        initial_source,
        Some(shutdown),
    );
    if !try_with_cookies
        && cookie_source.is_configured()
        && !shutdown.load(Ordering::Acquire)
        && matches!(result, Err(EngineError::AuthRequired { .. }))
    {
        emit(
            evt_tx,
            waker,
            BackendEvent::Notice("Authentication required; retrying with cookies...".to_owned()),
        );
        result = fetch_subtitles_with_cookie_source(
            &yt_dlp,
            &url,
            language,
            &work_dir,
            js_runtime
                .as_ref()
                .map(|(tool, path)| (*tool, path.as_path())),
            cookie_source,
            Some(shutdown),
        );
        if result.is_ok() {
            remember_cookie_auth_domain(store, url.as_str());
        }
    }
    if let Err(err) = std::fs::remove_dir_all(&work_dir) {
        eprintln!(
            "spool-desktop: failed to clean subtitle temp dir '{}': {err}",
            work_dir.display()
        );
    }

    let mut caption_missing_reason: Option<String> = None;
    let mut fetched_lang = language.to_owned();
    let mut segments = Vec::new();
    let mut plain_text = String::new();

    match result {
        Ok(fetched) => {
            let (segs, text) = clean_subtitles(&fetched.raw);
            if segs.is_empty() && text.trim().is_empty() {
                caption_missing_reason = Some("no subtitles available".to_owned());
            } else {
                fetched_lang = fetched.language;
                segments = segs;
                plain_text = text;
            }
        }
        Err(EngineError::Cancelled { .. }) if shutdown.load(Ordering::Acquire) => return,
        Err(err) => {
            caption_missing_reason = Some(err.to_string());
        }
    }

    let used_local_fallback = if let Some(reason) = caption_missing_reason {
        let detail =
            encode_transcript_missing_detail(&media.file_path, url.as_str(), language, &reason);
        if let Err(event_err) = store.record_event(
            EventKind::TranscriptMissing,
            None,
            Some(media_id),
            None,
            Some("desktop"),
            None,
            Some(&detail),
            now_ms(),
        ) {
            eprintln!("spool-desktop: failed to record transcript_missing event: {event_err}");
        } else {
            broadcast_and_dispatch(push_hub, hook_tx, store);
        }

        if transcriber != LocalTranscriber::Off && Path::new(&media.file_path).is_file() {
            match transcribe_local_audio(
                &media,
                language,
                transcriber,
                paths,
                doctor,
                ffmpeg_cache,
                shutdown,
            ) {
                Ok((local_text, local_segs)) => {
                    plain_text = local_text;
                    segments = local_segs;
                    true
                }
                Err(tr_err) => {
                    if shutdown.load(Ordering::Acquire) {
                        return;
                    }
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error(format!(
                            "Transcript fetch failed ({reason}); local transcription failed: {tr_err}"
                        )),
                    );
                    return;
                }
            }
        } else {
            let msg = if reason == "no subtitles available" {
                "No subtitles available for this item.".to_owned()
            } else {
                format!("Transcript fetch failed: {reason}")
            };
            emit(evt_tx, waker, BackendEvent::Error(msg));
            return;
        }
    } else {
        false
    };

    let record = TranscriptRecord {
        media_id,
        language: fetched_lang,
        plain_text,
        segments,
        created_at_ms: now_ms(),
    };
    if let Err(err) = store.upsert_transcript(&record) {
        report_store_err(evt_tx, waker, "Failed to save transcript", &err);
        return;
    }

    broadcast_and_dispatch(push_hub, hook_tx, store);
    send_coord(coord_tx, shutdown, BackendCommand::MediaUpdated(media_id));
    let notice = if used_local_fallback {
        "Captions unavailable — transcribed locally."
    } else {
        "Transcript fetched and indexed."
    };
    emit(evt_tx, waker, BackendEvent::Notice(notice.to_owned()));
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
    reason = "worker clip handler passes shared store, tool doctor, paths, coordinator sender, channels, push hub, cached ffmpeg path, and shutdown flag"
)]
fn handle_create_clip(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    paths: &SpoolPaths,
    media_id: MediaId,
    from: &str,
    to: &str,
    coord_tx: &Sender<BackendCommand>,
    hook_tx: &HookQueueTx,
    evt_tx: &Sender<BackendEvent>,
    push_hub: &EventPushHub,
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

    broadcast_and_dispatch(push_hub, hook_tx, store);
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
    library_dir: &Path,
    evt_tx: &Sender<BackendEvent>,
    waker: &SharedWaker,
) {
    let target_path = Path::new(path);
    let exists = target_path.exists();

    if !reveal && !exists {
        emit(
            evt_tx,
            waker,
            BackendEvent::FileStatusChanged {
                path: path.to_owned(),
                exists: false,
            },
        );
        emit(
            evt_tx,
            waker,
            BackendEvent::Notice(
                "File is missing on disk. Use Re-download or Open Folder.".to_owned(),
            ),
        );
        return;
    }

    let missing_reveal = reveal && !exists;
    let fallback_dir = if missing_reveal {
        emit(
            evt_tx,
            waker,
            BackendEvent::FileStatusChanged {
                path: path.to_owned(),
                exists: false,
            },
        );
        Some(
            target_path
                .parent()
                .filter(|p| p.is_dir())
                .unwrap_or(library_dir),
        )
    } else {
        None
    };

    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        if let Some(dir) = fallback_dir {
            c.arg(dir);
        } else {
            if reveal {
                c.arg("-R");
            }
            c.arg(path);
        }
        c
    };

    #[cfg(not(target_os = "macos"))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        if let Some(dir) = fallback_dir {
            c.arg(dir);
        } else if reveal {
            let target = target_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(target_path);
            c.arg(target);
        } else {
            c.arg(path);
        }
        c
    };

    let verb = if reveal { "reveal" } else { "open" };
    match cmd.spawn() {
        Ok(mut child) => {
            if missing_reveal {
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::Notice(
                        "File was moved or deleted — opened folder instead.".to_owned(),
                    ),
                );
            }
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
    reason = "worker subscription poll handler passes shared store, doctor, queues, hook queue, cancel maps, push hub, cached yt-dlp path, channels, and shutdown flag"
)]
fn handle_poll_subscriptions(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    dl_tx: &Sender<WorkerWork>,
    coord_tx: &Sender<BackendCommand>,
    hook_tx: &HookQueueTx,
    grab: bool,
    cookie_source: &CookieSource,
    cookie_policy: CookiePolicy,
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    push_hub: &EventPushHub,
    yt_dlp_cache: &SharedYtDlpPath,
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
    let Some(yt_dlp) = get_or_resolve_yt_dlp(yt_dlp_cache, doctor) else {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(
                "yt-dlp is not installed. Open Tools to update or install it.".to_owned(),
            ),
        );
        return;
    };

    let mut valid_subs = Vec::with_capacity(subs.len());
    let mut failed_subs = 0usize;
    let mut last_error: Option<String> = None;

    for sub in subs {
        match validate_media_url(&sub.url) {
            Ok(url) => valid_subs.push((sub, url)),
            Err(err) => {
                failed_subs += 1;
                last_error = Some(format!("Invalid subscription URL '{}': {err}", sub.url));
            }
        }
    }

    let worker_count = valid_subs.len().min(MAX_SUBSCRIPTION_POLL_WORKERS);
    let next_idx = AtomicUsize::new(0);
    let fetched_results = std::sync::Mutex::new(Vec::with_capacity(valid_subs.len()));
    let cookies = cookie_source.browser();
    let saved_auth_domains = load_cookie_auth_domains(store);
    let remembered_domains = std::sync::Mutex::new(Vec::new());

    if worker_count > 0 {
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    while !shutdown.load(Ordering::Acquire) {
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        let Some((sub, url)) = valid_subs.get(idx) else {
                            break;
                        };
                        let domain_needs_auth = cookie_domain_for_url(url)
                            .is_some_and(|d| saved_auth_domains.iter().any(|saved| saved == &d));
                        let try_with_cookies = cookie_source.is_configured()
                            && (cookie_policy == CookiePolicy::Always || domain_needs_auth);
                        let initial_source = if try_with_cookies {
                            cookie_source
                        } else {
                            &CookieSource::None
                        };
                        let mut res = list_playlist_entries_with_cookie_source(
                            &yt_dlp,
                            url,
                            DEFAULT_SUBSCRIPTION_POLL_LIMIT,
                            None,
                            initial_source,
                            Some(shutdown),
                        );
                        if !try_with_cookies
                            && cookie_source.is_configured()
                            && !shutdown.load(Ordering::Acquire)
                            && matches!(res, Err(EngineError::AuthRequired { .. }))
                        {
                            res = list_playlist_entries_with_cookie_source(
                                &yt_dlp,
                                url,
                                DEFAULT_SUBSCRIPTION_POLL_LIMIT,
                                None,
                                cookie_source,
                                Some(shutdown),
                            );
                            if res.is_ok()
                                && let Ok(mut guard) = remembered_domains.lock()
                            {
                                guard.push(url.clone());
                            }
                        }
                        if let Ok(mut guard) = fetched_results.lock() {
                            guard.push((sub, res));
                        }
                    }
                });
            }
        });
    }

    for url in remembered_domains
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        remember_cookie_auth_domain(store, url.as_str());
    }

    if shutdown.load(Ordering::Acquire) {
        return;
    }

    let mut new_count = 0usize;
    let mut queued_count = 0usize;

    let results = fetched_results
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    for (sub, res) in results {
        let entries = match res {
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
            if let Err(event_err) = store.record_event(
                EventKind::SubFound,
                None,
                None,
                None,
                Some("desktop"),
                None,
                Some(entry.url.as_str()),
                now_ms(),
            ) {
                eprintln!("spool-desktop: failed to record sub_found event: {event_err}");
            }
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
                        cookie_source: cookie_source.clone(),
                        cookie_policy,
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

    if new_count > 0 || queued_count > 0 {
        broadcast_and_dispatch(push_hub, hook_tx, store);
    }
    if queued_count > 0 {
        send_coord(coord_tx, shutdown, BackendCommand::ReloadInternal);
    } else {
        emit_subscriptions(store, evt_tx, waker);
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
    seq: u64,
    image_cache: &ImageCache,
    thumb_cache: &mut ThumbCache,
    recheck_existing: bool,
) -> Result<StoreSnapshot, StoreError> {
    let jobs = store.list_jobs(None, MAX_LIST_ROWS)?;
    let media = store.list_media(MAX_LIST_ROWS)?;
    let media_ids: Vec<MediaId> = media.iter().map(|m| m.id).collect();
    let media_meta: HashMap<MediaId, MediaSummaryMeta> = store
        .list_media_meta_for_ids(&media_ids)?
        .into_iter()
        .map(|meta| (meta.media_id, meta))
        .collect();
    let (total_media_count, total_transcript_count) = store.library_counts()?;
    let subscriptions = store.list_subscriptions()?;
    let hooks = store.list_hooks()?;
    let recent_events = store.recent_events(&EventFilter::default(), RECENT_EVENTS_LIMIT)?;
    let tools = store.list_tool_statuses()?;
    let (missing_media, missing_job_outputs) = compute_missing_files(&media, &jobs);
    let thumbnails = thumb_cache.sync(&jobs, &media, image_cache, recheck_existing);

    Ok(StoreSnapshot {
        seq,
        loaded_at_ms: now_ms(),
        jobs,
        media,
        media_meta,
        missing_media,
        missing_job_outputs,
        total_media_count,
        total_transcript_count,
        subscriptions,
        hooks,
        recent_events,
        tools,
        thumbnails,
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

fn push_json_str(out: &mut String, s: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let code = c as usize;
                out.push_str("\\u00");
                out.push(char::from(HEX[(code >> 4) & 0x0f]));
                out.push(char::from(HEX[code & 0x0f]));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_json_opt_str_field(out: &mut String, key: &str, value: Option<&str>) {
    if let Some(v) = value {
        out.push(',');
        push_json_str(out, key);
        out.push(':');
        push_json_str(out, v);
    }
}

const MAX_TRANSCRIPT_MISSING_REASON_CHARS: usize = 512;

fn truncate_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => text.get(..idx).unwrap_or(text),
        None => text,
    }
}

fn encode_transcript_missing_detail(
    file_path: &str,
    url: &str,
    language: &str,
    reason: &str,
) -> String {
    let reason = truncate_chars(reason, MAX_TRANSCRIPT_MISSING_REASON_CHARS);
    let mut out =
        String::with_capacity(file_path.len() + url.len() + language.len() + reason.len() + 64);
    out.push_str("{\"file_path\":");
    push_json_str(&mut out, file_path);
    out.push_str(",\"url\":");
    push_json_str(&mut out, url);
    out.push_str(",\"language\":");
    push_json_str(&mut out, language);
    out.push_str(",\"reason\":");
    push_json_str(&mut out, reason);
    out.push('}');
    out
}

fn encode_spool_event(out: &mut String, event: &SpoolEvent) {
    use std::fmt::Write;
    if write!(out, "{{\"seq\":{},\"event_id\":", event.seq).is_err() {
        return;
    }
    push_json_str(out, &event.event_id);
    if write!(out, ",\"at_ms\":{},\"kind\":", event.at_ms).is_err() {
        return;
    }
    push_json_str(out, event.kind.as_str());
    let job_id_str = event.job_id.map(|id| id.to_string());
    let media_id_str = event.media_id.map(|id| id.to_string());
    let clip_id_str = event.clip_id.map(|id| id.to_string());
    push_json_opt_str_field(out, "job_id", job_id_str.as_deref());
    push_json_opt_str_field(out, "media_id", media_id_str.as_deref());
    push_json_opt_str_field(out, "clip_id", clip_id_str.as_deref());
    push_json_opt_str_field(out, "source", event.source.as_deref());
    push_json_opt_str_field(out, "actor_name", event.actor_name.as_deref());
    push_json_opt_str_field(out, "detail", event.detail.as_deref());
    out.push('}');
}

#[cfg(any(unix, test))]
fn encode_push_frame(frame: &PushFrame) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(128);
    match frame {
        PushFrame::Ready {
            current_seq,
            boot_epoch,
        } => {
            if write!(
                out,
                "{{\"type\":\"ready\",\"current_seq\":{current_seq},\"boot_epoch\":{boot_epoch}}}"
            )
            .is_err()
            {
                return String::new();
            }
        }
        PushFrame::Lagged {
            earliest_seq,
            boot_epoch,
        } => {
            if write!(
                out,
                "{{\"type\":\"lagged\",\"earliest_seq\":{earliest_seq},\"boot_epoch\":{boot_epoch}}}"
            )
            .is_err()
            {
                return String::new();
            }
        }
        PushFrame::Item { event } => {
            out.push_str("{\"type\":\"item\",\"event\":");
            encode_spool_event(&mut out, event);
            out.push('}');
        }
    }
    out
}

struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    const fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn consume_byte(&mut self, expected: u8) -> Option<()> {
        if self.peek() == Some(expected) {
            self.pos += 1;
            Some(())
        } else {
            None
        }
    }

    fn consume_literal(&mut self, lit: &[u8]) -> Option<()> {
        self.skip_ws();
        if self.bytes.get(self.pos..)?.starts_with(lit) {
            self.pos += lit.len();
            Some(())
        } else {
            None
        }
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let slice = self.bytes.get(self.pos..self.pos + 4)?;
        let hex = std::str::from_utf8(slice).ok()?;
        let val = u16::from_str_radix(hex, 16).ok()?;
        self.pos += 4;
        Some(val)
    }

    fn parse_string(&mut self) -> Option<String> {
        self.consume_byte(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Some(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos)?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{08}'),
                    b'f' => out.push('\u{0C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let first = self.parse_hex4()?;
                        let codepoint = if (0xD800..=0xDBFF).contains(&first) {
                            if self.bytes.get(self.pos..self.pos + 2)? != b"\\u" {
                                return None;
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return None;
                            }
                            0x1_0000
                                + ((u32::from(first) - 0xD800) << 10)
                                + (u32::from(low) - 0xDC00)
                        } else if (0xDC00..=0xDFFF).contains(&first) {
                            return None;
                        } else {
                            u32::from(first)
                        };
                        out.push(char::from_u32(codepoint)?);
                    }
                    _ => return None,
                }
            } else if b < 0x20 {
                return None;
            } else {
                let rest = std::str::from_utf8(self.bytes.get(self.pos..)?).ok()?;
                let ch = rest.chars().next()?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        None
    }

    fn parse_number_token(&mut self) -> Option<&'a str> {
        self.skip_ws();
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        let digits_start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == digits_start {
            return None;
        }
        std::str::from_utf8(self.bytes.get(start..self.pos)?).ok()
    }

    fn parse_opt_i64(&mut self) -> Option<Option<i64>> {
        if self.peek() == Some(b'n') {
            self.consume_literal(b"null")?;
            return Some(None);
        }
        let token = self.parse_number_token()?;
        let val = token.parse::<i64>().ok()?;
        Some(Some(val))
    }

    fn parse_opt_u64(&mut self) -> Option<Option<u64>> {
        if self.peek() == Some(b'n') {
            self.consume_literal(b"null")?;
            return Some(None);
        }
        let token = self.parse_number_token()?;
        let val = token.parse::<u64>().ok()?;
        Some(Some(val))
    }

    fn parse_opt_string(&mut self) -> Option<Option<String>> {
        if self.peek() == Some(b'n') {
            self.consume_literal(b"null")?;
            return Some(None);
        }
        self.parse_string().map(Some)
    }

    fn skip_value(&mut self) -> Option<()> {
        match self.peek()? {
            b'"' => {
                self.parse_string()?;
                Some(())
            }
            b'{' => {
                self.pos += 1;
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Some(());
                }
                loop {
                    self.parse_string()?;
                    self.consume_byte(b':')?;
                    self.skip_value()?;
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b'}' => {
                            self.pos += 1;
                            return Some(());
                        }
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Some(());
                }
                loop {
                    self.skip_value()?;
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b']' => {
                            self.pos += 1;
                            return Some(());
                        }
                        _ => return None,
                    }
                }
            }
            b't' => self.consume_literal(b"true"),
            b'f' => self.consume_literal(b"false"),
            b'n' => self.consume_literal(b"null"),
            b'-' | b'0'..=b'9' => {
                self.parse_number_token()?;
                if self.bytes.get(self.pos) == Some(&b'.') {
                    self.pos += 1;
                    let frac_start = self.pos;
                    while let Some(&b) = self.bytes.get(self.pos) {
                        if b.is_ascii_digit() {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    if self.pos == frac_start {
                        return None;
                    }
                }
                if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
                    self.pos += 1;
                    if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                        self.pos += 1;
                    }
                    let exp_start = self.pos;
                    while let Some(&b) = self.bytes.get(self.pos) {
                        if b.is_ascii_digit() {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    if self.pos == exp_start {
                        return None;
                    }
                }
                Some(())
            }
            _ => None,
        }
    }

    fn parse_text_field(&mut self) -> Option<String> {
        self.consume_byte(b'{')?;
        if self.peek() == Some(b'}') {
            return None;
        }
        let mut found: Option<String> = None;
        loop {
            let key = self.parse_string()?;
            self.consume_byte(b':')?;
            if key == "text" {
                found = self.parse_opt_string()?;
            } else {
                self.skip_value()?;
            }
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    break;
                }
                _ => return None,
            }
        }
        found
    }

    fn parse_subscribe_object(&mut self) -> Option<WireSubscribeFilter> {
        self.consume_byte(b'{')?;
        let mut filter = WireSubscribeFilter::default();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(filter);
        }
        loop {
            let key = self.parse_string()?;
            self.consume_byte(b':')?;
            match key.as_str() {
                "after_seq" => filter.after_seq = self.parse_opt_i64()?,
                "boot_epoch" => filter.boot_epoch = self.parse_opt_u64()?,
                "kind" => {
                    filter.kind = match self.parse_opt_string()? {
                        Some(raw) => Some(raw.parse::<EventKind>().ok()?),
                        None => None,
                    };
                }
                "source" => filter.source = self.parse_opt_string()?,
                "job_id" => filter.job_id = self.parse_opt_string()?,
                "media_id" => filter.media_id = self.parse_opt_string()?,
                "label" => filter.label = self.parse_opt_string()?,
                _ => self.skip_value()?,
            }
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Some(filter);
                }
                _ => return None,
            }
        }
    }
}

#[cfg(any(unix, test))]
fn parse_wire_subscribe(input: &str) -> Option<WireSubscribeFilter> {
    let mut cursor = JsonCursor::new(input);
    cursor.consume_byte(b'{')?;
    if cursor.peek() == Some(b'}') {
        return None;
    }
    let mut subscribe: Option<WireSubscribeFilter> = None;
    loop {
        let key = cursor.parse_string()?;
        cursor.consume_byte(b':')?;
        if key == "subscribe" {
            subscribe = Some(cursor.parse_subscribe_object()?);
        } else {
            cursor.skip_value()?;
        }
        match cursor.peek()? {
            b',' => cursor.pos += 1,
            b'}' => {
                cursor.pos += 1;
                break;
            }
            _ => return None,
        }
    }
    if cursor.peek().is_some() {
        return None;
    }
    subscribe
}

#[cfg(unix)]
fn write_push_frame(stream: &mut std::os::unix::net::UnixStream, frame: &PushFrame) -> bool {
    let mut line = encode_push_frame(frame);
    line.insert(0, '>');
    line.push('\n');
    stream.write_all(line.as_bytes()).is_ok()
}

#[cfg(unix)]
fn read_first_line(stream: &mut std::os::unix::net::UnixStream, max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    let mut chunk = [0_u8; 256];
    while out.len() < max_bytes {
        let remaining = max_bytes - out.len();
        let to_read = remaining.min(chunk.len());
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(pos) = chunk[..n].iter().position(|&b| b == b'\n') {
                    out.extend_from_slice(&chunk[..=pos]);
                    break;
                }
                out.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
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
    out
}

#[cfg(unix)]
fn run_push_subscriber(
    mut stream: std::os::unix::net::UnixStream,
    db_path: &Path,
    push_hub: &EventPushHub,
    sub_id: u64,
    sub_rx: &Receiver<PushFrame>,
    filter: &WireSubscribeFilter,
    shutdown: &AtomicBool,
) {
    let _guard = SubscriberGuard {
        hub: push_hub,
        id: sub_id,
    };
    if let Err(err) = stream.set_write_timeout(Some(SOCKET_WRITE_TIMEOUT)) {
        eprintln!("spool-desktop: failed to set subscriber write timeout: {err}");
    }

    let store = match SpoolStore::open(db_path) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("spool-desktop: push subscriber failed to open database: {err}");
            return;
        }
    };

    let (boot_epoch, current_seq, purged_before_seq, earliest_seq) = match (
        store.event_boot_epoch(),
        store.latest_event_seq(),
        store.purged_before_seq(),
        store.earliest_event_seq(),
    ) {
        (Ok(epoch), Ok(latest), Ok(purged), Ok(earliest)) => {
            (epoch, latest, purged, earliest.unwrap_or(latest))
        }
        (Err(err), _, _, _) | (_, Err(err), _, _) | (_, _, Err(err), _) | (_, _, _, Err(err)) => {
            eprintln!("spool-desktop: push subscriber failed to read event metadata: {err}");
            return;
        }
    };

    if filter.boot_epoch.is_some_and(|e| e != boot_epoch)
        || filter.after_seq.is_some_and(|s| s < purged_before_seq)
    {
        if write_push_frame(
            &mut stream,
            &PushFrame::Lagged {
                earliest_seq,
                boot_epoch,
            },
        ) {
            drop(stream.flush());
        }
        return;
    }

    if !write_push_frame(
        &mut stream,
        &PushFrame::Ready {
            current_seq,
            boot_epoch,
        },
    ) || stream.flush().is_err()
    {
        return;
    }

    let mut last_sent_seq = filter.after_seq.unwrap_or(current_seq);
    if let Some(after_seq) = filter.after_seq {
        let replay_filter = EventFilter {
            kind: filter.kind,
            source: filter.source.clone(),
            job_id: None,
            media_id: None,
        };
        match store.events_after(after_seq, &replay_filter, PUSH_REPLAY_LIMIT) {
            Ok(events) => {
                for event in events {
                    if event.seq > last_sent_seq && filter.matches(&event) {
                        if !write_push_frame(
                            &mut stream,
                            &PushFrame::Item {
                                event: event.clone(),
                            },
                        ) {
                            return;
                        }
                        last_sent_seq = event.seq;
                    }
                }
                if stream.flush().is_err() {
                    return;
                }
            }
            Err(err) => {
                eprintln!("spool-desktop: push subscriber failed to replay events: {err}");
                return;
            }
        }
    }

    // Release SQLite handle before waiting on the live channel.
    drop(store);

    loop {
        if shutdown.load(Ordering::Acquire) {
            return;
        }
        match sub_rx.recv_timeout(SOCKET_SUB_RECV_TIMEOUT) {
            Ok(frame) => {
                if let PushFrame::Item { ref event } = frame {
                    if event.seq <= last_sent_seq {
                        continue;
                    }
                    last_sent_seq = event.seq;
                }
                if !write_push_frame(&mut stream, &frame) || stream.flush().is_err() {
                    return;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[cfg(unix)]
fn run_notify_socket(
    socket_path: &Path,
    db_path: &Path,
    push_hub: &Arc<EventPushHub>,
    cmd_tx: &Sender<BackendCommand>,
    shutdown: &Arc<AtomicBool>,
) {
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

    let mut sub_threads: Vec<JoinHandle<()>> = Vec::new();

    while !shutdown.load(Ordering::Acquire) {
        reap_finished_threads(&mut sub_threads);
        match listener.accept() {
            Ok((mut stream, _)) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                if let Err(err) = stream.set_read_timeout(Some(SOCKET_READ_TIMEOUT)) {
                    eprintln!("spool-desktop: failed to set socket read timeout: {err}");
                }
                let line = read_first_line(&mut stream, SOCKET_MAX_READ_BYTES);
                if line.is_empty() || shutdown.load(Ordering::Acquire) {
                    continue;
                }
                if let Ok(text) = std::str::from_utf8(&line)
                    && let Some(filter) = parse_wire_subscribe(text.trim())
                {
                    let Some((sub_id, sub_rx)) = push_hub.try_subscribe(filter.clone()) else {
                        eprintln!(
                            "spool-desktop: rejected push subscriber; reached limit of {MAX_SUBSCRIBERS}"
                        );
                        continue;
                    };
                    let sub_db = db_path.to_path_buf();
                    let sub_hub = Arc::clone(push_hub);
                    let sub_shutdown = Arc::clone(shutdown);
                    match spawn_bg_thread("spool-push-sub", move || {
                        run_push_subscriber(
                            stream,
                            &sub_db,
                            &sub_hub,
                            sub_id,
                            &sub_rx,
                            &filter,
                            &sub_shutdown,
                        );
                    }) {
                        Ok(handle) => sub_threads.push(handle),
                        Err(err) => {
                            push_hub.unsubscribe(sub_id);
                            eprintln!(
                                "spool-desktop: failed to spawn push subscriber thread: {err}"
                            );
                        }
                    }
                } else {
                    drop(stream.set_write_timeout(Some(SOCKET_WRITE_TIMEOUT)));
                    drop(stream.write_all(b"+\n"));
                    drop(stream.flush());
                    send_coord(cmd_tx, shutdown, BackendCommand::ReloadAll);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => {
                if !shutdown.load(Ordering::Acquire) {
                    eprintln!("spool-desktop: notify socket accept error: {err}");
                }
                break;
            }
        }
    }

    push_hub.close_all();
    for handle in sub_threads {
        if handle.join().is_err() {
            eprintln!("spool-desktop: push subscriber thread panicked on shutdown");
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
    _db_path: &Path,
    _push_hub: &Arc<EventPushHub>,
    _cmd_tx: &Sender<BackendCommand>,
    _shutdown: &Arc<AtomicBool>,
) {
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(desktop-thumb): thumbnail fetch thread handle is always joined in handle_grab before exit"
)]
fn spawn_thumb_thread(
    job_id: JobId,
    url: String,
    dest: PathBuf,
) -> std::io::Result<JoinHandle<Option<String>>> {
    std::thread::Builder::new()
        .name("spool-thumb".to_owned())
        .spawn(move || match fetch_thumbnail(&url, &dest) {
            Ok(saved) => Some(saved.display().to_string()),
            Err(err) => {
                eprintln!("spool-desktop: thumbnail fetch failed for job {job_id}: {err}");
                None
            }
        })
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(backend-clock): monotonic instant used only for live progress event throttling and lazy file-check debouncing"
)]
pub(crate) fn now_instant() -> Instant {
    Instant::now()
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(backend-clock): wall-clock timestamp only used for live store writes and subscription freshness"
)]
pub(crate) fn now_ms() -> i64 {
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
                cookie_source: CookieSource::None,
                cookie_policy: CookiePolicy::Auto,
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
                cookie_source: CookieSource::None,
                cookie_policy: CookiePolicy::Auto,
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

    fn test_paths() -> SpoolPaths {
        let data_dir = PathBuf::from(format!("/tmp/sp-desktop-test-{}", std::process::id()));
        SpoolPaths {
            db_path: data_dir.join("spool.sqlite"),
            library_dir: data_dir.join("library"),
            socket_path: data_dir.join("spool.sock"),
            data_dir,
        }
    }

    #[test]
    fn persisted_settings_round_trip() {
        let store = SpoolStore::open_in_memory().unwrap();
        let paths = test_paths();
        store
            .set_setting(SETTING_COOKIES, BrowserCookies::Brave.as_str(), 100)
            .unwrap();
        store
            .set_setting(SETTING_COOKIE_PROFILE, "Profile 2", 100)
            .unwrap();
        store
            .set_setting(SETTING_COOKIE_POLICY, CookiePolicy::Always.as_str(), 100)
            .unwrap();
        store
            .set_setting(SETTING_QUALITY, VideoQuality::Uhd4k.as_str(), 100)
            .unwrap();
        store
            .set_setting(SETTING_FORMAT, OutputFormat::Webm.as_str(), 100)
            .unwrap();
        store.set_setting(SETTING_APPEARANCE, "dark", 100).unwrap();

        let loaded = load_persisted_settings(&store, &paths);
        assert_eq!(loaded.cookies, Some(BrowserCookies::Brave));
        assert_eq!(
            loaded.cookie_source,
            CookieSource::Browser {
                browser: BrowserCookies::Brave,
                profile: Some("Profile 2".to_owned()),
            }
        );
        assert_eq!(loaded.cookie_policy, CookiePolicy::Always);
        assert_eq!(loaded.quality, Some(VideoQuality::Uhd4k));
        assert_eq!(loaded.format, Some(OutputFormat::Webm));
        assert_eq!(loaded.appearance, Some(ColorScheme::Dark));

        // File mode defaults to managed path when ui.cookie_file is empty.
        store.set_setting(SETTING_COOKIES, "file", 200).unwrap();
        store.set_setting(SETTING_COOKIE_FILE, "", 200).unwrap();
        let file_loaded = load_persisted_settings(&store, &paths);
        assert_eq!(
            file_loaded.cookie_source,
            CookieSource::File {
                path: managed_cookie_file_path(&paths).display().to_string(),
            }
        );
    }

    #[test]
    fn retry_requeue_applies_live_cookie_setting_instead_of_stale_job_cookies() {
        let store = SpoolStore::open_in_memory().unwrap();
        let paths = test_paths();
        let job_id = JobId::new();
        let mut job = sample_queued_job(job_id);
        job.cookies = BrowserCookies::None;
        job.state = JobState::Failed;
        store.insert_job(&job).unwrap();

        store
            .set_setting(SETTING_COOKIES, BrowserCookies::Chrome.as_str(), 2_000)
            .unwrap();
        store
            .set_setting(SETTING_COOKIE_PROFILE, "Default", 2_000)
            .unwrap();
        store
            .set_setting(SETTING_COOKIE_POLICY, CookiePolicy::Always.as_str(), 2_000)
            .unwrap();

        let (source, policy) = prepare_job_requeue(&store, &paths, job_id).unwrap();
        assert_eq!(
            source,
            CookieSource::Browser {
                browser: BrowserCookies::Chrome,
                profile: Some("Default".to_owned()),
            }
        );
        assert_eq!(policy, CookiePolicy::Always);

        let updated = store.get_job(job_id).unwrap().unwrap();
        assert_eq!(updated.cookies, BrowserCookies::Chrome);
    }

    #[test]
    fn remember_cookie_auth_domain_merges_atomically_and_deduplicates() {
        let store = SpoolStore::open_in_memory().unwrap();
        remember_cookie_auth_domain(&store, "https://www.youtube.com/watch?v=abc123");
        remember_cookie_auth_domain(&store, "https://x.com/example/status/42");
        remember_cookie_auth_domain(&store, "https://youtu.be/abc123");
        let domains = load_cookie_auth_domains(&store);
        assert!(domains.contains(&"youtube.com".to_owned()));
        assert!(domains.contains(&"x.com".to_owned()));
        assert_eq!(
            domains
                .iter()
                .filter(|d| d.as_str() == "youtube.com")
                .count(),
            1
        );
    }

    #[test]
    fn load_cookie_config_returns_none_when_cleared_in_sqlite() {
        let store = SpoolStore::open_in_memory().unwrap();
        let paths = test_paths();
        let (unset_source, unset_policy) = load_cookie_config(&store, &paths);
        assert_eq!(unset_source, CookieSource::None);
        assert_eq!(unset_policy, CookiePolicy::Auto);

        store.set_setting(SETTING_COOKIES, "none", 1_000).unwrap();
        store
            .set_setting(SETTING_COOKIE_PROFILE, "Default", 1_000)
            .unwrap();
        let (cleared_source, _) = load_cookie_config(&store, &paths);
        assert_eq!(cleared_source, CookieSource::None);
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
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixStream;

        let dir = PathBuf::from(format!("/tmp/sp-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        let sock_path = dir.join("spool.sock");
        let db_path = dir.join("spool.sqlite");
        let push_hub = Arc::new(EventPushHub::new(0));
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));

        let thread_sock = sock_path.clone();
        let thread_db = db_path;
        let thread_hub = Arc::clone(&push_hub);
        let thread_shutdown = Arc::clone(&shutdown);
        let handle = std::thread::spawn(move || {
            run_notify_socket(
                &thread_sock,
                &thread_db,
                &thread_hub,
                &cmd_tx,
                &thread_shutdown,
            );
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
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client.write_all(b"reload\n").unwrap();
        let mut ack = [0_u8; 4];
        let n = client.read(&mut ack).unwrap();
        assert_eq!(&ack[..n], b"+\n");
        drop(client);

        let cmd = cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(cmd, BackendCommand::ReloadAll));

        shutdown.store(true, Ordering::Release);
        wake_notify_socket(&sock_path);
        handle.join().unwrap();
        assert!(!sock_path.exists());
        drop(std::fs::remove_dir_all(&dir));
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test spawns and joins the notify socket thread and polls briefly for bind"
    )]
    fn notify_socket_push_subscriber_receives_ready_replay_and_live_item() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixStream;

        let dir = PathBuf::from(format!("/tmp/sp-push-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        ensure_private_dir(&dir).unwrap();
        let sock_path = dir.join("spool.sock");
        let db_path = dir.join("spool.sqlite");

        let store = SpoolStore::open(&db_path).unwrap();
        let initial_event = store
            .record_event(
                EventKind::Trigger,
                None,
                None,
                None,
                Some("test"),
                None,
                Some("replay-me"),
                1_000,
            )
            .unwrap();
        let push_hub = Arc::new(EventPushHub::new(initial_event.seq));
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));

        let thread_sock = sock_path.clone();
        let thread_db = db_path;
        let thread_hub = Arc::clone(&push_hub);
        let thread_shutdown = Arc::clone(&shutdown);
        let handle = std::thread::spawn(move || {
            run_notify_socket(
                &thread_sock,
                &thread_db,
                &thread_hub,
                &cmd_tx,
                &thread_shutdown,
            );
        });

        let mut bound = false;
        for _ in 0..50 {
            if sock_path.exists() {
                bound = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(bound, "notify socket was not created");

        let mut client = UnixStream::connect(&sock_path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .write_all(br#"{"subscribe":{"after_seq":0}}"#)
            .unwrap();
        client.write_all(b"\n").unwrap();

        let mut reader = BufReader::new(client);
        let mut ready_line = String::new();
        reader.read_line(&mut ready_line).unwrap();
        assert!(
            ready_line.starts_with(r#">{"type":"ready","#),
            "expected ready frame, got: {ready_line:?}"
        );

        let mut replay_line = String::new();
        reader.read_line(&mut replay_line).unwrap();
        assert!(
            replay_line.starts_with(r#">{"type":"item","event":"#)
                && replay_line.contains("replay-me"),
            "expected replayed item frame, got: {replay_line:?}"
        );

        store
            .record_event(
                EventKind::TranscriptMissing,
                None,
                None,
                None,
                Some("desktop"),
                None,
                Some(r#"{"reason":"missing"}"#),
                2_000,
            )
            .unwrap();
        let _: Vec<SpoolEvent> = push_hub.broadcast_new_from_store(&store);

        let mut live_line = String::new();
        reader.read_line(&mut live_line).unwrap();
        assert!(
            live_line.starts_with(r#">{"type":"item","event":"#)
                && live_line.contains("transcript_missing"),
            "expected live item frame, got: {live_line:?}"
        );

        drop(reader);
        shutdown.store(true, Ordering::Release);
        push_hub.close_all();
        wake_notify_socket(&sock_path);
        handle.join().unwrap();
        assert!(!sock_path.exists());
        drop(std::fs::remove_dir_all(&dir));
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test spawns and joins the notify socket thread and polls briefly for bind"
    )]
    fn notify_socket_push_subscriber_reports_lagged_on_epoch_mismatch() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixStream;

        let dir = PathBuf::from(format!("/tmp/sp-lag-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        ensure_private_dir(&dir).unwrap();
        let sock_path = dir.join("spool.sock");
        let db_path = dir.join("spool.sqlite");

        let store = SpoolStore::open(&db_path).unwrap();
        let boot_epoch = store.event_boot_epoch().unwrap();
        assert_ne!(boot_epoch, 999_999);
        let push_hub = Arc::new(EventPushHub::new(0));
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));

        let thread_sock = sock_path.clone();
        let thread_db = db_path;
        let thread_hub = Arc::clone(&push_hub);
        let thread_shutdown = Arc::clone(&shutdown);
        let handle = std::thread::spawn(move || {
            run_notify_socket(
                &thread_sock,
                &thread_db,
                &thread_hub,
                &cmd_tx,
                &thread_shutdown,
            );
        });

        let mut bound = false;
        for _ in 0..50 {
            if sock_path.exists() {
                bound = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(bound, "notify socket was not created");

        let mut client = UnixStream::connect(&sock_path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .write_all(br#"{"subscribe":{"after_seq":1,"boot_epoch":999999}}"#)
            .unwrap();
        client.write_all(b"\n").unwrap();

        let mut reader = BufReader::new(client);
        let mut lagged_line = String::new();
        reader.read_line(&mut lagged_line).unwrap();
        assert!(
            lagged_line.starts_with(r#">{"type":"lagged","#)
                && lagged_line.contains(&format!("\"boot_epoch\":{boot_epoch}")),
            "expected lagged frame, got: {lagged_line:?}"
        );

        drop(reader);
        shutdown.store(true, Ordering::Release);
        push_hub.close_all();
        wake_notify_socket(&sock_path);
        handle.join().unwrap();
        assert!(!sock_path.exists());
        drop(std::fs::remove_dir_all(&dir));
    }
}
