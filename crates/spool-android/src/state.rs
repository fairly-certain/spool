//! Application state and user actions for `spool-android`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::Duration;

use rune::{
    Haptic, HapticOutcome, Image, ImpactStrength, Share, SharedContent, TextEdit, Tx, Waker,
};
use spool_core::validate_media_url;
use spool_protocol::{
    ApiClipRequest, ApiDoctorResponse, ApiGrabRequest, ApiMediaDetailResponse,
    ApiPlaylistGrabRequest, ApiTranscriptHit, ClipId, JobId, JobRecord, JobState, MediaId,
    MediaProbe, MediaRecord, MediaSummaryMeta, OutputFormat, Preset, ProgressEvent, VideoQuality,
};

use crate::backend::{
    BackendCommand, BackendEvent, BackendHandle, ExportAction, ExportTarget, ThumbnailSource,
};
use crate::config::{
    AppearanceMode, DEFAULT_ENDPOINT, EMULATOR_ENDPOINT, SandboxConfig, default_config_path,
    default_export_dir, extract_shared_url, is_audio_path, is_playlist_url, load_config,
    media_open_action_url, media_save_action_url, mime_for_path, normalize_endpoint,
    normalize_token,
};
use crate::host::{
    HostStatus, OnboardingStage, default_host_status_path, derive_active_termux_stage,
    derive_onboarding_stage, load_host_status,
};
use crate::thumbs::{ThumbnailCache, job_thumb_key, media_thumb_key, remote_thumb_key};

const PROBE_DEBOUNCE_SECS: f64 = 0.45;
const MAX_THUMBNAILS_PER_REFRESH: usize = 24;
const MAX_FAILED_THUMBNAILS: usize = 256;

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
#[derive(Debug)]
pub(crate) struct AppState {
    pub(crate) tab: Tab,
    pub(crate) config: SandboxConfig,
    pub(crate) endpoint_input: TextEdit,
    pub(crate) token_input: TextEdit,
    pub(crate) grab_url: TextEdit,
    pub(crate) quality: VideoQuality,
    pub(crate) output_format: OutputFormat,
    pub(crate) search_input: TextEdit,
    pub(crate) clip_from: TextEdit,
    pub(crate) clip_to: TextEdit,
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
    pub(crate) media_detail: Option<ApiMediaDetailResponse>,
    pub(crate) detail_loading: bool,
    pub(crate) grab_busy: bool,
    pub(crate) doctor_busy: bool,
    pub(crate) doctor_update_busy: bool,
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
    pub(crate) saved_file_names: HashSet<String>,
    pub(crate) probe_state: ProbeState,
    pub(crate) playlist_choice: PlaylistGrabChoice,
    pub(crate) share_quick_grab_url: Option<String>,
    pub(crate) thumbnails: ThumbnailCache,
    pending_thumbnails: HashSet<String>,
    failed_thumbnails: HashSet<String>,
    failed_thumbnail_order: VecDeque<String>,
    exported_paths: HashMap<ExportTarget, PathBuf>,
    pending_export_action: Option<PendingExportAction>,
    last_media_save_seq: u64,
    last_clipboard_seq: u64,
    probe_seq: u64,
    probe_debounce_url: Option<String>,
    probe_debounce_at: Option<f64>,
    last_seen_grab_url: String,
    pub(crate) notice: Option<String>,
    pub(crate) error: Option<String>,
    pending_haptic: Option<Haptic>,
    generation: u64,
    submitted_grab_url: Option<String>,
    backend: Option<BackendHandle>,
}

impl Default for AppState {
    fn default() -> Self {
        let config = SandboxConfig::default();
        Self {
            tab: Tab::Queue,
            endpoint_input: TextEdit::new(&config.endpoint_url),
            token_input: TextEdit::new(""),
            grab_url: TextEdit::new(""),
            quality: VideoQuality::Best,
            output_format: OutputFormat::Auto,
            search_input: TextEdit::new(""),
            clip_from: TextEdit::new(""),
            clip_to: TextEdit::new(""),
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
            media_detail: None,
            detail_loading: false,
            grab_busy: false,
            doctor_busy: false,
            doctor_update_busy: false,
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
            saved_file_names: HashSet::new(),
            probe_state: ProbeState::Idle,
            playlist_choice: PlaylistGrabChoice::SingleVideo,
            share_quick_grab_url: None,
            thumbnails: ThumbnailCache::default(),
            pending_thumbnails: HashSet::new(),
            failed_thumbnails: HashSet::new(),
            failed_thumbnail_order: VecDeque::new(),
            exported_paths: HashMap::new(),
            pending_export_action: None,
            last_media_save_seq: 0,
            last_clipboard_seq: 0,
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
        state.host_status = host_status_path.as_deref().and_then(load_host_status);
        if let Some(status) = &state.host_status {
            state.last_media_save_seq = status.last_media_save.seq;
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
        state
    }

    /// Creates pure UI state (no worker thread) seeded with `config`, suitable for unit tests.
    #[must_use]
    pub(crate) fn from_config(config: SandboxConfig) -> Self {
        let endpoint_input = TextEdit::new(&config.endpoint_url);
        let token_input = TextEdit::new(config.bearer_token.as_deref().unwrap_or(""));
        Self {
            config,
            endpoint_input,
            token_input,
            ..Self::default()
        }
    }

    pub(crate) fn set_waker(&self, waker: Waker) {
        if let Some(backend) = &self.backend {
            backend.set_waker(waker);
        }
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
        self.selected_media_id = None;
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
        let entering_library = matches!(tab, Tab::Library) && !matches!(self.tab, Tab::Library);
        self.tab = tab;
        if !matches!(tab, Tab::Library) {
            self.selected_media_id = None;
        } else if entering_library && matches!(self.connection, ConnectionState::Connected { .. }) {
            self.refresh_library();
        }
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
            self.selected_media_id = None;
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
        self.selected_media_id = None;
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
        self.selected_media_id = Some(media_id);
        self.highlighted_timestamp_ms = timestamp_ms;
        self.thumbnails.touch(&media_thumb_key(media_id));
        self.media_detail = None;
        self.confirm_delete_media = None;
        self.confirm_delete_clip = None;
        self.clip_from = TextEdit::new("");
        self.clip_to = TextEdit::new("");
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

    pub(crate) fn close_media_detail(&mut self) {
        self.selected_media_id = None;
        self.highlighted_timestamp_ms = None;
        self.media_detail = None;
        self.confirm_delete_media = None;
        self.confirm_delete_clip = None;
        self.detail_loading = false;
        self.transcript_busy = false;
        self.clip_busy = false;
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
        self.endpoint_input = TextEdit::new(endpoint);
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
        let next = SandboxConfig {
            endpoint_url,
            bearer_token,
            appearance: self.config.appearance,
            local_setup_completed: self.config.local_setup_completed,
            manual_termux_mode: self.config.manual_termux_mode,
            auto_grab_on_share: self.config.auto_grab_on_share,
            auto_transcribe_on_grab: self.config.auto_transcribe_on_grab,
        };
        self.generation = self.generation.wrapping_add(1);
        self.config = next.clone();
        self.endpoint_input = TextEdit::new(&next.endpoint_url);
        self.connection = ConnectionState::Connecting;
        self.doctor = None;
        self.jobs.clear();
        self.progress.clear();
        self.media.clear();
        self.summaries.clear();
        self.transcript_hits.clear();
        self.selected_media_id = None;
        self.highlighted_timestamp_ms = None;
        self.media_detail = None;
        self.detail_loading = false;
        self.grab_busy = false;
        self.submitted_grab_url = None;
        self.doctor_busy = false;
        self.doctor_update_busy = false;
        self.transcript_busy = false;
        self.clip_busy = false;
        self.delete_busy = false;
        self.export_busy_target = None;
        self.confirm_delete_media = None;
        self.confirm_delete_clip = None;
        self.shutdown_busy = false;
        self.probe_seq = self.probe_seq.wrapping_add(1);
        self.probe_state = ProbeState::Idle;
        self.probe_debounce_url = None;
        self.probe_debounce_at = None;
        self.playlist_choice = PlaylistGrabChoice::SingleVideo;
        self.thumbnails.clear();
        self.pending_thumbnails.clear();
        self.clear_failed_thumbnails();
        self.exported_paths.clear();
        self.pending_export_action = None;
        self.error = None;
        self.notice = Some(format!("Connecting to {}...", next.endpoint_url));
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::Configure {
                generation: self.generation,
                config: next,
                persist: true,
            });
        }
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

    /// Handles Android Back / `Key::Escape` before exiting the activity.
    pub(crate) fn handle_back(&mut self) -> bool {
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

    /// Drains pending worker events on the Rune UI thread, runs debounced probes, and dispatches
    /// any pending local file actions (`Share`, `SaveToDevice`, `OpenWith`).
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
                    self.connection = ConnectionState::Connected {
                        version: h.version,
                        tools_ready: h.tools_ready,
                        active_jobs: h.active_jobs,
                        media_count: h.media_count,
                    };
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
                            self.notice =
                                Some(resp.message.unwrap_or_else(|| "yt-dlp updated.".to_owned()));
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
                    let newly_completed = queue.jobs.iter().any(|next| {
                        next.state == JobState::Completed
                            && self
                                .jobs
                                .iter()
                                .any(|prev| prev.id == next.id && is_active_job(prev.state))
                    });
                    if newly_completed {
                        self.queue_haptic(Haptic::Notify(HapticOutcome::Success));
                    }
                    self.jobs = queue.jobs;
                    self.progress = queue.progress.into_iter().map(|p| (p.job_id, p)).collect();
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
                        self.media_detail = Some(detail);
                    }
                    Err(msg) => {
                        self.error = Some(format!("Failed to load details: {msg}"));
                    }
                }
            }
            BackendEvent::MediaDeleted { media_id, result } => {
                self.delete_busy = false;
                match result {
                    Ok(resp) if resp.ok => {
                        self.media.retain(|m| m.id != media_id);
                        self.summaries.remove(&media_id);
                        self.transcript_hits.remove(&media_id);
                        self.exported_paths.remove(&ExportTarget::Media(media_id));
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
                        self.exported_paths.remove(&ExportTarget::Clip(clip_id));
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
                        self.exported_paths.insert(target, path.clone());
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
                if status.last_media_save.seq > 0
                    && status.last_media_save.seq != self.last_media_save_seq
                {
                    self.last_media_save_seq = status.last_media_save.seq;
                    if status.last_media_save.ok {
                        if let Some(name) = status.last_media_save.file_name.as_deref()
                            && !name.is_empty()
                        {
                            self.saved_file_names.insert(name.to_owned());
                        }
                        self.error = None;
                        self.notice =
                            Some(status.last_media_save.destination.as_deref().map_or_else(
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
                self.host_status = Some(status);
            }
            BackendEvent::ConfigPersistError(msg) => {
                self.error = Some(format!("Could not save settings: {msg}"));
            }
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
