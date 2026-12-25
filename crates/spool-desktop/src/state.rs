//! Application state, navigation sections, filtering, and backend command dispatch.

use std::collections::HashMap;

use rune::{ColorScheme, TextEdit};
use spool_protocol::{
    ClipRecord, JobId, JobRecord, JobState, MediaId, MediaRecord, OutputFormat, Preset,
    ProgressEvent, ToolStatus, TranscriptRecord, VideoQuality,
};

use crate::backend::{BackendCommand, BackendEvent, BackendHandle};

/// Top-level sidebar navigation section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Section {
    QueueActive,
    QueueCompleted,
    QueueFailed,
    LibraryAll,
    LibraryTranscripts,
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
            Self::Tools => "Tool Health",
        }
    }
}

/// Video/audio quality options exposed in the top bar segmented control.
pub(crate) const QUALITY_OPTIONS: [(VideoQuality, &str); 6] = [
    (VideoQuality::Best, "Best"),
    (VideoQuality::Uhd4k, "4K"),
    (VideoQuality::Fhd1080p, "1080p"),
    (VideoQuality::Hd720p, "720p"),
    (VideoQuality::Sd480p, "480p"),
    (VideoQuality::AudioOnly, "Audio"),
];

/// Output file format options exposed in the top bar segmented control.
pub(crate) const FORMAT_OPTIONS: [(OutputFormat, &str); 6] = [
    (OutputFormat::Auto, "Auto"),
    (OutputFormat::Mp4, "MP4"),
    (OutputFormat::Mkv, "MKV"),
    (OutputFormat::Webm, "WebM"),
    (OutputFormat::Mp3, "MP3"),
    (OutputFormat::M4a, "M4A"),
];

/// Full desktop UI state.
#[derive(Debug)]
pub(crate) struct AppState {
    pub(crate) section: Section,
    pub(crate) url_input: TextEdit,
    pub(crate) selected_preset: Preset,
    pub(crate) selected_quality: VideoQuality,
    pub(crate) selected_format: OutputFormat,
    pub(crate) search_query: TextEdit,
    pub(crate) jobs: Vec<JobRecord>,
    pub(crate) media: Vec<MediaRecord>,
    pub(crate) transcripts: HashMap<MediaId, TranscriptRecord>,
    pub(crate) clips: HashMap<MediaId, Vec<ClipRecord>>,
    pub(crate) tools: Vec<ToolStatus>,
    pub(crate) progress: HashMap<JobId, ProgressEvent>,
    pub(crate) selected_job_id: Option<JobId>,
    pub(crate) selected_media_id: Option<MediaId>,
    pub(crate) appearance: ColorScheme,
    pub(crate) notice: Option<String>,
    pub(crate) error: Option<String>,
    backend: Option<BackendHandle>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            section: Section::QueueActive,
            url_input: TextEdit::default(),
            selected_preset: Preset::Best,
            selected_quality: VideoQuality::Best,
            selected_format: OutputFormat::Mp4,
            search_query: TextEdit::default(),
            jobs: Vec::new(),
            media: Vec::new(),
            transcripts: HashMap::new(),
            clips: HashMap::new(),
            tools: Vec::new(),
            progress: HashMap::new(),
            selected_job_id: None,
            selected_media_id: None,
            appearance: ColorScheme::System,
            notice: None,
            error: None,
            backend: None,
        }
    }
}

impl AppState {
    /// Creates live desktop state connected to the background worker thread and Unix socket.
    #[must_use]
    pub(crate) fn new_live() -> Self {
        Self {
            backend: Some(BackendHandle::spawn()),
            ..Self::default()
        }
    }

    /// Drains any pending backend events without blocking the UI thread.
    pub(crate) fn poll_backend(&mut self, _clock_s: f64, _tx: &mut rune::Tx) -> bool {
        let mut events = Vec::new();
        if let Some(backend) = &self.backend {
            while let Some(event) = backend.try_recv() {
                events.push(event);
            }
        }
        if events.is_empty() {
            return false;
        }
        for event in events {
            match event {
                BackendEvent::Loaded(snapshot) => {
                    self.jobs = snapshot.jobs;
                    self.media = snapshot.media;
                    self.transcripts = snapshot.transcripts;
                    self.clips = snapshot.clips;
                    if !snapshot.tools.is_empty() {
                        self.tools = snapshot.tools;
                    }
                    self.ensure_selection();
                }
                BackendEvent::ToolsUpdated(tools) => {
                    self.tools = tools;
                }
                BackendEvent::Progress(ev) => {
                    self.progress.insert(ev.job_id, ev);
                }
                BackendEvent::Notice(msg) => {
                    self.notice = Some(msg);
                    self.error = None;
                }
                BackendEvent::Error(err) => {
                    self.error = Some(err);
                    self.notice = None;
                }
            }
        }
        true
    }

    /// Toggles between dark and light appearance.
    pub(crate) fn toggle_theme(&mut self, currently_dark: bool) {
        self.appearance = if currently_dark {
            ColorScheme::Light
        } else {
            ColorScheme::Dark
        };
    }

    /// Sets the selected quality from the segmented control index and syncs `selected_preset`.
    pub(crate) fn set_quality_index(&mut self, idx: usize) {
        if let Some((quality, _)) = QUALITY_OPTIONS.get(idx) {
            self.selected_quality = *quality;
            self.sync_preset();
        }
    }

    /// Returns the active index for the top-bar quality segmented control.
    #[must_use]
    pub(crate) fn quality_index(&self) -> usize {
        QUALITY_OPTIONS
            .iter()
            .position(|(quality, _)| *quality == self.selected_quality)
            .unwrap_or(0)
    }

    /// Sets the selected output format from the segmented control index and syncs `selected_preset`.
    pub(crate) fn set_format_index(&mut self, idx: usize) {
        if let Some((format, _)) = FORMAT_OPTIONS.get(idx) {
            self.selected_format = *format;
            self.sync_preset();
        }
    }

    /// Returns the active index for the top-bar output format segmented control.
    #[must_use]
    pub(crate) fn format_index(&self) -> usize {
        FORMAT_OPTIONS
            .iter()
            .position(|(format, _)| *format == self.selected_format)
            .unwrap_or(0)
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

    /// Submits the current URL input, quality, and output format to the background worker.
    pub(crate) fn submit_grab(&mut self) {
        let trimmed = self.url_input.text.trim().to_owned();
        if trimmed.is_empty() {
            self.error = Some("Enter a URL to grab.".to_owned());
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
            self.section = Section::QueueActive;
            self.notice = Some("Queued grab.".to_owned());
        } else {
            self.notice = Some("Preview mode: grab not dispatched.".to_owned());
        }
    }

    /// Requests cancellation of the currently selected job.
    pub(crate) fn cancel_selected_job(&mut self) {
        let Some(job_id) = self.selected_job_id else {
            return;
        };
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::CancelJob(job_id));
        } else {
            self.notice = Some("Preview mode: cancel not dispatched.".to_owned());
        }
    }

    /// Requests retrying the currently selected failed or cancelled job.
    pub(crate) fn retry_selected_job(&mut self) {
        let Some(job_id) = self.selected_job_id else {
            return;
        };
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::RetryJob(job_id));
        } else {
            self.notice = Some("Preview mode: retry not dispatched.".to_owned());
        }
    }

    /// Re-runs `ToolDoctor::probe_all()` in the background worker.
    pub(crate) fn refresh_tools(&mut self) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::RefreshTools);
            self.notice = Some("Refreshing tool status...".to_owned());
        } else {
            self.notice = Some("Preview mode: tools already loaded.".to_owned());
        }
    }

    /// Runs `yt-dlp --update-to nightly` in the background worker.
    pub(crate) fn update_yt_dlp(&mut self) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::UpdateYtDlp);
            self.notice = Some("Updating yt-dlp...".to_owned());
        } else {
            self.notice = Some("Preview mode: update not dispatched.".to_owned());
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

    /// Returns jobs belonging to the active queue section.
    #[must_use]
    pub(crate) fn filtered_jobs(&self) -> Vec<&JobRecord> {
        self.jobs
            .iter()
            .filter(|job| match self.section {
                Section::QueueActive => is_active_job(job.state),
                Section::QueueCompleted => job.state == JobState::Completed,
                Section::QueueFailed => {
                    matches!(job.state, JobState::Failed | JobState::Cancelled)
                }
                _ => true,
            })
            .collect()
    }

    /// Returns media items matching the active library section and search query.
    #[must_use]
    pub(crate) fn filtered_media(&self) -> Vec<&MediaRecord> {
        let query = self.search_query.text.trim().to_ascii_lowercase();
        self.media
            .iter()
            .filter(|item| {
                if self.section == Section::LibraryTranscripts
                    && !self.transcripts.contains_key(&item.id)
                {
                    return false;
                }
                if query.is_empty() {
                    return true;
                }
                let in_title = item.title.to_ascii_lowercase().contains(&query);
                let in_uploader = item
                    .uploader
                    .as_deref()
                    .is_some_and(|u| u.to_ascii_lowercase().contains(&query));
                let in_transcript = self
                    .transcripts
                    .get(&item.id)
                    .is_some_and(|tr| tr.plain_text.to_ascii_lowercase().contains(&query));
                in_title || in_uploader || in_transcript
            })
            .collect()
    }

    #[must_use]
    pub(crate) fn count_active_jobs(&self) -> usize {
        self.jobs
            .iter()
            .filter(|job| is_active_job(job.state))
            .count()
    }

    #[must_use]
    pub(crate) fn count_completed_jobs(&self) -> usize {
        self.jobs
            .iter()
            .filter(|job| job.state == JobState::Completed)
            .count()
    }

    #[must_use]
    pub(crate) fn count_failed_jobs(&self) -> usize {
        self.jobs
            .iter()
            .filter(|job| matches!(job.state, JobState::Failed | JobState::Cancelled))
            .count()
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

    fn ensure_selection(&mut self) {
        if self.selected_job_id.is_none()
            || !self
                .selected_job_id
                .is_some_and(|id| self.jobs.iter().any(|job| job.id == id))
        {
            self.selected_job_id = self.jobs.first().map(|job| job.id);
        }
        if self.selected_media_id.is_none()
            || !self
                .selected_media_id
                .is_some_and(|id| self.media.iter().any(|item| item.id == id))
        {
            self.selected_media_id = self.media.first().map(|item| item.id);
        }
    }
}

#[must_use]
pub(crate) fn is_active_job(state: JobState) -> bool {
    matches!(
        state,
        JobState::Queued
            | JobState::Probing
            | JobState::Downloading
            | JobState::PostProcessing
            | JobState::Paused
    )
}
