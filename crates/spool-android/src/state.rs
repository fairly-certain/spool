//! Application state and user actions for `spool-android`.

use std::collections::HashMap;
use std::path::PathBuf;

use rune::{Haptic, HapticOutcome, ImpactStrength, Share, SharedContent, TextEdit, Tx, Waker};
use spool_core::validate_media_url;
use spool_protocol::{
    ApiClipRequest, ApiDoctorResponse, ApiGrabRequest, ApiMediaDetailResponse, ClipId, JobId,
    JobRecord, JobState, MediaId, MediaRecord, MediaSummaryMeta, OutputFormat, Preset,
    ProgressEvent, VideoQuality,
};

use crate::backend::{BackendCommand, BackendEvent, BackendHandle};
use crate::config::{
    AppearanceMode, DEFAULT_ENDPOINT, EMULATOR_ENDPOINT, SandboxConfig, default_config_path,
    default_export_dir, extract_shared_url, load_config, normalize_endpoint, normalize_token,
};
use crate::host::{
    HostStatus, OnboardingStage, default_host_status_path, derive_active_termux_stage,
    derive_onboarding_stage, load_host_status,
};

/// Active bottom navigation tab.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Tab {
    #[default]
    Queue,
    Library,
    Sandbox,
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
    pub(crate) selected_media_id: Option<MediaId>,
    pub(crate) media_detail: Option<ApiMediaDetailResponse>,
    pub(crate) detail_loading: bool,
    pub(crate) grab_busy: bool,
    pub(crate) doctor_busy: bool,
    pub(crate) doctor_update_busy: bool,
    pub(crate) transcript_busy: bool,
    pub(crate) clip_busy: bool,
    pub(crate) export_busy: bool,
    pub(crate) shutdown_busy: bool,
    pub(crate) host_status: Option<HostStatus>,
    pub(crate) force_onboarding: bool,
    pub(crate) onboarding_dismissed: bool,
    pub(crate) battery_step_skipped: bool,
    pub(crate) pending_share_file: Option<(String, PathBuf)>,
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
            selected_media_id: None,
            media_detail: None,
            detail_loading: false,
            grab_busy: false,
            doctor_busy: false,
            doctor_update_busy: false,
            transcript_busy: false,
            clip_busy: false,
            export_busy: false,
            shutdown_busy: false,
            host_status: None,
            force_onboarding: false,
            onboarding_dismissed: false,
            battery_step_skipped: false,
            pending_share_file: None,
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

    fn prefill_shared_url(&mut self, url: &str) {
        self.grab_url = TextEdit::new(url);
        self.tab = Tab::Queue;
        self.selected_media_id = None;
        self.error = None;
        self.notice = Some("Shared URL ready. Tap Grab to download.".to_owned());
    }

    /// Validates the Grab URL and enqueues `POST /v1/grab` on the sandbox worker.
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

        let req = ApiGrabRequest {
            url: validated,
            preset: Some(preset),
            quality: Some(self.quality),
            output_format: Some(self.output_format),
        };

        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            self.notice = None;
            return;
        };
        self.error = None;
        self.notice = Some("Sending grab request...".to_owned());
        self.grab_busy = true;
        self.submitted_grab_url = Some(raw.to_owned());
        backend.send(BackendCommand::Grab(req));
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

    pub(crate) fn export_media(&mut self, id: MediaId, title: String, file_path: String) {
        if self.export_busy {
            return;
        }
        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.error = None;
        self.notice = Some("Downloading media for share...".to_owned());
        self.export_busy = true;
        backend.send(BackendCommand::ExportMedia {
            id,
            title,
            file_path,
        });
    }

    pub(crate) fn export_clip(&mut self, id: ClipId, title: String, file_path: String) {
        if self.export_busy {
            return;
        }
        let Some(backend) = &self.backend else {
            self.error = Some("Sandbox connection is not active.".to_owned());
            return;
        };
        self.error = None;
        self.notice = Some("Downloading clip for share...".to_owned());
        self.export_busy = true;
        backend.send(BackendCommand::ExportClip {
            id,
            title,
            file_path,
        });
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
        let Some(backend) = &self.backend else {
            return;
        };
        let query = trimmed_non_empty(&self.search_input.text);
        backend.send(BackendCommand::RefreshLibrary { query });
    }

    pub(crate) fn open_media_detail(&mut self, media_id: MediaId) {
        self.selected_media_id = Some(media_id);
        self.media_detail = None;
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
        self.media_detail = None;
        self.detail_loading = false;
        self.transcript_busy = false;
        self.clip_busy = false;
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
        self.selected_media_id = None;
        self.media_detail = None;
        self.detail_loading = false;
        self.grab_busy = false;
        self.submitted_grab_url = None;
        self.doctor_busy = false;
        self.doctor_update_busy = false;
        self.transcript_busy = false;
        self.clip_busy = false;
        self.export_busy = false;
        self.shutdown_busy = false;
        self.pending_share_file = None;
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

    /// Drains pending worker events on the Rune UI thread and opens any pending file share sheet.
    pub(crate) fn poll_backend(&mut self, _now: f64, tx: &mut Tx) -> bool {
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
        if let Some(haptic) = self.pending_haptic.take() {
            tx.haptic(haptic);
            changed = true;
        }
        if let Some((title, path)) = self.pending_share_file.take() {
            let payload = Share::new().title(title).file(path);
            tx.share(
                payload,
                "detail-share-media-file",
                |state: &mut Self, res, _| {
                    if let Err(err) = res {
                        state.error = Some(err.to_string());
                    }
                },
            );
            changed = true;
        }
        changed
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
                }
                Err(msg) => {
                    self.error = Some(format!("Queue refresh failed: {msg}"));
                }
            },
            BackendEvent::LibraryUpdated(res) => match res {
                Ok(lib) => {
                    self.media = lib.media;
                    self.summaries = lib.summaries.into_iter().map(|m| (m.media_id, m)).collect();
                }
                Err(msg) => {
                    self.error = Some(format!("Library refresh failed: {msg}"));
                }
            },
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
                        self.media_detail = Some(detail);
                    }
                    Err(msg) => {
                        self.error = Some(format!("Failed to load details: {msg}"));
                    }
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
            BackendEvent::ExportFinished { title, result } => {
                self.export_busy = false;
                match result {
                    Ok(path) => {
                        self.error = None;
                        self.notice = Some("Download ready. Opening share sheet...".to_owned());
                        self.pending_share_file = Some((title, path));
                    }
                    Err(msg) => {
                        self.notice = None;
                        self.error = Some(format!("Download failed: {msg}"));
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
                self.host_status = Some(status);
            }
            BackendEvent::ConfigPersistError(msg) => {
                self.error = Some(format!("Could not save settings: {msg}"));
            }
        }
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
