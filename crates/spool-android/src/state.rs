//! Application state and user actions for `spool-android`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::Duration;

use rune::{
    Haptic, HapticOutcome, Image, ImpactStrength, Share, SharedContent, TextEdit, Tx, Waker,
};
use spool_core::{parse_timestamp_seconds, validate_clip_range, validate_media_url};
use spool_protocol::{
    ApiClipRequest, ApiCookieStatusResponse, ApiDoctorResponse, ApiGrabRequest,
    ApiMediaDetailResponse, ApiPlaylistGrabRequest, ApiTranscriptHit, Chapter, ClipId, ClipRecord,
    JobId, JobRecord, JobState, MediaId, MediaProbe, MediaRecord, MediaSummaryMeta, OutputFormat,
    Preset, ProgressEvent, VideoQuality,
};

use crate::backend::{
    BackendCommand, BackendEvent, BackendHandle, CookieOpKind, ExportAction, ExportTarget,
    ThumbnailSource,
};
use crate::config::{
    AppearanceMode, DEFAULT_ENDPOINT, EMULATOR_ENDPOINT, LOCAL_PROFILE_ID, MAX_EXPORTED_FILES,
    NOTIFY_REQUEST_ACTION_URL, SandboxConfig, SandboxProfile, clip_stream_url, default_config_path,
    default_export_dir, extract_shared_url, is_audio_path, is_playlist_url, load_config,
    media_open_action_url, media_save_action_url, media_stream_url, mime_for_path,
    normalize_endpoint, normalize_token, notify_ack_action_url, notify_clear_action_url,
    notify_clear_profile_action_url, notify_complete_action_url, notify_progress_action_url,
    notify_reconcile_action_url,
};
use crate::host::{
    HostStatus, OnboardingStage, PendingNotificationAction, default_host_status_path,
    derive_active_termux_stage, derive_onboarding_stage, load_host_status,
};
use crate::player::{InlinePlayer, InlinePlayerTarget, OpenMediaArgs, format_clip_timestamp};
use crate::thumbs::{ThumbnailCache, job_thumb_key, media_thumb_key, remote_thumb_key};

const PROBE_DEBOUNCE_SECS: f64 = 0.45;
const MAX_THUMBNAILS_PER_REFRESH: usize = 24;
const MAX_FAILED_THUMBNAILS: usize = 256;
const MAX_CHAPTER_CACHE_ENTRIES: usize = 32;
const MAX_SAVED_MEDIA_FILES: usize = 64;
const MAX_DISMISSED_CLIPBOARD_URLS: usize = 64;

/// Saved playback position captured when Android moves the app to the background so the native
/// decoder can be released immediately while letting the user resume where they left off.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ResumeBookmark {
    pub(crate) target: InlinePlayerTarget,
    pub(crate) position_secs: f64,
    pub(crate) rate: f32,
}

/// Active bottom navigation tab.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Tab {
    #[default]
    Queue,
    Library,
    Sandbox,
}

/// Library media category filter chip.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum LibraryFilter {
    #[default]
    All,
    Video,
    Audio,
    Transcripts,
    Clips,
}

/// Library sort order chip.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum LibrarySort {
    #[default]
    Newest,
    Largest,
    Longest,
}

/// Choice presented when a pasted URL looks like a playlist.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PlaylistGrabChoice {
    #[default]
    SingleVideo,
    Playlist,
}

/// Live pre-grab metadata probe state inside the Queue Grab card.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum ProbeState {
    #[default]
    Idle,
    Loading {
        url: String,
    },
    Ready(Box<MediaProbe>),
    Failed {
        url: String,
        message: String,
    },
}

#[derive(Debug, Clone)]
struct PendingExportAction {
    action: ExportAction,
    title: String,
    mime: String,
    path: PathBuf,
}

/// Live connectivity state for the configured `spool serve` sandbox.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum ConnectionState {
    #[default]
    Connecting,
    Connected {
        version: String,
        tools_ready: bool,
        active_jobs: usize,
        media_count: usize,
    },
    Offline {
        message: String,
    },
}

/// Root UI state owned by the Rune runtime.
pub(crate) struct AppState {
    pub(crate) tab: Tab,
    pub(crate) config: SandboxConfig,
    pub(crate) endpoint_input: TextEdit,
    pub(crate) token_input: TextEdit,
    pub(crate) profile_name_input: TextEdit,
    pub(crate) editing_profile_id: Option<String>,
    pub(crate) sandbox_switcher_open: bool,
    pub(crate) cookies_input: TextEdit,
    pub(crate) cookies_status: Option<ApiCookieStatusResponse>,
    pub(crate) cookies_busy: bool,
    pub(crate) cookies_error: Option<String>,
    pub(crate) grab_url: TextEdit,
    pub(crate) quality: VideoQuality,
    pub(crate) output_format: OutputFormat,
    pub(crate) search_input: TextEdit,
    pub(crate) clip_from: TextEdit,
    pub(crate) clip_to: TextEdit,
    pub(crate) clip_title: TextEdit,
    pub(crate) connection: ConnectionState,
    pub(crate) doctor: Option<ApiDoctorResponse>,
    pub(crate) jobs: Vec<JobRecord>,
    pub(crate) progress: HashMap<JobId, ProgressEvent>,
    pub(crate) media: Vec<MediaRecord>,
    pub(crate) summaries: HashMap<MediaId, MediaSummaryMeta>,
    pub(crate) transcript_hits: HashMap<MediaId, Vec<ApiTranscriptHit>>,
    pub(crate) library_filter: LibraryFilter,
    pub(crate) library_sort: LibrarySort,
    pub(crate) selected_media_id: Option<MediaId>,
    pub(crate) highlighted_timestamp_ms: Option<u64>,
    pub(crate) selected_transcript_segment: Option<usize>,
    pub(crate) detail_chapters: Vec<Chapter>,
    detail_chapters_probed_for: Option<MediaId>,
    detail_chapters_cache: VecDeque<(MediaId, Vec<Chapter>)>,
    pub(crate) focus_clip_studio: bool,
    pub(crate) transcript_collapsed: bool,
    pub(crate) media_detail: Option<ApiMediaDetailResponse>,
    pub(crate) detail_loading: bool,
    pub(crate) player: InlinePlayer,
    pub(crate) resume_bookmark: Option<ResumeBookmark>,
    pub(crate) grab_busy: bool,
    pub(crate) doctor_busy: bool,
    pub(crate) doctor_update_busy: bool,
    pub(crate) pending_retry_after_update: Option<JobId>,
    pub(crate) transcript_busy: bool,
    pub(crate) clip_busy: bool,
    pub(crate) delete_busy: bool,
    pub(crate) export_busy_target: Option<ExportTarget>,
    pub(crate) confirm_delete_media: Option<MediaId>,
    pub(crate) confirm_delete_clip: Option<ClipId>,
    pub(crate) shutdown_busy: bool,
    pub(crate) host_status: Option<HostStatus>,
    pub(crate) force_onboarding: bool,
    pub(crate) onboarding_dismissed: bool,
    pub(crate) battery_step_skipped: bool,
    pub(crate) dismissed_clipboard_urls: HashSet<String>,
    dismissed_clipboard_order: VecDeque<String>,
    pub(crate) saved_file_names: HashSet<String>,
    saved_file_order: VecDeque<String>,
    pub(crate) probe_state: ProbeState,
    pub(crate) playlist_choice: PlaylistGrabChoice,
    pub(crate) share_quick_grab_url: Option<String>,
    pub(crate) thumbnails: ThumbnailCache,
    pending_thumbnails: HashSet<String>,
    failed_thumbnails: HashSet<String>,
    failed_thumbnail_order: VecDeque<String>,
    exported_paths: HashMap<ExportTarget, PathBuf>,
    exported_path_order: VecDeque<ExportTarget>,
    pending_export_action: Option<PendingExportAction>,
    pub(crate) pending_open_urls: VecDeque<String>,
    notified_job_progress: HashMap<JobId, (u8, String)>,
    previous_job_states: HashMap<JobId, JobState>,
    has_reconciled_notifications_for_generation: bool,
    pub(crate) auto_play_detail_media_id: Option<MediaId>,
    auto_share_detail_media_id: Option<MediaId>,
    cookies_request_seq: u64,
    last_media_save_seq: u64,
    last_clipboard_seq: u64,
    last_app_in_background: bool,
    probe_seq: u64,
    probe_debounce_url: Option<String>,
    probe_debounce_at: Option<f64>,
    last_seen_grab_url: String,
    pub(crate) notice: Option<String>,
    pub(crate) error: Option<String>,
    pending_haptic: Option<Haptic>,
    generation: u64,
    submitted_grab_url: Option<String>,
    waker: Option<Waker>,
    backend: Option<BackendHandle>,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("tab", &self.tab)
            .field("config", &self.config)
            .field("connection", &self.connection)
            .field("selected_media_id", &self.selected_media_id)
            .field("player", &self.player)
            .field("jobs_len", &self.jobs.len())
            .field("media_len", &self.media.len())
            .field("sandbox_switcher_open", &self.sandbox_switcher_open)
            .field("cookies_busy", &self.cookies_busy)
            .field("has_cookies_status", &self.cookies_status.is_some())
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl Default for AppState {
    fn default() -> Self {
        let mut config = SandboxConfig::default();
        config.ensure_profiles();
        let active_name = config.active_profile_name().to_owned();
        Self {
            tab: Tab::Queue,
            endpoint_input: TextEdit::new(&config.endpoint_url),
            token_input: TextEdit::new(""),
            profile_name_input: TextEdit::new(&active_name),
            editing_profile_id: None,
            sandbox_switcher_open: false,
            cookies_input: TextEdit::default().secure(),
            cookies_status: None,
            cookies_busy: false,
            cookies_error: None,
            grab_url: TextEdit::new(""),
            quality: VideoQuality::Best,
            output_format: OutputFormat::Auto,
            search_input: TextEdit::new(""),
            clip_from: TextEdit::new(""),
            clip_to: TextEdit::new(""),
            clip_title: TextEdit::new(""),
            connection: ConnectionState::Connecting,
            doctor: None,
            jobs: Vec::new(),
            progress: HashMap::new(),
            media: Vec::new(),
            summaries: HashMap::new(),
            transcript_hits: HashMap::new(),
            library_filter: LibraryFilter::All,
            library_sort: LibrarySort::Newest,
            selected_media_id: None,
            highlighted_timestamp_ms: None,
            selected_transcript_segment: None,
            detail_chapters: Vec::new(),
            detail_chapters_probed_for: None,
            detail_chapters_cache: VecDeque::new(),
            focus_clip_studio: false,
            transcript_collapsed: false,
            media_detail: None,
            detail_loading: false,
            player: InlinePlayer::default(),
            resume_bookmark: None,
            grab_busy: false,
            doctor_busy: false,
            doctor_update_busy: false,
            pending_retry_after_update: None,
            transcript_busy: false,
            clip_busy: false,
            delete_busy: false,
            export_busy_target: None,
            confirm_delete_media: None,
            confirm_delete_clip: None,
            shutdown_busy: false,
            host_status: None,
            force_onboarding: false,
            onboarding_dismissed: false,
            battery_step_skipped: false,
            dismissed_clipboard_urls: HashSet::new(),
            dismissed_clipboard_order: VecDeque::new(),
            saved_file_names: HashSet::new(),
            saved_file_order: VecDeque::new(),
            probe_state: ProbeState::Idle,
            playlist_choice: PlaylistGrabChoice::SingleVideo,
            share_quick_grab_url: None,
            thumbnails: ThumbnailCache::default(),
            pending_thumbnails: HashSet::new(),
            failed_thumbnails: HashSet::new(),
            failed_thumbnail_order: VecDeque::new(),
            exported_paths: HashMap::new(),
            exported_path_order: VecDeque::new(),
            pending_export_action: None,
            pending_open_urls: VecDeque::new(),
            notified_job_progress: HashMap::new(),
            previous_job_states: HashMap::new(),
            has_reconciled_notifications_for_generation: false,
            auto_play_detail_media_id: None,
            auto_share_detail_media_id: None,
            cookies_request_seq: 0,
            last_media_save_seq: 0,
            last_clipboard_seq: 0,
            last_app_in_background: false,
            probe_seq: 0,
            probe_debounce_url: None,
            probe_debounce_at: None,
            last_seen_grab_url: String::new(),
            notice: None,
            error: None,
            pending_haptic: None,
            config,
            generation: 1,
            submitted_grab_url: None,
            waker: None,
            backend: None,
        }
    }
}

impl AppState {
    /// Creates live state backed by persisted config and the background HTTP worker.
    #[must_use]
    pub(crate) fn new_live() -> Self {
        Self::new_with_all_paths(
            default_config_path(),
            default_export_dir(),
            default_host_status_path(),
        )
    }

    /// Creates live state reading/writing config at `config_path`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_with_config_path(config_path: Option<PathBuf>) -> Self {
        Self::new_with_all_paths(config_path, default_export_dir(), None)
    }

    /// Creates live state with explicit config, export, and `host_status.json` paths.
    #[must_use]
    pub(crate) fn new_with_all_paths(
        config_path: Option<PathBuf>,
        export_dir: Option<PathBuf>,
        host_status_path: Option<PathBuf>,
    ) -> Self {
        let config = config_path.as_deref().map_or_default(load_config);
        let mut state = Self::from_config(config.clone());
        let initial_host = host_status_path.as_deref().and_then(load_host_status);
        if let Some(status) = &initial_host {
            state.last_media_save_seq = status.last_media_save.seq;
            state.last_app_in_background = status.app_in_background;
        }
        match BackendHandle::spawn(
            config,
            config_path,
            export_dir,
            host_status_path,
            state.generation,
        ) {
            Ok(handle) => {
                state.backend = Some(handle);
            }
            Err(err) => {
                state.connection = ConnectionState::Offline {
                    message: err.clone(),
                };
                state.error = Some(err);
            }
        }
        if let Some(status) = initial_host {
            state.apply_host_status(status);
        }
        state
    }

    /// Creates pure UI state (no worker thread) seeded with `config`, suitable for unit tests.
    #[must_use]
    pub(crate) fn from_config(mut config: SandboxConfig) -> Self {
        config.ensure_profiles();
        let endpoint_input = TextEdit::new(&config.endpoint_url);
        let token_input = TextEdit::new(config.bearer_token.as_deref().unwrap_or(""));
        let profile_name_input = TextEdit::new(config.active_profile_name());
        Self {
            config,
            endpoint_input,
            token_input,
            profile_name_input,
            ..Self::default()
        }
    }

    pub(crate) fn set_waker(&mut self, waker: Waker) {
        self.player.set_waker(waker.clone());
        self.waker = Some(waker.clone());
        if let Some(backend) = &self.backend {
            backend.set_waker(waker);
        }
    }

    #[must_use]
    pub(crate) fn active_profile_id(&self) -> &str {
        &self.config.active_profile_id
    }

    #[must_use]
    fn is_in_background(&self) -> bool {
        self.host_status
            .as_ref()
            .is_some_and(|h| h.app_in_background)
    }

    /// Returns `true` when the app should gate behind the staged local setup wizard.
    #[must_use]
    pub(crate) fn should_show_onboarding(&self) -> bool {
        if self.force_onboarding {
            return true;
        }
        if self.onboarding_dismissed {
            return false;
        }
        self.host_status.is_some()
            && self.is_default_endpoint()
            && !self.config.local_setup_completed
            && !matches!(
                self.connection,
                ConnectionState::Connected {
                    tools_ready: true,
                    ..
                }
            )
    }

    /// Returns the active onboarding stage for the staged setup wizard.
    #[must_use]
    pub(crate) fn onboarding_stage(&self) -> OnboardingStage {
        let Some(host) = &self.host_status else {
            return if self.force_onboarding {
                OnboardingStage::InstallTermux
            } else {
                OnboardingStage::Complete
            };
        };
        if self.force_onboarding {
            return derive_active_termux_stage(host, &self.config, self.battery_step_skipped);
        }
        derive_onboarding_stage(
            host,
            &self.config,
            &self.connection,
            self.battery_step_skipped,
        )
    }

    pub(crate) fn open_setup_guide(&mut self) {
        self.force_onboarding = true;
        self.onboarding_dismissed = false;
        self.error = None;
        self.notice = None;
    }

    pub(crate) const fn close_setup_guide(&mut self) {
        self.force_onboarding = false;
        self.onboarding_dismissed = true;
    }

    pub(crate) const fn skip_battery_step(&mut self) {
        self.battery_step_skipped = true;
    }

    pub(crate) fn enable_manual_termux_mode(&mut self) {
        self.config.manual_termux_mode = true;
        self.notice = Some("Manual Termux mode enabled.".to_owned());
        self.persist_config();
    }

    pub(crate) fn disable_manual_termux_mode(&mut self) {
        self.config.manual_termux_mode = false;
        self.notice = Some("Switched to automatic GitHub / F-Droid Termux mode.".to_owned());
        self.persist_config();
    }

    pub(crate) fn switch_to_remote_setup(&mut self) {
        self.onboarding_dismissed = true;
        self.force_onboarding = false;
        self.tab = Tab::Sandbox;
        self.leave_library_detail();
        self.error = None;
        self.notice = None;
    }

    /// Returns `true` when the configured endpoint targets this device's loopback interface.
    #[must_use]
    pub(crate) fn is_local_endpoint(&self) -> bool {
        if self.is_default_endpoint() {
            return true;
        }
        let Ok(parsed) = url::Url::parse(&self.config.endpoint_url) else {
            return false;
        };
        parsed.host_str().is_some_and(|host| {
            host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]"
        })
    }

    pub(crate) fn shutdown_sandbox(&mut self) {
        if self.shutdown_busy || !self.is_local_endpoint() {
            return;
        }
        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.error = None;
        self.notice = Some("Stopping local sandbox...".to_owned());
        self.shutdown_busy = true;
        backend.send(BackendCommand::ShutdownSandbox);
    }

    fn is_default_endpoint(&self) -> bool {
        self.config.endpoint_url == DEFAULT_ENDPOINT
    }

    fn persist_config(&self) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::SaveConfig(self.config.clone()));
        }
    }

    fn mark_local_setup_completed(&mut self) {
        if self.is_default_endpoint() && !self.config.local_setup_completed {
            self.config.local_setup_completed = true;
            self.persist_config();
        }
    }

    const fn queue_haptic(&mut self, haptic: Haptic) {
        self.pending_haptic = Some(haptic);
    }

    pub(crate) fn set_tab(&mut self, tab: Tab) {
        if tab != self.tab {
            self.queue_haptic(Haptic::Selection);
        }
        self.sandbox_switcher_open = false;
        let entering_library = matches!(tab, Tab::Library) && !matches!(self.tab, Tab::Library);
        let entering_sandbox = matches!(tab, Tab::Sandbox) && !matches!(self.tab, Tab::Sandbox);
        self.tab = tab;
        if !matches!(tab, Tab::Library) {
            self.leave_library_detail();
        } else if entering_library && matches!(self.connection, ConnectionState::Connected { .. }) {
            self.refresh_library();
        }
        if entering_sandbox && matches!(self.connection, ConnectionState::Connected { .. }) {
            self.refresh_cookies_silent();
        }
    }

    pub(crate) const fn toggle_sandbox_switcher(&mut self) {
        self.queue_haptic(Haptic::Selection);
        self.sandbox_switcher_open = !self.sandbox_switcher_open;
    }

    pub(crate) fn set_quality(&mut self, quality: VideoQuality) {
        self.quality = quality;
        if quality == VideoQuality::AudioOnly && !self.output_format.is_audio() {
            self.output_format = OutputFormat::M4a;
        } else if quality != VideoQuality::AudioOnly && self.output_format.is_audio() {
            self.output_format = OutputFormat::Auto;
        }
    }

    pub(crate) fn set_output_format(&mut self, format: OutputFormat) {
        self.output_format = format;
        if format.is_audio() && self.quality != VideoQuality::AudioOnly {
            self.quality = VideoQuality::AudioOnly;
        } else if !format.is_audio() && self.quality == VideoQuality::AudioOnly {
            self.quality = VideoQuality::Best;
        }
    }

    /// Switches to the Queue tab with the extracted URL prefilled from an Android Share Sheet.
    pub(crate) fn handle_shared_content(&mut self, content: &SharedContent) {
        let candidate = content
            .text
            .as_deref()
            .and_then(extract_shared_url)
            .or_else(|| content.subject.as_deref().and_then(extract_shared_url));
        let Some(url) = candidate else {
            self.tab = Tab::Queue;
            self.leave_library_detail();
            self.error = Some("No http:// or https:// URL found in shared text.".to_owned());
            self.notice = None;
            return;
        };
        self.prefill_shared_url(&url);
    }

    /// Handles an incoming `ACTION_VIEW` deep link URL.
    pub(crate) fn handle_open_url(&mut self, raw_url: &str) {
        if let Some(url) = extract_shared_url(raw_url) {
            self.prefill_shared_url(&url);
        }
    }

    pub(crate) fn toggle_auto_grab_on_share(&mut self) {
        self.queue_haptic(Haptic::Selection);
        self.config.auto_grab_on_share = !self.config.auto_grab_on_share;
        self.persist_config();
    }

    pub(crate) fn toggle_auto_transcribe_on_grab(&mut self) {
        self.queue_haptic(Haptic::Selection);
        self.config.auto_transcribe_on_grab = !self.config.auto_transcribe_on_grab;
        self.persist_config();
    }

    /// Returns a validated copied URL from the host clipboard when it should be offered as a
    /// one-tap suggestion pill.
    #[must_use]
    pub(crate) fn clipboard_suggestion(&self) -> Option<&str> {
        let raw = self.host_status.as_ref()?.clipboard_url.as_deref()?.trim();
        if raw.is_empty()
            || raw == self.grab_url.text.trim()
            || self.dismissed_clipboard_urls.contains(raw)
        {
            return None;
        }
        validate_media_url(raw).ok()?;
        Some(raw)
    }

    /// Fills `grab_url` from the smart clipboard pill and triggers an immediate pre-grab probe.
    pub(crate) fn accept_clipboard_suggestion(&mut self) {
        let Some(url) = self.clipboard_suggestion().map(str::to_owned) else {
            return;
        };
        self.queue_haptic(Haptic::Selection);
        self.grab_url = TextEdit::new(&url);
        self.last_seen_grab_url = url.clone();
        self.playlist_choice = PlaylistGrabChoice::SingleVideo;
        self.share_quick_grab_url = None;
        self.error = None;
        self.notice = Some("Copied link filled.".to_owned());
        self.probe_url_now(&url);
    }

    /// Permanently dismisses the currently offered clipboard URL for this session.
    pub(crate) fn dismiss_clipboard_suggestion(&mut self) {
        if let Some(url) = self.clipboard_suggestion().map(str::to_owned) {
            if self.dismissed_clipboard_urls.contains(&url) {
                return;
            }
            while self.dismissed_clipboard_urls.len() >= MAX_DISMISSED_CLIPBOARD_URLS {
                let Some(oldest) = self.dismissed_clipboard_order.pop_front() else {
                    break;
                };
                self.dismissed_clipboard_urls.remove(&oldest);
            }
            self.dismissed_clipboard_order.push_back(url.clone());
            self.dismissed_clipboard_urls.insert(url);
        }
    }

    pub(crate) const fn set_playlist_choice(&mut self, choice: PlaylistGrabChoice) {
        self.playlist_choice = choice;
    }

    pub(crate) fn quick_grab(&mut self, quality: VideoQuality, output_format: OutputFormat) {
        self.quality = quality;
        self.output_format = output_format;
        self.share_quick_grab_url = None;
        self.submit_grab();
    }

    /// Looks up a cached decoded thumbnail image without mutating LRU recency order.
    #[must_use]
    pub(crate) fn media_thumbnail(&self, id: MediaId) -> Option<&Image> {
        self.thumbnails.peek(&media_thumb_key(id))
    }

    /// Looks up a cached decoded thumbnail image for a queue job.
    #[must_use]
    pub(crate) fn job_thumbnail(&self, id: JobId) -> Option<&Image> {
        self.thumbnails.peek(&job_thumb_key(id))
    }

    /// Looks up a cached decoded thumbnail image for a remote probe preview URL.
    #[must_use]
    pub(crate) fn remote_thumbnail(&self, url: &str) -> Option<&Image> {
        self.thumbnails.peek(&remote_thumb_key(url))
    }

    pub(crate) fn set_library_filter(&mut self, filter: LibraryFilter) {
        if self.library_filter != filter {
            self.queue_haptic(Haptic::Selection);
            self.library_filter = filter;
        }
    }

    pub(crate) fn set_library_sort(&mut self, sort: LibrarySort) {
        if self.library_sort != sort {
            self.queue_haptic(Haptic::Selection);
            self.library_sort = sort;
        }
    }

    /// Returns total storage used in bytes across currently loaded library items.
    #[must_use]
    pub(crate) fn total_library_bytes(&self) -> u64 {
        self.media
            .iter()
            .fold(0u64, |acc, m| acc.saturating_add(m.size_bytes))
    }

    /// Returns library records filtered by `library_filter` and ordered by `library_sort`.
    #[must_use]
    pub(crate) fn visible_media(&self) -> Vec<&MediaRecord> {
        let mut items: Vec<&MediaRecord> = self
            .media
            .iter()
            .filter(|m| match self.library_filter {
                LibraryFilter::All => true,
                LibraryFilter::Video => !is_audio_path(&m.file_path),
                LibraryFilter::Audio => is_audio_path(&m.file_path),
                LibraryFilter::Transcripts => self
                    .summaries
                    .get(&m.id)
                    .is_some_and(|meta| meta.has_transcript),
                LibraryFilter::Clips => self
                    .summaries
                    .get(&m.id)
                    .is_some_and(|meta| meta.clip_count > 0),
            })
            .collect();

        match self.library_sort {
            LibrarySort::Newest => {
                items.sort_by_key(|item| std::cmp::Reverse(item.created_at_ms));
            }
            LibrarySort::Largest => {
                items.sort_by_key(|item| std::cmp::Reverse(item.size_bytes));
            }
            LibrarySort::Longest => {
                items.sort_by_key(|item| std::cmp::Reverse(item.duration_seconds.unwrap_or(0)));
            }
        }
        items
    }

    /// Returns `true` when the given export target was already saved to device `MediaStore`.
    #[must_use]
    pub(crate) fn is_target_saved(&self, target: ExportTarget) -> bool {
        self.exported_paths
            .get(&target)
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|name| self.saved_file_names.contains(name))
    }

    /// Returns `true` when the given export target is currently downloading from the sandbox.
    #[must_use]
    pub(crate) fn is_exporting(&self, target: ExportTarget) -> bool {
        self.export_busy_target == Some(target)
    }

    /// Returns the estimated file size in bytes from a `MediaProbe` matching the active quality.
    #[must_use]
    pub(crate) fn estimated_probe_size(&self, probe: &MediaProbe) -> Option<u64> {
        let want_audio = self.output_format.is_audio() || self.quality == VideoQuality::AudioOnly;
        let max_height: Option<u32> = match self.quality {
            VideoQuality::Uhd4k => Some(2_160),
            VideoQuality::Fhd1080p => Some(1_080),
            VideoQuality::Hd720p => Some(720),
            VideoQuality::Sd480p => Some(480),
            VideoQuality::Best | VideoQuality::AudioOnly => None,
        };

        let mut best_match: Option<u64> = None;
        for fmt in &probe.formats {
            let Some(size) = fmt.filesize_bytes else {
                continue;
            };
            if size == 0 {
                continue;
            }
            let has_video = fmt
                .vcodec
                .as_deref()
                .is_some_and(|v| !v.is_empty() && v != "none");
            let has_audio = fmt
                .acodec
                .as_deref()
                .is_some_and(|a| !a.is_empty() && a != "none");
            if want_audio {
                if !has_video && has_audio {
                    best_match = Some(best_match.map_or(size, |prev| prev.max(size)));
                }
                continue;
            }
            if !has_video {
                continue;
            }
            let parsed_h = fmt.resolution.as_deref().and_then(|res| {
                let (_, h) = res.split_once('x')?;
                h.trim().parse::<u32>().ok()
            });
            if let Some(limit) = max_height {
                if parsed_h.is_some_and(|h| h <= limit) {
                    best_match = Some(best_match.map_or(size, |prev| prev.max(size)));
                }
            } else {
                best_match = Some(best_match.map_or(size, |prev| prev.max(size)));
            }
        }
        best_match.or_else(|| {
            probe
                .formats
                .iter()
                .filter_map(|f| f.filesize_bytes)
                .filter(|&s| s > 0)
                .max()
        })
    }

    fn probe_url_now(&mut self, url: &str) {
        self.probe_debounce_url = None;
        self.probe_debounce_at = None;
        let Ok(validated) = validate_media_url(url.trim()) else {
            self.probe_state = ProbeState::Idle;
            return;
        };
        let url_string = validated.to_string();
        let Some(backend) = &self.backend else {
            self.probe_state = ProbeState::Idle;
            return;
        };
        self.probe_seq = self.probe_seq.wrapping_add(1);
        let seq = self.probe_seq;
        self.probe_state = ProbeState::Loading {
            url: url_string.clone(),
        };
        backend.send(BackendCommand::ProbeUrl {
            seq,
            url: url_string,
        });
    }

    fn mark_thumbnail_failed(&mut self, key: String) {
        if self.failed_thumbnails.contains(&key) {
            return;
        }
        while self.failed_thumbnails.len() >= MAX_FAILED_THUMBNAILS {
            let Some(oldest) = self.failed_thumbnail_order.pop_front() else {
                break;
            };
            self.failed_thumbnails.remove(&oldest);
        }
        self.failed_thumbnail_order.push_back(key.clone());
        self.failed_thumbnails.insert(key);
    }

    fn remove_failed_thumbnail(&mut self, key: &str) {
        if self.failed_thumbnails.remove(key)
            && let Some(pos) = self.failed_thumbnail_order.iter().position(|k| k == key)
        {
            drop(self.failed_thumbnail_order.remove(pos));
        }
    }

    fn clear_failed_thumbnails(&mut self) {
        self.failed_thumbnails.clear();
        self.failed_thumbnail_order.clear();
    }

    #[cfg(test)]
    pub(crate) fn failed_thumbnail_count(&self) -> usize {
        self.failed_thumbnails.len()
    }

    fn request_thumbnail(&mut self, key: String, source: ThumbnailSource) {
        if self.thumbnails.contains(&key) {
            self.thumbnails.touch(&key);
            return;
        }
        if self.pending_thumbnails.contains(&key) || self.failed_thumbnails.contains(&key) {
            return;
        }
        let Some(backend) = &self.backend else {
            return;
        };
        self.pending_thumbnails.insert(key.clone());
        backend.send(BackendCommand::FetchThumbnail { key, source });
    }

    fn request_queue_thumbnails(&mut self) {
        let ids: Vec<JobId> = self
            .jobs
            .iter()
            .filter(|j| j.thumbnail_path.is_some())
            .take(MAX_THUMBNAILS_PER_REFRESH)
            .map(|j| j.id)
            .collect();
        for id in ids {
            self.request_thumbnail(job_thumb_key(id), ThumbnailSource::Job(id));
        }
    }

    fn request_library_thumbnails(&mut self) {
        let ids: Vec<MediaId> = self
            .visible_media()
            .into_iter()
            .filter(|m| m.thumbnail_path.is_some())
            .take(MAX_THUMBNAILS_PER_REFRESH)
            .map(|m| m.id)
            .collect();
        for id in ids {
            self.request_thumbnail(media_thumb_key(id), ThumbnailSource::Media(id));
        }
    }

    fn prefill_shared_url(&mut self, url: &str) {
        self.grab_url = TextEdit::new(url);
        self.last_seen_grab_url = url.to_owned();
        self.playlist_choice = PlaylistGrabChoice::SingleVideo;
        self.tab = Tab::Queue;
        self.leave_library_detail();
        self.error = None;
        if self.config.auto_grab_on_share
            && matches!(self.connection, ConnectionState::Connected { .. })
            && self.backend.is_some()
        {
            if self.grab_busy {
                self.share_quick_grab_url = Some(url.to_owned());
                self.notice = Some(
                    "Shared link ready. Tap Grab when the current request finishes.".to_owned(),
                );
                self.probe_url_now(url);
            } else {
                self.share_quick_grab_url = None;
                self.submit_grab();
                if self.grab_busy {
                    self.notice = Some("Auto-grabbed shared link.".to_owned());
                }
            }
        } else {
            self.share_quick_grab_url = Some(url.to_owned());
            self.notice = Some("Shared link ready. Pick a preset or tap Grab.".to_owned());
            self.probe_url_now(url);
        }
    }

    /// Validates the Grab URL and enqueues `POST /v1/grab` (or `/v1/grab/playlist`) on the worker.
    pub(crate) fn submit_grab(&mut self) {
        if self.grab_busy {
            return;
        }
        let raw = self.grab_url.text.trim();
        let validated = match validate_media_url(raw) {
            Ok(url) => url.to_string(),
            Err(err) => {
                self.error = Some(err.to_string());
                self.notice = None;
                return;
            }
        };

        let preset = if self.output_format.is_audio() || self.quality == VideoQuality::AudioOnly {
            Preset::Audio
        } else if self.quality == VideoQuality::Fhd1080p {
            Preset::Video1080p
        } else {
            Preset::Best
        };

        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            self.notice = None;
            return;
        };
        let notif_granted = self
            .host_status
            .as_ref()
            .is_some_and(|h| h.notifications_granted);
        if !self.config.notification_permission_requested && !notif_granted {
            self.config.notification_permission_requested = true;
            self.persist_config();
            self.pending_open_urls
                .push_back(NOTIFY_REQUEST_ACTION_URL.to_owned());
        }
        self.error = None;
        self.share_quick_grab_url = None;
        self.probe_seq = self.probe_seq.wrapping_add(1);
        self.probe_debounce_url = None;
        self.probe_debounce_at = None;
        self.grab_busy = true;
        self.submitted_grab_url = Some(raw.to_owned());

        if self.playlist_choice == PlaylistGrabChoice::Playlist && is_playlist_url(&validated) {
            self.notice = Some("Queuing playlist...".to_owned());
            backend.send(BackendCommand::GrabPlaylist(ApiPlaylistGrabRequest {
                url: validated,
                preset: Some(preset),
                quality: Some(self.quality),
                output_format: Some(self.output_format),
                limit: None,
                auto_transcribe: self.config.auto_transcribe_on_grab,
            }));
        } else {
            self.notice = Some("Sending grab request...".to_owned());
            backend.send(BackendCommand::Grab(ApiGrabRequest {
                url: validated,
                preset: Some(preset),
                quality: Some(self.quality),
                output_format: Some(self.output_format),
                auto_transcribe: self.config.auto_transcribe_on_grab,
                force: false,
            }));
        }
    }

    pub(crate) fn cancel_job(&mut self, job_id: JobId) {
        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.error = None;
        self.notice = Some("Cancelling job...".to_owned());
        backend.send(BackendCommand::CancelJob(job_id));
    }

    pub(crate) fn retry_job(&mut self, job_id: JobId) {
        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.error = None;
        self.notice = Some("Retrying job...".to_owned());
        backend.send(BackendCommand::RetryJob(job_id));
    }

    pub(crate) fn clear_queue(&mut self) {
        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.error = None;
        self.notice = Some("Clearing finished jobs...".to_owned());
        backend.send(BackendCommand::ClearQueue);
    }

    pub(crate) fn trigger_media_action(
        &mut self,
        id: MediaId,
        title: String,
        file_path: String,
        action: ExportAction,
    ) {
        let target = ExportTarget::Media(id);
        let mime = mime_for_path(&file_path).to_owned();
        if let Some(cached) = self.exported_paths.get(&target)
            && cached.is_file()
        {
            self.error = None;
            self.pending_export_action = Some(PendingExportAction {
                action,
                title,
                mime,
                path: cached.clone(),
            });
            return;
        }
        if self.export_busy_target.is_some() {
            return;
        }
        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.error = None;
        self.notice = Some(preparing_notice(action).to_owned());
        self.export_busy_target = Some(target);
        backend.send(BackendCommand::ExportMedia {
            id,
            title,
            file_path,
            mime,
            action,
        });
    }

    pub(crate) fn trigger_clip_action(
        &mut self,
        id: ClipId,
        title: String,
        file_path: String,
        action: ExportAction,
    ) {
        let target = ExportTarget::Clip(id);
        let mime = mime_for_path(&file_path).to_owned();
        if let Some(cached) = self.exported_paths.get(&target)
            && cached.is_file()
        {
            self.error = None;
            self.pending_export_action = Some(PendingExportAction {
                action,
                title,
                mime,
                path: cached.clone(),
            });
            return;
        }
        if self.export_busy_target.is_some() {
            return;
        }
        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.error = None;
        self.notice = Some(preparing_notice(action).to_owned());
        self.export_busy_target = Some(target);
        backend.send(BackendCommand::ExportClip {
            id,
            title,
            file_path,
            mime,
            action,
        });
    }

    pub(crate) fn request_delete_media(&mut self, media_id: MediaId) {
        if self.delete_busy {
            return;
        }
        if self.confirm_delete_media != Some(media_id) {
            self.confirm_delete_media = Some(media_id);
            self.confirm_delete_clip = None;
            return;
        }
        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.confirm_delete_media = None;
        self.delete_busy = true;
        self.error = None;
        self.notice = Some("Deleting media...".to_owned());
        backend.send(BackendCommand::DeleteMedia(media_id));
    }

    pub(crate) const fn cancel_delete_media(&mut self) {
        self.confirm_delete_media = None;
    }

    pub(crate) fn request_delete_clip(&mut self, media_id: MediaId, clip_id: ClipId) {
        if self.delete_busy {
            return;
        }
        if self.confirm_delete_clip != Some(clip_id) {
            self.confirm_delete_clip = Some(clip_id);
            self.confirm_delete_media = None;
            return;
        }
        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.confirm_delete_clip = None;
        self.delete_busy = true;
        self.error = None;
        self.notice = Some("Deleting clip...".to_owned());
        backend.send(BackendCommand::DeleteClip { media_id, clip_id });
    }

    pub(crate) const fn cancel_delete_clip(&mut self) {
        self.confirm_delete_clip = None;
    }

    pub(crate) fn set_appearance(&mut self, mode: AppearanceMode) {
        if self.config.appearance == mode {
            return;
        }
        self.config.appearance = mode;
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::SaveConfig(self.config.clone()));
        }
    }

    pub(crate) fn refresh_library(&mut self) {
        self.clear_failed_thumbnails();
        let Some(backend) = &self.backend else {
            return;
        };
        let query = trimmed_non_empty(&self.search_input.text);
        backend.send(BackendCommand::RefreshLibrary { query });
    }

    pub(crate) fn open_media_detail(&mut self, media_id: MediaId) {
        self.open_media_detail_at(media_id, None);
    }

    pub(crate) fn open_media_detail_at(&mut self, media_id: MediaId, timestamp_ms: Option<u64>) {
        if self.selected_media_id != Some(media_id) {
            self.player.stop();
        }
        self.selected_media_id = Some(media_id);
        self.highlighted_timestamp_ms = timestamp_ms;
        self.selected_transcript_segment = None;
        if let Some(cached) = self.cached_chapters_for(media_id) {
            self.detail_chapters = cached;
            self.detail_chapters_probed_for = Some(media_id);
        } else {
            self.detail_chapters.clear();
            self.detail_chapters_probed_for = None;
        }
        self.focus_clip_studio = false;
        self.transcript_collapsed = false;
        self.thumbnails.touch(&media_thumb_key(media_id));
        self.media_detail = None;
        self.confirm_delete_media = None;
        self.confirm_delete_clip = None;
        self.clip_from = TextEdit::new("");
        self.clip_to = TextEdit::new("");
        self.clip_title = TextEdit::new("");
        self.transcript_busy = false;
        self.clip_busy = false;
        self.error = None;
        if let Some(backend) = &self.backend {
            self.detail_loading = true;
            backend.send(BackendCommand::LoadMediaDetail(media_id));
        } else {
            self.detail_loading = false;
        }
    }

    pub(crate) fn leave_library_detail(&mut self) {
        self.player.stop();
        self.selected_media_id = None;
        self.highlighted_timestamp_ms = None;
        self.selected_transcript_segment = None;
        self.detail_chapters.clear();
        self.detail_chapters_probed_for = None;
        self.focus_clip_studio = false;
        self.transcript_collapsed = false;
        self.auto_play_detail_media_id = None;
        self.auto_share_detail_media_id = None;
        self.media_detail = None;
        self.confirm_delete_media = None;
        self.confirm_delete_clip = None;
        self.detail_loading = false;
        self.transcript_busy = false;
        self.clip_busy = false;
    }

    pub(crate) fn close_media_detail(&mut self) {
        self.leave_library_detail();
    }

    pub(crate) const fn toggle_transcript_collapsed(&mut self) {
        self.transcript_collapsed = !self.transcript_collapsed;
    }

    /// Copies the currently loaded detail transcript text without cloning it on every render frame.
    pub(crate) fn copy_selected_transcript(&mut self, tx: &mut Tx) {
        let Some(text) = self
            .media_detail
            .as_ref()
            .and_then(|d| d.transcript.as_ref())
            .map(|t| t.plain_text.clone())
            .filter(|t| !t.is_empty())
        else {
            return;
        };
        tx.copy(text);
        self.notice = Some("Transcript copied.".to_owned());
    }

    /// Shares the currently loaded detail transcript text without cloning it on every render frame.
    pub(crate) fn share_selected_transcript(&mut self, tx: &mut Tx) {
        let Some(detail) = self.media_detail.as_ref() else {
            return;
        };
        let Some(tr) = detail
            .transcript
            .as_ref()
            .filter(|t| !t.plain_text.is_empty())
        else {
            return;
        };
        let payload = Share::new()
            .title(detail.media.title.clone())
            .text(tr.plain_text.clone());
        tx.share(
            payload,
            "detail-share-transcript",
            |state: &mut Self, res, _| {
                if let Err(err) = res {
                    state.error = Some(err.to_string());
                }
            },
        );
        self.notice = Some("Opening share sheet...".to_owned());
    }

    #[cfg(test)]
    pub(crate) fn chapter_cache_len(&self) -> usize {
        self.detail_chapters_cache.len()
    }

    fn cached_chapters_for(&mut self, media_id: MediaId) -> Option<Vec<Chapter>> {
        let pos = self
            .detail_chapters_cache
            .iter()
            .position(|(id, _)| *id == media_id)?;
        let entry = self.detail_chapters_cache.remove(pos)?;
        let chapters = entry.1.clone();
        self.detail_chapters_cache.push_back(entry);
        Some(chapters)
    }

    fn store_cached_chapters(&mut self, media_id: MediaId, chapters: Vec<Chapter>) {
        if let Some(pos) = self
            .detail_chapters_cache
            .iter()
            .position(|(id, _)| *id == media_id)
        {
            drop(self.detail_chapters_cache.remove(pos));
        }
        while self.detail_chapters_cache.len() >= MAX_CHAPTER_CACHE_ENTRIES {
            let _: Option<(MediaId, Vec<Chapter>)> = self.detail_chapters_cache.pop_front();
        }
        self.detail_chapters_cache.push_back((media_id, chapters));
    }

    fn record_exported_path(&mut self, target: ExportTarget, path: PathBuf) {
        if let Some(pos) = self.exported_path_order.iter().position(|t| *t == target) {
            let _: Option<ExportTarget> = self.exported_path_order.remove(pos);
        }
        while self.exported_paths.len() >= MAX_EXPORTED_FILES {
            let Some(oldest) = self.exported_path_order.pop_front() else {
                break;
            };
            self.exported_paths.remove(&oldest);
        }
        self.exported_path_order.push_back(target);
        self.exported_paths.insert(target, path);
    }

    fn remove_exported_path(&mut self, target: &ExportTarget) {
        self.exported_paths.remove(target);
        if let Some(pos) = self.exported_path_order.iter().position(|t| t == target) {
            let _: Option<ExportTarget> = self.exported_path_order.remove(pos);
        }
    }

    fn record_saved_file_name(&mut self, name: String) {
        if self.saved_file_names.contains(&name) {
            return;
        }
        while self.saved_file_names.len() >= MAX_SAVED_MEDIA_FILES {
            let Some(oldest) = self.saved_file_order.pop_front() else {
                break;
            };
            self.saved_file_names.remove(&oldest);
        }
        self.saved_file_order.push_back(name.clone());
        self.saved_file_names.insert(name);
    }

    fn maybe_apply_resume_bookmark(&mut self, target: &InlinePlayerTarget) {
        let matches = self
            .resume_bookmark
            .as_ref()
            .is_some_and(|bm| &bm.target == target);
        if matches && let Some(bookmark) = self.resume_bookmark.take() {
            self.player.set_rate(bookmark.rate);
            self.player.seek(bookmark.position_secs);
        }
    }

    fn open_media_target(&mut self, media: &MediaRecord, auto_play: bool) {
        let key = media.id.to_string();
        let target = InlinePlayerTarget::Media(media.id);
        let is_audio = is_audio_path(&media.file_path);
        let local_path = self
            .exported_paths
            .get(&ExportTarget::Media(media.id))
            .map(PathBuf::as_path);
        let stream_url = media_stream_url(&self.config.endpoint_url, media.id);
        let args = OpenMediaArgs {
            media_id: key,
            target: Some(target.clone()),
            title: media.title.clone(),
            is_audio,
            duration_hint_secs: media.duration_seconds.map(|d| d as f64),
            local_path,
            stream_url: &stream_url,
            bearer_token: self.config.bearer_token.as_deref(),
            auto_play,
        };
        self.player.open_media(args);
        self.maybe_apply_resume_bookmark(&target);
    }

    /// Starts or toggles inline playback for a library media item.
    pub(crate) fn play_media_inline(&mut self, media: &MediaRecord) {
        let key = media.id.to_string();
        if self.player.is_loaded_for(&key) && self.player.error.is_none() {
            self.player.toggle_play();
            return;
        }
        self.open_media_target(media, true);
    }

    /// Ensures `media` is playing (resuming if paused or opening if unloaded). Never pauses
    /// an already-playing item.
    pub(crate) fn ensure_playing_media_inline(&mut self, media: &MediaRecord) {
        let key = media.id.to_string();
        if self.player.is_loaded_for(&key) && self.player.error.is_none() {
            if !self.player.playing {
                self.player.play();
            }
            return;
        }
        self.open_media_target(media, true);
    }

    /// Starts or toggles inline playback for a saved clip.
    pub(crate) fn play_clip_inline(&mut self, clip: &ClipRecord, media_title: &str) {
        let key = format!("clip:{}", clip.id);
        if self.player.is_loaded_for(&key) && self.player.error.is_none() {
            self.player.toggle_play();
            return;
        }
        let target = InlinePlayerTarget::Clip {
            clip_id: clip.id,
            media_id: clip.media_id,
            start_secs: clip.start_seconds as f64,
        };
        let is_audio = is_audio_path(&clip.file_path);
        let local_path = self
            .exported_paths
            .get(&ExportTarget::Clip(clip.id))
            .map(PathBuf::as_path);
        let stream_url = clip_stream_url(&self.config.endpoint_url, clip.id);
        let title = format!(
            "{media_title} clip {}-{}",
            clip.start_seconds, clip.end_seconds
        );
        let duration_hint = Some(clip.end_seconds.saturating_sub(clip.start_seconds) as f64);
        let args = OpenMediaArgs {
            media_id: key,
            target: Some(target.clone()),
            title,
            is_audio,
            duration_hint_secs: duration_hint,
            local_path,
            stream_url: &stream_url,
            bearer_token: self.config.bearer_token.as_deref(),
            auto_play: true,
        };
        self.player.open_media(args);
        self.maybe_apply_resume_bookmark(&target);
    }

    pub(crate) fn toggle_player_play(&mut self) {
        if self.player.media_id.is_some() {
            self.player.toggle_play();
        } else if let Some(media) = self.active_detail_media().cloned() {
            self.play_media_inline(&media);
        }
    }

    pub(crate) fn seek_player(&mut self, secs: f64) {
        self.player.seek(secs);
    }

    pub(crate) fn seek_player_relative(&mut self, delta: f64) {
        self.player.seek_relative(delta);
    }

    pub(crate) fn cycle_player_rate(&mut self) {
        self.queue_haptic(Haptic::Selection);
        let _: f32 = self.player.cycle_rate();
    }

    pub(crate) const fn toggle_player_fullscreen(&mut self) {
        self.player.toggle_fullscreen();
    }

    fn active_detail_media(&self) -> Option<&MediaRecord> {
        let selected = self.selected_media_id?;
        self.media_detail
            .as_ref()
            .filter(|d| d.media.id == selected)
            .map(|d| &d.media)
            .or_else(|| self.media.iter().find(|m| m.id == selected))
    }

    fn ensure_detail_player_and_play_range(&mut self, start_secs: f64, end_secs: Option<f64>) {
        let Some(media) = self.active_detail_media().cloned() else {
            return;
        };
        let key = media.id.to_string();
        if !self.player.is_loaded_for(&key) {
            self.open_media_target(&media, false);
        }
        self.player.play_range(start_secs, end_secs);
    }

    /// Toggles selection of a transcript segment to expose Jump / Set Start / Set End actions.
    pub(crate) fn select_transcript_segment(&mut self, idx: usize) {
        self.queue_haptic(Haptic::Selection);
        self.selected_transcript_segment = if self.selected_transcript_segment == Some(idx) {
            None
        } else {
            Some(idx)
        };
    }

    /// Starts or seeks inline playback to the given transcript segment timestamp.
    pub(crate) fn jump_to_transcript_segment(&mut self, start_ms: u64) {
        self.ensure_detail_player_and_play_range((start_ms as f64) / 1_000.0, None);
    }

    /// Sets `clip_from` to the start timestamp of a transcript segment.
    pub(crate) fn set_clip_start_from_segment(&mut self, start_ms: u64) {
        self.queue_haptic(Haptic::Selection);
        self.clip_from = TextEdit::new(format_clip_timestamp(start_ms));
    }

    /// Sets `clip_to` to the end timestamp of a transcript segment, rounding up to whole seconds
    /// so selected speech is never clipped early.
    pub(crate) fn set_clip_end_from_segment(&mut self, end_ms: u64) {
        self.queue_haptic(Haptic::Selection);
        let start_sec = parse_timestamp_seconds(&self.clip_from.text).unwrap_or(0);
        let end_sec = end_ms.div_ceil(1_000).max(start_sec.saturating_add(1));
        self.clip_to = TextEdit::new(format_clip_timestamp(end_sec.saturating_mul(1_000)));
    }

    /// Sets `clip_from` from the current inline player playhead position in parent media time.
    pub(crate) fn set_clip_start_from_playhead(&mut self) {
        let secs = self.player.source_position_secs();
        let ms = (secs * 1_000.0).round() as u64;
        self.queue_haptic(Haptic::Selection);
        self.clip_from = TextEdit::new(format_clip_timestamp(ms));
    }

    /// Sets `clip_to` from the current inline player playhead position in parent media time.
    pub(crate) fn set_clip_end_from_playhead(&mut self) {
        let secs = self.player.source_position_secs();
        let ms = (secs * 1_000.0).round() as u64;
        self.queue_haptic(Haptic::Selection);
        self.clip_to = TextEdit::new(format_clip_timestamp(ms));
    }

    /// Fills clip start, end, and title from a probed chapter chip in 1 tap.
    pub(crate) fn select_chapter(&mut self, idx: usize) {
        let Some(chapter) = self.detail_chapters.get(idx).cloned() else {
            return;
        };
        let end_secs = chapter
            .end_seconds
            .or_else(|| self.active_detail_media().and_then(|m| m.duration_seconds));
        self.queue_haptic(Haptic::Selection);
        self.clip_from = TextEdit::new(format_clip_timestamp(
            chapter.start_seconds.saturating_mul(1_000),
        ));
        if let Some(end) = end_secs {
            self.clip_to = TextEdit::new(format_clip_timestamp(end.saturating_mul(1_000)));
        }
        self.clip_title = TextEdit::new(&chapter.title);
    }

    /// Selects a chapter and previews its `[start, end)` range inside the inline player.
    pub(crate) fn preview_chapter(&mut self, idx: usize) {
        let Some(chapter) = self.detail_chapters.get(idx).cloned() else {
            return;
        };
        self.select_chapter(idx);
        let start = chapter.start_seconds as f64;
        let end = chapter
            .end_seconds
            .or_else(|| self.active_detail_media().and_then(|m| m.duration_seconds))
            .map(|e| e as f64);
        self.ensure_detail_player_and_play_range(start, end);
    }

    /// Parses the currently entered clip range as `(start_secs, end_secs)`.
    #[must_use]
    pub(crate) fn parsed_clip_range(&self) -> (Option<f64>, Option<f64>) {
        (
            parse_timestamp_seconds(&self.clip_from.text)
                .ok()
                .map(|s| s as f64),
            parse_timestamp_seconds(&self.clip_to.text)
                .ok()
                .map(|s| s as f64),
        )
    }

    /// Plays the configured `[clip_from..clip_to]` range inline and auto-pauses at `clip_to`.
    pub(crate) fn preview_clip_range(&mut self) {
        let from_raw = self.clip_from.text.trim();
        let Ok(start_sec) = parse_timestamp_seconds(from_raw) else {
            self.error = Some("Enter a valid From timestamp (for example 0:10).".to_owned());
            return;
        };
        let to_raw = self.clip_to.text.trim();
        let end_opt = if to_raw.is_empty() {
            None
        } else {
            let Ok(end_sec) = parse_timestamp_seconds(to_raw) else {
                self.error = Some("Enter a valid To timestamp (for example 0:30).".to_owned());
                return;
            };
            let duration = self.active_detail_media().and_then(|m| m.duration_seconds);
            if let Err(err) = validate_clip_range(start_sec, end_sec, duration) {
                self.error = Some(err.to_string());
                return;
            }
            Some(end_sec as f64)
        };
        self.error = None;
        self.ensure_detail_player_and_play_range(start_sec as f64, end_opt);
    }

    pub(crate) const fn clear_highlighted_timestamp(&mut self) {
        self.highlighted_timestamp_ms = None;
    }

    pub(crate) fn fetch_transcript(&mut self, refresh: bool) {
        let Some(media_id) = self.selected_media_id else {
            return;
        };
        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.error = None;
        self.notice = Some(if refresh {
            "Refreshing transcript...".to_owned()
        } else {
            "Fetching transcript...".to_owned()
        });
        self.transcript_busy = true;
        backend.send(BackendCommand::FetchTranscript {
            id: media_id,
            refresh,
        });
    }

    pub(crate) fn create_clip(&mut self) {
        let Some(media_id) = self.selected_media_id else {
            return;
        };
        let from = self.clip_from.text.trim();
        let to = self.clip_to.text.trim();
        if from.is_empty() || to.is_empty() {
            self.error =
                Some("Enter both From and To timestamps (for example 0:10 and 0:30).".to_owned());
            self.notice = None;
            return;
        }
        let start_sec = match parse_timestamp_seconds(from) {
            Ok(sec) => sec,
            Err(err) => {
                self.error = Some(err.to_string());
                self.notice = None;
                return;
            }
        };
        let end_sec = match parse_timestamp_seconds(to) {
            Ok(sec) => sec,
            Err(err) => {
                self.error = Some(err.to_string());
                self.notice = None;
                return;
            }
        };
        let duration = self.active_detail_media().and_then(|m| m.duration_seconds);
        if let Err(err) = validate_clip_range(start_sec, end_sec, duration) {
            self.error = Some(err.to_string());
            self.notice = None;
            return;
        }
        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.error = None;
        self.notice = Some("Creating clip...".to_owned());
        self.clip_busy = true;
        backend.send(BackendCommand::CreateClip {
            id: media_id,
            req: ApiClipRequest {
                from: from.to_owned(),
                to: to.to_owned(),
            },
        });
    }

    pub(crate) fn apply_sandbox_preset(&mut self, endpoint: &str) {
        self.queue_haptic(Haptic::Selection);
        if let Some(matched) = self
            .config
            .profiles
            .iter()
            .find(|p| p.endpoint_url == endpoint)
            .cloned()
        {
            self.editing_profile_id = Some(matched.id);
            self.profile_name_input = TextEdit::new(&matched.name);
            self.endpoint_input = TextEdit::new(&matched.endpoint_url);
            self.token_input = TextEdit::new(matched.bearer_token.as_deref().unwrap_or(""));
        } else {
            self.editing_profile_id = None;
            self.profile_name_input = TextEdit::new("");
            self.endpoint_input = TextEdit::new(endpoint);
            self.token_input = TextEdit::new("");
        }
        self.error = None;
        self.notice = Some("Preset filled. Tap Save & Connect to apply.".to_owned());
    }

    pub(crate) fn apply_local_preset(&mut self) {
        self.apply_sandbox_preset(DEFAULT_ENDPOINT);
    }

    pub(crate) fn apply_emulator_preset(&mut self) {
        self.apply_sandbox_preset(EMULATOR_ENDPOINT);
    }

    pub(crate) fn save_and_connect(&mut self) {
        let endpoint_url = match normalize_endpoint(&self.endpoint_input.text) {
            Ok(url) => url,
            Err(err) => {
                self.error = Some(err);
                self.notice = None;
                return;
            }
        };
        let bearer_token = match normalize_token(&self.token_input.text) {
            Ok(token) => token,
            Err(err) => {
                self.error = Some(err);
                self.notice = None;
                return;
            }
        };
        let mut profiles = self.config.profiles.clone();
        let raw_name = self.profile_name_input.text.trim();
        let target_id = self.editing_profile_id.clone().unwrap_or_else(|| {
            profiles
                .iter()
                .find(|p| p.endpoint_url == endpoint_url)
                .map_or_else(|| self.next_profile_id(raw_name), |p| p.id.clone())
        });
        let resolved_name = if target_id == LOCAL_PROFILE_ID {
            crate::config::LOCAL_PROFILE_NAME.to_owned()
        } else if raw_name.is_empty() {
            endpoint_url
                .strip_prefix("http://")
                .unwrap_or(&endpoint_url)
                .to_owned()
        } else {
            raw_name.to_owned()
        };
        if let Some(existing) = profiles.iter_mut().find(|p| p.id == target_id) {
            existing.name = resolved_name;
            existing.endpoint_url = endpoint_url.clone();
            existing.bearer_token = bearer_token.clone();
        } else {
            profiles.push(SandboxProfile {
                id: target_id.clone(),
                name: resolved_name,
                endpoint_url: endpoint_url.clone(),
                bearer_token: bearer_token.clone(),
            });
        }
        let mut next = SandboxConfig {
            endpoint_url,
            bearer_token,
            appearance: self.config.appearance,
            local_setup_completed: self.config.local_setup_completed,
            manual_termux_mode: self.config.manual_termux_mode,
            auto_grab_on_share: self.config.auto_grab_on_share,
            auto_transcribe_on_grab: self.config.auto_transcribe_on_grab,
            notification_permission_requested: self.config.notification_permission_requested,
            last_handled_action_seq: self.config.last_handled_action_seq,
            profiles,
            active_profile_id: target_id,
        };
        next.ensure_profiles();
        self.editing_profile_id = None;
        self.apply_sandbox_config(next);
    }

    fn next_profile_id(&self, name: &str) -> String {
        let slug: String = name
            .chars()
            .filter_map(|ch| {
                if ch.is_ascii_alphanumeric() {
                    Some(ch.to_ascii_lowercase())
                } else if matches!(ch, ' ' | '-' | '_') {
                    Some('-')
                } else {
                    None
                }
            })
            .collect();
        let base = slug.trim_matches('-');
        let base = if base.is_empty() || base == LOCAL_PROFILE_ID {
            "sandbox"
        } else {
            base
        };
        if !self.config.profiles.iter().any(|p| p.id == base) {
            return base.to_owned();
        }
        let mut n = 2usize;
        loop {
            let candidate = format!("{base}-{n}");
            if !self.config.profiles.iter().any(|p| p.id == candidate) {
                return candidate;
            }
            n = n.saturating_add(1);
        }
    }

    /// Switches immediately to a saved named sandbox profile, isolating state and stopping media.
    pub(crate) fn connect_to_profile(&mut self, profile_id: &str) {
        let Some(profile) = self
            .config
            .profiles
            .iter()
            .find(|p| p.id == profile_id)
            .cloned()
        else {
            return;
        };
        self.sandbox_switcher_open = false;
        self.editing_profile_id = None;
        let mut next = self.config.clone();
        next.active_profile_id = profile.id;
        next.endpoint_url = profile.endpoint_url;
        next.bearer_token = profile.bearer_token;
        next.ensure_profiles();
        self.apply_sandbox_config(next);
    }

    /// Populates the Sandbox form fields to edit an existing named profile.
    pub(crate) fn edit_profile(&mut self, profile_id: &str) {
        let Some(profile) = self
            .config
            .profiles
            .iter()
            .find(|p| p.id == profile_id)
            .cloned()
        else {
            return;
        };
        self.editing_profile_id = Some(profile.id);
        self.profile_name_input = TextEdit::new(&profile.name);
        self.endpoint_input = TextEdit::new(&profile.endpoint_url);
        self.token_input = TextEdit::new(profile.bearer_token.as_deref().unwrap_or(""));
        self.error = None;
        self.notice = Some(format!("Editing \"{}\".", profile.name));
    }

    /// Starts creating a new named profile in the Sandbox form.
    pub(crate) fn new_profile_form(&mut self) {
        self.editing_profile_id = None;
        self.profile_name_input = TextEdit::new("");
        self.endpoint_input = TextEdit::new("");
        self.token_input = TextEdit::new("");
        self.error = None;
        self.notice = None;
    }

    /// Deletes a non-local sandbox profile, switching back to `This Phone` if it was active.
    pub(crate) fn delete_profile(&mut self, profile_id: &str) {
        if profile_id == LOCAL_PROFILE_ID {
            self.error = Some("The built-in \"This Phone\" profile cannot be removed.".to_owned());
            return;
        }
        let was_active = self.config.active_profile_id == profile_id;
        let before = self.config.profiles.len();
        self.config.profiles.retain(|p| p.id != profile_id);
        if self.config.profiles.len() == before {
            return;
        }
        if self.editing_profile_id.as_deref() == Some(profile_id) {
            self.editing_profile_id = None;
        }
        if was_active {
            self.config.active_profile_id = LOCAL_PROFILE_ID.to_owned();
            self.connect_to_profile(LOCAL_PROFILE_ID);
        } else {
            self.persist_config();
            self.notice = Some("Sandbox profile removed.".to_owned());
        }
    }

    fn apply_sandbox_config(&mut self, next: SandboxConfig) {
        self.player.stop();
        self.resume_bookmark = None;
        if self.config.active_profile_id != next.active_profile_id
            || self.config.endpoint_url != next.endpoint_url
        {
            self.pending_open_urls
                .push_back(notify_clear_profile_action_url(
                    &self.config.active_profile_id,
                ));
        }
        self.generation = self.generation.wrapping_add(1);
        self.config = next.clone();
        self.endpoint_input = TextEdit::new(&next.endpoint_url);
        self.token_input = TextEdit::new(next.bearer_token.as_deref().unwrap_or(""));
        self.profile_name_input = TextEdit::new(next.active_profile_name());
        self.connection = ConnectionState::Connecting;
        self.doctor = None;
        self.jobs.clear();
        self.progress.clear();
        self.notified_job_progress.clear();
        self.previous_job_states.clear();
        self.has_reconciled_notifications_for_generation = false;
        self.media.clear();
        self.summaries.clear();
        self.transcript_hits.clear();
        self.detail_chapters_cache.clear();
        self.leave_library_detail();
        self.grab_busy = false;
        self.submitted_grab_url = None;
        self.doctor_busy = false;
        self.doctor_update_busy = false;
        self.pending_retry_after_update = None;
        self.shutdown_busy = false;
        self.cookies_input = TextEdit::default().secure();
        self.cookies_status = None;
        self.cookies_busy = false;
        self.cookies_error = None;
        self.cookies_request_seq = self.cookies_request_seq.wrapping_add(1);
        self.probe_seq = self.probe_seq.wrapping_add(1);
        self.probe_state = ProbeState::Idle;
        self.probe_debounce_url = None;
        self.probe_debounce_at = None;
        self.playlist_choice = PlaylistGrabChoice::SingleVideo;
        self.thumbnails.clear();
        self.pending_thumbnails.clear();
        self.clear_failed_thumbnails();
        self.exported_paths.clear();
        self.exported_path_order.clear();
        self.pending_export_action = None;
        self.error = None;
        self.notice = Some(format!("Connecting to {}...", next.active_profile_name()));
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::Configure {
                generation: self.generation,
                config: next,
                persist: true,
            });
        }
    }

    pub(crate) fn refresh_cookies_silent(&mut self) {
        if let Some(backend) = &self.backend {
            self.cookies_request_seq = self.cookies_request_seq.wrapping_add(1);
            backend.send(BackendCommand::FetchCookies {
                generation: self.generation,
                request_seq: self.cookies_request_seq,
            });
        }
    }

    pub(crate) fn import_cookies(&mut self) {
        if self.cookies_input.text.trim().is_empty() {
            self.cookies_error = Some("Paste Netscape cookies.txt contents first.".to_owned());
            return;
        }
        let Some(backend) = &self.backend else {
            self.cookies_error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        let verbatim = self.cookies_input.text.clone();
        self.cookies_request_seq = self.cookies_request_seq.wrapping_add(1);
        self.cookies_busy = true;
        self.cookies_error = None;
        self.error = None;
        self.notice = Some("Importing cookies...".to_owned());
        backend.send(BackendCommand::ImportCookies {
            generation: self.generation,
            request_seq: self.cookies_request_seq,
            cookies_txt: verbatim,
        });
    }

    pub(crate) fn clear_cookies(&mut self) {
        let Some(backend) = &self.backend else {
            self.cookies_error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.cookies_request_seq = self.cookies_request_seq.wrapping_add(1);
        self.cookies_busy = true;
        self.cookies_error = None;
        self.error = None;
        self.notice = Some("Clearing cookies...".to_owned());
        backend.send(BackendCommand::ClearCookies {
            generation: self.generation,
            request_seq: self.cookies_request_seq,
        });
    }

    pub(crate) fn check_tools(&mut self) {
        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.error = None;
        self.doctor_busy = true;
        backend.send(BackendCommand::CheckDoctor);
    }

    pub(crate) fn update_doctor(&mut self) {
        if self.doctor_update_busy {
            return;
        }
        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.error = None;
        self.notice = Some("Updating yt-dlp in sandbox...".to_owned());
        self.doctor_update_busy = true;
        backend.send(BackendCommand::UpdateDoctor);
    }

    /// Updates `yt-dlp` in the active sandbox and automatically retries `job_id` once the update
    /// succeeds.
    pub(crate) fn update_doctor_and_retry(&mut self, job_id: JobId) {
        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.pending_retry_after_update = Some(job_id);
        self.error = None;
        self.notice = Some("Updating yt-dlp and retrying job...".to_owned());
        if !self.doctor_update_busy {
            self.doctor_update_busy = true;
            backend.send(BackendCommand::UpdateDoctor);
        }
    }

    /// Handles Android Back / `Key::Escape` before exiting the activity.
    pub(crate) fn handle_back(&mut self) -> bool {
        if self.sandbox_switcher_open {
            self.sandbox_switcher_open = false;
            return true;
        }
        if self.player.fullscreen {
            self.player.fullscreen = false;
            return true;
        }
        if self.force_onboarding {
            self.close_setup_guide();
            return true;
        }
        if self.confirm_delete_media.is_some() || self.confirm_delete_clip.is_some() {
            self.confirm_delete_media = None;
            self.confirm_delete_clip = None;
            return true;
        }
        if self.tab == Tab::Library && self.selected_media_id.is_some() {
            self.close_media_detail();
            return true;
        }
        if self.error.is_some() {
            self.error = None;
            return true;
        }
        if self.notice.is_some() {
            self.notice = None;
            return true;
        }
        false
    }

    /// Drains pending worker events on the Rune UI thread, runs debounced probes, ticks the
    /// inline player, and dispatches any pending local file or notification actions.
    pub(crate) fn poll_backend(&mut self, now: f64, tx: &mut Tx) -> bool {
        let mut changed = false;
        if let Some(backend) = &self.backend {
            let events = backend.drain();
            if !events.is_empty() {
                changed = true;
                for msg in events {
                    if msg.generation != self.generation {
                        continue;
                    }
                    self.apply_event(msg.event);
                }
            }
        }
        if self.player.sync_from_native() {
            changed = true;
        }
        if self.player.is_active_ticking() {
            tx.wake_after(Duration::from_millis(200));
        }
        if self.sync_grab_probe_debounce(now) {
            changed = true;
        }
        if let Some(at) = self.probe_debounce_at
            && at > now
            && (at - now).is_finite()
        {
            tx.wake_after(Duration::from_secs_f64((at - now).max(0.001)));
        }
        if let Some(haptic) = self.pending_haptic.take() {
            tx.haptic(haptic);
            changed = true;
        }
        if let Some(pending) = self.pending_export_action.take() {
            self.dispatch_export_action(pending, tx);
            changed = true;
        }
        while let Some(url) = self.pending_open_urls.pop_front() {
            drop(tx.open_url(&url));
            changed = true;
        }
        changed
    }

    fn sync_grab_probe_debounce(&mut self, now: f64) -> bool {
        let mut changed = false;
        let current = self.grab_url.text.clone();
        if current != self.last_seen_grab_url {
            self.last_seen_grab_url.clone_from(&current);
            self.probe_seq = self.probe_seq.wrapping_add(1);
            self.playlist_choice = PlaylistGrabChoice::SingleVideo;
            let trimmed = current.trim();
            if self.share_quick_grab_url.as_deref() != Some(trimmed) {
                self.share_quick_grab_url = None;
            }
            if let Ok(validated) = validate_media_url(trimmed) {
                self.probe_debounce_url = Some(validated.to_string());
                self.probe_debounce_at = Some(now + PROBE_DEBOUNCE_SECS);
            } else {
                self.probe_debounce_url = None;
                self.probe_debounce_at = None;
                if !matches!(self.probe_state, ProbeState::Idle) {
                    self.probe_state = ProbeState::Idle;
                    changed = true;
                }
            }
        }
        if let Some(at) = self.probe_debounce_at
            && now >= at
            && let Some(url) = self.probe_debounce_url.take()
        {
            self.probe_debounce_at = None;
            self.probe_url_now(&url);
            changed = true;
        }
        changed
    }

    fn dispatch_export_action(&mut self, pending: PendingExportAction, tx: &mut Tx) {
        let file_name = pending
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("media.mp4");
        match pending.action {
            ExportAction::Share => {
                let payload = Share::new().title(pending.title).file(pending.path);
                tx.share(
                    payload,
                    "detail-share-media-file",
                    |state: &mut Self, res, _| {
                        if let Err(err) = res {
                            state.error = Some(err.to_string());
                        }
                    },
                );
            }
            ExportAction::SaveToDevice => {
                let action_url = media_save_action_url(file_name, &pending.mime, &pending.title);
                if let Err(err) = tx.open_url(&action_url) {
                    self.error = Some(err.to_string());
                } else {
                    self.notice = Some("Saving to device...".to_owned());
                }
            }
            ExportAction::OpenWith => {
                let action_url = media_open_action_url(file_name, &pending.mime);
                if let Err(err) = tx.open_url(&action_url) {
                    self.error = Some(err.to_string());
                } else {
                    self.notice = Some("Opening player...".to_owned());
                }
            }
        }
    }

    pub(crate) fn apply_event(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::HealthUpdated(res) => match res {
                Ok(h) => {
                    let was_connected =
                        matches!(self.connection, ConnectionState::Connected { .. });
                    self.connection = ConnectionState::Connected {
                        version: h.version,
                        tools_ready: h.tools_ready,
                        active_jobs: h.active_jobs,
                        media_count: h.media_count,
                    };
                    if !was_connected
                        && self.tab == Tab::Sandbox
                        && self.cookies_status.is_none()
                        && !self.cookies_busy
                    {
                        self.refresh_cookies_silent();
                    }
                }
                Err(msg) => {
                    self.connection = ConnectionState::Offline { message: msg };
                }
            },
            BackendEvent::DoctorUpdated(res) => {
                self.doctor_busy = false;
                match res {
                    Ok(doctor) => {
                        let tools_ready = doctor.all_available;
                        self.doctor = Some(doctor);
                        if let ConnectionState::Connected {
                            tools_ready: ready, ..
                        } = &mut self.connection
                        {
                            *ready = tools_ready;
                        }
                        if tools_ready {
                            self.mark_local_setup_completed();
                        }
                    }
                    Err(msg) => {
                        self.error = Some(format!("Tool check failed: {msg}"));
                    }
                }
            }
            BackendEvent::DoctorUpdateFinished(res) => {
                self.doctor_update_busy = false;
                let retry_after = self.pending_retry_after_update.take();
                match res {
                    Ok(resp) => {
                        let tools_ready = resp.doctor.all_available;
                        self.doctor = Some(resp.doctor);
                        if let ConnectionState::Connected {
                            tools_ready: ready, ..
                        } = &mut self.connection
                        {
                            *ready = tools_ready;
                        }
                        if tools_ready {
                            self.mark_local_setup_completed();
                        }
                        if resp.ok {
                            self.error = None;
                            if let Some(job_id) = retry_after {
                                self.retry_job(job_id);
                                self.notice =
                                    Some("yt-dlp updated. Job queued for retry.".to_owned());
                            } else {
                                self.notice = Some(
                                    resp.message.unwrap_or_else(|| "yt-dlp updated.".to_owned()),
                                );
                            }
                        } else {
                            self.notice = None;
                            self.error = Some(
                                resp.error
                                    .or(resp.message)
                                    .unwrap_or_else(|| "yt-dlp update failed.".to_owned()),
                            );
                        }
                    }
                    Err(msg) => {
                        self.notice = None;
                        self.error = Some(format!("yt-dlp update failed: {msg}"));
                    }
                }
            }
            BackendEvent::QueueUpdated(res) => match res {
                Ok(queue) => {
                    let progress_map: HashMap<JobId, ProgressEvent> =
                        queue.progress.into_iter().map(|p| (p.job_id, p)).collect();
                    let profile_id = self.active_profile_id().to_owned();
                    if !self.has_reconciled_notifications_for_generation {
                        self.has_reconciled_notifications_for_generation = true;
                        let active_ids: Vec<String> = queue
                            .jobs
                            .iter()
                            .filter(|j| is_progress_job(j.state))
                            .map(|j| j.id.to_string())
                            .collect();
                        let active_refs: Vec<&str> =
                            active_ids.iter().map(String::as_str).collect();
                        self.pending_open_urls
                            .push_back(notify_reconcile_action_url(&profile_id, &active_refs));
                    }
                    let mut newly_completed = false;
                    let mut current_ids = HashSet::with_capacity(queue.jobs.len());
                    let mut next_states = HashMap::with_capacity(queue.jobs.len());

                    for job in &queue.jobs {
                        current_ids.insert(job.id);
                        next_states.insert(job.id, job.state);
                        let prev_state =
                            self.previous_job_states.get(&job.id).copied().or_else(|| {
                                self.jobs.iter().find(|j| j.id == job.id).map(|j| j.state)
                            });
                        let had_progress_notif = self.notified_job_progress.contains_key(&job.id);

                        if is_progress_job(job.state) {
                            let pct_opt = progress_map.get(&job.id).and_then(|p| p.percent);
                            let pct = pct_opt.unwrap_or(0);
                            let stage = job.state.as_str();
                            let should_notify = match self.notified_job_progress.get(&job.id) {
                                None => true,
                                Some((last_pct, last_stage)) => {
                                    last_stage != stage || pct.abs_diff(*last_pct) >= 5
                                }
                            };
                            if should_notify {
                                self.pending_open_urls.push_back(notify_progress_action_url(
                                    &profile_id,
                                    &job.id.to_string(),
                                    job_display_title(job),
                                    pct_opt,
                                    stage,
                                ));
                                self.notified_job_progress
                                    .insert(job.id, (pct, stage.to_owned()));
                            }
                        } else if job.state == JobState::Completed {
                            if prev_state.is_some_and(is_active_job) {
                                newly_completed = true;
                                let media_id_str = job.media_id.map(|id| id.to_string());
                                self.pending_open_urls.push_back(notify_complete_action_url(
                                    &profile_id,
                                    &job.id.to_string(),
                                    media_id_str.as_deref(),
                                    job_display_title(job),
                                ));
                                self.notified_job_progress.remove(&job.id);
                            } else if had_progress_notif {
                                self.pending_open_urls.push_back(notify_clear_action_url(
                                    &profile_id,
                                    &job.id.to_string(),
                                ));
                                self.notified_job_progress.remove(&job.id);
                            }
                        } else if prev_state.is_some_and(is_progress_job)
                            || had_progress_notif
                            || (matches!(job.state, JobState::Failed | JobState::Cancelled)
                                && prev_state.is_some_and(is_active_job))
                        {
                            self.pending_open_urls.push_back(notify_clear_action_url(
                                &profile_id,
                                &job.id.to_string(),
                            ));
                            self.notified_job_progress.remove(&job.id);
                        }
                    }

                    let vanished_active: Vec<JobId> = self
                        .previous_job_states
                        .iter()
                        .filter(|(id, state)| {
                            (is_active_job(**state) || self.notified_job_progress.contains_key(id))
                                && !current_ids.contains(id)
                        })
                        .map(|(id, _)| *id)
                        .collect();
                    for id in vanished_active {
                        self.pending_open_urls
                            .push_back(notify_clear_action_url(&profile_id, &id.to_string()));
                        self.notified_job_progress.remove(&id);
                    }

                    if newly_completed {
                        self.queue_haptic(Haptic::Notify(HapticOutcome::Success));
                    }
                    self.previous_job_states = next_states;
                    self.jobs = queue.jobs;
                    self.progress = progress_map;
                    self.request_queue_thumbnails();
                }
                Err(msg) => {
                    self.error = Some(format!("Queue refresh failed: {msg}"));
                }
            },
            BackendEvent::LibraryUpdated(res) => match res {
                Ok(lib) => {
                    self.media = lib.media;
                    self.summaries = lib.summaries.into_iter().map(|m| (m.media_id, m)).collect();
                    let mut hits_map: HashMap<MediaId, Vec<ApiTranscriptHit>> = HashMap::new();
                    for hit in lib.transcript_hits {
                        hits_map.entry(hit.media_id).or_default().push(hit);
                    }
                    self.transcript_hits = hits_map;
                    self.request_library_thumbnails();
                }
                Err(msg) => {
                    self.error = Some(format!("Library refresh failed: {msg}"));
                }
            },
            BackendEvent::DetailChaptersLoaded { media_id, chapters } => {
                self.store_cached_chapters(media_id, chapters.clone());
                if self.selected_media_id == Some(media_id) {
                    self.detail_chapters = chapters;
                }
            }
            BackendEvent::CookiesLoaded {
                generation,
                request_seq,
                op,
                result,
            } => {
                if generation != self.generation || request_seq != self.cookies_request_seq {
                    return;
                }
                let is_mutation = matches!(op, CookieOpKind::Import | CookieOpKind::Clear);
                self.cookies_busy = false;
                match result {
                    Ok(status) => {
                        self.cookies_status = Some(status);
                        self.cookies_error = None;
                        if is_mutation {
                            // Never retain raw cookie text in memory after successful import/clear.
                            self.cookies_input = TextEdit::default().secure();
                            self.error = None;
                            self.notice = Some(match op {
                                CookieOpKind::Import => "Browser cookies imported.".to_owned(),
                                CookieOpKind::Clear => "Browser cookies cleared.".to_owned(),
                                CookieOpKind::Fetch => String::new(),
                            });
                        }
                    }
                    Err(msg) => {
                        if is_mutation {
                            self.cookies_error = Some(msg.clone());
                            self.notice = None;
                            self.error = Some(format!("Cookie update failed: {msg}"));
                        }
                    }
                }
            }
            BackendEvent::ProbeFinished { seq, url, result } => {
                let current_trimmed = self.grab_url.text.trim();
                let matches_current = url == current_trimmed
                    || validate_media_url(current_trimmed)
                        .ok()
                        .is_some_and(|u| u.as_str() == url);
                if seq != self.probe_seq || !matches_current {
                    return;
                }
                match result {
                    Ok(probe) => {
                        if let Some(thumb_url) = probe
                            .thumbnail_url
                            .as_deref()
                            .filter(|u| u.starts_with("http://"))
                        {
                            self.request_thumbnail(
                                remote_thumb_key(thumb_url),
                                ThumbnailSource::Remote(thumb_url.to_owned()),
                            );
                        }
                        self.probe_state = ProbeState::Ready(Box::new(probe));
                    }
                    Err(message) => {
                        self.probe_state = ProbeState::Failed { url, message };
                    }
                }
            }
            BackendEvent::GrabFinished(res) => {
                self.grab_busy = false;
                let submitted = self.submitted_grab_url.take();
                match res {
                    Ok(job) => {
                        self.queue_haptic(Haptic::Impact(ImpactStrength::Light));
                        if submitted
                            .as_deref()
                            .is_some_and(|s| s == self.grab_url.text.trim())
                        {
                            self.grab_url = TextEdit::new("");
                            self.last_seen_grab_url.clear();
                            self.probe_seq = self.probe_seq.wrapping_add(1);
                            self.probe_debounce_url = None;
                            self.probe_debounce_at = None;
                            self.probe_state = ProbeState::Idle;
                        }
                        self.error = None;
                        self.notice = Some(format!("Queued: {}", job_display_title(&job)));
                        if let Some(pos) = self.jobs.iter().position(|j| j.id == job.id) {
                            self.jobs[pos] = job;
                        } else {
                            self.jobs.insert(0, job);
                        }
                    }
                    Err(msg) => {
                        self.notice = None;
                        self.error = Some(format!("Grab failed: {msg}"));
                    }
                }
            }
            BackendEvent::PlaylistGrabFinished(res) => {
                self.grab_busy = false;
                let submitted = self.submitted_grab_url.take();
                match res {
                    Ok(resp) => {
                        self.queue_haptic(Haptic::Impact(ImpactStrength::Light));
                        if submitted
                            .as_deref()
                            .is_some_and(|s| s == self.grab_url.text.trim())
                        {
                            self.grab_url = TextEdit::new("");
                            self.last_seen_grab_url.clear();
                            self.probe_seq = self.probe_seq.wrapping_add(1);
                            self.probe_debounce_url = None;
                            self.probe_debounce_at = None;
                            self.probe_state = ProbeState::Idle;
                        }
                        self.playlist_choice = PlaylistGrabChoice::SingleVideo;
                        self.error = None;
                        let queued = resp.jobs.len();
                        let total = resp.total_entries;
                        self.notice = Some(if queued < total {
                            format!("Queued {queued} of {total} playlist items.")
                        } else {
                            format!("Queued {} from playlist.", job_count_label(queued))
                        });
                        for job in resp.jobs.into_iter().rev() {
                            if let Some(pos) = self.jobs.iter().position(|j| j.id == job.id) {
                                self.jobs[pos] = job;
                            } else {
                                self.jobs.insert(0, job);
                            }
                        }
                    }
                    Err(msg) => {
                        self.notice = None;
                        self.error = Some(format!("Playlist grab failed: {msg}"));
                    }
                }
            }
            BackendEvent::CancelFinished { job_id, result } => match result {
                Ok(job) => {
                    let is_cancelled = job.state == JobState::Cancelled;
                    if let Some(pos) = self.jobs.iter().position(|j| j.id == job_id) {
                        self.jobs[pos] = job;
                    }
                    self.notice = Some(if is_cancelled {
                        "Job cancelled.".to_owned()
                    } else {
                        "Cancellation requested.".to_owned()
                    });
                }
                Err(msg) => {
                    self.error = Some(format!("Cancel failed: {msg}"));
                }
            },
            BackendEvent::RetryFinished { job_id, result } => match result {
                Ok(job) => {
                    if let Some(pos) = self.jobs.iter().position(|j| j.id == job_id) {
                        self.jobs[pos] = job;
                    } else {
                        self.jobs.insert(0, job);
                    }
                    self.error = None;
                    self.notice = Some("Job queued for retry.".to_owned());
                }
                Err(msg) => {
                    self.error = Some(format!("Retry failed: {msg}"));
                }
            },
            BackendEvent::QueueCleared(res) => match res {
                Ok(resp) => {
                    self.jobs.retain(|j| !j.state.is_terminal());
                    self.error = None;
                    self.notice = Some(if resp.cleared == 0 {
                        "No finished jobs to clear.".to_owned()
                    } else {
                        format!("Cleared {}.", job_count_label(resp.cleared))
                    });
                }
                Err(msg) => {
                    self.error = Some(format!("Clear queue failed: {msg}"));
                }
            },
            BackendEvent::MediaDetailLoaded { media_id, result } => {
                if self.selected_media_id != Some(media_id) {
                    return;
                }
                self.detail_loading = false;
                match result {
                    Ok(detail) => {
                        if detail.media.thumbnail_path.is_some() {
                            self.request_thumbnail(
                                media_thumb_key(detail.media.id),
                                ThumbnailSource::Media(detail.media.id),
                            );
                        }
                        if detail.media.chapters.is_empty() {
                            let probe_url = detail.media.url.clone();
                            let should_probe = self.detail_chapters_probed_for != Some(media_id)
                                && validate_media_url(probe_url.trim()).is_ok();
                            if should_probe && let Some(backend) = &self.backend {
                                self.detail_chapters_probed_for = Some(media_id);
                                backend.send(BackendCommand::ProbeDetail {
                                    generation: self.generation,
                                    media_id,
                                    url: probe_url,
                                });
                            }
                        } else {
                            self.store_cached_chapters(media_id, detail.media.chapters.clone());
                            self.detail_chapters = detail.media.chapters.clone();
                            self.detail_chapters_probed_for = Some(media_id);
                        }
                        let media_clone = detail.media.clone();
                        self.media_detail = Some(detail);
                        if self.auto_play_detail_media_id == Some(media_id) {
                            self.auto_play_detail_media_id = None;
                            if !self.is_in_background() {
                                self.ensure_playing_media_inline(&media_clone);
                            }
                        }
                        if self.auto_share_detail_media_id == Some(media_id) {
                            self.auto_share_detail_media_id = None;
                            self.trigger_media_action(
                                media_clone.id,
                                media_clone.title,
                                media_clone.file_path,
                                ExportAction::Share,
                            );
                        }
                    }
                    Err(msg) => {
                        self.auto_play_detail_media_id = None;
                        self.auto_share_detail_media_id = None;
                        self.error = Some(format!("Failed to load details: {msg}"));
                    }
                }
            }
            BackendEvent::MediaDeleted { media_id, result } => {
                self.delete_busy = false;
                match result {
                    Ok(resp) if resp.ok => {
                        if self.player.is_loaded_for(&media_id.to_string()) {
                            self.player.stop();
                        }
                        self.media.retain(|m| m.id != media_id);
                        self.summaries.remove(&media_id);
                        self.transcript_hits.remove(&media_id);
                        self.remove_exported_path(&ExportTarget::Media(media_id));
                        self.thumbnails.remove(&media_thumb_key(media_id));
                        if self.selected_media_id == Some(media_id) {
                            self.close_media_detail();
                        }
                        self.error = None;
                        self.notice = Some("Deleted from library.".to_owned());
                    }
                    Ok(resp) => {
                        self.notice = None;
                        self.error = Some(resp.message);
                    }
                    Err(msg) => {
                        self.notice = None;
                        self.error = Some(format!("Delete failed: {msg}"));
                    }
                }
            }
            BackendEvent::ClipDeleted {
                media_id,
                clip_id,
                result,
            } => {
                self.delete_busy = false;
                match result {
                    Ok(resp) if resp.ok => {
                        if self.player.is_loaded_for(&format!("clip:{clip_id}")) {
                            self.player.stop();
                        }
                        self.remove_exported_path(&ExportTarget::Clip(clip_id));
                        if self.selected_media_id == Some(media_id)
                            && let Some(detail) = &mut self.media_detail
                        {
                            detail.clips.retain(|c| c.id != clip_id);
                        }
                        if let Some(meta) = self.summaries.get_mut(&media_id) {
                            meta.clip_count = meta.clip_count.saturating_sub(1);
                        }
                        self.error = None;
                        self.notice = Some("Clip deleted.".to_owned());
                    }
                    Ok(resp) => {
                        self.notice = None;
                        self.error = Some(resp.message);
                    }
                    Err(msg) => {
                        self.notice = None;
                        self.error = Some(format!("Delete clip failed: {msg}"));
                    }
                }
            }
            BackendEvent::ThumbnailLoaded { key, image } => {
                self.pending_thumbnails.remove(&key);
                if let Some(img) = image {
                    self.remove_failed_thumbnail(&key);
                    self.thumbnails.insert(key, img);
                } else {
                    self.mark_thumbnail_failed(key);
                }
            }
            BackendEvent::TranscriptFinished { media_id, result } => {
                self.transcript_busy = false;
                match result {
                    Ok(resp) => {
                        if self.selected_media_id == Some(media_id)
                            && let Some(detail) = &mut self.media_detail
                        {
                            detail.transcript = Some(resp.transcript);
                        }
                        self.notice = Some("Transcript ready.".to_owned());
                    }
                    Err(msg) => {
                        self.error = Some(format!("Transcript failed: {msg}"));
                    }
                }
            }
            BackendEvent::ClipFinished { media_id, result } => {
                self.clip_busy = false;
                match result {
                    Ok(resp) => {
                        self.queue_haptic(Haptic::Notify(HapticOutcome::Success));
                        if self.selected_media_id == Some(media_id)
                            && let Some(detail) = &mut self.media_detail
                        {
                            detail.clips.push(resp.clip);
                        }
                        self.clip_from = TextEdit::new("");
                        self.clip_to = TextEdit::new("");
                        self.notice = Some("Clip created.".to_owned());
                    }
                    Err(msg) => {
                        self.error = Some(format!("Clip failed: {msg}"));
                    }
                }
            }
            BackendEvent::ExportFinished {
                target,
                title,
                mime,
                action,
                result,
            } => {
                if self.export_busy_target == Some(target) {
                    self.export_busy_target = None;
                }
                match result {
                    Ok(path) => {
                        self.record_exported_path(target, path.clone());
                        self.error = None;
                        self.notice = Some(match action {
                            ExportAction::Share => "Opening share sheet...".to_owned(),
                            ExportAction::SaveToDevice => "Saving to device...".to_owned(),
                            ExportAction::OpenWith => "Opening player...".to_owned(),
                        });
                        self.pending_export_action = Some(PendingExportAction {
                            action,
                            title,
                            mime,
                            path,
                        });
                    }
                    Err(msg) => {
                        self.notice = None;
                        self.error = Some(format!("Transfer failed: {msg}"));
                    }
                }
            }
            BackendEvent::SandboxShutdownFinished(res) => {
                self.shutdown_busy = false;
                match res {
                    Ok(resp) => {
                        self.connection = ConnectionState::Offline {
                            message: resp.message.clone(),
                        };
                        self.error = None;
                        self.notice = Some(resp.message);
                    }
                    Err(msg) => {
                        self.notice = None;
                        self.error = Some(format!("Stop sandbox failed: {msg}"));
                    }
                }
            }
            BackendEvent::HostStatusUpdated(status) => {
                self.apply_host_status(status);
            }
            BackendEvent::ConfigPersistError(msg) => {
                self.error = Some(format!("Could not save settings: {msg}"));
            }
        }
    }

    pub(crate) fn apply_host_status(&mut self, status: HostStatus) {
        if status.last_media_save.seq > 0 && status.last_media_save.seq != self.last_media_save_seq
        {
            self.last_media_save_seq = status.last_media_save.seq;
            if status.last_media_save.ok {
                if let Some(name) = status.last_media_save.file_name.as_deref()
                    && !name.is_empty()
                {
                    self.record_saved_file_name(name.to_owned());
                }
                self.error = None;
                self.notice = Some(status.last_media_save.destination.as_deref().map_or_else(
                    || "Saved to device.".to_owned(),
                    |dest| format!("Saved to {dest}."),
                ));
            } else if let Some(err) = status.last_media_save.error.as_deref() {
                self.notice = None;
                self.error = Some(format!("Save failed: {err}"));
            }
        }
        if status.clipboard_seq != self.last_clipboard_seq {
            self.last_clipboard_seq = status.clipboard_seq;
        }
        self.last_app_in_background = status.app_in_background;
        if status.app_in_background && self.player.is_loaded() {
            if let Some(target) = self.player.target.clone() {
                self.resume_bookmark = Some(ResumeBookmark {
                    target,
                    position_secs: self.player.position_secs,
                    rate: self.player.rate,
                });
            }
            self.player.stop();
        }
        let mut actions: Vec<PendingNotificationAction> = if !status.pending_actions.is_empty() {
            status.pending_actions.clone()
        } else if status.pending_action.seq > 0 {
            vec![status.pending_action.clone()]
        } else {
            Vec::new()
        };
        self.host_status = Some(status);

        actions.sort_by_key(|a| a.seq);
        let initial_seq = self.config.last_handled_action_seq;
        for action in actions {
            if action.seq == 0
                || action.seq <= self.config.last_handled_action_seq
                || action.kind.trim().is_empty()
            {
                continue;
            }
            if let Some(pid) = action
                .profile_id
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                && pid != self.active_profile_id()
            {
                if self.config.profiles.iter().any(|p| p.id == pid) {
                    self.connect_to_profile(pid);
                } else {
                    // Profile was removed; safely discard & acknowledge this action.
                    self.config.last_handled_action_seq = action.seq;
                    self.pending_open_urls
                        .push_back(notify_ack_action_url(action.seq));
                    continue;
                }
            }
            let dispatched = self.handle_notification_action(&action);
            if dispatched {
                self.config.last_handled_action_seq = action.seq;
                self.pending_open_urls
                    .push_back(notify_ack_action_url(action.seq));
            }
        }
        if self.config.last_handled_action_seq != initial_seq {
            self.persist_config();
        }
    }

    fn handle_notification_action(&mut self, action: &PendingNotificationAction) -> bool {
        match action.kind.trim() {
            "open_queue" => {
                self.set_tab(Tab::Queue);
                true
            }
            "cancel" => {
                if let Some(raw) = action.job_id.as_deref()
                    && let Ok(job_id) = serde_json::from_value::<JobId>(serde_json::Value::String(
                        raw.trim().to_owned(),
                    ))
                {
                    self.cancel_job(job_id);
                }
                true
            }
            "play" => {
                if let Some(raw) = action.media_id.as_deref()
                    && let Ok(media_id) = serde_json::from_value::<MediaId>(
                        serde_json::Value::String(raw.trim().to_owned()),
                    )
                {
                    self.tab = Tab::Library;
                    self.sandbox_switcher_open = false;
                    self.open_media_detail(media_id);
                    if !self.is_in_background() {
                        if let Some(media) = self.media.iter().find(|m| m.id == media_id).cloned() {
                            self.auto_play_detail_media_id = None;
                            self.ensure_playing_media_inline(&media);
                        } else {
                            self.auto_play_detail_media_id = Some(media_id);
                        }
                    }
                }
                true
            }
            "clip" => {
                if let Some(raw) = action.media_id.as_deref()
                    && let Ok(media_id) = serde_json::from_value::<MediaId>(
                        serde_json::Value::String(raw.trim().to_owned()),
                    )
                {
                    self.tab = Tab::Library;
                    self.sandbox_switcher_open = false;
                    self.open_media_detail(media_id);
                    self.focus_clip_studio = true;
                    self.transcript_collapsed = true;
                }
                true
            }
            "share" => {
                if let Some(raw) = action.media_id.as_deref()
                    && let Ok(media_id) = serde_json::from_value::<MediaId>(
                        serde_json::Value::String(raw.trim().to_owned()),
                    )
                {
                    self.tab = Tab::Library;
                    self.sandbox_switcher_open = false;
                    self.open_media_detail(media_id);
                    if let Some(media) = self.media.iter().find(|m| m.id == media_id).cloned() {
                        self.trigger_media_action(
                            media.id,
                            media.title,
                            media.file_path,
                            ExportAction::Share,
                        );
                    } else {
                        self.auto_share_detail_media_id = Some(media_id);
                    }
                }
                true
            }
            _ => true,
        }
    }
}

const fn preparing_notice(action: ExportAction) -> &'static str {
    match action {
        ExportAction::Share => "Preparing file to share...",
        ExportAction::SaveToDevice => "Preparing file to save...",
        ExportAction::OpenWith => "Preparing media to play...",
    }
}

pub(crate) fn job_count_label(count: usize) -> String {
    if count == 1 {
        "1 job".to_owned()
    } else {
        format!("{count} jobs")
    }
}

pub(crate) const fn is_retryable_job(state: JobState) -> bool {
    matches!(state, JobState::Failed | JobState::Cancelled)
}

pub(crate) const fn is_progress_job(state: JobState) -> bool {
    matches!(
        state,
        JobState::Probing | JobState::Downloading | JobState::PostProcessing
    )
}

pub(crate) const fn is_active_job(state: JobState) -> bool {
    matches!(
        state,
        JobState::Queued | JobState::Probing | JobState::Downloading | JobState::PostProcessing
    )
}

pub(crate) fn job_display_title(job: &JobRecord) -> &str {
    job.title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(&job.url)
}

pub(crate) fn is_dns_background_error(err: &str) -> bool {
    err.contains("No address associated with hostname")
        || err.contains("Errno 7")
        || err.contains("Temporary failure in name resolution")
}

fn trimmed_non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}
