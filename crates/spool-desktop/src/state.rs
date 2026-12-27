//! Application state, navigation sections, filtering, and backend command dispatch.

use std::collections::HashMap;

use rune::{ColorScheme, Image, TextEdit};
use spool_protocol::{
    BrowserCookies, ClipRecord, JobId, JobRecord, JobState, MediaId, MediaRecord, OutputFormat,
    Preset, ProgressEvent, SubscriptionId, SubscriptionRecord, ToolStatus, TranscriptRecord,
    VideoQuality,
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
    Subscriptions,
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
            Self::Tools => "Tool Health",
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
    pub(crate) quality_select_open: bool,
    pub(crate) format_select_open: bool,
    pub(crate) cookies_select_open: bool,
    pub(crate) inspector_open: bool,
    pub(crate) search_query: TextEdit,
    pub(crate) clip_from_input: TextEdit,
    pub(crate) clip_to_input: TextEdit,
    pub(crate) jobs: Vec<JobRecord>,
    pub(crate) media: Vec<MediaRecord>,
    pub(crate) subscriptions: Vec<SubscriptionRecord>,
    pub(crate) transcripts: HashMap<MediaId, TranscriptRecord>,
    pub(crate) clips: HashMap<MediaId, Vec<ClipRecord>>,
    pub(crate) tools: Vec<ToolStatus>,
    pub(crate) progress: HashMap<JobId, ProgressEvent>,
    pub(crate) thumbnails: HashMap<String, Image>,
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
    backend: Option<BackendHandle>,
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
            quality_select_open: false,
            format_select_open: false,
            cookies_select_open: false,
            inspector_open: false,
            search_query: TextEdit::default(),
            clip_from_input: TextEdit::default(),
            clip_to_input: TextEdit::default(),
            jobs: Vec::new(),
            media: Vec::new(),
            subscriptions: Vec::new(),
            transcripts: HashMap::new(),
            clips: HashMap::new(),
            tools: Vec::new(),
            progress: HashMap::new(),
            thumbnails: HashMap::new(),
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

    /// Installs the UI waker so background progress and state updates trigger immediate redraws.
    pub(crate) fn set_waker(&mut self, waker: rune::Waker) {
        if let Some(backend) = &self.backend {
            backend.set_waker(waker);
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
                    self.subscriptions = snapshot.subscriptions;
                    self.transcripts = snapshot.transcripts;
                    self.clips = snapshot.clips;
                    self.thumbnails = snapshot.thumbnails;
                    if !snapshot.tools.is_empty() {
                        self.tools = snapshot.tools;
                    }
                    // Keep progress entries for active & paused jobs; prune terminal or removed ones.
                    self.progress.retain(|job_id, _| {
                        self.jobs
                            .iter()
                            .any(|job| job.id == *job_id && !job.state.is_terminal())
                    });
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

    /// Switches the active sidebar section, clears transient notices, and scopes selection.
    pub(crate) fn set_section(&mut self, section: Section) {
        self.section = section;
        self.notice = None;
        self.hovered_job_id = None;
        self.hovered_media_id = None;
        self.hovered_subscription_id = None;
        self.close_selects();
        self.ensure_selection();
    }

    /// Closes all dropdown select menus.
    pub(crate) fn close_selects(&mut self) {
        self.quality_select_open = false;
        self.format_select_open = false;
        self.cookies_select_open = false;
    }

    /// Toggles the right inspector pane visibility.
    pub(crate) fn toggle_inspector(&mut self) {
        self.inspector_open = !self.inspector_open;
    }

    /// Toggles inline expansion for a job card.
    pub(crate) fn toggle_job_expanded(&mut self, job_id: JobId) {
        if self.expanded_job_id == Some(job_id) {
            self.expanded_job_id = None;
        } else {
            self.expanded_job_id = Some(job_id);
        }
    }

    /// Toggles inline expansion for a media card.
    pub(crate) fn toggle_media_expanded(&mut self, media_id: MediaId) {
        if self.expanded_media_id == Some(media_id) {
            self.expanded_media_id = None;
        } else {
            self.expanded_media_id = Some(media_id);
        }
    }

    /// Selects a media item and opens the right inspector pane.
    pub(crate) fn open_inspector_for_media(&mut self, media_id: MediaId) {
        self.selected_media_id = Some(media_id);
        self.inspector_open = true;
    }

    /// Looks up a pre-decoded thumbnail image by path.
    #[must_use]
    pub(crate) fn thumbnail(&self, path: Option<&str>) -> Option<&Image> {
        path.and_then(|p| self.thumbnails.get(p))
    }

    /// Sets the selected quality from index, pairs audio/video formats, and syncs `selected_preset`.
    pub(crate) fn set_quality_index(&mut self, idx: usize) {
        if let Some((quality, _)) = QUALITY_OPTIONS.get(idx) {
            self.selected_quality = *quality;
            if *quality == VideoQuality::AudioOnly && !self.selected_format.is_audio() {
                self.selected_format = OutputFormat::M4a;
            } else if *quality != VideoQuality::AudioOnly && self.selected_format.is_audio() {
                self.selected_format = OutputFormat::Mp4;
            }
            self.sync_preset();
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

    /// Sets the selected output format from index, pairs audio/video quality, and syncs `selected_preset`.
    pub(crate) fn set_format_index(&mut self, idx: usize) {
        if let Some((format, _)) = FORMAT_OPTIONS.get(idx) {
            self.selected_format = *format;
            if format.is_audio() {
                self.selected_quality = VideoQuality::AudioOnly;
            } else if self.selected_quality == VideoQuality::AudioOnly {
                self.selected_quality = VideoQuality::Best;
            }
            self.sync_preset();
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

    /// Sets the selected browser cookie source from index.
    pub(crate) fn set_cookies_index(&mut self, idx: usize) {
        if let Some((cookies, _)) = COOKIES_OPTIONS.get(idx) {
            self.selected_cookies = *cookies;
        }
    }

    /// Sets the selected browser cookie source from a dropdown display label.
    pub(crate) fn set_cookies_by_label(&mut self, label: &str) {
        if let Some(idx) = COOKIES_OPTIONS.iter().position(|(_, l)| *l == label) {
            self.set_cookies_index(idx);
        }
    }

    /// Returns the active index for the browser cookies dropdown.
    #[must_use]
    pub(crate) fn cookies_index(&self) -> usize {
        COOKIES_OPTIONS
            .iter()
            .position(|(cookies, _)| *cookies == self.selected_cookies)
            .unwrap_or(0)
    }

    /// Returns the active display label for the browser cookies dropdown.
    #[must_use]
    pub(crate) fn cookies_label(&self) -> &'static str {
        COOKIES_OPTIONS
            .get(self.cookies_index())
            .map_or("No cookies", |(_, label)| *label)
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
                cookies: self.selected_cookies,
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

    /// Requests resuming the specified paused download via `yt-dlp --continue`.
    pub(crate) fn resume_job(&mut self, job_id: JobId) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::ResumeJob {
                job_id,
                quality: self.selected_quality,
                output_format: self.selected_format,
                cookies: self.selected_cookies,
            });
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

    /// Requests retrying the specified failed or cancelled job.
    pub(crate) fn retry_job(&mut self, job_id: JobId) {
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::RetryJob {
                job_id,
                cookies: self.selected_cookies,
            });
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
            _ => return,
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
            self.transcripts.remove(&media_id);
            self.clips.remove(&media_id);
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
                cookies: self.selected_cookies,
            });
            self.notice = Some("Fetching transcript...".to_owned());
        } else {
            self.notice = Some("Preview mode: transcript fetch not dispatched.".to_owned());
        }
    }

    /// Adds a new channel or playlist subscription from `subscription_url_input`.
    pub(crate) fn submit_add_subscription(&mut self) {
        let trimmed = self.subscription_url_input.text.trim().to_owned();
        if trimmed.is_empty() {
            self.error = Some("Enter a channel or playlist URL to follow.".to_owned());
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
            self.ensure_selection();
            self.notice = Some("Preview mode: removed subscription.".to_owned());
        }
    }

    /// Polls all subscriptions for new entries, optionally queueing them for download.
    pub(crate) fn poll_subscriptions(&mut self, grab: bool) {
        self.error = None;
        if let Some(backend) = &self.backend {
            backend.send(BackendCommand::PollSubscriptions {
                grab,
                cookies: self.selected_cookies,
            });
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

    /// Validates the clip timestamp inputs and dispatches clipping for the selected media item.
    pub(crate) fn submit_clip_selected(&mut self) {
        let Some(media_id) = self.selected_media_id else {
            return;
        };
        let from = self.clip_from_input.text.trim().to_owned();
        let to = self.clip_to_input.text.trim().to_owned();
        if from.is_empty() || to.is_empty() {
            self.error = Some("Enter both start and end timestamps to clip.".to_owned());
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

    /// Moves selection up or down through the currently filtered list.
    pub(crate) fn move_selection(&mut self, down: bool) {
        match self.section {
            Section::QueueActive | Section::QueueCompleted | Section::QueueFailed => {
                let ids: Vec<JobId> = self.filtered_jobs().iter().map(|j| j.id).collect();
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
                let ids: Vec<MediaId> = self.filtered_media().iter().map(|m| m.id).collect();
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
                self.selected_media_id = Some(ids[next_idx]);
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
            Section::Tools => {}
        }
    }

    pub(crate) fn ensure_selection(&mut self) {
        match self.section {
            Section::QueueActive | Section::QueueCompleted | Section::QueueFailed => {
                let visible_ids: Vec<JobId> = self.filtered_jobs().iter().map(|j| j.id).collect();
                if !self
                    .selected_job_id
                    .is_some_and(|id| visible_ids.contains(&id))
                {
                    self.selected_job_id = visible_ids.first().copied();
                }
            }
            Section::LibraryAll | Section::LibraryTranscripts => {
                let visible_ids: Vec<MediaId> =
                    self.filtered_media().iter().map(|m| m.id).collect();
                if !self
                    .selected_media_id
                    .is_some_and(|id| visible_ids.contains(&id))
                {
                    self.selected_media_id = visible_ids.first().copied();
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
            Section::Tools => {}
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
