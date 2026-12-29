//! Shared protocol types and state machine contracts for Spool.
//!
//! Leaf crate with zero OS, UI, SQLite, or async runtime dependencies.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Strongly typed identifier for a download or processing job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JobId(pub Uuid);

impl JobId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for JobId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Strongly typed identifier for a saved media item in the local library.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MediaId(pub Uuid);

impl MediaId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for MediaId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for MediaId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Strongly typed identifier for a clipped media segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClipId(pub Uuid);

impl ClipId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for ClipId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for ClipId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Strongly typed identifier for a channel or playlist subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SubscriptionId(pub Uuid);

impl SubscriptionId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for SubscriptionId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for SubscriptionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Strongly typed identifier for a reactive event hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HookId(pub Uuid);

impl HookId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for HookId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for HookId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for HookId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(Uuid::parse_str(s)?))
    }
}

/// Explicit lifecycle state for a Spool job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Probing,
    Downloading,
    PostProcessing,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl JobState {
    /// Returns the stable `snake_case` wire/storage string for this state.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Probing => "probing",
            Self::Downloading => "downloading",
            Self::PostProcessing => "post_processing",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Parses a stable `snake_case` wire/storage string into a [`JobState`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "queued" => Some(Self::Queued),
            "probing" => Some(Self::Probing),
            "downloading" => Some(Self::Downloading),
            "post_processing" => Some(Self::PostProcessing),
            "paused" => Some(Self::Paused),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// Returns `true` when transitioning from `self` to `next` is permitted.
    #[must_use]
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Queued,
                Self::Probing | Self::Paused | Self::Cancelled | Self::Failed
            ) | (
                Self::Probing,
                Self::Downloading | Self::Paused | Self::Completed | Self::Failed | Self::Cancelled
            ) | (
                Self::Downloading,
                Self::PostProcessing
                    | Self::Paused
                    | Self::Completed
                    | Self::Failed
                    | Self::Cancelled
            ) | (
                Self::PostProcessing,
                Self::Downloading | Self::Completed | Self::Failed | Self::Cancelled
            ) | (Self::Paused, Self::Queued | Self::Cancelled)
                | (Self::Failed | Self::Cancelled, Self::Queued)
        )
    }

    /// Returns `true` if the job will not perform more work without an explicit retry.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Built-in media download presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Preset {
    Best,
    Video1080p,
    Audio,
    SubsOnly,
    Clip,
}

impl Preset {
    /// Returns the stable wire/storage string for this preset.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Best => "best",
            Self::Video1080p => "video1080p",
            Self::Audio => "audio",
            Self::SubsOnly => "subs-only",
            Self::Clip => "clip",
        }
    }

    /// Parses a stable wire/storage string into a [`Preset`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "best" => Some(Self::Best),
            "video1080p" => Some(Self::Video1080p),
            "audio" => Some(Self::Audio),
            "subs-only" => Some(Self::SubsOnly),
            "clip" => Some(Self::Clip),
            _ => None,
        }
    }
}

/// Explicit video or audio quality selection for a media download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VideoQuality {
    Best,
    Uhd4k,
    Fhd1080p,
    Hd720p,
    Sd480p,
    AudioOnly,
}

impl VideoQuality {
    /// Returns the stable CLI/storage string for this quality.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Best => "best",
            Self::Uhd4k => "4k",
            Self::Fhd1080p => "1080p",
            Self::Hd720p => "720p",
            Self::Sd480p => "480p",
            Self::AudioOnly => "audio",
        }
    }

    /// Returns the human-readable label for this quality.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Best => "Best",
            Self::Uhd4k => "4K",
            Self::Fhd1080p => "1080p",
            Self::Hd720p => "720p",
            Self::Sd480p => "480p",
            Self::AudioOnly => "Audio",
        }
    }

    /// Parses a quality string (including `"2160p"` and `"audio-only"` aliases).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "best" => Some(Self::Best),
            "4k" | "2160p" => Some(Self::Uhd4k),
            "1080p" => Some(Self::Fhd1080p),
            "720p" => Some(Self::Hd720p),
            "480p" => Some(Self::Sd480p),
            "audio" | "audio-only" => Some(Self::AudioOnly),
            _ => None,
        }
    }
}

/// Target output file container or audio format for a media download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputFormat {
    Auto,
    Mp4,
    Mkv,
    Webm,
    Mp3,
    M4a,
    Wav,
    Flac,
}

impl OutputFormat {
    /// Returns the stable CLI/storage string for this output format.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Mp4 => "mp4",
            Self::Mkv => "mkv",
            Self::Webm => "webm",
            Self::Mp3 => "mp3",
            Self::M4a => "m4a",
            Self::Wav => "wav",
            Self::Flac => "flac",
        }
    }

    /// Returns the human-readable label for this output format.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Mp4 => "MP4",
            Self::Mkv => "MKV",
            Self::Webm => "WebM",
            Self::Mp3 => "MP3",
            Self::M4a => "M4A",
            Self::Wav => "WAV",
            Self::Flac => "FLAC",
        }
    }

    /// Returns `true` when this format extracts an audio-only file.
    #[must_use]
    pub const fn is_audio(self) -> bool {
        matches!(self, Self::Mp3 | Self::M4a | Self::Wav | Self::Flac)
    }

    /// Parses an output format string into an [`OutputFormat`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "mp4" => Some(Self::Mp4),
            "mkv" => Some(Self::Mkv),
            "webm" => Some(Self::Webm),
            "mp3" => Some(Self::Mp3),
            "m4a" => Some(Self::M4a),
            "wav" => Some(Self::Wav),
            "flac" => Some(Self::Flac),
            _ => None,
        }
    }
}

/// Optional browser source for `yt-dlp --cookies-from-browser`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BrowserCookies {
    #[default]
    None,
    Brave,
    Chrome,
    Firefox,
    Safari,
    Edge,
}

impl BrowserCookies {
    /// Returns the stable CLI/storage string for this cookie source.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Brave => "brave",
            Self::Chrome => "chrome",
            Self::Firefox => "firefox",
            Self::Safari => "safari",
            Self::Edge => "edge",
        }
    }

    /// Returns the `yt-dlp --cookies-from-browser` argument, or `None` when disabled.
    #[must_use]
    pub const fn ytdlp_arg(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Brave => Some("brave"),
            Self::Chrome => Some("chrome"),
            Self::Firefox => Some("firefox"),
            Self::Safari => Some("safari"),
            Self::Edge => Some("edge"),
        }
    }

    /// Returns the human-readable label for this cookie source.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "No cookies",
            Self::Brave => "Brave",
            Self::Chrome => "Chrome",
            Self::Firefox => "Firefox",
            Self::Safari => "Safari",
            Self::Edge => "Edge",
        }
    }

    /// Parses a cookie source string into a [`BrowserCookies`] value.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" | "" => Some(Self::None),
            "brave" => Some(Self::Brave),
            "chrome" => Some(Self::Chrome),
            "firefox" => Some(Self::Firefox),
            "safari" => Some(Self::Safari),
            "edge" => Some(Self::Edge),
            _ => None,
        }
    }
}

/// Resolved cookie source for authenticated `yt-dlp` extraction.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum CookieSource {
    #[default]
    None,
    Browser {
        browser: BrowserCookies,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
    },
    File {
        path: String,
    },
}

impl CookieSource {
    /// Builds a browser cookie source, normalising `BrowserCookies::None` to `CookieSource::None`
    /// and dropping empty profile names.
    #[must_use]
    pub fn from_browser(browser: BrowserCookies, profile: Option<String>) -> Self {
        if browser == BrowserCookies::None {
            return Self::None;
        }
        let clean_profile = profile.and_then(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        });
        Self::Browser {
            browser,
            profile: clean_profile,
        }
    }

    /// Builds a Netscape `cookies.txt` file cookie source, returning `None` when empty.
    #[must_use]
    pub fn from_file(path: impl Into<String>) -> Self {
        let raw = path.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            Self::None
        } else {
            Self::File {
                path: trimmed.to_owned(),
            }
        }
    }

    /// Returns `true` when any cookie source (browser or file) is configured.
    #[must_use]
    pub const fn is_configured(&self) -> bool {
        !matches!(self, Self::None)
    }

    /// Returns the legacy [`BrowserCookies`] variant, or `BrowserCookies::None` for non-browser sources.
    #[must_use]
    pub const fn browser(&self) -> BrowserCookies {
        match self {
            Self::Browser { browser, .. } => *browser,
            Self::None | Self::File { .. } => BrowserCookies::None,
        }
    }

    /// Returns the configured browser profile name, if any.
    #[must_use]
    pub fn profile(&self) -> Option<&str> {
        match self {
            Self::Browser { profile, .. } => profile.as_deref(),
            Self::None | Self::File { .. } => None,
        }
    }

    /// Returns the configured Netscape `cookies.txt` path, if any.
    #[must_use]
    pub const fn file_path(&self) -> Option<&str> {
        match self {
            Self::File { path } => Some(path.as_str()),
            Self::None | Self::Browser { .. } => None,
        }
    }

    /// Parses a compact cookie spec: `"none"`, `"<browser>"`, `"<browser>:<profile>"`, or `"file:<path>"`.
    #[must_use]
    pub fn parse_spec(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            return Some(Self::None);
        }
        if let Some(rest) = trimmed
            .strip_prefix("file:")
            .or_else(|| trimmed.strip_prefix("FILE:"))
        {
            let path = rest.trim();
            if path.is_empty() {
                return None;
            }
            return Some(Self::File {
                path: path.to_owned(),
            });
        }
        if let Some((browser_part, profile_part)) = trimmed.split_once(':') {
            let browser = BrowserCookies::parse(browser_part)?;
            if browser == BrowserCookies::None {
                return None;
            }
            return Some(Self::from_browser(browser, Some(profile_part.to_owned())));
        }
        BrowserCookies::parse(trimmed).map(|browser| Self::from_browser(browser, None))
    }

    /// Formats this cookie source into a compact round-trippable spec string.
    #[must_use]
    pub fn to_spec_string(&self) -> String {
        match self {
            Self::None => "none".to_owned(),
            Self::Browser {
                browser,
                profile: Some(profile),
            } => format!("{}:{profile}", browser.as_str()),
            Self::Browser {
                browser,
                profile: None,
            } => browser.as_str().to_owned(),
            Self::File { path } => format!("file:{path}"),
        }
    }

    /// Returns a concise human-readable label for UI and CLI output.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::None => "No cookies".to_owned(),
            Self::Browser {
                browser,
                profile: Some(profile),
            } => format!("{} ({profile})", browser.label()),
            Self::Browser {
                browser,
                profile: None,
            } => browser.label().to_owned(),
            Self::File { .. } => "cookies.txt file".to_owned(),
        }
    }
}

/// Controls when Spool attaches configured cookies to `yt-dlp` requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CookiePolicy {
    /// Attempt unauthenticated first and retry with cookies on auth errors (or remembered auth domains).
    #[default]
    Auto,
    /// Always attach configured cookies to every request.
    Always,
}

impl CookiePolicy {
    /// Returns the stable CLI/storage string for this policy.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
        }
    }

    /// Returns the human-readable label for this policy.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (on auth error)",
            Self::Always => "Always",
        }
    }

    /// Parses a cookie policy string into a [`CookiePolicy`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Some(Self::Auto),
            "always" => Some(Self::Always),
            _ => None,
        }
    }
}

/// User-selected colour scheme preference persisted in settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AppearanceMode {
    #[default]
    System,
    Light,
    Dark,
}

impl AppearanceMode {
    /// Returns the stable storage string for this appearance mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    /// Parses a storage string into an [`AppearanceMode`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }
}

/// Discovered local browser profile selectable for `--cookies-from-browser <browser>:<profile>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BrowserProfile {
    pub id: String,
    pub label: String,
}

/// Preflight accessibility and health state for a configured [`CookieSource`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum CookieAccessState {
    Disabled,
    Ready {
        #[serde(default)]
        profiles: Vec<BrowserProfile>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    PermissionDenied {
        path: String,
        guidance: String,
    },
    NotInstalled {
        path: String,
    },
    FileMissing {
        path: String,
    },
    FileInvalid {
        path: String,
        detail: String,
    },
    FileReady {
        path: String,
        #[serde(default)]
        domains: Vec<String>,
        cookie_count: usize,
        expired_count: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        earliest_expiry_secs: Option<i64>,
        #[serde(default)]
        world_readable: bool,
    },
}

impl CookieAccessState {
    /// Returns `true` when the configured cookie source is readable and ready for `yt-dlp`.
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. } | Self::FileReady { .. })
    }

    /// Returns `true` when OS permissions (such as macOS Full Disk Access) block reading cookies.
    #[must_use]
    pub const fn is_permission_denied(&self) -> bool {
        matches!(self, Self::PermissionDenied { .. })
    }

    /// Returns a short UI status badge label for this state.
    #[must_use]
    pub const fn status_label(&self) -> &'static str {
        match self {
            Self::Disabled => "Off",
            Self::Ready { .. } | Self::FileReady { .. } => "Ready",
            Self::PermissionDenied { .. } => "Permission needed",
            Self::NotInstalled { .. } => "Not installed",
            Self::FileMissing { .. } => "File missing",
            Self::FileInvalid { .. } => "Invalid file",
        }
    }
}

/// Combined health snapshot for Spool's configured cookie source and policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookieHealthReport {
    pub source: CookieSource,
    pub policy: CookiePolicy,
    pub status: CookieAccessState,
    #[serde(default)]
    pub ad_hoc_signed: bool,
}

/// External CLI tools supervised by `spool-engine`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolKind {
    YtDlp,
    Bun,
    Deno,
    Node,
    Ffmpeg,
    Ffprobe,
}

impl ToolKind {
    /// Returns the stable wire/storage string for this tool.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.binary_name()
    }

    /// Returns the expected executable name for this tool.
    #[must_use]
    pub const fn binary_name(self) -> &'static str {
        match self {
            Self::YtDlp => "yt-dlp",
            Self::Bun => "bun",
            Self::Deno => "deno",
            Self::Node => "node",
            Self::Ffmpeg => "ffmpeg",
            Self::Ffprobe => "ffprobe",
        }
    }

    /// Returns `true` when this tool is a supported JavaScript runtime for `yt-dlp`.
    #[must_use]
    pub const fn is_js_runtime(self) -> bool {
        matches!(self, Self::Bun | Self::Deno | Self::Node)
    }

    /// Parses a stable wire/storage string into a [`ToolKind`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "yt-dlp" => Some(Self::YtDlp),
            "bun" => Some(Self::Bun),
            "deno" => Some(Self::Deno),
            "node" => Some(Self::Node),
            "ffmpeg" => Some(Self::Ffmpeg),
            "ffprobe" => Some(Self::Ffprobe),
            _ => None,
        }
    }
}

/// Health snapshot for a single supervised external tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolStatus {
    pub tool: ToolKind,
    pub available: bool,
    pub version: Option<String>,
    pub path: Option<String>,
    pub error: Option<String>,
}

/// Structured progress update emitted by the engine and shared across CLI, MCP, and UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub job_id: JobId,
    pub state: JobState,
    pub percent: Option<u8>,
    pub bytes_downloaded: u64,
    pub total_bytes: Option<u64>,
    pub speed_bytes_per_sec: Option<u64>,
    pub eta_seconds: Option<u64>,
    pub message: Option<String>,
}

/// Chapter marker parsed from media metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chapter {
    pub title: String,
    pub start_seconds: u64,
    pub end_seconds: Option<u64>,
}

/// Stream format entry returned by `yt-dlp` probing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatDescriptor {
    pub format_id: String,
    pub ext: String,
    pub resolution: Option<String>,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    pub filesize_bytes: Option<u64>,
}

/// Metadata snapshot returned by probing a media URL without downloading it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaProbe {
    pub url: String,
    pub id: Option<String>,
    pub title: String,
    pub uploader: Option<String>,
    pub duration_seconds: Option<u64>,
    pub thumbnail_url: Option<String>,
    pub chapters: Vec<Chapter>,
    pub formats: Vec<FormatDescriptor>,
    pub subtitle_languages: Vec<String>,
}

/// Compact probe summary tailored for agent context budgets and quick inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaProbeSummary {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uploader: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chapters: Vec<Chapter>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_resolutions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub video_codecs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_codecs: Vec<String>,
    pub format_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtitle_languages: Vec<String>,
    pub total_subtitle_languages: usize,
}

fn normalize_codec_family(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "none" {
        return None;
    }
    if lower.starts_with("av01") || lower == "av1" {
        Some("av1")
    } else if lower.starts_with("vp09") || lower == "vp9" {
        Some("vp9")
    } else if lower.starts_with("vp8") {
        Some("vp8")
    } else if lower.starts_with("avc1") || lower == "h264" || lower == "x264" {
        Some("h264")
    } else if lower.starts_with("hvc1")
        || lower.starts_with("hev1")
        || lower == "hevc"
        || lower == "h265"
    {
        Some("hevc")
    } else if lower.starts_with("mp4a") || lower == "aac" {
        Some("aac")
    } else if lower.starts_with("opus") {
        Some("opus")
    } else if lower.starts_with("mp3") || lower == "mp4a.69" {
        Some("mp3")
    } else if lower.starts_with("flac") {
        Some("flac")
    } else if lower.starts_with("vorbis") {
        Some("vorbis")
    } else {
        None
    }
}

fn parse_resolution_height(res: &str) -> Option<(u64, u64)> {
    let (w_raw, h_raw) = res.split_once('x')?;
    let w = w_raw.trim().parse::<u64>().ok()?;
    let h = h_raw.trim().parse::<u64>().ok()?;
    Some((w, h))
}

impl MediaProbe {
    /// Produces a compact summary omitting verbose raw format rows and auto-translated subtitle bloat.
    #[must_use]
    pub fn to_summary(&self) -> MediaProbeSummary {
        let mut res_pairs: Vec<(u64, u64, String)> = Vec::new();
        let mut vcodecs: Vec<String> = Vec::new();
        let mut acodecs: Vec<String> = Vec::new();

        for fmt in &self.formats {
            if fmt.ext.eq_ignore_ascii_case("mhtml") {
                continue;
            }
            if let Some(ref res) = fmt.resolution
                && let Some((w, h)) = parse_resolution_height(res)
                && w >= 200
                && h >= 140
                && !res_pairs.iter().any(|(_, _, existing)| existing == res)
            {
                res_pairs.push((h, w, res.clone()));
            }
            if let Some(ref vc) = fmt.vcodec {
                let family = normalize_codec_family(vc).map_or_else(
                    || {
                        let trimmed = vc.trim();
                        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                            None
                        } else {
                            Some(trimmed.to_owned())
                        }
                    },
                    |f| Some(f.to_owned()),
                );
                if let Some(name) = family
                    && !vcodecs.contains(&name)
                {
                    vcodecs.push(name);
                }
            }
            if let Some(ref ac) = fmt.acodec {
                let family = normalize_codec_family(ac).map_or_else(
                    || {
                        let trimmed = ac.trim();
                        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                            None
                        } else {
                            Some(trimmed.to_owned())
                        }
                    },
                    |f| Some(f.to_owned()),
                );
                if let Some(name) = family
                    && !acodecs.contains(&name)
                {
                    acodecs.push(name);
                }
            }
        }

        res_pairs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let available_resolutions: Vec<String> =
            res_pairs.into_iter().take(8).map(|(_, _, s)| s).collect();

        let total_subtitle_languages = self.subtitle_languages.len();
        let subtitle_languages = if total_subtitle_languages <= 12 {
            self.subtitle_languages.clone()
        } else {
            let mut primary: Vec<String> = Vec::new();
            for lang in &self.subtitle_languages {
                if let Some(base) = lang.strip_suffix("-orig") {
                    if self.subtitle_languages.iter().any(|l| l == base)
                        && !primary.iter().any(|p| p == base)
                    {
                        primary.push(base.to_owned());
                    }
                    if !primary.contains(lang) {
                        primary.push(lang.clone());
                    }
                }
            }
            if primary.is_empty() {
                for preferred in ["en", "en-US", "en-GB"] {
                    if self.subtitle_languages.iter().any(|l| l == preferred)
                        && !primary.iter().any(|p| p == preferred)
                    {
                        primary.push(preferred.to_owned());
                    }
                }
            }
            if primary.is_empty() {
                primary.extend(self.subtitle_languages.iter().take(6).cloned());
            }
            primary
        };

        MediaProbeSummary {
            url: self.url.clone(),
            id: self.id.clone(),
            title: self.title.clone(),
            uploader: self.uploader.clone(),
            duration_seconds: self.duration_seconds,
            thumbnail_url: self.thumbnail_url.clone(),
            chapters: self.chapters.clone(),
            available_resolutions,
            video_codecs: vcodecs,
            audio_codecs: acodecs,
            format_count: self.formats.len(),
            subtitle_languages,
            total_subtitle_languages,
        }
    }
}

/// Metadata for a single extracted keyframe image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameEntry {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapter: Option<String>,
}

/// Machine-readable structured error payload for CLI `--json` and MCP tool errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredError {
    pub ok: bool,
    pub code: String,
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
}

/// Single cleaned, timestamped subtitle/transcript segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

/// Persistent job row stored in SQLite and returned across CLI, MCP, and UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRecord {
    pub id: JobId,
    pub url: String,
    pub preset: Preset,
    #[serde(default)]
    pub quality: Option<VideoQuality>,
    #[serde(default)]
    pub output_format: Option<OutputFormat>,
    #[serde(default)]
    pub cookies: BrowserCookies,
    pub state: JobState,
    pub source_agent: Option<String>,
    pub media_id: Option<MediaId>,
    pub output_path: Option<String>,
    pub error: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub uploader: Option<String>,
    #[serde(default)]
    pub duration_seconds: Option<u64>,
    #[serde(default)]
    pub thumbnail_path: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Persistent library media item stored in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaRecord {
    pub id: MediaId,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    pub title: String,
    pub uploader: Option<String>,
    pub duration_seconds: Option<u64>,
    pub file_path: String,
    pub codec: Option<String>,
    pub size_bytes: u64,
    #[serde(default)]
    pub thumbnail_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chapters: Vec<Chapter>,
    pub created_at_ms: i64,
}

/// Lightweight per-media summary flags for batched library loading without N+1 queries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSummaryMeta {
    pub media_id: MediaId,
    pub has_transcript: bool,
    pub clip_count: usize,
    #[serde(default)]
    pub transcript_updated_at_ms: Option<i64>,
}

/// Cached cleaned transcript for a media item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptRecord {
    pub media_id: MediaId,
    pub language: String,
    pub plain_text: String,
    pub segments: Vec<TranscriptSegment>,
    pub created_at_ms: i64,
}

/// Ranked FTS5 search hit across cached transcripts or library metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptSearchHit {
    pub media_id: MediaId,
    pub title: String,
    pub language: String,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_source: Option<String>,
}

/// Persistent clipped segment derived from a saved media item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipRecord {
    pub id: ClipId,
    pub media_id: MediaId,
    pub start_seconds: u64,
    pub end_seconds: u64,
    pub file_path: String,
    pub created_at_ms: i64,
}

/// Audit log row recording an agent-initiated Spool action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentAuditEntry {
    pub id: i64,
    pub agent_name: String,
    pub action: String,
    pub target: String,
    pub created_at_ms: i64,
}

/// Persistent channel or playlist subscription stored in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionRecord {
    pub id: SubscriptionId,
    pub url: String,
    pub title: Option<String>,
    pub preset: Preset,
    pub last_checked_ms: Option<i64>,
    pub created_at_ms: i64,
}

/// Single media entry returned by flat playlist or channel enumeration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistEntry {
    pub id: String,
    pub url: String,
    pub title: String,
}

/// Durable event kind emitted into the SQLite event log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    JobQueued,
    JobStateChanged,
    MediaAdded,
    MediaDeleted,
    TranscriptSaved,
    TranscriptMissing,
    ClipCreated,
    SubFound,
    Trigger,
}

impl EventKind {
    /// Returns the stable `snake_case` wire/storage string for this event kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::JobQueued => "job_queued",
            Self::JobStateChanged => "job_state_changed",
            Self::MediaAdded => "media_added",
            Self::MediaDeleted => "media_deleted",
            Self::TranscriptSaved => "transcript_saved",
            Self::TranscriptMissing => "transcript_missing",
            Self::ClipCreated => "clip_created",
            Self::SubFound => "sub_found",
            Self::Trigger => "trigger",
        }
    }
}

impl fmt::Display for EventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when parsing an unknown [`EventKind`] string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseEventKindError(pub String);

impl fmt::Display for ParseEventKindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown event kind: {}", self.0)
    }
}

impl std::error::Error for ParseEventKindError {}

impl FromStr for EventKind {
    type Err = ParseEventKindError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "job_queued" => Ok(Self::JobQueued),
            "job_state_changed" => Ok(Self::JobStateChanged),
            "media_added" => Ok(Self::MediaAdded),
            "media_deleted" => Ok(Self::MediaDeleted),
            "transcript_saved" => Ok(Self::TranscriptSaved),
            "transcript_missing" => Ok(Self::TranscriptMissing),
            "clip_created" => Ok(Self::ClipCreated),
            "sub_found" => Ok(Self::SubFound),
            "trigger" => Ok(Self::Trigger),
            other => Err(ParseEventKindError(other.to_owned())),
        }
    }
}

/// Durable event row persisted in the Spool event log and streamed to subscribers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpoolEvent {
    pub seq: i64,
    pub event_id: String,
    pub at_ms: i64,
    pub kind: EventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<JobId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_id: Option<MediaId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip_id: Option<ClipId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Persistent reactive event hook stored in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookRecord {
    pub id: HookId,
    pub name: String,
    pub event_kind: EventKind,
    pub command: String,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at_ms: i64,
}

/// Client subscription filter sent when attaching to the live event push stream.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscribeRequest {
    #[serde(default)]
    pub after_seq: Option<i64>,
    #[serde(default)]
    pub boot_epoch: Option<u64>,
    #[serde(default)]
    pub kind: Option<EventKind>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub job_id: Option<JobId>,
    #[serde(default)]
    pub media_id: Option<MediaId>,
    #[serde(default)]
    pub label: Option<String>,
}

/// Server-to-client frame emitted over the live event push socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PushFrame {
    Ready { current_seq: i64, boot_epoch: u64 },
    Item { event: SpoolEvent },
    Lagged { earliest_seq: i64, boot_epoch: u64 },
}

/// Transport mechanism that satisfied a wait request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitTransport {
    Durable,
    Push,
    Poll,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T signature"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}

/// Structured result returned by event-waiting commands and MCP tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitOutcome {
    pub timed_out: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub lagged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_seq: Option<i64>,
    pub cursor_seq: i64,
    pub boot_epoch: u64,
    pub transport: WaitTransport,
    pub event: Option<SpoolEvent>,
}

/// Wire protocol version served by `spool serve` under `/v1/...`.
pub const HTTP_API_VERSION: u32 = 1;

/// Structured JSON error payload returned by `spool serve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiErrorBody {
    pub error: String,
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
}

/// Response for `GET /v1/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiHealthResponse {
    pub status: String,
    pub version: String,
    pub api_version: u32,
    pub tools_ready: bool,
    pub active_jobs: usize,
    pub media_count: usize,
}

/// Response for `GET /v1/doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiDoctorResponse {
    pub all_available: bool,
    pub tools: Vec<ToolStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cookies: Option<CookieHealthReport>,
}

/// Response for `POST /v1/doctor/update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiDoctorUpdateResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub doctor: ApiDoctorResponse,
}

/// Response for `POST /v1/queue/clear`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiClearQueueResponse {
    pub cleared: usize,
}

/// Request body for `POST /v1/grab`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiGrabRequest {
    pub url: String,
    #[serde(default)]
    pub preset: Option<Preset>,
    #[serde(default)]
    pub quality: Option<VideoQuality>,
    #[serde(default)]
    pub output_format: Option<OutputFormat>,
    #[serde(default)]
    pub auto_transcribe: bool,
    #[serde(default)]
    pub force: bool,
}

/// Request body for `POST /v1/grab/playlist`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiPlaylistGrabRequest {
    pub url: String,
    #[serde(default)]
    pub preset: Option<Preset>,
    #[serde(default)]
    pub quality: Option<VideoQuality>,
    #[serde(default)]
    pub output_format: Option<OutputFormat>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub auto_transcribe: bool,
}

/// Response for `POST /v1/grab/playlist`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiPlaylistGrabResponse {
    pub jobs: Vec<JobRecord>,
    pub total_entries: usize,
}

/// Response for `POST /v1/grab` (202 Accepted) and `POST /v1/queue/{job_id}/cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiJobResponse {
    pub job: JobRecord,
}

/// Response for `GET /v1/queue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiQueueResponse {
    pub jobs: Vec<JobRecord>,
    #[serde(default)]
    pub progress: Vec<ProgressEvent>,
}

/// Request body for `POST /v1/probe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiProbeRequest {
    pub url: String,
}

/// Highlighted FTS5 transcript snippet hit returned alongside `/v1/library?q=...`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiTranscriptHit {
    pub media_id: MediaId,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<u64>,
}

/// Response for `GET /v1/library`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiLibraryResponse {
    pub media: Vec<MediaRecord>,
    #[serde(default)]
    pub summaries: Vec<MediaSummaryMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transcript_hits: Vec<ApiTranscriptHit>,
}

/// Response for `GET /v1/library/{media_id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiMediaDetailResponse {
    pub media: MediaRecord,
    pub transcript: Option<TranscriptRecord>,
    pub clips: Vec<ClipRecord>,
}

/// Request body for `POST /v1/library/{media_id}/transcript`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiTranscriptRequest {
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub refresh: bool,
}

/// Response for `POST /v1/library/{media_id}/transcript`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiTranscriptResponse {
    pub transcript: TranscriptRecord,
}

/// Request body for `POST /v1/library/{media_id}/clip`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiClipRequest {
    pub from: String,
    pub to: String,
}

/// Response for `POST /v1/library/{media_id}/clip`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiClipResponse {
    pub clip: ClipRecord,
}

/// Response for `GET /v1/events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiEventsResponse {
    pub boot_epoch: u64,
    pub current_seq: i64,
    pub events: Vec<SpoolEvent>,
}

/// Response for `POST /v1/shutdown`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiShutdownResponse {
    pub ok: bool,
    pub message: String,
}

/// Response for `DELETE /v1/library/{media_id}` and `DELETE /v1/clips/{clip_id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiDeleteResponse {
    pub ok: bool,
    pub deleted: bool,
    pub message: String,
}

/// Response for `GET /v1/cookies`, `POST /v1/cookies/import`, and `DELETE /v1/cookies`.
/// Never returns raw cookie values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiCookieStatusResponse {
    pub configured: bool,
    pub valid: bool,
    pub summary: String,
}

/// Request body for `POST /v1/cookies/import`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiCookieImportRequest {
    pub cookies_txt: String,
}

impl fmt::Debug for ApiCookieImportRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiCookieImportRequest")
            .field("cookies_txt", &"<redacted>")
            .field("bytes", &self.cookies_txt.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_lifecycle_transitions_succeed() {
        assert!(JobState::Queued.can_transition_to(JobState::Probing));
        assert!(JobState::Probing.can_transition_to(JobState::Downloading));
        assert!(JobState::Downloading.can_transition_to(JobState::PostProcessing));
        assert!(JobState::PostProcessing.can_transition_to(JobState::Downloading));
        assert!(JobState::PostProcessing.can_transition_to(JobState::Completed));
        assert!(JobState::Downloading.can_transition_to(JobState::Paused));
        assert!(JobState::Paused.can_transition_to(JobState::Queued));
        assert!(JobState::Failed.can_transition_to(JobState::Queued));
        assert!(JobState::Cancelled.can_transition_to(JobState::Queued));
    }

    #[test]
    fn invalid_lifecycle_transitions_fail() {
        assert!(!JobState::Queued.can_transition_to(JobState::Completed));
        assert!(!JobState::Queued.can_transition_to(JobState::Downloading));
        assert!(!JobState::Completed.can_transition_to(JobState::Queued));
        assert!(!JobState::Completed.can_transition_to(JobState::Failed));
        assert!(!JobState::PostProcessing.can_transition_to(JobState::Paused));
        assert!(!JobState::Paused.can_transition_to(JobState::Downloading));
    }

    #[test]
    fn job_state_as_str_parse_and_serde_round_trip() {
        let all = [
            JobState::Queued,
            JobState::Probing,
            JobState::Downloading,
            JobState::PostProcessing,
            JobState::Paused,
            JobState::Completed,
            JobState::Failed,
            JobState::Cancelled,
        ];
        for state in all {
            assert_eq!(JobState::parse(state.as_str()), Some(state));
            let json = serde_json::to_string(&state).ok();
            assert_eq!(json, Some(format!("\"{}\"", state.as_str())));
        }
        assert_eq!(JobState::parse("unknown"), None);
        assert_eq!(JobState::parse("Queued"), None);
    }

    #[test]
    fn preset_as_str_parse_and_serde_round_trip() {
        let all = [
            Preset::Best,
            Preset::Video1080p,
            Preset::Audio,
            Preset::SubsOnly,
            Preset::Clip,
        ];
        for preset in all {
            assert_eq!(Preset::parse(preset.as_str()), Some(preset));
            let json = serde_json::to_string(&preset).ok();
            assert_eq!(json, Some(format!("\"{}\"", preset.as_str())));
        }
        assert_eq!(Preset::parse("4k"), None);
    }

    #[test]
    fn video_quality_round_trips_and_aliases() {
        let all = [
            (VideoQuality::Best, "best", "Best"),
            (VideoQuality::Uhd4k, "4k", "4K"),
            (VideoQuality::Fhd1080p, "1080p", "1080p"),
            (VideoQuality::Hd720p, "720p", "720p"),
            (VideoQuality::Sd480p, "480p", "480p"),
            (VideoQuality::AudioOnly, "audio", "Audio"),
        ];
        for (quality, expected_str, expected_label) in all {
            assert_eq!(quality.as_str(), expected_str);
            assert_eq!(quality.label(), expected_label);
            assert_eq!(VideoQuality::parse(expected_str), Some(quality));
            let json = serde_json::to_string(&quality).ok();
            assert!(json.is_some());
            if let Some(raw) = json {
                let decoded: Result<VideoQuality, _> = serde_json::from_str(&raw);
                assert_eq!(decoded.ok(), Some(quality));
            }
        }
        assert_eq!(VideoQuality::parse("2160p"), Some(VideoQuality::Uhd4k));
        assert_eq!(
            VideoQuality::parse("audio-only"),
            Some(VideoQuality::AudioOnly)
        );
        assert_eq!(VideoQuality::parse("144p"), None);
    }

    #[test]
    fn browser_cookies_round_trips() {
        assert_eq!(BrowserCookies::default(), BrowserCookies::None);
        let all = [
            (BrowserCookies::None, "none", None, "No cookies"),
            (BrowserCookies::Brave, "brave", Some("brave"), "Brave"),
            (BrowserCookies::Chrome, "chrome", Some("chrome"), "Chrome"),
            (
                BrowserCookies::Firefox,
                "firefox",
                Some("firefox"),
                "Firefox",
            ),
            (BrowserCookies::Safari, "safari", Some("safari"), "Safari"),
            (BrowserCookies::Edge, "edge", Some("edge"), "Edge"),
        ];
        for (cookies, expected_str, expected_arg, expected_label) in all {
            assert_eq!(cookies.as_str(), expected_str);
            assert_eq!(cookies.ytdlp_arg(), expected_arg);
            assert_eq!(cookies.label(), expected_label);
            assert_eq!(BrowserCookies::parse(expected_str), Some(cookies));
            let json = serde_json::to_string(&cookies).ok();
            assert_eq!(json, Some(format!("\"{expected_str}\"")));
            if let Some(raw) = json {
                let decoded: Result<BrowserCookies, _> = serde_json::from_str(&raw);
                assert_eq!(decoded.ok(), Some(cookies));
            }
        }
        assert_eq!(
            BrowserCookies::parse("  BRAVE "),
            Some(BrowserCookies::Brave)
        );
        assert_eq!(BrowserCookies::parse("arc"), None);
    }

    #[test]
    fn output_format_round_trips_and_is_audio() {
        let all = [
            (OutputFormat::Auto, "auto", "Auto", false),
            (OutputFormat::Mp4, "mp4", "MP4", false),
            (OutputFormat::Mkv, "mkv", "MKV", false),
            (OutputFormat::Webm, "webm", "WebM", false),
            (OutputFormat::Mp3, "mp3", "MP3", true),
            (OutputFormat::M4a, "m4a", "M4A", true),
            (OutputFormat::Wav, "wav", "WAV", true),
            (OutputFormat::Flac, "flac", "FLAC", true),
        ];
        for (fmt, expected_str, expected_label, is_audio) in all {
            assert_eq!(fmt.as_str(), expected_str);
            assert_eq!(fmt.label(), expected_label);
            assert_eq!(fmt.is_audio(), is_audio);
            assert_eq!(OutputFormat::parse(expected_str), Some(fmt));
            let json = serde_json::to_string(&fmt).ok();
            assert_eq!(json, Some(format!("\"{expected_str}\"")));
            if let Some(raw) = json {
                let decoded: Result<OutputFormat, _> = serde_json::from_str(&raw);
                assert_eq!(decoded.ok(), Some(fmt));
            }
        }
        assert_eq!(OutputFormat::parse("avi"), None);
    }

    #[test]
    fn tool_kind_as_str_binary_name_parse_and_serde_round_trip() {
        let all = [
            (ToolKind::YtDlp, "yt-dlp", false),
            (ToolKind::Bun, "bun", true),
            (ToolKind::Deno, "deno", true),
            (ToolKind::Node, "node", true),
            (ToolKind::Ffmpeg, "ffmpeg", false),
            (ToolKind::Ffprobe, "ffprobe", false),
        ];
        for (tool, expected, is_js) in all {
            assert_eq!(tool.as_str(), expected);
            assert_eq!(tool.binary_name(), expected);
            assert_eq!(tool.is_js_runtime(), is_js);
            assert_eq!(ToolKind::parse(expected), Some(tool));
            let json = serde_json::to_string(&tool).ok();
            assert_eq!(json, Some(format!("\"{expected}\"")));
        }
        assert_eq!(ToolKind::parse("aria2c"), None);
    }

    #[test]
    fn id_newtypes_serialize_transparently() {
        let clip_id = ClipId::new();
        let sub_id = SubscriptionId::new();
        assert_eq!(
            serde_json::to_string(&clip_id).ok(),
            Some(format!("\"{clip_id}\""))
        );
        assert_eq!(
            serde_json::to_string(&sub_id).ok(),
            Some(format!("\"{sub_id}\""))
        );
    }

    #[test]
    fn progress_event_round_trips_json() {
        let event = ProgressEvent {
            job_id: JobId::new(),
            state: JobState::Downloading,
            percent: Some(42),
            bytes_downloaded: 1024,
            total_bytes: Some(2048),
            speed_bytes_per_sec: Some(512),
            eta_seconds: Some(2),
            message: Some("downloading stream".to_owned()),
        };

        let encoded = serde_json::to_string(&event);
        assert!(encoded.is_ok(), "encode failed: {encoded:?}");
        if let Ok(json) = encoded {
            let decoded: Result<ProgressEvent, _> = serde_json::from_str(&json);
            assert_eq!(decoded.ok(), Some(event));
        }
    }

    #[test]
    fn tool_status_round_trips_json() {
        let status = ToolStatus {
            tool: ToolKind::Ffmpeg,
            available: false,
            version: None,
            path: Some("/opt/homebrew/bin/ffmpeg".to_owned()),
            error: Some("missing libx265.217.dylib".to_owned()),
        };

        let encoded = serde_json::to_string(&status);
        assert!(encoded.is_ok(), "encode failed: {encoded:?}");
        if let Ok(json) = encoded {
            let decoded: Result<ToolStatus, _> = serde_json::from_str(&json);
            assert_eq!(decoded.ok(), Some(status));
        }
    }

    #[test]
    fn phase_one_records_round_trip_json() {
        let media_id = MediaId::new();
        let job_id = JobId::new();
        let clip_id = ClipId::new();

        let probe = MediaProbe {
            url: "https://example.com/watch?v=1".to_owned(),
            id: Some("1".to_owned()),
            title: "Example Video".to_owned(),
            uploader: Some("Channel".to_owned()),
            duration_seconds: Some(180),
            thumbnail_url: Some("https://example.com/thumb.jpg".to_owned()),
            chapters: vec![Chapter {
                title: "Intro".to_owned(),
                start_seconds: 0,
                end_seconds: Some(30),
            }],
            formats: vec![FormatDescriptor {
                format_id: "22".to_owned(),
                ext: "mp4".to_owned(),
                resolution: Some("1280x720".to_owned()),
                vcodec: Some("avc1".to_owned()),
                acodec: Some("mp4a".to_owned()),
                filesize_bytes: Some(1_048_576),
            }],
            subtitle_languages: vec!["en".to_owned()],
        };
        assert_eq!(
            serde_json::to_string(&probe)
                .ok()
                .and_then(|j| serde_json::from_str::<MediaProbe>(&j).ok()),
            Some(probe)
        );

        let job = JobRecord {
            id: job_id,
            url: "https://example.com/watch?v=1".to_owned(),
            preset: Preset::Video1080p,
            quality: Some(VideoQuality::Fhd1080p),
            output_format: Some(OutputFormat::Mp4),
            cookies: BrowserCookies::Brave,
            state: JobState::Completed,
            source_agent: Some("claude".to_owned()),
            media_id: Some(media_id),
            output_path: Some("/tmp/example.mp4".to_owned()),
            error: None,
            title: Some("Example Video".to_owned()),
            uploader: Some("Channel".to_owned()),
            duration_seconds: Some(180),
            thumbnail_path: Some("/tmp/thumbs/1.img".to_owned()),
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_010_000,
        };
        assert_eq!(
            serde_json::to_string(&job)
                .ok()
                .and_then(|j| serde_json::from_str::<JobRecord>(&j).ok()),
            Some(job)
        );

        let media = MediaRecord {
            id: media_id,
            url: "https://example.com/watch?v=1".to_owned(),
            external_id: Some("1".to_owned()),
            title: "Example Video".to_owned(),
            uploader: Some("Channel".to_owned()),
            duration_seconds: Some(180),
            file_path: "/tmp/example.mp4".to_owned(),
            codec: Some("h264".to_owned()),
            size_bytes: 2_048,
            thumbnail_path: Some("/tmp/thumbs/1.img".to_owned()),
            chapters: vec![Chapter {
                title: "Intro".to_owned(),
                start_seconds: 0,
                end_seconds: Some(30),
            }],
            created_at_ms: 1_700_000_010_000,
        };
        assert_eq!(
            serde_json::to_string(&media)
                .ok()
                .and_then(|j| serde_json::from_str::<MediaRecord>(&j).ok()),
            Some(media)
        );

        let transcript = TranscriptRecord {
            media_id,
            language: "en".to_owned(),
            plain_text: "Hello world".to_owned(),
            segments: vec![TranscriptSegment {
                start_ms: 0,
                end_ms: 1_500,
                text: "Hello world".to_owned(),
            }],
            created_at_ms: 1_700_000_010_000,
        };
        assert_eq!(
            serde_json::to_string(&transcript)
                .ok()
                .and_then(|j| serde_json::from_str::<TranscriptRecord>(&j).ok()),
            Some(transcript)
        );

        let hit = TranscriptSearchHit {
            media_id,
            title: "Example Video".to_owned(),
            language: "en".to_owned(),
            snippet: "...Hello world...".to_owned(),
            match_source: Some("transcript".to_owned()),
        };
        assert_eq!(
            serde_json::to_string(&hit)
                .ok()
                .and_then(|j| serde_json::from_str::<TranscriptSearchHit>(&j).ok()),
            Some(hit)
        );

        let clip = ClipRecord {
            id: clip_id,
            media_id,
            start_seconds: 10,
            end_seconds: 25,
            file_path: "/tmp/example-clip.mp4".to_owned(),
            created_at_ms: 1_700_000_020_000,
        };
        assert_eq!(
            serde_json::to_string(&clip)
                .ok()
                .and_then(|j| serde_json::from_str::<ClipRecord>(&j).ok()),
            Some(clip)
        );

        let audit = AgentAuditEntry {
            id: 7,
            agent_name: "claude".to_owned(),
            action: "grab".to_owned(),
            target: "https://example.com/watch?v=1".to_owned(),
            created_at_ms: 1_700_000_000_000,
        };
        assert_eq!(
            serde_json::to_string(&audit)
                .ok()
                .and_then(|j| serde_json::from_str::<AgentAuditEntry>(&j).ok()),
            Some(audit)
        );
    }

    #[test]
    fn subscription_and_playlist_records_round_trip_json() {
        let sub = SubscriptionRecord {
            id: SubscriptionId::new(),
            url: "https://example.com/@channel/videos".to_owned(),
            title: Some("Example Channel".to_owned()),
            preset: Preset::Audio,
            last_checked_ms: Some(1_700_000_005_000),
            created_at_ms: 1_700_000_000_000,
        };
        assert_eq!(
            serde_json::to_string(&sub)
                .ok()
                .and_then(|j| serde_json::from_str::<SubscriptionRecord>(&j).ok()),
            Some(sub)
        );

        let entry = PlaylistEntry {
            id: "vid123".to_owned(),
            url: "https://example.com/watch?v=vid123".to_owned(),
            title: "Episode 1".to_owned(),
        };
        assert_eq!(
            serde_json::to_string(&entry)
                .ok()
                .and_then(|j| serde_json::from_str::<PlaylistEntry>(&j).ok()),
            Some(entry)
        );

        let meta_id = MediaId::new();
        let meta = MediaSummaryMeta {
            media_id: meta_id,
            has_transcript: true,
            clip_count: 3,
            transcript_updated_at_ms: Some(1_700_000_030_000),
        };
        assert_eq!(
            serde_json::to_string(&meta)
                .ok()
                .and_then(|j| serde_json::from_str::<MediaSummaryMeta>(&j).ok()),
            Some(meta)
        );
        let legacy_json =
            format!(r#"{{"media_id":"{meta_id}","has_transcript":false,"clip_count":0}}"#);
        assert_eq!(
            serde_json::from_str::<MediaSummaryMeta>(&legacy_json).ok(),
            Some(MediaSummaryMeta {
                media_id: meta_id,
                has_transcript: false,
                clip_count: 0,
                transcript_updated_at_ms: None,
            })
        );
    }

    #[test]
    fn event_kind_as_str_display_from_str_and_serde_round_trip() {
        let all = [
            (EventKind::JobQueued, "job_queued"),
            (EventKind::JobStateChanged, "job_state_changed"),
            (EventKind::MediaAdded, "media_added"),
            (EventKind::MediaDeleted, "media_deleted"),
            (EventKind::TranscriptSaved, "transcript_saved"),
            (EventKind::TranscriptMissing, "transcript_missing"),
            (EventKind::ClipCreated, "clip_created"),
            (EventKind::SubFound, "sub_found"),
            (EventKind::Trigger, "trigger"),
        ];
        for (kind, expected) in all {
            assert_eq!(kind.as_str(), expected);
            assert_eq!(kind.to_string(), expected);
            assert_eq!(expected.parse::<EventKind>(), Ok(kind));
            let json = serde_json::to_string(&kind).ok();
            assert_eq!(json, Some(format!("\"{expected}\"")));
            if let Some(raw) = json {
                assert_eq!(serde_json::from_str::<EventKind>(&raw).ok(), Some(kind));
            }
        }
        assert_eq!(
            "unknown_kind".parse::<EventKind>(),
            Err(ParseEventKindError("unknown_kind".to_owned()))
        );
    }

    #[test]
    fn spool_event_round_trips_and_omits_none_fields() {
        let minimal = SpoolEvent {
            seq: 1,
            event_id: "ev-1".to_owned(),
            at_ms: 1_700_000_000_000,
            kind: EventKind::Trigger,
            job_id: None,
            media_id: None,
            clip_id: None,
            source: None,
            actor_name: None,
            detail: None,
        };
        let min_json = serde_json::to_string(&minimal).ok();
        assert_eq!(
            min_json.as_deref(),
            Some(r#"{"seq":1,"event_id":"ev-1","at_ms":1700000000000,"kind":"trigger"}"#)
        );
        assert_eq!(
            min_json.and_then(|j| serde_json::from_str::<SpoolEvent>(&j).ok()),
            Some(minimal)
        );

        let full = SpoolEvent {
            seq: 42,
            event_id: "ev-42".to_owned(),
            at_ms: 1_700_000_001_000,
            kind: EventKind::ClipCreated,
            job_id: Some(JobId::new()),
            media_id: Some(MediaId::new()),
            clip_id: Some(ClipId::new()),
            source: Some("cli".to_owned()),
            actor_name: Some("claude".to_owned()),
            detail: Some("/tmp/clip.mp4".to_owned()),
        };
        assert_eq!(
            serde_json::to_string(&full)
                .ok()
                .and_then(|j| serde_json::from_str::<SpoolEvent>(&j).ok()),
            Some(full)
        );
    }

    #[test]
    fn subscribe_request_push_frame_and_wait_outcome_round_trip_json() {
        assert_eq!(
            serde_json::from_str::<SubscribeRequest>("{}").ok(),
            Some(SubscribeRequest::default())
        );

        let sub = SubscribeRequest {
            after_seq: Some(10),
            boot_epoch: Some(99),
            kind: Some(EventKind::TranscriptSaved),
            source: Some("watcher".to_owned()),
            job_id: Some(JobId::new()),
            media_id: Some(MediaId::new()),
            label: Some("agent-1".to_owned()),
        };
        assert_eq!(
            serde_json::to_string(&sub)
                .ok()
                .and_then(|j| serde_json::from_str::<SubscribeRequest>(&j).ok()),
            Some(sub)
        );

        let event = SpoolEvent {
            seq: 11,
            event_id: "ev-11".to_owned(),
            at_ms: 1_700_000_002_000,
            kind: EventKind::TranscriptSaved,
            job_id: None,
            media_id: Some(MediaId::new()),
            clip_id: None,
            source: None,
            actor_name: None,
            detail: Some("en".to_owned()),
        };

        for frame in [
            PushFrame::Ready {
                current_seq: 11,
                boot_epoch: 99,
            },
            PushFrame::Item {
                event: event.clone(),
            },
            PushFrame::Lagged {
                earliest_seq: 5,
                boot_epoch: 99,
            },
        ] {
            assert_eq!(
                serde_json::to_string(&frame)
                    .ok()
                    .and_then(|j| serde_json::from_str::<PushFrame>(&j).ok()),
                Some(frame)
            );
        }

        for transport in [
            WaitTransport::Durable,
            WaitTransport::Push,
            WaitTransport::Poll,
        ] {
            assert_eq!(
                serde_json::to_string(&transport)
                    .ok()
                    .and_then(|j| serde_json::from_str::<WaitTransport>(&j).ok()),
                Some(transport)
            );
        }

        let outcome_default = WaitOutcome {
            timed_out: false,
            lagged: false,
            earliest_seq: None,
            cursor_seq: 11,
            boot_epoch: 99,
            transport: WaitTransport::Push,
            event: Some(event),
        };
        let encoded = serde_json::to_string(&outcome_default).ok();
        assert!(
            encoded
                .as_deref()
                .is_some_and(|j| !j.contains("\"lagged\"") && !j.contains("\"earliest_seq\""))
        );
        assert_eq!(
            encoded.and_then(|j| serde_json::from_str::<WaitOutcome>(&j).ok()),
            Some(outcome_default)
        );

        let outcome_lagged = WaitOutcome {
            timed_out: false,
            lagged: true,
            earliest_seq: Some(5),
            cursor_seq: 5,
            boot_epoch: 100,
            transport: WaitTransport::Durable,
            event: None,
        };
        assert_eq!(
            serde_json::to_string(&outcome_lagged)
                .ok()
                .and_then(|j| serde_json::from_str::<WaitOutcome>(&j).ok()),
            Some(outcome_lagged)
        );
    }

    #[test]
    fn hook_id_and_hook_record_round_trip_json() {
        let id = HookId::new();
        let id_str = id.to_string();
        assert_eq!(id_str.parse::<HookId>().ok(), Some(id));
        assert!("not-a-uuid".parse::<HookId>().is_err());

        let id_json = serde_json::to_string(&id).ok();
        assert_eq!(id_json, Some(format!("\"{id}\"")));
        assert_eq!(
            id_json.and_then(|j| serde_json::from_str::<HookId>(&j).ok()),
            Some(id)
        );

        let minimal = HookRecord {
            id,
            name: "Notify".to_owned(),
            event_kind: EventKind::MediaAdded,
            command: "echo {media_id}".to_owned(),
            enabled: true,
            last_run_at_ms: None,
            last_status: None,
            last_error: None,
            created_at_ms: 1_700_000_000_000,
        };
        let min_json = serde_json::to_string(&minimal).ok();
        assert!(min_json.as_deref().is_some_and(|j| {
            !j.contains("\"last_run_at_ms\"")
                && !j.contains("\"last_status\"")
                && !j.contains("\"last_error\"")
        }));
        assert_eq!(
            min_json.and_then(|j| serde_json::from_str::<HookRecord>(&j).ok()),
            Some(minimal)
        );

        let full = HookRecord {
            id: HookId::new(),
            name: "Transcribe".to_owned(),
            event_kind: EventKind::TranscriptMissing,
            command: "spool transcript {media_id}".to_owned(),
            enabled: false,
            last_run_at_ms: Some(1_700_000_005_000),
            last_status: Some("failed".to_owned()),
            last_error: Some("exit 1".to_owned()),
            created_at_ms: 1_700_000_000_000,
        };
        assert_eq!(
            serde_json::to_string(&full)
                .ok()
                .and_then(|j| serde_json::from_str::<HookRecord>(&j).ok()),
            Some(full)
        );
    }

    #[test]
    fn cookie_source_and_policy_round_trip() {
        assert_eq!(CookieSource::default(), CookieSource::None);
        assert!(!CookieSource::None.is_configured());
        assert_eq!(CookieSource::parse_spec("none"), Some(CookieSource::None));
        assert_eq!(
            CookieSource::parse_spec("brave"),
            Some(CookieSource::Browser {
                browser: BrowserCookies::Brave,
                profile: None,
            })
        );
        assert_eq!(
            CookieSource::parse_spec("chrome:Profile 1"),
            Some(CookieSource::Browser {
                browser: BrowserCookies::Chrome,
                profile: Some("Profile 1".to_owned()),
            })
        );
        assert_eq!(
            CookieSource::parse_spec("file:/tmp/cookies.txt"),
            Some(CookieSource::File {
                path: "/tmp/cookies.txt".to_owned(),
            })
        );
        assert_eq!(CookieSource::parse_spec("file:   "), None);
        assert_eq!(CookieSource::parse_spec("none:Default"), None);

        let browser_src =
            CookieSource::from_browser(BrowserCookies::Firefox, Some("  ".to_owned()));
        assert_eq!(browser_src.to_spec_string(), "firefox");
        assert_eq!(browser_src.profile(), None);

        let prof_src =
            CookieSource::from_browser(BrowserCookies::Brave, Some("Profile 2".to_owned()));
        assert_eq!(prof_src.to_spec_string(), "brave:Profile 2");
        assert_eq!(prof_src.label(), "Brave (Profile 2)");

        let json = serde_json::to_string(&prof_src).ok();
        assert_eq!(
            json.and_then(|j| serde_json::from_str::<CookieSource>(&j).ok()),
            Some(prof_src)
        );

        assert_eq!(CookiePolicy::default(), CookiePolicy::Auto);
        for policy in [CookiePolicy::Auto, CookiePolicy::Always] {
            assert_eq!(CookiePolicy::parse(policy.as_str()), Some(policy));
        }
        assert_eq!(CookiePolicy::parse("never"), None);

        let report = CookieHealthReport {
            source: CookieSource::from_file("/tmp/cookies.txt"),
            policy: CookiePolicy::Auto,
            status: CookieAccessState::FileReady {
                path: "/tmp/cookies.txt".to_owned(),
                domains: vec!["reddit.com".to_owned()],
                cookie_count: 3,
                expired_count: 0,
                earliest_expiry_secs: Some(1_900_000_000),
                world_readable: false,
            },
            ad_hoc_signed: false,
        };
        assert!(report.status.is_ready());
        assert_eq!(report.status.status_label(), "Ready");
        assert_eq!(
            serde_json::to_string(&report)
                .ok()
                .and_then(|j| serde_json::from_str::<CookieHealthReport>(&j).ok()),
            Some(report)
        );
    }

    #[test]
    fn appearance_mode_round_trips_strings_and_serde() {
        assert_eq!(AppearanceMode::default(), AppearanceMode::System);
        for mode in [
            AppearanceMode::System,
            AppearanceMode::Light,
            AppearanceMode::Dark,
        ] {
            assert_eq!(AppearanceMode::parse(mode.as_str()), Some(mode));
            let json = serde_json::to_string(&mode).ok();
            assert_eq!(
                json.and_then(|j| serde_json::from_str::<AppearanceMode>(&j).ok()),
                Some(mode)
            );
        }
        assert_eq!(AppearanceMode::parse(" DARK "), Some(AppearanceMode::Dark));
        assert_eq!(AppearanceMode::parse("sepia"), None);
    }

    #[test]
    fn api_cookie_import_request_debug_redacts_secret() {
        let secret = "SUPER_SECRET_SESSION_COOKIE_VALUE";
        let req = ApiCookieImportRequest {
            cookies_txt: format!(
                "# Netscape HTTP Cookie File\n.example.com\tTRUE\t/\tTRUE\t0\tsid\t{secret}\n"
            ),
        };
        let debug = format!("{req:?}");
        assert!(!debug.contains(secret));
        assert!(debug.contains("<redacted>"));
        assert!(debug.contains(&format!("bytes: {}", req.cookies_txt.len())));
    }

    #[test]
    fn media_probe_to_summary_compacts_formats_and_auto_translated_subs() {
        let mut langs: Vec<String> = (0..20).map(|i| format!("lang-{i}")).collect();
        langs.push("en".to_owned());
        langs.push("en-orig".to_owned());
        let probe = MediaProbe {
            url: "https://www.youtube.com/watch?v=u9KNtnCZDMI".to_owned(),
            id: Some("u9KNtnCZDMI".to_owned()),
            title: "Learning From Failure".to_owned(),
            uploader: Some("Media Molecule".to_owned()),
            duration_seconds: Some(1846),
            thumbnail_url: Some("https://i.ytimg.com/vi/u9KNtnCZDMI/maxresdefault.jpg".to_owned()),
            chapters: vec![Chapter {
                title: "Intro".to_owned(),
                start_seconds: 0,
                end_seconds: Some(90),
            }],
            formats: vec![
                FormatDescriptor {
                    format_id: "sb0".to_owned(),
                    ext: "mhtml".to_owned(),
                    resolution: Some("320x180".to_owned()),
                    vcodec: Some("none".to_owned()),
                    acodec: Some("none".to_owned()),
                    filesize_bytes: None,
                },
                FormatDescriptor {
                    format_id: "251".to_owned(),
                    ext: "webm".to_owned(),
                    resolution: Some("audio only".to_owned()),
                    vcodec: Some("none".to_owned()),
                    acodec: Some("opus".to_owned()),
                    filesize_bytes: Some(10_000),
                },
                FormatDescriptor {
                    format_id: "136".to_owned(),
                    ext: "mp4".to_owned(),
                    resolution: Some("1280x720".to_owned()),
                    vcodec: Some("avc1.64001F".to_owned()),
                    acodec: Some("none".to_owned()),
                    filesize_bytes: Some(100_000),
                },
                FormatDescriptor {
                    format_id: "398".to_owned(),
                    ext: "mp4".to_owned(),
                    resolution: Some("1280x720".to_owned()),
                    vcodec: Some("av01.0.05M.08".to_owned()),
                    acodec: Some("none".to_owned()),
                    filesize_bytes: Some(40_000),
                },
            ],
            subtitle_languages: langs,
        };

        let summary = probe.to_summary();
        assert_eq!(summary.format_count, 4);
        assert_eq!(summary.available_resolutions, vec!["1280x720"]);
        assert_eq!(summary.video_codecs, vec!["h264", "av1"]);
        assert_eq!(summary.audio_codecs, vec!["opus"]);
        assert_eq!(summary.total_subtitle_languages, 22);
        assert_eq!(summary.subtitle_languages, vec!["en", "en-orig"]);
        assert_eq!(summary.chapters.len(), 1);
    }

    #[test]
    fn legacy_media_record_deserializes_without_external_id_or_chapters() {
        let id = MediaId::new();
        let raw = format!(
            r#"{{"id":"{id}","url":"https://example.com/v","title":"Legacy","uploader":null,"duration_seconds":60,"file_path":"/tmp/a.mp4","codec":"h264","size_bytes":100,"thumbnail_path":null,"created_at_ms":1000}}"#
        );
        let decoded: Result<MediaRecord, _> = serde_json::from_str(&raw);
        assert!(decoded.is_ok(), "decode failed: {decoded:?}");
        if let Ok(record) = decoded {
            assert_eq!(record.external_id, None);
            assert!(record.chapters.is_empty());
        }
    }
}
