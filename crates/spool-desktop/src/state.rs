//! Application state, navigation sections, filtering, and backend command dispatch.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rune::{ColorScheme, Image, ImageCache, ImageLimits, SurfaceFit, TextEdit};
use spool_core::{parse_timestamp_seconds, validate_clip_range, validate_media_url};
pub(crate) use spool_desktop_backend::LocalTranscriber;
use spool_desktop_backend::{
    BackendCommand, BackendEvent, BackendHandle, SETTING_APPEARANCE, SETTING_COOKIE_POLICY,
    SETTING_COOKIE_PROFILE, SETTING_COOKIES, SETTING_FORMAT, SETTING_QUALITY, SETTING_TRANSCRIBER,
    ThumbDecoder, WakeFn,
};
use spool_engine::validate_hook_command;
use spool_protocol::{
    AppearanceMode, BrowserCookies, ClipRecord, CookieAccessState, CookieHealthReport,
    CookiePolicy, CookieSource, EventKind, HookId, HookRecord, JobId, JobRecord, JobState, MediaId,
    MediaRecord, MediaSummaryMeta, OutputFormat, Preset, ProgressEvent, SpoolEvent, SubscriptionId,
    SubscriptionRecord, ToolStatus, TranscriptRecord, VideoQuality,
};

use crate::theme::METRICS;

const THUMB_SCALE: f32 = if cfg!(target_os = "macos") { 2.0 } else { 1.0 };

pub(crate) const TRANSCRIPT_SNIPPET_CHARS: usize = 240;
const FILE_CHECK_DEBOUNCE: Duration = Duration::from_secs(10);

struct RuneThumbDecoder {
    cache: ImageCache,
}

impl RuneThumbDecoder {
    fn new(wake: WakeFn) -> Self {
        let thumb_limits = ImageLimits::new()
            .with_gpu_only(true)
            .with_first_frame_only(true);
        let cache = ImageCache::new(wake).with_default_limits(thumb_limits);
        Self { cache }
    }
}

impl ThumbDecoder for RuneThumbDecoder {
    type Image = Image;

    fn decode(&self, path: &Path) -> Option<Self::Image> {
        Some(self.cache.file_resized(
            path,
            [METRICS.thumb_w, METRICS.thumb_h],
            THUMB_SCALE,
            SurfaceFit::Fill,
        ))
    }

    fn evict(&self, image: &Self::Image) {
        self.cache.evict(image.id());
    }
}

const fn appearance_from_mode(mode: AppearanceMode) -> ColorScheme {
    match mode {
        AppearanceMode::System => ColorScheme::System,
        AppearanceMode::Light => ColorScheme::Light,
        AppearanceMode::Dark => ColorScheme::Dark,
    }
}

const fn mode_from_appearance(scheme: ColorScheme) -> AppearanceMode {
    match scheme {
        ColorScheme::System => AppearanceMode::System,
        ColorScheme::Light => AppearanceMode::Light,
        ColorScheme::Dark => AppearanceMode::Dark,
    }
}

/// Event kinds offered in the reactive hook creation dropdown.
pub(crate) const HOOK_EVENT_OPTIONS: [(EventKind, &str); 6] = [
    (EventKind::MediaAdded, "media_added"),
    (EventKind::TranscriptMissing, "transcript_missing"),
    (EventKind::TranscriptSaved, "transcript_saved"),
    (EventKind::ClipCreated, "clip_created"),
    (EventKind::SubFound, "sub_found"),
    (EventKind::Trigger, "trigger"),
];

/// Top-level sidebar navigation section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Section {
    QueueActive,
    QueueCompleted,
    QueueFailed,
    LibraryAll,
    LibraryTranscripts,
    Subscriptions,
    Events,
    Tools,
}

impl Section {
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::QueueActive => "Active",
            Self::QueueCompleted => "Completed",
            Self::QueueFailed => "Failed",
            Self::LibraryAll => "All Media",
            Self::LibraryTranscripts => "Transcripts",
            Self::Subscriptions => "Subscriptions",
            Self::Events => "Events",
            Self::Tools => "Tools",
        }
    }

    #[must_use]
    pub(crate) const fn heading(self) -> &'static str {
        match self {
            Self::QueueActive => "Active Queue",
            Self::QueueCompleted => "Completed Jobs",
            Self::QueueFailed => "Failed & Cancelled",
            Self::LibraryAll => "Media Library",
            Self::LibraryTranscripts => "Transcripts",
            Self::Subscriptions => "Subscriptions",
            Self::Events => "Events & Automations",
            Self::Tools => "Tool Health",
        }
    }

    #[must_use]
    pub(crate) const fn nav_key(self) -> &'static str {
        match self {
            Self::QueueActive => "nav-active",
            Self::QueueCompleted => "nav-completed",
            Self::QueueFailed => "nav-failed",
            Self::LibraryAll => "nav-all-media",
            Self::LibraryTranscripts => "nav-transcripts",
            Self::Subscriptions => "nav-subscriptions",
            Self::Events => "nav-events",
            Self::Tools => "nav-tools",
        }
    }
}

/// Video/audio quality options exposed in the top bar dropdown.
pub(crate) const QUALITY_OPTIONS: [(VideoQuality, &str); 6] = [
    (VideoQuality::Best, "Best"),
    (VideoQuality::Uhd4k, "4K"),
    (VideoQuality::Fhd1080p, "1080p"),
    (VideoQuality::Hd720p, "720p"),
    (VideoQuality::Sd480p, "480p"),
    (VideoQuality::AudioOnly, "Audio"),
];

/// Output file format options exposed in the top bar dropdown.
pub(crate) const FORMAT_OPTIONS: [(OutputFormat, &str); 8] = [
    (OutputFormat::Auto, "Auto"),
    (OutputFormat::Mp4, "MP4"),
    (OutputFormat::Mkv, "MKV"),
    (OutputFormat::Webm, "WebM"),
    (OutputFormat::Mp3, "MP3"),
    (OutputFormat::M4a, "M4A"),
    (OutputFormat::Wav, "WAV"),
    (OutputFormat::Flac, "FLAC"),
];

/// Browser session cookie source options exposed in the Tools view.
pub(crate) const COOKIES_OPTIONS: [(BrowserCookies, &str); 6] = [
    (BrowserCookies::None, "No cookies"),
    (BrowserCookies::Brave, "Brave"),
    (BrowserCookies::Chrome, "Chrome"),
    (BrowserCookies::Firefox, "Firefox"),
    (BrowserCookies::Safari, "Safari"),
    (BrowserCookies::Edge, "Edge"),
];

pub(crate) const COOKIE_FILE_LABEL: &str = "cookies.txt file";
pub(crate) const COOKIE_PROFILE_AUTO_LABEL: &str = "Auto (most recent)";

pub(crate) const COOKIE_SOURCE_LABELS: &[&str] = &[
    "No cookies",
    "Brave",
    "Chrome",
    "Firefox",
    "Safari",
    "Edge",
    COOKIE_FILE_LABEL,
];

pub(crate) const COOKIE_POLICY_LABELS: &[&str] = &["Auto (on auth error)", "Always"];

/// Lazily loaded transcript, pre-computed snippet, and clips for a single media item.
#[derive(Debug, Clone)]
pub(crate) struct MediaDetails {
    pub(crate) transcript: Option<TranscriptRecord>,
    pub(crate) transcript_snippet: Option<String>,
    pub(crate) clips: Vec<ClipRecord>,
}

impl MediaDetails {
    #[must_use]
    pub(crate) fn from_parts(transcript: Option<TranscriptRecord>, clips: Vec<ClipRecord>) -> Self {
        let transcript_snippet = transcript.as_ref().map(|tr| {
            let mut chars = tr.plain_text.chars();
            let mut snippet: String = chars.by_ref().take(TRANSCRIPT_SNIPPET_CHARS).collect();
            if chars.next().is_some() {
                snippet.push('…');
            }
            snippet
        });
        Self {
            transcript,
            transcript_snippet,
            clips,
        }
    }
}

/// Aggregated sidebar badge counts computed in a single pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SidebarCounts {
    pub(crate) active_jobs: usize,
    pub(crate) completed_jobs: usize,
    pub(crate) failed_jobs: usize,
    pub(crate) media_count: usize,
    pub(crate) transcript_count: usize,
    pub(crate) subscriptions_count: usize,
    pub(crate) enabled_hooks_count: usize,
}

/// Full desktop UI state.
#[derive(Debug)]
pub(crate) struct AppState {
    pub(crate) section: Section,
    pub(crate) url_input: TextEdit,
    pub(crate) subscription_url_input: TextEdit,
    pub(crate) selected_preset: Preset,
    pub(crate) selected_quality: VideoQuality,
    pub(crate) selected_format: OutputFormat,
    pub(crate) selected_cookies: BrowserCookies,
    pub(crate) cookie_source: CookieSource,
    pub(crate) cookie_policy: CookiePolicy,
    pub(crate) cookie_health: CookieHealthReport,
    pub(crate) selected_transcriber: LocalTranscriber,
    pub(crate) quality_select_open: bool,
    pub(crate) format_select_open: bool,
    pub(crate) cookies_select_open: bool,
    pub(crate) cookie_profile_select_open: bool,
    pub(crate) cookie_policy_select_open: bool,
    pub(crate) transcriber_select_open: bool,
    pub(crate) hook_event_select_open: bool,
    pub(crate) cookie_file_input: TextEdit,
    pub(crate) cookie_file_draft: bool,
    cookie_file_import_pending: bool,
    pub(crate) inspector_open: bool,
    pub(crate) search_query: TextEdit,
    pub(crate) clip_from_input: TextEdit,
    pub(crate) clip_to_input: TextEdit,
    pub(crate) hook_event_kind: EventKind,
    pub(crate) hook_command_input: TextEdit,
    pub(crate) trigger_source_input: TextEdit,
    pub(crate) trigger_detail_input: TextEdit,
    pub(crate) jobs: Vec<JobRecord>,
    pub(crate) media: Vec<MediaRecord>,
    pub(crate) media_meta: HashMap<MediaId, MediaSummaryMeta>,
    pub(crate) media_details: HashMap<MediaId, MediaDetails>,
    pub(crate) missing_media: HashSet<MediaId>,
    pub(crate) missing_job_outputs: HashSet<JobId>,
    last_file_check: Option<Instant>,
    pending_media_details: HashSet<MediaId>,
    pub(crate) subscriptions: Vec<SubscriptionRecord>,
    pub(crate) hooks: Vec<HookRecord>,
    pub(crate) recent_events: Vec<SpoolEvent>,
    pub(crate) tools: Vec<ToolStatus>,
    pub(crate) progress: HashMap<JobId, ProgressEvent>,
    pub(crate) thumbnails: Arc<HashMap<String, Image>>,
    pub(crate) store_counts: Option<(usize, usize)>,
    pub(crate) tools_refreshing: bool,
    pub(crate) yt_dlp_updating: bool,
    pub(crate) subs_polling: bool,
    pub(crate) transcript_show_all: bool,
    media_search_index: HashMap<MediaId, (String, Option<String>)>,
    filtered_job_indices: Vec<usize>,
    filtered_media_indices: Vec<usize>,
    cached_sidebar_counts: SidebarCounts,
    transcript_search_seq: u64,
    last_dispatched_search_query: String,
    transcript_search_hits: HashSet<MediaId>,
    pub(crate) selected_job_id: Option<JobId>,
    pub(crate) selected_media_id: Option<MediaId>,
    pub(crate) selected_subscription_id: Option<SubscriptionId>,
    pub(crate) hovered_job_id: Option<JobId>,
    pub(crate) hovered_media_id: Option<MediaId>,
    pub(crate) hovered_subscription_id: Option<SubscriptionId>,
    pub(crate) expanded_job_id: Option<JobId>,
    pub(crate) expanded_media_id: Option<MediaId>,
    pub(crate) appearance: ColorScheme,
    pub(crate) notice: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) last_snapshot_seq: u64,
    pub(crate) snapshot_now_ms: Option<i64>,
    last_sub_clock_s: Option<f64>,
    backend: Option<BackendHandle<Image>>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            section: Section::QueueActive,
            url_input: TextEdit::default(),
            subscription_url_input: TextEdit::default(),
            selected_preset: Preset::Best,
            selected_quality: VideoQuality::Best,
            selected_format: OutputFormat::Mp4,
            selected_cookies: BrowserCookies::None,
            cookie_source: CookieSource::None,
            cookie_policy: CookiePolicy::Auto,
            cookie_health: CookieHealthReport {
                source: CookieSource::None,
                policy: CookiePolicy::Auto,
                status: CookieAccessState::Disabled,
                ad_hoc_signed: false,
            },
            selected_transcriber: LocalTranscriber::Off,
            quality_select_open: false,
            format_select_open: false,
            cookies_select_open: false,
            cookie_profile_select_open: false,
            cookie_policy_select_open: false,
            transcriber_select_open: false,
            hook_event_select_open: false,
            cookie_file_input: TextEdit::default(),
            cookie_file_draft: false,
            cookie_file_import_pending: false,
            inspector_open: false,
            search_query: TextEdit::default(),
            clip_from_input: TextEdit::default(),
            clip_to_input: TextEdit::default(),
            hook_event_kind: EventKind::MediaAdded,
            hook_command_input: TextEdit::default(),
            trigger_source_input: TextEdit::new("ui"),
            trigger_detail_input: TextEdit::default(),
            jobs: Vec::new(),
            media: Vec::new(),
            media_meta: HashMap::new(),
            media_details: HashMap::new(),
            missing_media: HashSet::new(),
            missing_job_outputs: HashSet::new(),
            last_file_check: None,
            pending_media_details: HashSet::new(),
            subscriptions: Vec::new(),
            hooks: Vec::new(),
            recent_events: Vec::new(),
            tools: Vec::new(),
            progress: HashMap::new(),
            thumbnails: Arc::new(HashMap::new()),
            store_counts: None,
            tools_refreshing: false,
            yt_dlp_updating: false,
            subs_polling: false,
            transcript_show_all: false,
            media_search_index: HashMap::new(),
            filtered_job_indices: Vec::new(),
            filtered_media_indices: Vec::new(),
            cached_sidebar_counts: SidebarCounts::default(),
            transcript_search_seq: 0,
            last_dispatched_search_query: String::new(),
            transcript_search_hits: HashSet::new(),
            selected_job_id: None,
            selected_media_id: None,
            selected_subscription_id: None,
            hovered_job_id: None,
            hovered_media_id: None,
            hovered_subscription_id: None,
            expanded_job_id: None,
            expanded_media_id: None,
            appearance: ColorScheme::System,
            notice: None,
            error: None,
            last_snapshot_seq: 0,
            snapshot_now_ms: None,
            last_sub_clock_s: None,
            backend: None,
        }
    }
}

impl AppState {
    /// Creates live desktop state connected to the background worker thread and Unix socket.
    #[must_use]
    pub(crate) fn new_live() -> Self {
        Self {
            backend: Some(BackendHandle::spawn(
                RuneThumbDecoder::new,
                Arc::new(|msg| eprintln!("{msg}")),
            )),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn set_backend_for_test(&mut self, backend: BackendHandle<Image>) {
        self.backend = Some(backend);
    }

    /// Installs the UI waker so background progress and state updates trigger immediate redraws.
    pub(crate) fn set_waker(&self, waker: rune::Waker) {
        if let Some(backend) = &self.backend {
            backend.set_waker(waker);
        }
    }

    /// Applies a single backend event (separated for unit testing).
    /// Returns `true` when visible UI state changed and a repaint is warranted.
    pub(crate) fn apply_backend_event(
        &mut self,
        event: BackendEvent<Image>,
        tx: Option<&mut rune::Tx>,
    ) -> bool {
        match event {
            BackendEvent::SettingsLoaded(settings) => {
                self.cookie_source = settings.cookie_source;
                self.selected_cookies = settings
                    .cookies
                    .unwrap_or_else(|| self.cookie_source.browser());
                self.cookie_policy = settings.cookie_policy;
                self.cookie_health = settings.cookie_health;
                if let CookieSource::File { ref path } = self.cookie_source {
                    self.cookie_file_draft = false;
                    if self.cookie_file_input.text.is_empty() {
                        self.cookie_file_input = TextEdit::new(path);
                    }
                }
                if let Some(quality) = settings.quality {
                    self.selected_quality = quality;
                }
                if let Some(format) = settings.format {
                    self.selected_format = format;
                }
                if let Some(appearance) = settings.appearance {
                    self.appearance = appearance_from_mode(appearance);
                }
                if let Some(transcriber) = settings.transcriber {
                    self.selected_transcriber = transcriber;
                }
                self.sync_preset();
                true
            }
            BackendEvent::CookieHealth(report) => {
                let source_changed = self.cookie_source != report.source;
                let health_changed = self.cookie_health != report;
                let policy_changed = self.cookie_policy != report.policy;
                let browser_changed = self.selected_cookies != report.source.browser();
                let draft_was_active = self.cookie_file_draft;
                let import_pending = self.cookie_file_import_pending;

                self.cookie_source = report.source.clone();
                self.cookie_policy = report.policy;
                self.selected_cookies = report.source.browser();
                self.cookie_health = report;

                let mut input_changed = false;
                match &self.cookie_source {
                    CookieSource::File { path } => {
                        self.cookie_file_draft = false;
                        if self.cookie_health.status.is_ready()
                            && (import_pending || source_changed)
                        {
                            let managed = if let CookieAccessState::FileReady {
                                path: ready_path,
                                ..
                            } = &self.cookie_health.status
                            {
                                ready_path.as_str()
                            } else {
                                path.as_str()
                            };
                            if self.cookie_file_input.text != managed {
                                self.cookie_file_input = TextEdit::new(managed);
                                input_changed = true;
                            }
                        }
                        if import_pending {
                            self.cookie_file_import_pending = false;
                        }
                    }
                    CookieSource::Browser { .. } => {
                        self.cookie_file_draft = false;
                        self.cookie_file_import_pending = false;
                    }
                    CookieSource::None => {
                        if !self.cookie_file_draft && !self.cookie_file_input.text.is_empty() {
                            self.cookie_file_input = TextEdit::default();
                            input_changed = true;
                        }
                        if import_pending {
                            self.cookie_file_import_pending = false;
                        }
                    }
                }

                source_changed
                    || health_changed
                    || policy_changed
                    || browser_changed
                    || draft_was_active != self.cookie_file_draft
                    || input_changed
            }
            BackendEvent::Loaded(snapshot) => {
                if snapshot.seq < self.last_snapshot_seq {
                    return false;
                }
                self.last_snapshot_seq = snapshot.seq;
                self.snapshot_now_ms = Some(snapshot.loaded_at_ms);

                // Track media IDs whose summary metadata changed so cached details refresh.
                let changed_media: Vec<MediaId> = self
                    .media_details
                    .keys()
                    .copied()
                    .filter(|id| self.media_meta.get(id) != snapshot.media_meta.get(id))
                    .collect();

                self.jobs = snapshot.jobs;
                self.media = snapshot.media;
                self.media_meta = snapshot.media_meta;
                self.missing_media = snapshot.missing_media;
                self.missing_job_outputs = snapshot.missing_job_outputs;
                if self.backend.is_some() {
                    self.last_file_check = Some(spool_desktop_backend::now_instant());
                }
                self.store_counts =
                    Some((snapshot.total_media_count, snapshot.total_transcript_count));
                self.subscriptions = snapshot.subscriptions;
                self.hooks = snapshot.hooks;
                self.recent_events = snapshot.recent_events;
                self.thumbnails = snapshot.thumbnails;
                if !snapshot.tools.is_empty() {
                    self.tools = snapshot.tools;
                }
                self.rebuild_media_search_index();
                self.rebuild_job_filter();
                self.rebuild_sidebar_counts();

                // Prune progress for any job that is no longer in-flight or was removed.
                let in_flight: HashSet<JobId> = self
                    .jobs
                    .iter()
                    .filter(|job| is_in_flight_job(job.state))
                    .map(|job| job.id)
                    .collect();
                self.progress.retain(|job_id, _| in_flight.contains(job_id));

                // Prune stale IDs across hover, expansion, and lazy detail caches.
                let job_ids: HashSet<JobId> = self.jobs.iter().map(|j| j.id).collect();
                if self
                    .expanded_job_id
                    .is_some_and(|id| !job_ids.contains(&id))
                {
                    self.expanded_job_id = None;
                }
                if self.hovered_job_id.is_some_and(|id| !job_ids.contains(&id)) {
                    self.hovered_job_id = None;
                }

                let media_ids: HashSet<MediaId> = self.media.iter().map(|m| m.id).collect();
                if self
                    .expanded_media_id
                    .is_some_and(|id| !media_ids.contains(&id))
                {
                    self.expanded_media_id = None;
                }
                if self
                    .hovered_media_id
                    .is_some_and(|id| !media_ids.contains(&id))
                {
                    self.hovered_media_id = None;
                }
                self.media_details.retain(|id, _| media_ids.contains(id));
                self.pending_media_details
                    .retain(|id| media_ids.contains(id));
                for id in changed_media {
                    self.media_details.remove(&id);
                    self.pending_media_details.remove(&id);
                }

                let sub_ids: HashSet<SubscriptionId> =
                    self.subscriptions.iter().map(|s| s.id).collect();
                if self
                    .hovered_subscription_id
                    .is_some_and(|id| !sub_ids.contains(&id))
                {
                    self.hovered_subscription_id = None;
                }

                self.ensure_selection();
                if let Some(expanded_id) = self.expanded_media_id {
                    self.request_media_details_if_missing(expanded_id);
                }
                true
            }
            BackendEvent::JobsUpdated(jobs) => {
                if self.jobs == jobs {
                    return false;
                }
                self.jobs = jobs;
                let in_flight: HashSet<JobId> = self
                    .jobs
                    .iter()
                    .filter(|job| is_in_flight_job(job.state))
                    .map(|job| job.id)
                    .collect();
                self.progress.retain(|job_id, _| in_flight.contains(job_id));

                let job_ids: HashSet<JobId> = self.jobs.iter().map(|j| j.id).collect();
                if self
                    .expanded_job_id
                    .is_some_and(|id| !job_ids.contains(&id))
                {
                    self.expanded_job_id = None;
                }
                if self.hovered_job_id.is_some_and(|id| !job_ids.contains(&id)) {
                    self.hovered_job_id = None;
                }

                self.rebuild_job_filter();
                self.rebuild_sidebar_counts();
                self.ensure_selection();
                true
            }
            BackendEvent::JobUpdated(updated) => {
                let job_id = updated.id;
                let in_flight = is_in_flight_job(updated.state);
                if let Some(existing) = self.jobs.iter_mut().find(|j| j.id == job_id) {
                    if *existing == updated {
                        return false;
                    }
                    *existing = updated;
                } else {
                    self.jobs.insert(0, updated);
                }
                if !in_flight {
                    self.progress.remove(&job_id);
                }
                self.rebuild_job_filter();
                self.rebuild_sidebar_counts();
                self.ensure_selection();
                true
            }
            BackendEvent::SubscriptionsUpdated(subs) => {
                let minute_changed = if self.backend.is_some() {
                    let prev_min = self.snapshot_now_ms.map(|ms| ms / 60_000);
                    let now = spool_desktop_backend::now_ms();
                    self.snapshot_now_ms = Some(now);
                    prev_min != Some(now / 60_000)
                } else {
                    false
                };
                let subs_changed = self.subscriptions != subs;
                if !subs_changed && !minute_changed {
                    return false;
                }
                if subs_changed {
                    self.subscriptions = subs;
                    let sub_ids: HashSet<SubscriptionId> =
                        self.subscriptions.iter().map(|s| s.id).collect();
                    if self
                        .hovered_subscription_id
                        .is_some_and(|id| !sub_ids.contains(&id))
                    {
                        self.hovered_subscription_id = None;
                    }
                    self.rebuild_sidebar_counts();
                    self.ensure_selection();
                }
                true
            }
            BackendEvent::HooksUpdated(hooks) => {
                if self.hooks == hooks {
                    return false;
                }
                self.hooks = hooks;
                self.rebuild_sidebar_counts();
                true
            }
            BackendEvent::EventsUpdated(events) => {
                if self.recent_events == events {
                    return false;
                }
                self.recent_events = events;
                true
            }
            BackendEvent::FileStatusChanged { path, exists } => {
                let mut changed = false;
                for item in &self.media {
                    if item.file_path == path {
                        if exists {
                            changed |= self.missing_media.remove(&item.id);
                        } else {
                            changed |= self.missing_media.insert(item.id);
                        }
                    }
                }
                for job in &self.jobs {
                    if job.output_path.as_deref() == Some(path.as_str()) {
                        if exists {
                            changed |= self.missing_job_outputs.remove(&job.id);
                        } else {
                            changed |= self.missing_job_outputs.insert(job.id);
                        }
                    }
                }
                changed
            }
            BackendEvent::FileExistenceChecked {
                missing_media,
                missing_job_outputs,
            } => {
                let changed = self.missing_media != missing_media
                    || self.missing_job_outputs != missing_job_outputs;
                self.missing_media = missing_media;
                self.missing_job_outputs = missing_job_outputs;
                changed
            }
            BackendEvent::MediaDetailsLoaded {
                media_id,
                transcript,
                clips,
            } => {
                self.pending_media_details.remove(&media_id);
                if self.media.iter().any(|item| item.id == media_id) {
                    self.media_details
                        .insert(media_id, MediaDetails::from_parts(transcript, clips));
                    if self.backend.is_none() {
                        self.rebuild_media_filter();
                    }
                    return true;
                }
                false
            }
            BackendEvent::TranscriptSearchHits { seq, media_ids } => {
                if seq < self.transcript_search_seq {
                    return false;
                }
                if self.transcript_search_hits == media_ids {
                    return false;
                }
                self.transcript_search_hits = media_ids;
                self.ensure_selection();
                true
            }
            BackendEvent::ClipboardCopy { text, notice } => {
                if let Some(tx) = tx {
                    tx.copy(&text);
                }
                self.notice = Some(notice);
                true
            }
            BackendEvent::ToolsRefreshStarted => {
                let changed = !self.tools_refreshing;
                self.tools_refreshing = true;
                changed
            }
            BackendEvent::ToolsRefreshFinished => {
                let changed = self.tools_refreshing;
                self.tools_refreshing = false;
                changed
            }
            BackendEvent::YtDlpUpdateStarted => {
                let changed = !self.yt_dlp_updating;
                self.yt_dlp_updating = true;
                changed
            }
            BackendEvent::YtDlpUpdateFinished => {
                let changed = self.yt_dlp_updating;
                self.yt_dlp_updating = false;
                changed
            }
            BackendEvent::SubsPollStarted => {
                let changed = !self.subs_polling;
                self.subs_polling = true;
                changed
            }
            BackendEvent::SubsPollFinished => {
                let changed = self.subs_polling;
                self.subs_polling = false;
                changed
            }
            BackendEvent::ToolsUpdated(tools) => {
                if self.tools == tools {
                    return false;
                }
                self.tools = tools;
                true
            }
            BackendEvent::Progress(ev) => {
                // Ignore trailing progress events for paused or terminal jobs.
                if self
                    .jobs
                    .iter()
                    .find(|job| job.id == ev.job_id)
                    .is_some_and(|job| !is_in_flight_job(job.state))
                {
                    return false;
                }
                if self.progress.get(&ev.job_id) == Some(&ev) {
                    return false;
                }
                self.progress.insert(ev.job_id, ev);
                true
            }
            BackendEvent::Notice(msg) => {
                let changed = self.notice.as_deref() != Some(msg.as_str());
                self.notice = Some(msg);
                changed
            }
            BackendEvent::Error(err) => {
                self.cookie_file_import_pending = false;
                let changed = self.error.as_deref() != Some(err.as_str()) || self.notice.is_some();
                self.error = Some(err);
                self.notice = None;
                changed
            }
        }
    }

    /// Drains any pending backend events without blocking the UI thread.
    pub(crate) fn poll_backend(&mut self, clock_s: f64, tx: &mut rune::Tx) -> bool {
        let mut events = Vec::new();
        if let Some(backend) = &self.backend {
            while let Some(event) = backend.try_recv() {
                events.push(event);
            }
        }
        let mut dirty = false;
        if self.section == Section::Subscriptions
            && self.backend.is_some()
            && self
                .last_sub_clock_s
                .is_none_or(|prev| clock_s - prev >= 60.0)
        {
            self.last_sub_clock_s = Some(clock_s);
            let prev_min = self.snapshot_now_ms.map(|ms| ms / 60_000);
            let now = spool_desktop_backend::now_ms();
            self.snapshot_now_ms = Some(now);
            if prev_min != Some(now / 60_000) {
                dirty = true;
            }
        }
        if events.is_empty() {
            return dirty;
        }
        for event in events {
            dirty |= self.apply_backend_event(event, Some(tx));
        }
        dirty
    }

    fn should_load_media_details(&self, media_id: MediaId) -> bool {
        self.inspector_open || self.expanded_media_id == Some(media_id)
    }

    fn save_setting(&self, key: &str, value: &str) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::SaveSetting {
                key: key.to_owned(),
                value: value.to_owned(),
            });
        }
    }

    fn request_media_details_if_missing(&mut self, media_id: MediaId) {
        if self.media_details.contains_key(&media_id)
            || self.pending_media_details.contains(&media_id)
        {
            return;
        }
        if let Some(backend) = &self.backend {
            self.pending_media_details.insert(media_id);
            backend.send(BackendCommand::LoadMediaDetails(media_id));
        }
    }

    /// Toggles between dark and light appearance and persists the choice.
    pub(crate) fn toggle_theme(&mut self, currently_dark: bool) {
        self.appearance = if currently_dark {
            ColorScheme::Light
        } else {
            ColorScheme::Dark
        };
        let value = mode_from_appearance(self.appearance).as_str();
        self.save_setting(SETTING_APPEARANCE, value);
    }

    /// Switches the active sidebar section, clears transient notices, and scopes selection.
    pub(crate) fn set_section(&mut self, section: Section) {
        self.section = section;
        self.notice = None;
        self.hovered_job_id = None;
        self.hovered_media_id = None;
        self.hovered_subscription_id = None;
        if section == Section::Subscriptions && self.backend.is_some() {
            self.snapshot_now_ms = Some(spool_desktop_backend::now_ms());
            self.last_sub_clock_s = None;
        }
        if section == Section::Events && self.backend.is_some() {
            self.snapshot_now_ms = Some(spool_desktop_backend::now_ms());
        }
        if matches!(
            section,
            Section::LibraryAll | Section::LibraryTranscripts | Section::QueueCompleted
        ) && let Some(backend) = &self.backend
        {
            let now = spool_desktop_backend::now_instant();
            let should_check = self
                .last_file_check
                .is_none_or(|prev| now.saturating_duration_since(prev) >= FILE_CHECK_DEBOUNCE);
            if should_check {
                self.last_file_check = Some(now);
                backend.send(BackendCommand::CheckFilesExist);
            }
        }
        self.close_selects();
        self.rebuild_job_filter();
        self.rebuild_sidebar_counts();
        self.ensure_selection();
    }

    /// Returns `true` when any dropdown select menu is currently open.
    #[must_use]
    pub(crate) const fn any_select_open(&self) -> bool {
        self.quality_select_open
            || self.format_select_open
            || self.cookies_select_open
            || self.cookie_profile_select_open
            || self.cookie_policy_select_open
            || self.transcriber_select_open
            || self.hook_event_select_open
    }

    /// Closes all dropdown select menus.
    pub(crate) const fn close_selects(&mut self) {
        self.quality_select_open = false;
        self.format_select_open = false;
        self.cookies_select_open = false;
        self.cookie_profile_select_open = false;
        self.cookie_policy_select_open = false;
        self.transcriber_select_open = false;
        self.hook_event_select_open = false;
    }

    /// Returns `true` when the saved media file is known to be missing on disk.
    #[must_use]
    pub(crate) fn is_media_missing(&self, id: MediaId) -> bool {
        self.missing_media.contains(&id)
    }

    /// Returns `true` when the completed job's output file is known to be missing on disk.
    #[must_use]
    pub(crate) fn is_job_output_missing(&self, id: JobId) -> bool {
        self.missing_job_outputs.contains(&id)
    }

    /// Re-queues a download for a media item whose local file was moved or deleted.
    pub(crate) fn redownload_media(&mut self, id: MediaId) {
        let Some(url) = self
            .media
            .iter()
            .find(|item| item.id == id)
            .map(|item| item.url.clone())
        else {
            return;
        };
        if let Err(err) = validate_media_url(&url) {
            self.error = Some(format!("Invalid URL: {err}"));
            self.notice = None;
            return;
        }
        self.error = None;
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::Grab {
                url,
                preset: self.selected_preset,
                quality: self.selected_quality,
                output_format: self.selected_format,
            });
            self.set_section(Section::QueueActive);
            self.notice = Some("Re-downloading missing media item...".to_owned());
        } else {
            self.notice = Some("Preview mode: re-download not dispatched.".to_owned());
        }
    }

    /// Toggles the right inspector pane visibility.
    pub(crate) fn toggle_inspector(&mut self) {
        self.inspector_open = !self.inspector_open;
        if self.inspector_open
            && let Some(media_id) = self.selected_media_id
        {
            self.request_media_details_if_missing(media_id);
        }
    }

    /// Toggles inline expansion for a job card.
    pub(crate) fn toggle_job_expanded(&mut self, job_id: JobId) {
        if self.expanded_job_id == Some(job_id) {
            self.expanded_job_id = None;
        } else {
            self.expanded_job_id = Some(job_id);
        }
    }

    /// Selects a media item and lazily loads its details when visible in the inspector or card.
    pub(crate) fn select_media(&mut self, media_id: MediaId) {
        if self.selected_media_id != Some(media_id) {
            self.transcript_show_all = false;
        }
        self.selected_media_id = Some(media_id);
        if self.should_load_media_details(media_id) {
            self.request_media_details_if_missing(media_id);
        }
    }

    /// Toggles inline expansion for a media card and lazily loads its details when opening.
    pub(crate) fn toggle_media_expanded(&mut self, media_id: MediaId) {
        if self.expanded_media_id == Some(media_id) {
            self.expanded_media_id = None;
        } else {
            self.expanded_media_id = Some(media_id);
            self.request_media_details_if_missing(media_id);
        }
    }

    /// Selects a media item, opens the right inspector pane, and ensures details are loaded.
    pub(crate) fn open_inspector_for_media(&mut self, media_id: MediaId) {
        if self.selected_media_id != Some(media_id) {
            self.transcript_show_all = false;
        }
        self.selected_media_id = Some(media_id);
        self.inspector_open = true;
        self.request_media_details_if_missing(media_id);
    }

    /// Copies the transcript for `media_id`, falling back to a backend load if not yet cached.
    pub(crate) fn copy_transcript(&mut self, media_id: MediaId, tx: &mut rune::Tx) {
        if let Some(tr) = self
            .media_details
            .get(&media_id)
            .and_then(|d| d.transcript.as_ref())
        {
            tx.copy(&tr.plain_text);
            self.notice = Some("Transcript copied to clipboard.".to_owned());
        } else if let Some(backend) = &self.backend {
            backend.send(BackendCommand::CopyTranscript(media_id));
        } else {
            self.error = Some("Transcript is not loaded.".to_owned());
        }
    }

    /// Updates cached media filters and dispatches debounced FTS5 transcript search in live mode.
    pub(crate) fn on_search_query_changed(&mut self) {
        self.sync_transcript_search();
        self.ensure_selection();
    }

    fn sync_transcript_search(&mut self) {
        let trimmed = self.search_query.text.trim().to_owned();
        if trimmed == self.last_dispatched_search_query {
            return;
        }
        self.last_dispatched_search_query.clone_from(&trimmed);
        self.transcript_search_seq = self.transcript_search_seq.saturating_add(1);
        if trimmed.is_empty() {
            self.transcript_search_hits.clear();
        }
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::SearchTranscripts {
                seq: self.transcript_search_seq,
                query: trimmed,
            });
        }
    }

    /// Looks up a pre-decoded thumbnail image by path.
    #[must_use]
    pub(crate) fn thumbnail(&self, path: Option<&str>) -> Option<&Image> {
        path.and_then(|p| self.thumbnails.get(p))
    }

    /// Sets the selected quality from index, pairs audio/video formats, syncs preset, and persists.
    pub(crate) fn set_quality_index(&mut self, idx: usize) {
        if let Some((quality, _)) = QUALITY_OPTIONS.get(idx) {
            let prev_format = self.selected_format;
            self.selected_quality = *quality;
            if *quality == VideoQuality::AudioOnly && !self.selected_format.is_audio() {
                self.selected_format = OutputFormat::M4a;
            } else if *quality != VideoQuality::AudioOnly && self.selected_format.is_audio() {
                self.selected_format = OutputFormat::Mp4;
            }
            self.sync_preset();
            self.save_setting(SETTING_QUALITY, self.selected_quality.as_str());
            if self.selected_format != prev_format {
                self.save_setting(SETTING_FORMAT, self.selected_format.as_str());
            }
        }
    }

    /// Sets the selected quality from a dropdown display label.
    pub(crate) fn set_quality_by_label(&mut self, label: &str) {
        if let Some(idx) = QUALITY_OPTIONS.iter().position(|(_, l)| *l == label) {
            self.set_quality_index(idx);
        }
    }

    /// Returns the active index for the top-bar quality control.
    #[must_use]
    pub(crate) fn quality_index(&self) -> usize {
        QUALITY_OPTIONS
            .iter()
            .position(|(quality, _)| *quality == self.selected_quality)
            .unwrap_or(0)
    }

    /// Returns the active display label for the top-bar quality dropdown.
    #[must_use]
    pub(crate) fn quality_label(&self) -> &'static str {
        QUALITY_OPTIONS
            .get(self.quality_index())
            .map_or("Best", |(_, label)| *label)
    }

    /// Sets the selected output format from index, pairs audio/video quality, syncs preset, and persists.
    pub(crate) fn set_format_index(&mut self, idx: usize) {
        if let Some((format, _)) = FORMAT_OPTIONS.get(idx) {
            let prev_quality = self.selected_quality;
            self.selected_format = *format;
            if format.is_audio() {
                self.selected_quality = VideoQuality::AudioOnly;
            } else if self.selected_quality == VideoQuality::AudioOnly {
                self.selected_quality = VideoQuality::Best;
            }
            self.sync_preset();
            self.save_setting(SETTING_FORMAT, self.selected_format.as_str());
            if self.selected_quality != prev_quality {
                self.save_setting(SETTING_QUALITY, self.selected_quality.as_str());
            }
        }
    }

    /// Sets the selected output format from a dropdown display label.
    pub(crate) fn set_format_by_label(&mut self, label: &str) {
        if let Some(idx) = FORMAT_OPTIONS.iter().position(|(_, l)| *l == label) {
            self.set_format_index(idx);
        }
    }

    /// Returns the active index for the top-bar output format control.
    #[must_use]
    pub(crate) fn format_index(&self) -> usize {
        FORMAT_OPTIONS
            .iter()
            .position(|(format, _)| *format == self.selected_format)
            .unwrap_or(0)
    }

    /// Returns the active display label for the top-bar format dropdown.
    #[must_use]
    pub(crate) fn format_label(&self) -> &'static str {
        FORMAT_OPTIONS
            .get(self.format_index())
            .map_or("MP4", |(_, label)| *label)
    }

    /// Sets the selected browser cookie source from index and persists it.
    pub(crate) fn set_cookies_index(&mut self, idx: usize) {
        if let Some((cookies, _)) = COOKIES_OPTIONS.get(idx) {
            self.set_cookie_source_browser(*cookies);
        }
    }

    /// Sets the active cookie source (browser or `cookies.txt file`) from a dropdown label.
    pub(crate) fn set_cookies_by_label(&mut self, label: &str) {
        if label == COOKIE_FILE_LABEL {
            self.select_cookie_file_mode();
            return;
        }
        if let Some(idx) = COOKIES_OPTIONS.iter().position(|(_, l)| *l == label) {
            self.set_cookies_index(idx);
        }
    }

    /// Switches cookie source to a browser (or `None`), clears profile, persists, and re-checks.
    pub(crate) fn set_cookie_source_browser(&mut self, browser: BrowserCookies) {
        self.cookie_file_draft = false;
        self.cookie_file_import_pending = false;
        self.selected_cookies = browser;
        self.cookie_source = CookieSource::from_browser(browser, None);
        self.save_setting(SETTING_COOKIES, browser.as_str());
        self.save_setting(SETTING_COOKIE_PROFILE, "");
        self.check_cookie_access();
    }

    /// Switches cookie source to Netscape `cookies.txt` draft mode and disables any active browser.
    pub(crate) fn select_cookie_file_mode(&mut self) {
        if matches!(self.cookie_source, CookieSource::File { .. }) {
            return;
        }
        self.cookie_file_draft = true;
        self.selected_cookies = BrowserCookies::None;
        self.cookie_source = CookieSource::None;
        self.cookie_health = CookieHealthReport {
            source: CookieSource::None,
            policy: self.cookie_policy,
            status: CookieAccessState::Disabled,
            ad_hoc_signed: self.cookie_health.ad_hoc_signed,
        };
        self.save_setting(SETTING_COOKIES, "none");
        self.save_setting(SETTING_COOKIE_PROFILE, "");
    }

    /// Sets the selected browser profile from a dropdown label, persists it, and re-checks.
    pub(crate) fn set_cookie_profile_by_label(&mut self, label: &str) {
        let CookieSource::Browser { browser, .. } = self.cookie_source else {
            return;
        };
        let profile = if label == COOKIE_PROFILE_AUTO_LABEL {
            None
        } else if let CookieAccessState::Ready { profiles, .. } = &self.cookie_health.status {
            profiles
                .iter()
                .find(|p| p.label == label || p.id == label)
                .map(|p| p.id.clone())
                .or_else(|| {
                    let trimmed = label.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                })
        } else {
            let trimmed = label.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        self.cookie_source = CookieSource::from_browser(browser, profile.clone());
        self.save_setting(SETTING_COOKIE_PROFILE, profile.as_deref().unwrap_or(""));
        self.check_cookie_access();
    }

    /// Sets the cookie attachment policy (`Auto` or `Always`), persists it, and re-checks.
    pub(crate) fn set_cookie_policy_by_label(&mut self, label: &str) {
        let policy = if label == CookiePolicy::Always.label() {
            CookiePolicy::Always
        } else {
            CookiePolicy::Auto
        };
        self.cookie_policy = policy;
        self.save_setting(SETTING_COOKIE_POLICY, policy.as_str());
        self.check_cookie_access();
    }

    /// Dispatches a preflight cookie accessibility check to the backend.
    pub(crate) fn check_cookie_access(&mut self) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::CheckCookieAccess {
                source: self.cookie_source.clone(),
                policy: self.cookie_policy,
            });
        }
    }

    /// Opens macOS System Settings directly on the Full Disk Access pane.
    pub(crate) fn open_full_disk_access_settings(&mut self) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::OpenFullDiskAccessSettings);
        } else {
            self.notice = Some("Preview mode: Full Disk Access settings not opened.".to_owned());
        }
    }

    /// Reveals `Spool.app` in Finder so the user can drag it directly into macOS Full Disk Access.
    pub(crate) fn reveal_app_bundle(&mut self) {
        let exe = std::env::current_exe().ok();
        let path = resolve_macos_app_bundle_path(exe.as_deref());
        self.reveal_path(path.display().to_string());
    }

    /// Imports the Netscape `cookies.txt` file typed into `cookie_file_input`.
    pub(crate) fn import_cookie_file_from_input(&mut self) {
        let expanded = expand_home_prefix(&self.cookie_file_input.text);
        if expanded.is_empty() {
            self.error = Some("Enter a path to a Netscape cookies.txt file.".to_owned());
            self.notice = None;
            return;
        }
        self.error = None;
        if let Some(backend) = &self.backend {
            self.cookie_file_import_pending = true;
            backend.send(BackendCommand::ImportCookieFile {
                src_path: std::path::PathBuf::from(expanded),
            });
            self.notice = Some("Importing cookie file...".to_owned());
        } else {
            self.notice = Some("Preview mode: cookie file not imported.".to_owned());
        }
    }

    /// Clears the managed `cookies.txt` file and disables cookie auth.
    pub(crate) fn clear_cookie_file(&mut self) {
        self.error = None;
        self.cookie_file_draft = false;
        self.cookie_file_import_pending = false;
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::ClearCookieFile);
        } else {
            self.cookie_file_input = TextEdit::default();
            self.cookie_source = CookieSource::None;
            self.selected_cookies = BrowserCookies::None;
            self.cookie_health = CookieHealthReport {
                source: CookieSource::None,
                policy: self.cookie_policy,
                status: CookieAccessState::Disabled,
                ad_hoc_signed: false,
            };
            self.notice = Some("Preview mode: cleared cookie file.".to_owned());
        }
    }

    /// Navigates to Tools and refreshes cookie access status.
    pub(crate) fn open_cookie_settings(&mut self) {
        self.set_section(Section::Tools);
        self.check_cookie_access();
    }

    /// Returns the active index for the browser cookies dropdown.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn cookies_index(&self) -> usize {
        COOKIES_OPTIONS
            .iter()
            .position(|(cookies, _)| *cookies == self.selected_cookies)
            .unwrap_or(0)
    }

    /// Returns the active display label for the browser cookies dropdown.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn cookies_label(&self) -> &'static str {
        COOKIES_OPTIONS
            .get(self.cookies_index())
            .map_or("No cookies", |(_, label)| *label)
    }

    /// Returns the active display label for the Tools cookie source dropdown.
    #[must_use]
    pub(crate) const fn cookie_source_label(&self) -> &'static str {
        if self.cookie_file_draft {
            return COOKIE_FILE_LABEL;
        }
        match self.cookie_source {
            CookieSource::None => "No cookies",
            CookieSource::Browser { browser, .. } => browser.label(),
            CookieSource::File { .. } => COOKIE_FILE_LABEL,
        }
    }

    /// Returns the active display label for the cookie policy dropdown.
    #[must_use]
    pub(crate) const fn cookie_policy_label(&self) -> &'static str {
        self.cookie_policy.label()
    }

    /// Returns the list of profile dropdown options (`Auto (most recent)` plus discovered profiles).
    #[must_use]
    pub(crate) fn cookie_profile_options(&self) -> Vec<String> {
        let mut options = vec![COOKIE_PROFILE_AUTO_LABEL.to_owned()];
        if let CookieAccessState::Ready { profiles, .. } = &self.cookie_health.status {
            for profile in profiles {
                options.push(profile.label.clone());
            }
        }
        options
    }

    /// Returns the active display label for the browser profile dropdown.
    #[must_use]
    pub(crate) fn cookie_profile_label(&self) -> String {
        let Some(active_id) = self.cookie_source.profile() else {
            return COOKIE_PROFILE_AUTO_LABEL.to_owned();
        };
        if let CookieAccessState::Ready { profiles, .. } = &self.cookie_health.status
            && let Some(found) = profiles
                .iter()
                .find(|p| p.id == active_id || p.label == active_id)
        {
            return found.label.clone();
        }
        active_id.to_owned()
    }

    /// Sets the selected local audio transcriber and persists it.
    pub(crate) fn set_transcriber(&mut self, transcriber: LocalTranscriber) {
        self.selected_transcriber = transcriber;
        self.save_setting(SETTING_TRANSCRIBER, transcriber.as_str());
    }

    /// Sets the selected local audio transcriber from a dropdown display label.
    pub(crate) fn set_transcriber_by_label(&mut self, label: &str) {
        if let Some(choice) = LocalTranscriber::ALL
            .into_iter()
            .find(|t| t.label() == label)
        {
            self.set_transcriber(choice);
        }
    }

    /// Returns the active display label for the local audio transcriber dropdown.
    #[must_use]
    pub(crate) const fn transcriber_label(&self) -> &'static str {
        self.selected_transcriber.label()
    }

    /// Returns the active display label for the hook event kind dropdown.
    #[must_use]
    pub(crate) const fn hook_event_label(&self) -> &'static str {
        self.hook_event_kind.as_str()
    }

    /// Sets the event kind for the new hook inline form from its dropdown label.
    pub(crate) fn set_hook_event_by_label(&mut self, label: &str) {
        if let Some((kind, _)) = HOOK_EVENT_OPTIONS.iter().find(|(_, l)| *l == label) {
            self.hook_event_kind = *kind;
        }
    }

    /// Validates and submits a new reactive hook command from `hook_command_input`.
    pub(crate) fn submit_add_hook(&mut self) {
        let trimmed = self.hook_command_input.text.trim().to_owned();
        if let Err(err) = validate_hook_command(&trimmed) {
            self.error = Some(format!("Invalid hook command: {err}"));
            self.notice = None;
            return;
        }
        self.error = None;
        let name = format!("{} hook", self.hook_event_kind.as_str());
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::AddHook {
                name,
                event_kind: self.hook_event_kind,
                command: trimmed,
            });
            self.hook_command_input = TextEdit::default();
            self.notice = Some("Adding hook...".to_owned());
        } else {
            let hook = HookRecord {
                id: HookId::new(),
                name,
                event_kind: self.hook_event_kind,
                command: trimmed,
                enabled: true,
                last_run_at_ms: None,
                last_status: None,
                last_error: None,
                created_at_ms: 0,
            };
            self.hooks.push(hook);
            self.hook_command_input = TextEdit::default();
            self.rebuild_sidebar_counts();
            self.notice = Some("Preview mode: hook added locally.".to_owned());
        }
    }

    /// Toggles a reactive hook enabled/disabled.
    pub(crate) fn toggle_hook(&mut self, hook_id: HookId) {
        let Some(next) = self
            .hooks
            .iter()
            .find(|h| h.id == hook_id)
            .map(|h| !h.enabled)
        else {
            return;
        };
        if let Some(hook) = self.hooks.iter_mut().find(|h| h.id == hook_id) {
            hook.enabled = next;
        }
        self.rebuild_sidebar_counts();
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::ToggleHook {
                hook_id,
                enabled: next,
            });
        }
    }

    /// Deletes a reactive hook.
    pub(crate) fn delete_hook(&mut self, hook_id: HookId) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::DeleteHook(hook_id));
        } else {
            self.hooks.retain(|h| h.id != hook_id);
            self.rebuild_sidebar_counts();
            self.notice = Some("Preview mode: removed hook.".to_owned());
        }
    }

    /// Runs a single test execution for a reactive hook.
    pub(crate) fn test_hook(&mut self, hook_id: HookId) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::TestHook(hook_id));
            self.notice = Some("Running hook test...".to_owned());
        } else {
            self.notice = Some("Preview mode: hook test not dispatched.".to_owned());
        }
    }

    /// Emits a manual `trigger` event into the durable log and reactive dispatchers.
    pub(crate) fn submit_emit_trigger(&mut self) {
        let source = {
            let trimmed = self.trigger_source_input.text.trim();
            if trimmed.is_empty() {
                "ui".to_owned()
            } else {
                trimmed.to_owned()
            }
        };
        let detail = self.trigger_detail_input.text.trim().to_owned();
        self.error = None;
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::EmitTrigger { source, detail });
            self.trigger_detail_input = TextEdit::default();
            self.notice = Some("Trigger event emitted.".to_owned());
        } else {
            self.notice = Some("Preview mode: trigger not dispatched.".to_owned());
        }
    }

    /// Prunes expired/excess rows from the durable event log.
    pub(crate) fn prune_events(&mut self) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::PruneEvents);
        } else {
            self.notice = Some("Preview mode: events not pruned.".to_owned());
        }
    }

    /// Clears all rows from the durable event log.
    pub(crate) fn clear_events(&mut self) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::ClearEvents);
        } else {
            self.recent_events.clear();
            self.notice = Some("Preview mode: cleared events.".to_owned());
        }
    }

    fn sync_preset(&mut self) {
        self.selected_preset = if self.selected_format.is_audio()
            || self.selected_quality == VideoQuality::AudioOnly
        {
            Preset::Audio
        } else {
            Preset::Best
        };
    }

    /// Validates and submits the current URL input, quality, and output format.
    pub(crate) fn submit_grab(&mut self) {
        let trimmed = self.url_input.text.trim().to_owned();
        if trimmed.is_empty() {
            self.error = Some("Enter a URL to grab.".to_owned());
            self.notice = None;
            return;
        }
        if let Err(err) = validate_media_url(&trimmed) {
            self.error = Some(format!("Invalid URL: {err}"));
            self.notice = None;
            return;
        }
        self.error = None;
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::Grab {
                url: trimmed,
                preset: self.selected_preset,
                quality: self.selected_quality,
                output_format: self.selected_format,
            });
            self.url_input = TextEdit::default();
            self.set_section(Section::QueueActive);
            self.notice = Some("Queued grab.".to_owned());
        } else {
            self.notice = Some("Preview mode: grab not dispatched.".to_owned());
        }
    }

    /// Requests pausing the specified active download, preserving its `.part` file.
    pub(crate) fn pause_job(&mut self, job_id: JobId) {
        if let Some(backend) = &self.backend {
            backend.pause_job(job_id);
        } else {
            self.notice = Some("Preview mode: pause not dispatched.".to_owned());
        }
    }

    /// Requests pausing the currently selected job.
    pub(crate) fn pause_selected_job(&mut self) {
        if let Some(job_id) = self.selected_job_id {
            self.pause_job(job_id);
        }
    }

    /// Requests resuming the specified paused download using its stored options.
    pub(crate) fn resume_job(&mut self, job_id: JobId) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::ResumeJob(job_id));
        } else {
            self.notice = Some("Preview mode: resume not dispatched.".to_owned());
        }
    }

    /// Requests resuming the currently selected paused job.
    pub(crate) fn resume_selected_job(&mut self) {
        if let Some(job_id) = self.selected_job_id {
            self.resume_job(job_id);
        }
    }

    /// Requests cancellation of the specified job.
    pub(crate) fn cancel_job(&mut self, job_id: JobId) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::CancelJob(job_id));
        } else {
            self.notice = Some("Preview mode: cancel not dispatched.".to_owned());
        }
    }

    /// Requests cancellation of the currently selected job.
    pub(crate) fn cancel_selected_job(&mut self) {
        if let Some(job_id) = self.selected_job_id {
            self.cancel_job(job_id);
        }
    }

    /// Requests retrying the specified failed or cancelled job using its stored options.
    pub(crate) fn retry_job(&mut self, job_id: JobId) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::RetryJob(job_id));
        } else {
            self.notice = Some("Preview mode: retry not dispatched.".to_owned());
        }
    }

    /// Requests retrying the currently selected failed or cancelled job.
    pub(crate) fn retry_selected_job(&mut self) {
        if let Some(job_id) = self.selected_job_id {
            self.retry_job(job_id);
        }
    }

    /// Removes a single job row from the queue without deleting media files.
    pub(crate) fn delete_job(&mut self, job_id: JobId) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::DeleteJob(job_id));
        } else {
            self.jobs.retain(|job| job.id != job_id);
            self.progress.remove(&job_id);
            self.rebuild_job_filter();
            self.rebuild_sidebar_counts();
            self.ensure_selection();
            self.notice = Some("Preview mode: removed job from queue.".to_owned());
        }
    }

    /// Removes the currently selected job row from the queue.
    pub(crate) fn delete_selected_job(&mut self) {
        if let Some(job_id) = self.selected_job_id {
            self.delete_job(job_id);
        }
    }

    /// Clears jobs belonging to the current completed or failed queue section.
    pub(crate) fn clear_current_queue_section(&mut self) {
        let states = match self.section {
            Section::QueueCompleted => vec![JobState::Completed],
            Section::QueueFailed => vec![JobState::Failed, JobState::Cancelled],
            Section::QueueActive
            | Section::LibraryAll
            | Section::LibraryTranscripts
            | Section::Subscriptions
            | Section::Events
            | Section::Tools => return,
        };
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::ClearJobs(states));
        } else {
            let before = self.jobs.len();
            let removed_ids: Vec<JobId> = self
                .jobs
                .iter()
                .filter(|job| states.contains(&job.state))
                .map(|job| job.id)
                .collect();
            self.jobs.retain(|job| !states.contains(&job.state));
            for id in removed_ids {
                self.progress.remove(&id);
            }
            let cleared = before.saturating_sub(self.jobs.len());
            self.rebuild_job_filter();
            self.rebuild_sidebar_counts();
            self.ensure_selection();
            let noun = if cleared == 1 { "job" } else { "jobs" };
            self.notice = Some(format!("Preview mode: cleared {cleared} {noun}."));
        }
    }

    /// Deletes a media item from the library store.
    pub(crate) fn delete_media(&mut self, media_id: MediaId) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::DeleteMedia(media_id));
        } else {
            self.media.retain(|item| item.id != media_id);
            self.media_meta.remove(&media_id);
            self.media_details.remove(&media_id);
            self.pending_media_details.remove(&media_id);
            self.media_search_index.remove(&media_id);
            self.rebuild_sidebar_counts();
            self.ensure_selection();
            self.notice = Some("Preview mode: removed item from library.".to_owned());
        }
    }

    /// Requests fetching and indexing subtitles for the specified media item.
    pub(crate) fn fetch_transcript_for(&mut self, media_id: MediaId) {
        self.error = None;
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::FetchTranscript {
                media_id,
                language: "en".to_owned(),
                from_audio: false,
            });
            self.notice = Some("Fetching transcript...".to_owned());
        } else {
            self.notice = Some("Preview mode: transcript fetch not dispatched.".to_owned());
        }
    }

    /// Requests local audio transcription for the specified media item using the configured engine.
    pub(crate) fn transcribe_audio_for(&mut self, media_id: MediaId) {
        if self.selected_transcriber == LocalTranscriber::Off {
            self.error = Some("Enable a local transcriber in Tools first.".to_owned());
            self.notice = None;
            return;
        }
        self.error = None;
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::FetchTranscript {
                media_id,
                language: "en".to_owned(),
                from_audio: true,
            });
            self.notice = Some("Transcribing local audio...".to_owned());
        } else {
            self.notice = Some("Preview mode: local transcription not dispatched.".to_owned());
        }
    }

    /// Requests local audio transcription for the currently selected media item.
    pub(crate) fn transcribe_selected_audio(&mut self) {
        if let Some(media_id) = self.selected_media_id {
            self.transcribe_audio_for(media_id);
        }
    }

    /// Validates and adds a new channel or playlist subscription from `subscription_url_input`.
    pub(crate) fn submit_add_subscription(&mut self) {
        let trimmed = self.subscription_url_input.text.trim().to_owned();
        if trimmed.is_empty() {
            self.error = Some("Enter a channel or playlist URL to follow.".to_owned());
            self.notice = None;
            return;
        }
        if let Err(err) = validate_media_url(&trimmed) {
            self.error = Some(format!("Invalid subscription URL: {err}"));
            self.notice = None;
            return;
        }
        self.error = None;
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::AddSubscription {
                url: trimmed,
                preset: self.selected_preset,
            });
            self.subscription_url_input = TextEdit::default();
            self.notice = Some("Adding subscription...".to_owned());
        } else {
            self.notice = Some("Preview mode: subscription not dispatched.".to_owned());
        }
    }

    /// Removes a subscription from the store.
    pub(crate) fn delete_subscription(&mut self, id: SubscriptionId) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::DeleteSubscription(id));
        } else {
            self.subscriptions.retain(|sub| sub.id != id);
            self.rebuild_sidebar_counts();
            self.ensure_selection();
            self.notice = Some("Preview mode: removed subscription.".to_owned());
        }
    }

    /// Polls all subscriptions for new entries, optionally queueing them for download.
    pub(crate) fn poll_subscriptions(&mut self, grab: bool) {
        if self.subs_polling {
            self.notice = Some("Subscription poll is already running.".to_owned());
            return;
        }
        self.error = None;
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::PollSubscriptions { grab });
            let msg = if grab {
                "Polling subscriptions and queueing new items..."
            } else {
                "Polling subscriptions..."
            };
            self.notice = Some(msg.to_owned());
        } else {
            self.notice = Some("Preview mode: poll not dispatched.".to_owned());
        }
    }

    /// Requests fetching and indexing subtitles for the currently selected media item.
    pub(crate) fn fetch_selected_transcript(&mut self) {
        if let Some(media_id) = self.selected_media_id {
            self.fetch_transcript_for(media_id);
        }
    }

    /// Populates the clip start and end inputs from a selected chapter.
    pub(crate) fn select_chapter_for_clip(
        &mut self,
        start_seconds: u64,
        end_seconds: Option<u64>,
        title: &str,
    ) {
        let format_ts = |secs: u64| {
            let h = secs / 3600;
            let m = (secs % 3600) / 60;
            let s = secs % 60;
            if h > 0 {
                format!("{h}:{m:02}:{s:02}")
            } else {
                format!("{m}:{s:02}")
            }
        };
        let end = end_seconds.or_else(|| self.selected_media().and_then(|m| m.duration_seconds));
        self.clip_from_input = TextEdit::new(format_ts(start_seconds));
        if let Some(e) = end.filter(|e| *e > start_seconds) {
            self.clip_to_input = TextEdit::new(format_ts(e));
        }
        self.error = None;
        self.notice = Some(format!("Clip range filled from chapter \"{title}\"."));
    }

    /// Validates the clip timestamp inputs and dispatches clipping for the selected media item.
    pub(crate) fn submit_clip_selected(&mut self) {
        let Some(media_id) = self.selected_media_id else {
            return;
        };
        let from = self.clip_from_input.text.trim().to_owned();
        let to = self.clip_to_input.text.trim().to_owned();
        if from.is_empty() || to.is_empty() {
            self.error = Some("Enter both start and end timestamps to clip.".to_owned());
            self.notice = None;
            return;
        }
        let start_sec = match parse_timestamp_seconds(&from) {
            Ok(s) => s,
            Err(err) => {
                self.error = Some(format!("Invalid start timestamp: {err}"));
                self.notice = None;
                return;
            }
        };
        let end_sec = match parse_timestamp_seconds(&to) {
            Ok(s) => s,
            Err(err) => {
                self.error = Some(format!("Invalid end timestamp: {err}"));
                self.notice = None;
                return;
            }
        };
        let duration = self.selected_media().and_then(|m| m.duration_seconds);
        if let Err(err) = validate_clip_range(start_sec, end_sec, duration) {
            self.error = Some(format!("Invalid clip range: {err}"));
            self.notice = None;
            return;
        }
        self.error = None;
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::CreateClip { media_id, from, to });
            self.clip_from_input = TextEdit::default();
            self.clip_to_input = TextEdit::default();
            self.notice = Some("Creating clip...".to_owned());
        } else {
            self.notice = Some("Preview mode: clip not dispatched.".to_owned());
        }
    }

    /// Reloads the store snapshot and re-probes tools.
    pub(crate) fn refresh_all(&mut self) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::ReloadAll);
            backend.send(BackendCommand::RefreshTools);
            self.notice = Some("Refreshing library and tool status...".to_owned());
        } else {
            self.notice = Some("Preview mode: snapshot already loaded.".to_owned());
        }
    }

    /// Re-runs `ToolDoctor::probe_all()` in the background worker.
    pub(crate) fn refresh_tools(&mut self) {
        if self.tools_refreshing {
            self.notice = Some("Tool probe is already running.".to_owned());
            return;
        }
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::RefreshTools);
            self.notice = Some("Refreshing tool status...".to_owned());
        } else {
            self.notice = Some("Preview mode: tools already loaded.".to_owned());
        }
    }

    /// Runs `yt-dlp --update-to nightly` in the background worker.
    pub(crate) fn update_yt_dlp(&mut self) {
        if self.yt_dlp_updating {
            self.notice = Some("yt-dlp update is already running.".to_owned());
            return;
        }
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::UpdateYtDlp);
            self.notice = Some("Updating yt-dlp...".to_owned());
        } else {
            self.notice = Some("Preview mode: update not dispatched.".to_owned());
        }
    }

    /// Opens the output file of a specific job looked up by `job_id`.
    pub(crate) fn open_job(&mut self, job_id: JobId) {
        if let Some(path) = self
            .jobs
            .iter()
            .find(|j| j.id == job_id)
            .and_then(|j| j.output_path.clone())
        {
            self.open_path(path);
        }
    }

    /// Reveals the output file of a specific job looked up by `job_id`.
    pub(crate) fn reveal_job(&mut self, job_id: JobId) {
        if let Some(path) = self
            .jobs
            .iter()
            .find(|j| j.id == job_id)
            .and_then(|j| j.output_path.clone())
        {
            self.reveal_path(path);
        }
    }

    /// Copies the output path of a specific job looked up by `job_id`.
    pub(crate) fn copy_job_path(&mut self, job_id: JobId, tx: &mut rune::Tx) {
        if let Some(path) = self
            .jobs
            .iter()
            .find(|j| j.id == job_id)
            .and_then(|j| j.output_path.as_deref())
        {
            tx.copy(path);
            self.notice = Some("Path copied to clipboard.".to_owned());
        }
    }

    /// Copies the source URL of a specific job looked up by `job_id`.
    pub(crate) fn copy_job_url(&mut self, job_id: JobId, tx: &mut rune::Tx) {
        if let Some(url) = self
            .jobs
            .iter()
            .find(|j| j.id == job_id)
            .map(|j| j.url.as_str())
        {
            tx.copy(url);
            self.notice = Some("URL copied to clipboard.".to_owned());
        }
    }

    /// Opens the file of a specific media item looked up by `media_id`.
    pub(crate) fn open_media(&mut self, media_id: MediaId) {
        if let Some(path) = self
            .media
            .iter()
            .find(|m| m.id == media_id)
            .map(|m| m.file_path.clone())
        {
            self.open_path(path);
        }
    }

    /// Reveals the file of a specific media item looked up by `media_id`.
    pub(crate) fn reveal_media(&mut self, media_id: MediaId) {
        if let Some(path) = self
            .media
            .iter()
            .find(|m| m.id == media_id)
            .map(|m| m.file_path.clone())
        {
            self.reveal_path(path);
        }
    }

    /// Copies the file path of a specific media item looked up by `media_id`.
    pub(crate) fn copy_media_path(&mut self, media_id: MediaId, tx: &mut rune::Tx) {
        if let Some(path) = self
            .media
            .iter()
            .find(|m| m.id == media_id)
            .map(|m| m.file_path.as_str())
        {
            tx.copy(path);
            self.notice = Some("Path copied to clipboard.".to_owned());
        }
    }

    /// Opens `path` with the OS default application.
    pub(crate) fn open_path(&mut self, path: String) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::OpenPath(path));
        } else {
            self.notice = Some(format!("Preview mode: would open {path}."));
        }
    }

    /// Reveals `path` in Finder (macOS) or the file manager (Linux).
    pub(crate) fn reveal_path(&mut self, path: String) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::RevealPath(path));
        } else {
            self.notice = Some(format!("Preview mode: would reveal {path}."));
        }
    }

    /// Opens the output file of the currently selected job.
    pub(crate) fn open_selected_job(&mut self) {
        if let Some(path) = self.selected_job().and_then(|j| j.output_path.clone()) {
            self.open_path(path);
        }
    }

    /// Reveals the output file of the currently selected job in the file manager.
    pub(crate) fn reveal_selected_job(&mut self) {
        if let Some(path) = self.selected_job().and_then(|j| j.output_path.clone()) {
            self.reveal_path(path);
        }
    }

    /// Opens the file of the currently selected media item.
    pub(crate) fn open_selected_media(&mut self) {
        if let Some(path) = self.selected_media().map(|m| m.file_path.clone()) {
            self.open_path(path);
        }
    }

    /// Reveals the file of the currently selected media item in the file manager.
    pub(crate) fn reveal_selected_media(&mut self) {
        if let Some(path) = self.selected_media().map(|m| m.file_path.clone()) {
            self.reveal_path(path);
        }
    }

    /// Recomputes cached filtered job indices for the active section.
    pub(crate) fn rebuild_job_filter(&mut self) {
        self.filtered_job_indices.clear();
        for (idx, job) in self.jobs.iter().enumerate() {
            let include = match self.section {
                Section::QueueActive => is_active_job(job.state),
                Section::QueueCompleted => job.state == JobState::Completed,
                Section::QueueFailed => {
                    matches!(job.state, JobState::Failed | JobState::Cancelled)
                }
                Section::LibraryAll
                | Section::LibraryTranscripts
                | Section::Subscriptions
                | Section::Events
                | Section::Tools => true,
            };
            if include {
                self.filtered_job_indices.push(idx);
            }
        }
    }

    /// Recomputes cached sidebar badge counts in a single pass.
    pub(crate) fn rebuild_sidebar_counts(&mut self) {
        let (media_count, transcript_count) = self.store_counts.unwrap_or_else(|| {
            let transcripts = self
                .media_meta
                .values()
                .filter(|meta| meta.has_transcript)
                .count();
            (self.media.len(), transcripts)
        });
        let mut counts = SidebarCounts {
            media_count,
            transcript_count,
            subscriptions_count: self.subscriptions.len(),
            enabled_hooks_count: self.hooks.iter().filter(|h| h.enabled).count(),
            ..SidebarCounts::default()
        };
        for job in &self.jobs {
            if is_active_job(job.state) {
                counts.active_jobs += 1;
            } else if job.state == JobState::Completed {
                counts.completed_jobs += 1;
            } else if matches!(job.state, JobState::Failed | JobState::Cancelled) {
                counts.failed_jobs += 1;
            }
        }
        self.cached_sidebar_counts = counts;
    }

    /// Recomputes all derived view caches (job filter, media search index, media filter, sidebar counts).
    pub(crate) fn rebuild_derived_caches(&mut self) {
        self.rebuild_job_filter();
        self.rebuild_media_search_index();
        self.rebuild_media_filter();
        self.rebuild_sidebar_counts();
    }

    /// Returns cached indices into `self.jobs` matching the active queue section (zero allocations).
    #[must_use]
    pub(crate) fn filtered_job_indices(&self) -> &[usize] {
        &self.filtered_job_indices
    }

    /// Returns cached indices into `self.media` matching the active library section and query.
    #[must_use]
    pub(crate) fn filtered_media_indices(&self) -> &[usize] {
        &self.filtered_media_indices
    }

    /// Returns jobs belonging to the active queue section using cached indices.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn filtered_jobs(&self) -> Vec<&JobRecord> {
        self.filtered_job_indices
            .iter()
            .filter_map(|&idx| self.jobs.get(idx))
            .collect()
    }

    pub(crate) fn rebuild_media_search_index(&mut self) {
        self.media_search_index.clear();
        self.media_search_index.reserve(self.media.len());
        for item in &self.media {
            let title_lc = item.title.to_ascii_lowercase();
            let uploader_lc = item.uploader.as_deref().map(str::to_ascii_lowercase);
            self.media_search_index
                .insert(item.id, (title_lc, uploader_lc));
        }
    }

    pub(crate) fn rebuild_media_filter(&mut self) {
        let query_trimmed = self.search_query.text.trim();
        let query_lc = if query_trimmed.is_empty() {
            None
        } else {
            Some(query_trimmed.to_ascii_lowercase())
        };
        let is_live = self.backend.is_some();

        self.filtered_media_indices.clear();
        for (idx, item) in self.media.iter().enumerate() {
            if self.section == Section::LibraryTranscripts
                && !self
                    .media_meta
                    .get(&item.id)
                    .is_some_and(|meta| meta.has_transcript)
            {
                continue;
            }
            let Some(ref q) = query_lc else {
                self.filtered_media_indices.push(idx);
                continue;
            };
            let (in_title, in_uploader) =
                if let Some((title_lc, uploader_lc)) = self.media_search_index.get(&item.id) {
                    (
                        title_lc.contains(q.as_str()),
                        uploader_lc
                            .as_deref()
                            .is_some_and(|u| u.contains(q.as_str())),
                    )
                } else {
                    (
                        item.title.to_ascii_lowercase().contains(q.as_str()),
                        item.uploader
                            .as_deref()
                            .is_some_and(|u| u.to_ascii_lowercase().contains(q.as_str())),
                    )
                };
            let in_transcript = if is_live {
                self.transcript_search_hits.contains(&item.id)
            } else {
                self.transcript_search_hits.contains(&item.id)
                    || self
                        .media_details
                        .get(&item.id)
                        .and_then(|d| d.transcript.as_ref())
                        .is_some_and(|tr| tr.plain_text.to_ascii_lowercase().contains(q.as_str()))
            };
            if in_title || in_uploader || in_transcript {
                self.filtered_media_indices.push(idx);
            }
        }
    }

    /// Returns cached media items matching the active library section and search query.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn filtered_media(&self) -> Vec<&MediaRecord> {
        self.filtered_media_indices
            .iter()
            .filter_map(|&idx| self.media.get(idx))
            .collect()
    }

    /// Returns cached sidebar badge counts (zero scans per frame).
    #[must_use]
    pub(crate) const fn sidebar_counts(&self) -> SidebarCounts {
        self.cached_sidebar_counts
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn count_active_jobs(&self) -> usize {
        self.sidebar_counts().active_jobs
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn count_completed_jobs(&self) -> usize {
        self.sidebar_counts().completed_jobs
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn count_failed_jobs(&self) -> usize {
        self.sidebar_counts().failed_jobs
    }

    #[must_use]
    pub(crate) fn tools_all_healthy(&self) -> bool {
        !self.tools.is_empty() && self.tools.iter().all(|tool| tool.available)
    }

    #[must_use]
    pub(crate) fn selected_job(&self) -> Option<&JobRecord> {
        self.selected_job_id
            .and_then(|id| self.jobs.iter().find(|job| job.id == id))
    }

    #[must_use]
    pub(crate) fn selected_media(&self) -> Option<&MediaRecord> {
        self.selected_media_id
            .and_then(|id| self.media.iter().find(|item| item.id == id))
    }

    /// Moves selection up or down through the currently filtered list.
    pub(crate) fn move_selection(&mut self, down: bool) {
        match self.section {
            Section::QueueActive | Section::QueueCompleted | Section::QueueFailed => {
                let ids: Vec<JobId> = self
                    .filtered_job_indices
                    .iter()
                    .filter_map(|&idx| self.jobs.get(idx).map(|j| j.id))
                    .collect();
                if ids.is_empty() {
                    self.selected_job_id = None;
                    return;
                }
                let next_idx = match self
                    .selected_job_id
                    .and_then(|id| ids.iter().position(|candidate| *candidate == id))
                {
                    Some(idx) if down => (idx + 1).min(ids.len() - 1),
                    Some(idx) => idx.saturating_sub(1),
                    None => 0,
                };
                self.selected_job_id = Some(ids[next_idx]);
            }
            Section::LibraryAll | Section::LibraryTranscripts => {
                let ids: Vec<MediaId> = self
                    .filtered_media_indices
                    .iter()
                    .filter_map(|&idx| self.media.get(idx).map(|m| m.id))
                    .collect();
                if ids.is_empty() {
                    self.selected_media_id = None;
                    return;
                }
                let next_idx = match self
                    .selected_media_id
                    .and_then(|id| ids.iter().position(|candidate| *candidate == id))
                {
                    Some(idx) if down => (idx + 1).min(ids.len() - 1),
                    Some(idx) => idx.saturating_sub(1),
                    None => 0,
                };
                let next_id = ids[next_idx];
                if self.selected_media_id != Some(next_id) {
                    self.transcript_show_all = false;
                }
                self.selected_media_id = Some(next_id);
                if self.should_load_media_details(next_id) {
                    self.request_media_details_if_missing(next_id);
                }
            }
            Section::Subscriptions => {
                let ids: Vec<SubscriptionId> = self.subscriptions.iter().map(|s| s.id).collect();
                if ids.is_empty() {
                    self.selected_subscription_id = None;
                    return;
                }
                let next_idx = match self
                    .selected_subscription_id
                    .and_then(|id| ids.iter().position(|candidate| *candidate == id))
                {
                    Some(idx) if down => (idx + 1).min(ids.len() - 1),
                    Some(idx) => idx.saturating_sub(1),
                    None => 0,
                };
                self.selected_subscription_id = Some(ids[next_idx]);
            }
            Section::Events | Section::Tools => {}
        }
    }

    pub(crate) fn ensure_selection(&mut self) {
        self.rebuild_media_filter();
        match self.section {
            Section::QueueActive | Section::QueueCompleted | Section::QueueFailed => {
                let visible_ids: Vec<JobId> = self
                    .filtered_job_indices
                    .iter()
                    .filter_map(|&idx| self.jobs.get(idx).map(|j| j.id))
                    .collect();
                if !self
                    .selected_job_id
                    .is_some_and(|id| visible_ids.contains(&id))
                {
                    self.selected_job_id = visible_ids.first().copied();
                }
            }
            Section::LibraryAll | Section::LibraryTranscripts => {
                let visible_ids: Vec<MediaId> = self
                    .filtered_media_indices
                    .iter()
                    .filter_map(|&idx| self.media.get(idx).map(|m| m.id))
                    .collect();
                if !self
                    .selected_media_id
                    .is_some_and(|id| visible_ids.contains(&id))
                {
                    self.selected_media_id = visible_ids.first().copied();
                    self.transcript_show_all = false;
                }
                if let Some(id) = self.selected_media_id
                    && self.should_load_media_details(id)
                {
                    self.request_media_details_if_missing(id);
                }
            }
            Section::Subscriptions => {
                let visible_ids: Vec<SubscriptionId> =
                    self.subscriptions.iter().map(|s| s.id).collect();
                if !self
                    .selected_subscription_id
                    .is_some_and(|id| visible_ids.contains(&id))
                {
                    self.selected_subscription_id = visible_ids.first().copied();
                }
            }
            Section::Events | Section::Tools => {}
        }
    }
}

fn expand_home_prefix(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return std::path::Path::new(&home).join(rest).display().to_string();
    }
    trimmed.to_owned()
}

/// Resolves the enclosing `.app` bundle path when running inside a macOS app bundle, falling back
/// to `/Applications/Spool.app`, `~/Applications/Spool.app`, or the current executable path.
#[must_use]
pub(crate) fn resolve_macos_app_bundle_path(
    exe_path: Option<&std::path::Path>,
) -> std::path::PathBuf {
    if let Some(exe) = exe_path {
        for ancestor in exe.ancestors() {
            if ancestor
                .extension()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
            {
                return ancestor.to_path_buf();
            }
        }
    }

    let system_app = std::path::PathBuf::from("/Applications/Spool.app");
    if system_app.exists() {
        return system_app;
    }

    if let Some(home) = std::env::var_os("HOME") {
        let user_app = std::path::Path::new(&home)
            .join("Applications")
            .join("Spool.app");
        if user_app.exists() {
            return user_app;
        }
    }

    exe_path.map_or(system_app, std::path::Path::to_path_buf)
}

#[must_use]
pub(crate) const fn is_active_job(state: JobState) -> bool {
    matches!(
        state,
        JobState::Queued
            | JobState::Probing
            | JobState::Downloading
            | JobState::PostProcessing
            | JobState::Paused
    )
}

#[must_use]
pub(crate) const fn is_in_flight_job(state: JobState) -> bool {
    matches!(
        state,
        JobState::Queued | JobState::Probing | JobState::Downloading | JobState::PostProcessing
    )
}
