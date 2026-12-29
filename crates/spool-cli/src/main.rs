#![expect(
    clippy::print_stderr,
    reason = "binary crate logs fatal/operational diagnostics to stderr"
)]

//! Spool CLI and stdio MCP server entry point.

#[expect(
    clippy::redundant_pub_crate,
    reason = "workspace enables unreachable_pub on private binary modules"
)]
mod events_ipc;
#[expect(
    clippy::redundant_pub_crate,
    reason = "workspace enables unreachable_pub on private binary modules"
)]
mod mcp;
#[expect(
    clippy::redundant_pub_crate,
    reason = "workspace enables unreachable_pub on private binary modules"
)]
mod ops;
#[expect(
    clippy::redundant_pub_crate,
    reason = "workspace enables unreachable_pub on private binary modules"
)]
mod paths;
#[expect(
    clippy::redundant_pub_crate,
    reason = "workspace enables unreachable_pub on private binary modules"
)]
mod serve;

use std::fs;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use spool_engine::{AudioExtractFormat, ToolDoctor};
use spool_protocol::{
    BrowserCookies, CookieAccessState, CookieHealthReport, CookiePolicy, CookieSource, HookId,
    JobId, JobState, MediaId, OutputFormat, Preset, SpoolEvent, SubscribeRequest, SubscriptionId,
    VideoQuality,
};
use spool_store::{EventFilter, SpoolStore};
use uuid::Uuid;

use crate::events_ipc::{DEFAULT_WAIT_SECS, FollowError, MAX_WAIT_SECS};
use crate::ops::{
    GrabRequest, OpsError, SpoolOps, TranscriptFormat, TranscriptRequest, parse_range,
};
use crate::paths::SpoolPaths;

const MAX_STDIN_INGEST_BYTES: u64 = 16 * 1024 * 1024;
const DEFAULT_EVENTS_LIST_LIMIT: usize = 50;

#[derive(Debug, Parser)]
#[command(
    name = "spool",
    version,
    about = "Local-first media grabber, transcript store, and clip engine"
)]
struct Cli {
    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,

    /// Override the Spool data directory (default: OS app data dir or `SPOOL_DATA_DIR`).
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    /// Override the media library directory (default: Movies/Spool or `SPOOL_LIBRARY_DIR`).
    #[arg(long, global = true)]
    library_dir: Option<PathBuf>,

    /// Optional caller agent name recorded in the audit log.
    #[arg(long, global = true)]
    agent: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Fetch metadata for a URL without downloading media.
    Probe {
        url: String,
        /// Emit full raw yt-dlp formats and all subtitle languages instead of a compact summary.
        #[arg(long)]
        full: bool,
        /// Optional proxy URL or named route (via `SPOOL_ROUTE_<NAME>`).
        #[arg(long)]
        route: Option<String>,
        /// Optional browser to read cookies from (overrides saved default).
        #[arg(long, value_enum, conflicts_with_all = ["cookies_file", "no_cookies"])]
        cookies_from_browser: Option<BrowserCookiesArg>,
        /// Browser profile ID or directory name for `--cookies-from-browser`.
        #[arg(long, requires = "cookies_from_browser", conflicts_with_all = ["cookies_file", "no_cookies"])]
        cookie_profile: Option<String>,
        /// Path to a Netscape `cookies.txt` file (overrides saved default).
        #[arg(long = "cookies", value_name = "PATH", conflicts_with_all = ["cookies_from_browser", "cookie_profile", "no_cookies"])]
        cookies_file: Option<PathBuf>,
        /// Disable saved cookies for this command.
        #[arg(long, conflicts_with_all = ["cookies_from_browser", "cookie_profile", "cookies_file"])]
        no_cookies: bool,
    },
    /// Queue and run one or more media downloads.
    Grab {
        /// Media URL(s) to download (optional when --from-shelf is set).
        urls: Vec<String>,
        /// Maximum concurrent downloads when multiple URLs are passed.
        #[arg(long, default_value_t = 3)]
        concurrency: usize,
        #[arg(long, value_enum, default_value_t = PresetArg::Best)]
        preset: PresetArg,
        /// Explicit quality ceiling (best, 4k, 1080p, 720p, 480p, audio).
        #[arg(long, value_enum)]
        quality: Option<VideoQualityArg>,
        /// Target output container or audio format (auto, mp4, mkv, webm, mp3, m4a, wav, flac).
        #[arg(long, value_enum)]
        format: Option<OutputFormatArg>,
        /// Optional timestamp range to download (START-END).
        #[arg(long)]
        clip: Option<String>,
        /// Optional output directory override.
        #[arg(long)]
        output_dir: Option<PathBuf>,
        /// Optional proxy URL or named route (via `SPOOL_ROUTE_<NAME>`).
        #[arg(long)]
        route: Option<String>,
        /// Optional browser to read cookies from (overrides saved default).
        #[arg(long, value_enum, conflicts_with_all = ["cookies_file", "no_cookies"])]
        cookies_from_browser: Option<BrowserCookiesArg>,
        /// Browser profile ID or directory name for `--cookies-from-browser`.
        #[arg(long, requires = "cookies_from_browser", conflicts_with_all = ["cookies_file", "no_cookies"])]
        cookie_profile: Option<String>,
        /// Path to a Netscape `cookies.txt` file (overrides saved default).
        #[arg(long = "cookies", value_name = "PATH", conflicts_with_all = ["cookies_from_browser", "cookie_profile", "no_cookies"])]
        cookies_file: Option<PathBuf>,
        /// Disable saved cookies for this command.
        #[arg(long, conflicts_with_all = ["cookies_from_browser", "cookie_profile", "cookies_file"])]
        no_cookies: bool,
        /// Read the most recent HTTP(S) URL from Shelf.
        #[arg(long)]
        from_shelf: bool,
        /// Send the downloaded output path back to Shelf.
        #[arg(long)]
        to_shelf: bool,
        /// Offload the grab to a remote provider via `sw`.
        #[arg(long)]
        offload: Option<String>,
        /// Also fetch and cache subtitles/transcript alongside the downloaded media.
        #[arg(long)]
        with_transcript: bool,
        /// Preferred subtitle language when `--with-transcript` is set.
        #[arg(long, default_value = "en")]
        lang: String,
        /// Force a fresh download even when this URL is already present in the library.
        #[arg(long)]
        force: bool,
        /// Include full raw yt-dlp probe formats and subtitle languages in `--json` output.
        #[arg(long)]
        full: bool,
    },
    /// Fetch, display, transcribe, or ingest a cleaned transcript.
    Transcript {
        /// `MediaId` UUID, prefix, external video ID, or HTTP(S) URL.
        target: String,
        #[arg(long, default_value = "en")]
        lang: String,
        #[arg(long, value_enum, default_value_t = TranscriptFormatArg::Text)]
        format: TranscriptFormatArg,
        /// Maximum number of characters to emit.
        #[arg(long)]
        max_chars: Option<usize>,
        /// Character offset for paginating long transcripts.
        #[arg(long)]
        offset_chars: Option<usize>,
        /// Only include segments starting at or after this millisecond timestamp.
        #[arg(long)]
        after_ms: Option<u64>,
        /// Optional timestamp range filter (START-END).
        #[arg(long)]
        range: Option<String>,
        /// Optional chapter number (1-based) or title substring filter.
        #[arg(long)]
        chapter: Option<String>,
        /// Write the formatted transcript to a file path instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Optional browser to read cookies from (overrides saved default).
        #[arg(long, value_enum, conflicts_with_all = ["cookies_file", "no_cookies"])]
        cookies_from_browser: Option<BrowserCookiesArg>,
        /// Browser profile ID or directory name for `--cookies-from-browser`.
        #[arg(long, requires = "cookies_from_browser", conflicts_with_all = ["cookies_file", "no_cookies"])]
        cookie_profile: Option<String>,
        /// Path to a Netscape `cookies.txt` file (overrides saved default).
        #[arg(long = "cookies", value_name = "PATH", conflicts_with_all = ["cookies_from_browser", "cookie_profile", "no_cookies"])]
        cookies_file: Option<PathBuf>,
        /// Disable saved cookies for this command.
        #[arg(long, conflicts_with_all = ["cookies_from_browser", "cookie_profile", "cookies_file"])]
        no_cookies: bool,
        /// Bypass cached transcript and re-fetch subtitles or re-transcribe.
        #[arg(long)]
        refresh: bool,
        /// Transcribe local media audio directly using an external transcriber.
        #[arg(long)]
        from_audio: bool,
        /// External transcriber spec (`hex`, `whisperkit`, or custom command). Falls back to `SPOOL_TRANSCRIBER_CMD`.
        #[arg(long)]
        transcriber: Option<String>,
        /// Ingest an external transcript from a file path, or `-` to read from stdin.
        #[arg(long)]
        ingest: Option<String>,
        /// Optional producer label recorded when using `--ingest` (e.g. `hex`, `whisper`).
        #[arg(long)]
        source: Option<String>,
        /// Send the cleaned transcript text to Shelf.
        #[arg(long)]
        to_shelf: bool,
    },
    /// Extract an audio track from a library item or local media file.
    Audio {
        /// `MediaId` UUID or local media file path.
        target: String,
        /// Target audio format (wav, m4a, mp3, flac).
        #[arg(long, value_enum, default_value_t = AudioExtractFormatArg::Wav)]
        format: AudioExtractFormatArg,
        /// Resample to 16 kHz mono for Whisper / STT pipelines.
        #[arg(long)]
        mono_16k: bool,
        /// Optional output audio file path.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Query, follow, prune, or clear the durable event log.
    Events {
        /// Maximum events to return when listing (default: 50).
        #[arg(long)]
        limit: Option<usize>,
        /// Return or follow events strictly after this sequence cursor (ascending).
        #[arg(long)]
        after_seq: Option<i64>,
        /// Filter by event kind.
        #[arg(long)]
        kind: Option<String>,
        /// Filter by event source.
        #[arg(long)]
        source: Option<String>,
        /// Filter by job UUID.
        #[arg(long)]
        job: Option<String>,
        /// Filter by media UUID.
        #[arg(long)]
        media: Option<String>,
        /// Stream matching events as NDJSON lines as they arrive.
        #[arg(long)]
        follow: bool,
        /// Stop following after N seconds.
        #[arg(long)]
        timeout_sec: Option<u64>,
        /// Follow indefinitely until EOF or SIGPIPE (incompatible with `--timeout-sec` and `--json`).
        #[arg(long)]
        forever: bool,
        /// Prune expired or excess stored events according to the retention policy.
        #[arg(long)]
        prune: bool,
        /// Age retention window in days for `--prune` (`0` disables age pruning).
        #[arg(long)]
        retention_days: Option<u64>,
        /// Maximum retained event rows for `--prune` (`0` disables count pruning).
        #[arg(long)]
        max_rows: Option<usize>,
        /// Clear all stored events and advance the purge cursor.
        #[arg(long)]
        clear: bool,
    },
    /// Block until the next matching durable event arrives or timeout expires.
    Wait {
        /// Resume cursor sequence number.
        #[arg(long)]
        after_seq: Option<i64>,
        /// Expected store boot epoch to detect store resets.
        #[arg(long)]
        boot_epoch: Option<u64>,
        /// Filter by event kind.
        #[arg(long)]
        kind: Option<String>,
        /// Filter by event source.
        #[arg(long)]
        source: Option<String>,
        /// Filter by job UUID.
        #[arg(long)]
        job: Option<String>,
        /// Filter by media UUID.
        #[arg(long)]
        media: Option<String>,
        /// Maximum wait duration in seconds (1..=55, default: 45).
        #[arg(long, default_value_t = DEFAULT_WAIT_SECS)]
        timeout_sec: u64,
    },
    /// Emit a neutral external trigger event into the durable log.
    Trigger {
        /// Source identifier for the trigger event.
        #[arg(long)]
        source: String,
        /// Optional related job UUID.
        #[arg(long)]
        job: Option<String>,
        /// Optional related media UUID.
        #[arg(long)]
        media: Option<String>,
        /// Optional detail text or JSON payload.
        #[arg(long)]
        detail: Option<String>,
    },
    /// Manage and test reactive event hooks.
    Hooks {
        #[command(subcommand)]
        action: HooksAction,
    },
    /// Cut a timestamp range into a standalone clip.
    Clip {
        /// `MediaId` UUID or local media file path.
        target: String,
        /// Start timestamp (SS, MM:SS, or HH:MM:SS).
        #[arg(long)]
        from: String,
        /// End timestamp (SS, MM:SS, or HH:MM:SS).
        #[arg(long)]
        to: String,
        /// Optional output clip file path.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Extract bounded JPEG keyframes for vision agents.
    Frames {
        /// `MediaId` UUID, prefix, external ID, URL, or local media file path.
        target: String,
        /// Extract one frame every N seconds.
        #[arg(long)]
        every: Option<u64>,
        /// Comma-separated timestamps (SS, MM:SS, or HH:MM:SS).
        #[arg(long, value_delimiter = ',')]
        at: Vec<String>,
        /// Extract one representative keyframe per stored media chapter.
        #[arg(long)]
        chapters: bool,
        /// Also stitch extracted frames into a single tiled `contact-sheet.jpg`.
        #[arg(long)]
        contact_sheet: bool,
        /// Maximum number of extracted frames.
        #[arg(long, default_value_t = 12)]
        max_frames: usize,
        /// Maximum frame width in pixels.
        #[arg(long, default_value_t = 1280)]
        width: u32,
        /// Optional output directory for extracted JPEGs.
        #[arg(long)]
        output_dir: Option<PathBuf>,
    },
    /// Inspect and manage the download queue.
    Queue {
        #[command(subcommand)]
        command: QueueCommand,
    },
    /// Search and manage the local media and transcript library.
    Library {
        #[command(subcommand)]
        command: LibraryCommand,
    },
    /// Manage channel and playlist subscriptions.
    Subs {
        #[command(subcommand)]
        command: SubsCommand,
    },
    /// Verify yt-dlp, deno/node, ffmpeg, and ffprobe health.
    Doctor {
        /// Update or install yt-dlp nightly before probing.
        #[arg(long)]
        update: bool,
    },
    /// Inspect and configure cookie authentication for login-gated media.
    Cookies {
        #[command(subcommand)]
        action: CookiesCommand,
    },
    /// Model Context Protocol (MCP) server commands.
    Mcp {
        #[command(subcommand)]
        command: McpCommand,
    },
    /// Run the HTTP/1.1 JSON API server for thin clients.
    Serve {
        /// Socket address to bind (non-loopback requires --allow-remote and a bearer token).
        #[arg(long, default_value = serve::DEFAULT_BIND_ADDR)]
        bind: SocketAddr,
        /// Bearer token required on all /v1/* routes (falls back to `SPOOL_SERVE_TOKEN`).
        #[arg(long)]
        token: Option<String>,
        /// Allow binding a non-loopback address when paired with a bearer token.
        #[arg(long)]
        allow_remote: bool,
        /// Number of background grab worker threads (clamped to 1..=8).
        #[arg(long, default_value_t = serve::DEFAULT_MAX_WORKERS)]
        max_workers: usize,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum PresetArg {
    Best,
    Video1080p,
    Audio,
    SubsOnly,
    Clip,
}

impl From<PresetArg> for Preset {
    fn from(value: PresetArg) -> Self {
        match value {
            PresetArg::Best => Self::Best,
            PresetArg::Video1080p => Self::Video1080p,
            PresetArg::Audio => Self::Audio,
            PresetArg::SubsOnly => Self::SubsOnly,
            PresetArg::Clip => Self::Clip,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum VideoQualityArg {
    Best,
    #[value(name = "4k")]
    Uhd4k,
    #[value(name = "1080p")]
    Fhd1080p,
    #[value(name = "720p")]
    Hd720p,
    #[value(name = "480p")]
    Sd480p,
    Audio,
}

impl From<VideoQualityArg> for VideoQuality {
    fn from(value: VideoQualityArg) -> Self {
        match value {
            VideoQualityArg::Best => Self::Best,
            VideoQualityArg::Uhd4k => Self::Uhd4k,
            VideoQualityArg::Fhd1080p => Self::Fhd1080p,
            VideoQualityArg::Hd720p => Self::Hd720p,
            VideoQualityArg::Sd480p => Self::Sd480p,
            VideoQualityArg::Audio => Self::AudioOnly,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OutputFormatArg {
    Auto,
    Mp4,
    Mkv,
    Webm,
    Mp3,
    M4a,
    Wav,
    Flac,
}

impl From<OutputFormatArg> for OutputFormat {
    fn from(value: OutputFormatArg) -> Self {
        match value {
            OutputFormatArg::Auto => Self::Auto,
            OutputFormatArg::Mp4 => Self::Mp4,
            OutputFormatArg::Mkv => Self::Mkv,
            OutputFormatArg::Webm => Self::Webm,
            OutputFormatArg::Mp3 => Self::Mp3,
            OutputFormatArg::M4a => Self::M4a,
            OutputFormatArg::Wav => Self::Wav,
            OutputFormatArg::Flac => Self::Flac,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum BrowserCookiesArg {
    None,
    Brave,
    Chrome,
    Firefox,
    Safari,
    Edge,
}

impl From<BrowserCookiesArg> for BrowserCookies {
    fn from(value: BrowserCookiesArg) -> Self {
        match value {
            BrowserCookiesArg::None => Self::None,
            BrowserCookiesArg::Brave => Self::Brave,
            BrowserCookiesArg::Chrome => Self::Chrome,
            BrowserCookiesArg::Firefox => Self::Firefox,
            BrowserCookiesArg::Safari => Self::Safari,
            BrowserCookiesArg::Edge => Self::Edge,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CookiePolicyArg {
    Auto,
    Always,
}

impl From<CookiePolicyArg> for CookiePolicy {
    fn from(value: CookiePolicyArg) -> Self {
        match value {
            CookiePolicyArg::Auto => Self::Auto,
            CookiePolicyArg::Always => Self::Always,
        }
    }
}

#[derive(Debug, Subcommand)]
enum CookiesCommand {
    /// Show configured cookie source, permission status, profiles, and expiry summary.
    Status,
    /// Configure a browser or Netscape cookies.txt source and optional retry policy.
    Set {
        /// Browser to read cookies from (none, brave, chrome, firefox, safari, edge).
        #[arg(long, value_enum, conflicts_with = "file")]
        browser: Option<BrowserCookiesArg>,
        /// Browser profile ID or directory name (used with `--browser`).
        #[arg(long, requires = "browser", conflicts_with = "file")]
        profile: Option<String>,
        /// Path to a Netscape `cookies.txt` file.
        #[arg(long, conflicts_with_all = ["browser", "profile"])]
        file: Option<PathBuf>,
        /// When to attach cookies (`auto` or `always`).
        #[arg(long, value_enum)]
        policy: Option<CookiePolicyArg>,
    },
    /// Validate and import a Netscape cookies.txt file into Spool's data dir (0600).
    Import {
        /// Path to the Netscape `cookies.txt` file to import.
        path: PathBuf,
        /// When to attach cookies (`auto` or `always`).
        #[arg(long, value_enum)]
        policy: Option<CookiePolicyArg>,
    },
    /// Disable cookies and delete any managed imported cookies.txt file.
    Clear,
}

fn resolve_cli_cookie_override(
    cookies_from_browser: Option<BrowserCookiesArg>,
    cookie_profile: Option<&str>,
    cookies_file: Option<&Path>,
    no_cookies: bool,
) -> Result<Option<CookieSource>, OpsError> {
    if no_cookies {
        return Ok(Some(CookieSource::None));
    }
    if let Some(path) = cookies_file {
        let raw = path.display().to_string();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(OpsError::InvalidArgument(
                "--cookies path must not be empty".to_owned(),
            ));
        }
        return Ok(Some(CookieSource::File {
            path: trimmed.to_owned(),
        }));
    }
    if let Some(browser_arg) = cookies_from_browser {
        let browser: BrowserCookies = browser_arg.into();
        if browser == BrowserCookies::None {
            if cookie_profile.is_some() {
                return Err(OpsError::InvalidArgument(
                    "--cookie-profile cannot be used with --cookies-from-browser none".to_owned(),
                ));
            }
            return Ok(Some(CookieSource::None));
        }
        let profile = match cookie_profile {
            Some(raw) => Some(spool_core::validate_cookie_profile(raw)?.to_owned()),
            None => None,
        };
        return Ok(Some(CookieSource::from_browser(browser, profile)));
    }
    if cookie_profile.is_some() {
        return Err(OpsError::InvalidArgument(
            "--cookie-profile requires --cookies-from-browser".to_owned(),
        ));
    }
    Ok(None)
}

fn format_cookie_health_lines(report: &CookieHealthReport) -> Vec<String> {
    let mut lines = vec![format!(
        "cookies: {} ({}, policy: {})",
        report.status.status_label(),
        report.source.label(),
        report.policy.as_str()
    )];
    match &report.status {
        CookieAccessState::Disabled => {}
        CookieAccessState::Ready { profiles, note } => {
            if !profiles.is_empty() {
                let labels: Vec<String> = profiles
                    .iter()
                    .map(|p| {
                        if p.label == p.id {
                            p.id.clone()
                        } else {
                            format!("{} [{}]", p.label, p.id)
                        }
                    })
                    .collect();
                lines.push(format!("profiles: {}", labels.join(", ")));
            }
            if let Some(note) = note {
                lines.push(format!("note: {note}"));
            }
        }
        CookieAccessState::PermissionDenied { path, guidance } => {
            lines.push(format!("path: {path}"));
            lines.push(format!("hint: {guidance}"));
        }
        CookieAccessState::NotInstalled { path } | CookieAccessState::FileMissing { path } => {
            lines.push(format!("path: {path}"));
        }
        CookieAccessState::FileInvalid { path, detail } => {
            lines.push(format!("path: {path}"));
            lines.push(format!("error: {detail}"));
        }
        CookieAccessState::FileReady {
            path,
            domains,
            cookie_count,
            expired_count,
            earliest_expiry_secs,
            world_readable,
        } => {
            lines.push(format!("path: {path}"));
            lines.push(format!("entries: {cookie_count} ({expired_count} expired)"));
            if !domains.is_empty() {
                const MAX_DISPLAY: usize = 8;
                let preview = domains
                    .iter()
                    .take(MAX_DISPLAY)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                if domains.len() > MAX_DISPLAY {
                    lines.push(format!(
                        "domains: {preview}, +{} more",
                        domains.len() - MAX_DISPLAY
                    ));
                } else {
                    lines.push(format!("domains: {preview}"));
                }
            }
            if let Some(expiry) = earliest_expiry_secs {
                lines.push(format!("earliest_expiry_epoch: {expiry}"));
            }
            if *world_readable {
                lines.push(
                    "warning: cookies.txt is group/world-readable; consider chmod 600".to_owned(),
                );
            }
        }
    }
    if report.ad_hoc_signed
        && (matches!(report.source, CookieSource::Browser { .. })
            || report.status.is_permission_denied())
    {
        lines.push(
            "warning: ad-hoc signed build; macOS Full Disk Access grants will not persist across rebuilds"
                .to_owned(),
        );
    }
    lines
}

fn format_doctor_cookie_line(report: &CookieHealthReport) -> String {
    let mut detail = format!("{} ({})", report.source.label(), report.policy.as_str());
    match &report.status {
        CookieAccessState::PermissionDenied { guidance, .. } => {
            detail = format!("{detail} — {guidance}");
        }
        CookieAccessState::FileInvalid { detail: err, .. } => {
            detail = format!("{detail} — {err}");
        }
        CookieAccessState::FileMissing { path } | CookieAccessState::NotInstalled { path } => {
            detail = format!("{detail} — {path}");
        }
        CookieAccessState::FileReady { cookie_count, .. } => {
            detail = format!("{detail} — {cookie_count} cookies");
        }
        CookieAccessState::Disabled | CookieAccessState::Ready { .. } => {}
    }
    if report.ad_hoc_signed
        && (matches!(report.source, CookieSource::Browser { .. })
            || report.status.is_permission_denied())
    {
        detail = format!("{detail} [ad-hoc signed: FDA resets on rebuild]");
    }
    format!(
        "{:<8} {:<14} {detail}",
        "cookies",
        report.status.status_label()
    )
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TranscriptFormatArg {
    Text,
    Timestamped,
    Paragraphs,
    Chapters,
    Json,
}

impl From<TranscriptFormatArg> for TranscriptFormat {
    fn from(value: TranscriptFormatArg) -> Self {
        match value {
            TranscriptFormatArg::Text => Self::Text,
            TranscriptFormatArg::Timestamped => Self::Timestamped,
            TranscriptFormatArg::Paragraphs => Self::Paragraphs,
            TranscriptFormatArg::Chapters => Self::Chapters,
            TranscriptFormatArg::Json => Self::Json,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum AudioExtractFormatArg {
    Wav,
    M4a,
    Mp3,
    Flac,
}

impl From<AudioExtractFormatArg> for AudioExtractFormat {
    fn from(value: AudioExtractFormatArg) -> Self {
        match value {
            AudioExtractFormatArg::Wav => Self::Wav,
            AudioExtractFormatArg::M4a => Self::M4a,
            AudioExtractFormatArg::Mp3 => Self::Mp3,
            AudioExtractFormatArg::Flac => Self::Flac,
        }
    }
}

#[derive(Debug, Subcommand)]
enum QueueCommand {
    /// List queued and historical jobs.
    List {
        /// Filter by job state (queued, probing, downloading, `post_processing`, paused, completed, failed, cancelled).
        #[arg(long)]
        state: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Cancel a job by ID.
    Cancel { job_id: String },
    /// Retry a failed or cancelled job by ID.
    Retry { job_id: String },
    /// Remove a job row from the queue without deleting media files.
    Rm { job_id: String },
    /// Clear completed, failed, or cancelled jobs from the queue.
    Clear {
        /// Optional single state to clear (completed, failed, cancelled).
        #[arg(long)]
        state: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum LibraryCommand {
    /// List saved media items.
    List {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Full-text search across cached transcripts, titles, uploaders, and IDs.
    Search {
        query: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show metadata, chapters, clips, and transcript status for a media item.
    Show { media_id: String },
    /// Remove a media item and its transcripts/clips from the store.
    Rm { media_id: String },
}

#[derive(Debug, Subcommand)]
enum SubsCommand {
    /// Subscribe to a channel or playlist URL.
    Add {
        url: String,
        #[arg(long, value_enum, default_value_t = PresetArg::Best)]
        preset: PresetArg,
        /// Optional display title for the subscription.
        #[arg(long)]
        title: Option<String>,
    },
    /// List configured subscriptions.
    List,
    /// Remove a subscription by ID.
    Rm { id: String },
    /// Poll subscriptions for unseen entries.
    Poll {
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Optional proxy URL or named route (via `SPOOL_ROUTE_<NAME>`).
        #[arg(long)]
        route: Option<String>,
        /// Download newly discovered entries immediately.
        #[arg(long)]
        grab: bool,
    },
}

#[derive(Debug, Subcommand)]
enum HooksAction {
    /// Register a shell-free reactive hook for an event kind.
    Add {
        /// Event kind to match (e.g. `media_added`, `transcript_saved`, `trigger`).
        #[arg(long = "on")]
        on: String,
        /// Command argv template to execute without a shell.
        #[arg(long = "cmd")]
        cmd: String,
        /// Optional display name for the hook.
        #[arg(long)]
        name: Option<String>,
        /// Create the hook in a disabled state.
        #[arg(long)]
        disabled: bool,
    },
    /// List configured reactive hooks.
    List,
    /// Enable a hook by ID.
    Enable { hook_id: String },
    /// Disable a hook by ID.
    Disable { hook_id: String },
    /// Remove a hook by ID.
    Rm { hook_id: String },
    /// Execute a hook against the latest matching event (or a synthetic test event).
    Test { hook_id: String },
}

#[derive(Debug, Subcommand)]
enum McpCommand {
    /// Run the stdio JSON-RPC 2.0 MCP server.
    Serve,
}

fn write_line(line: &str) -> io::Result<()> {
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    handle.write_all(line.as_bytes())?;
    handle.write_all(b"\n")?;
    handle.flush()
}

fn write_json_output<T: serde::Serialize>(value: &T) -> Result<(), OpsError> {
    let encoded = serde_json::to_string_pretty(value)
        .map_err(|err| OpsError::InvalidArgument(err.to_string()))?;
    write_line(&encoded)?;
    Ok(())
}

fn open_ops(cli: &Cli) -> Result<SpoolOps, OpsError> {
    let paths = SpoolPaths::resolve(cli.data_dir.as_deref(), cli.library_dir.as_deref());
    fs::create_dir_all(&paths.data_dir)?;
    let store = SpoolStore::open(&paths.db_path)?;
    let doctor = ToolDoctor::standard();
    Ok(SpoolOps::new(store, doctor, paths, cli.agent.clone()))
}

fn parse_job_id(raw: &str) -> Result<JobId, OpsError> {
    let uuid = Uuid::parse_str(raw.trim())
        .map_err(|_| OpsError::InvalidArgument(format!("invalid job_id UUID '{raw}'")))?;
    Ok(JobId(uuid))
}

fn parse_media_id(raw: &str) -> Result<MediaId, OpsError> {
    let uuid = Uuid::parse_str(raw.trim())
        .map_err(|_| OpsError::InvalidArgument(format!("invalid media_id UUID '{raw}'")))?;
    Ok(MediaId(uuid))
}

fn parse_subscription_id(raw: &str) -> Result<SubscriptionId, OpsError> {
    let uuid = Uuid::parse_str(raw.trim())
        .map_err(|_| OpsError::InvalidArgument(format!("invalid subscription_id UUID '{raw}'")))?;
    Ok(SubscriptionId(uuid))
}

fn parse_hook_id(raw: &str) -> Result<HookId, OpsError> {
    let uuid = Uuid::parse_str(raw.trim())
        .map_err(|_| OpsError::InvalidArgument(format!("invalid hook_id UUID '{raw}'")))?;
    Ok(HookId(uuid))
}

fn read_ingest_input(spec: &str) -> Result<String, OpsError> {
    if spec == "-" {
        let stdin = io::stdin();
        let mut buf = Vec::new();
        let bytes = stdin
            .lock()
            .take(MAX_STDIN_INGEST_BYTES + 1)
            .read_to_end(&mut buf)?;
        if u64::try_from(bytes).unwrap_or(u64::MAX) > MAX_STDIN_INGEST_BYTES {
            return Err(OpsError::InvalidArgument(
                "stdin transcript exceeds 16 MiB limit".to_owned(),
            ));
        }
        String::from_utf8(buf)
            .map_err(|err| OpsError::InvalidArgument(format!("stdin is not valid UTF-8: {err}")))
    } else {
        Ok(fs::read_to_string(spec)?)
    }
}

fn build_event_filter(
    kind: Option<&str>,
    source: Option<&str>,
    job: Option<&str>,
    media: Option<&str>,
) -> Result<EventFilter, OpsError> {
    let parsed_kind = kind
        .map(events_ipc::parse_event_kind)
        .transpose()
        .map_err(OpsError::InvalidArgument)?;
    let parsed_job = job.map(parse_job_id).transpose()?;
    let parsed_media = media.map(parse_media_id).transpose()?;
    Ok(EventFilter {
        kind: parsed_kind,
        source: source
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        job_id: parsed_job,
        media_id: parsed_media,
    })
}

fn format_event_tsv(event: &SpoolEvent) -> String {
    let source = event.source.as_deref().unwrap_or("-");
    let job = event
        .job_id
        .map_or_else(|| "-".to_owned(), |id| id.to_string());
    let media = event
        .media_id
        .map_or_else(|| "-".to_owned(), |id| id.to_string());
    let detail = event
        .detail
        .as_deref()
        .map_or_else(|| "-".to_owned(), |s| s.replace(['\t', '\n', '\r'], " "));
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}",
        event.seq,
        event.at_ms,
        event.kind.as_str(),
        source,
        job,
        media,
        detail
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors Command::Events CLI flag set for mutual-exclusion validation"
)]
fn validate_events_prune_flags(
    prune: bool,
    retention_days: Option<u64>,
    max_rows: Option<usize>,
    clear: bool,
    follow: bool,
    forever: bool,
    timeout_sec: Option<u64>,
    after_seq: Option<i64>,
    kind: Option<&str>,
    source: Option<&str>,
    job: Option<&str>,
    media: Option<&str>,
    limit: Option<usize>,
) -> Result<(), OpsError> {
    if !prune && (retention_days.is_some() || max_rows.is_some()) {
        return Err(OpsError::InvalidArgument(
            "--retention-days and --max-rows require --prune".to_owned(),
        ));
    }
    if prune
        && (clear
            || follow
            || forever
            || timeout_sec.is_some()
            || after_seq.is_some()
            || kind.is_some()
            || source.is_some()
            || job.is_some()
            || media.is_some()
            || limit.is_some())
    {
        return Err(OpsError::InvalidArgument(
            "--prune cannot be combined with --clear, --follow, --forever, --timeout-sec, --after-seq, --kind, --source, --job, --media, or --limit"
                .to_owned(),
        ));
    }
    Ok(())
}

fn dispatch(cli: &Cli, ops: &SpoolOps) -> Result<ExitCode, OpsError> {
    match &cli.command {
        Command::Probe {
            url,
            full,
            route,
            cookies_from_browser,
            cookie_profile,
            cookies_file,
            no_cookies,
        } => {
            let cookie_override = resolve_cli_cookie_override(
                *cookies_from_browser,
                cookie_profile.as_deref(),
                cookies_file.as_deref(),
                *no_cookies,
            )?;
            let probe = ops.probe(url, route.as_deref(), cookie_override.as_ref())?;
            if cli.json {
                if *full {
                    write_json_output(&probe)?;
                } else {
                    write_json_output(&probe.to_summary())?;
                }
            } else {
                let summary = probe.to_summary();
                let mut lines = vec![format!("title: {}", summary.title)];
                if let Some(uploader) = &summary.uploader {
                    lines.push(format!("uploader: {uploader}"));
                }
                if let Some(dur) = summary.duration_seconds {
                    lines.push(format!("duration: {dur}s"));
                }
                if !summary.chapters.is_empty() {
                    lines.push(format!("chapters: {}", summary.chapters.len()));
                }
                if summary.available_resolutions.is_empty() {
                    lines.push(format!("formats: {}", summary.format_count));
                } else {
                    lines.push(format!(
                        "resolutions: {} ({} formats)",
                        summary.available_resolutions.join(", "),
                        summary.format_count
                    ));
                }
                if !summary.subtitle_languages.is_empty() {
                    if summary.total_subtitle_languages > summary.subtitle_languages.len() {
                        lines.push(format!(
                            "subtitles: {} (+{} translated)",
                            summary.subtitle_languages.join(", "),
                            summary.total_subtitle_languages - summary.subtitle_languages.len()
                        ));
                    } else {
                        lines.push(format!(
                            "subtitles: {}",
                            summary.subtitle_languages.join(", ")
                        ));
                    }
                }
                write_line(&lines.join("\n"))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Grab {
            urls,
            concurrency,
            preset,
            quality,
            format,
            clip,
            output_dir,
            route,
            cookies_from_browser,
            cookie_profile,
            cookies_file,
            no_cookies,
            from_shelf,
            to_shelf,
            offload,
            with_transcript,
            lang,
            force,
            full,
        } => {
            let cookie_override = resolve_cli_cookie_override(
                *cookies_from_browser,
                cookie_profile.as_deref(),
                cookies_file.as_deref(),
                *no_cookies,
            )?;
            if *concurrency == 0 {
                return Err(OpsError::InvalidArgument(
                    "--concurrency must be at least 1".to_owned(),
                ));
            }
            let resolved_urls = if !urls.is_empty() {
                urls.clone()
            } else if *from_shelf {
                vec![SpoolOps::read_url_from_shelf()?]
            } else {
                return Err(OpsError::InvalidArgument(
                    "missing URL; pass <URL>... or --from-shelf".to_owned(),
                ));
            };

            if let Some(provider) = offload.as_deref() {
                if let [resolved_url] = resolved_urls.as_slice() {
                    let remote_output =
                        ops.grab_offload(resolved_url, (*preset).into(), provider)?;
                    if cli.json {
                        write_json_output(&serde_json::json!({
                            "offload": true,
                            "provider": provider,
                            "url": resolved_url,
                            "output": remote_output,
                        }))?;
                    } else {
                        write_line(remote_output.trim_end())?;
                    }
                    return Ok(ExitCode::SUCCESS);
                }

                let mut results = Vec::with_capacity(resolved_urls.len());
                let mut any_failed = false;
                for resolved_url in &resolved_urls {
                    match ops.grab_offload(resolved_url, (*preset).into(), provider) {
                        Ok(remote_output) => {
                            if !cli.json {
                                write_line(remote_output.trim_end())?;
                            }
                            results.push(serde_json::json!({
                                "url": resolved_url,
                                "ok": true,
                                "output": remote_output,
                            }));
                        }
                        Err(err) => {
                            any_failed = true;
                            if !cli.json {
                                eprintln!("spool: {resolved_url}: {err}");
                            }
                            results.push(serde_json::json!({
                                "url": resolved_url,
                                "ok": false,
                                "error": err.to_string(),
                            }));
                        }
                    }
                }
                if cli.json {
                    write_json_output(&serde_json::json!({
                        "offload": true,
                        "provider": provider,
                        "results": results,
                    }))?;
                }
                return Ok(if any_failed {
                    ExitCode::FAILURE
                } else {
                    ExitCode::SUCCESS
                });
            }

            let clip_pair = clip.as_deref().map(parse_range).transpose()?;
            if let [resolved_url] = resolved_urls.as_slice() {
                let outcome = ops.grab(&GrabRequest {
                    url: resolved_url,
                    preset: (*preset).into(),
                    quality: quality.map(Into::into),
                    output_format: format.map(Into::into),
                    clip: clip_pair,
                    output_dir: output_dir.as_deref(),
                    route: route.as_deref(),
                    cookie_override,
                    include_full_probe: *full,
                    with_transcript: *with_transcript,
                    transcript_language: lang,
                    force: *force,
                })?;
                if *to_shelf && let Some(ref file_path) = outcome.file_path {
                    SpoolOps::send_text_to_shelf(file_path, "Spool Download")?;
                }
                if cli.json {
                    write_json_output(&outcome)?;
                } else {
                    let path = outcome.file_path.as_deref().unwrap_or("-");
                    let suffix = if outcome.reused { " (reused)" } else { "" };
                    write_line(&format!(
                        "job {} completed{suffix} -> {path}",
                        outcome.job.id
                    ))?;
                }
                return Ok(ExitCode::SUCCESS);
            }

            let batch = ops.grab_batch(
                &resolved_urls,
                (*preset).into(),
                quality.map(Into::into),
                format.map(Into::into),
                clip_pair,
                output_dir.as_deref(),
                route.as_deref(),
                cookie_override.as_ref(),
                *full,
                *with_transcript,
                lang,
                *force,
                *concurrency,
            )?;
            let mut completed_paths = Vec::new();
            let mut json_results = Vec::with_capacity(batch.len());
            let mut any_failed = false;
            for (url, res) in batch {
                match res {
                    Ok(outcome) => {
                        if let Some(ref file_path) = outcome.file_path {
                            completed_paths.push(file_path.clone());
                        }
                        if !cli.json {
                            let path = outcome.file_path.as_deref().unwrap_or("-");
                            let suffix = if outcome.reused { " (reused)" } else { "" };
                            write_line(&format!(
                                "job {} completed{suffix} -> {path}",
                                outcome.job.id
                            ))?;
                        }
                        json_results.push(serde_json::json!({
                            "url": url,
                            "ok": true,
                            "reused": outcome.reused,
                            "job": outcome.job,
                            "media": outcome.media,
                            "file_path": outcome.file_path,
                            "probe": outcome.probe,
                            "probe_summary": outcome.probe_summary,
                            "transcript": outcome.transcript,
                            "transcript_error": outcome.transcript_error,
                        }));
                    }
                    Err(err) => {
                        any_failed = true;
                        if !cli.json {
                            eprintln!("spool: {url}: {err}");
                        }
                        let structured = err.to_structured();
                        json_results.push(serde_json::json!({
                            "url": url,
                            "ok": false,
                            "code": structured.code,
                            "error": structured.error,
                            "hint": structured.hint,
                            "retryable": structured.retryable,
                        }));
                    }
                }
            }
            if *to_shelf && !completed_paths.is_empty() {
                SpoolOps::send_text_to_shelf(&completed_paths.join("\n"), "Spool Downloads")?;
            }
            if cli.json {
                write_json_output(&serde_json::json!({
                    "results": json_results,
                }))?;
            }
            Ok(if any_failed {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Transcript {
            target,
            lang,
            format,
            max_chars,
            offset_chars,
            after_ms,
            range,
            chapter,
            out,
            cookies_from_browser,
            cookie_profile,
            cookies_file,
            no_cookies,
            refresh,
            from_audio,
            transcriber,
            ingest,
            source,
            to_shelf,
        } => {
            let cookie_override = resolve_cli_cookie_override(
                *cookies_from_browser,
                cookie_profile.as_deref(),
                cookies_file.as_deref(),
                *no_cookies,
            )?;
            let mut outcome = if let Some(ingest_path) = ingest.as_deref() {
                if *refresh
                    || *from_audio
                    || range.is_some()
                    || chapter.is_some()
                    || offset_chars.is_some()
                    || after_ms.is_some()
                    || transcriber.is_some()
                {
                    return Err(OpsError::InvalidArgument(
                        "--ingest cannot be combined with --refresh, --from-audio, --transcriber, --range, --chapter, --offset-chars, or --after-ms"
                            .to_owned(),
                    ));
                }
                let media_id = ops.resolve_media_id(target)?;
                let raw_input = read_ingest_input(ingest_path)?;
                ops.transcript_ingest(
                    media_id,
                    &raw_input,
                    lang,
                    source.as_deref(),
                    (*format).into(),
                    *max_chars,
                )?
            } else {
                let range_pair = range.as_deref().map(parse_range).transpose()?;
                ops.transcript(&TranscriptRequest {
                    target,
                    language: lang,
                    format: (*format).into(),
                    max_chars: *max_chars,
                    offset_chars: *offset_chars,
                    after_ms: *after_ms,
                    range: range_pair,
                    chapter: chapter.as_deref(),
                    cookie_override,
                    refresh: *refresh,
                    from_audio: *from_audio,
                    transcriber: transcriber.as_deref(),
                })?
            };
            if *to_shelf {
                SpoolOps::send_text_to_shelf(&outcome.plain_text, "Spool Transcript")?;
            }
            if let Some(out_path) = out.as_deref() {
                if let Some(parent) = out_path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                spool_store::durable::write_atomic(out_path, outcome.formatted.as_bytes())?;
                outcome.output_path = Some(out_path.display().to_string());
            }
            if cli.json {
                let returned_chars = outcome.formatted.chars().count();
                let mut payload = serde_json::json!({
                    "source": outcome.source,
                    "media_id": outcome.media_id,
                    "language": outcome.language,
                    "format": outcome.format,
                    "total_chars": outcome.total_chars,
                    "returned_chars": returned_chars,
                    "truncated": outcome.truncated,
                    "segment_count": outcome.segments.len(),
                });
                if let Some(map) = payload.as_object_mut() {
                    if let Some(next_offset) = outcome.next_offset_chars {
                        map.insert(
                            "next_offset_chars".to_owned(),
                            serde_json::json!(next_offset),
                        );
                    }
                    if let Some(next_ms) = outcome.next_from_ms {
                        map.insert("next_from_ms".to_owned(), serde_json::json!(next_ms));
                    }
                    if let Some(ref ch) = outcome.chapter {
                        map.insert("chapter".to_owned(), serde_json::json!(ch));
                    }
                    if let Some(ref saved) = outcome.output_path {
                        map.insert("output_path".to_owned(), serde_json::json!(saved));
                    } else if outcome.format == TranscriptFormat::Json && !outcome.truncated {
                        map.insert("segments".to_owned(), serde_json::json!(outcome.segments));
                    } else {
                        map.insert("text".to_owned(), serde_json::json!(outcome.formatted));
                    }
                }
                write_json_output(&payload)?;
            } else if let Some(ref saved) = outcome.output_path {
                write_line(&format!("transcript saved -> {saved}"))?;
            } else {
                write_line(&outcome.formatted)?;
                if outcome.truncated {
                    eprintln!(
                        "spool: transcript truncated ({} total chars; next_offset_chars={:?}, next_from_ms={:?})",
                        outcome.total_chars, outcome.next_offset_chars, outcome.next_from_ms
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Audio {
            target,
            format,
            mono_16k,
            output,
        } => {
            let outcome =
                ops.extract_audio(target, (*format).into(), *mono_16k, output.as_deref())?;
            if cli.json {
                write_json_output(&outcome)?;
            } else {
                write_line(&format!(
                    "audio ({}, {} bytes) -> {}",
                    outcome.format, outcome.size_bytes, outcome.output_path
                ))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Events {
            limit,
            after_seq,
            kind,
            source,
            job,
            media,
            follow,
            timeout_sec,
            forever,
            prune,
            retention_days,
            max_rows,
            clear,
        } => {
            validate_events_prune_flags(
                *prune,
                *retention_days,
                *max_rows,
                *clear,
                *follow,
                *forever,
                *timeout_sec,
                *after_seq,
                kind.as_deref(),
                source.as_deref(),
                job.as_deref(),
                media.as_deref(),
                *limit,
            )?;

            if *prune {
                let outcome = ops.events_prune(*retention_days, *max_rows)?;
                if cli.json {
                    write_json_output(&serde_json::json!({
                        "pruned": outcome.deleted,
                        "purged_before_seq": outcome.purged_before_seq,
                        "retention_days": outcome.retention_days,
                        "max_rows": outcome.max_rows,
                    }))?;
                } else {
                    let noun = if outcome.deleted == 1 {
                        "event"
                    } else {
                        "events"
                    };
                    write_line(&format!(
                        "pruned {} {noun} (purged_before_seq={}, retention_days={}, max_rows={})",
                        outcome.deleted,
                        outcome.purged_before_seq,
                        outcome.retention_days,
                        outcome.max_rows
                    ))?;
                }
                return Ok(ExitCode::SUCCESS);
            }

            if *clear {
                if after_seq.is_some()
                    || kind.is_some()
                    || source.is_some()
                    || job.is_some()
                    || media.is_some()
                    || *follow
                    || timeout_sec.is_some()
                    || *forever
                {
                    return Err(OpsError::InvalidArgument(
                        "--clear cannot be combined with filter or streaming flags".to_owned(),
                    ));
                }
                let cleared = ops.events_clear()?;
                if cli.json {
                    write_json_output(&serde_json::json!({ "cleared": cleared }))?;
                } else {
                    let noun = if cleared == 1 { "event" } else { "events" };
                    write_line(&format!("cleared {cleared} {noun}"))?;
                }
                return Ok(ExitCode::SUCCESS);
            }

            if *forever && timeout_sec.is_some() {
                return Err(OpsError::InvalidArgument(
                    "--forever cannot be combined with --timeout-sec".to_owned(),
                ));
            }
            if *forever && cli.json {
                return Err(OpsError::InvalidArgument(
                    "--forever cannot be combined with --json (use NDJSON streaming without --json)"
                        .to_owned(),
                ));
            }
            if !*follow && (*forever || timeout_sec.is_some()) {
                return Err(OpsError::InvalidArgument(
                    "--forever and --timeout-sec require --follow".to_owned(),
                ));
            }
            if let Some(secs) = timeout_sec
                && *secs == 0
            {
                return Err(OpsError::InvalidArgument(
                    "--timeout-sec must be at least 1".to_owned(),
                ));
            }

            let filter = build_event_filter(
                kind.as_deref(),
                source.as_deref(),
                job.as_deref(),
                media.as_deref(),
            )?;

            if *follow {
                let timeout = timeout_sec.map(Duration::from_secs);
                let sock_path = events_ipc::socket_path(&ops.paths);
                let res = events_ipc::follow_events(
                    &ops.store,
                    &sock_path,
                    *after_seq,
                    &filter,
                    timeout,
                    &mut |event| {
                        let line = serde_json::to_string(event)
                            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                        write_line(&line)
                    },
                );
                return match res {
                    Ok(()) => Ok(ExitCode::SUCCESS),
                    Err(FollowError::Io(err)) if err.kind() == io::ErrorKind::BrokenPipe => {
                        Ok(ExitCode::SUCCESS)
                    }
                    Err(FollowError::Store(err)) => Err(OpsError::Store(err)),
                    Err(FollowError::Io(err)) => Err(OpsError::Io(err)),
                    Err(FollowError::Lagged {
                        earliest_seq,
                        boot_epoch,
                    }) => Err(OpsError::InvalidArgument(format!(
                        "event stream lagged (earliest available seq={earliest_seq}, boot_epoch={boot_epoch})"
                    ))),
                };
            }

            let events = ops.events_list(
                *after_seq,
                &filter,
                limit.unwrap_or(DEFAULT_EVENTS_LIST_LIMIT),
            )?;
            if cli.json {
                write_json_output(&events)?;
            } else if events.is_empty() {
                write_line("no events")?;
            } else {
                let lines: Vec<String> = events.iter().map(format_event_tsv).collect();
                write_line(&lines.join("\n"))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Wait {
            after_seq,
            boot_epoch,
            kind,
            source,
            job,
            media,
            timeout_sec,
        } => {
            if *timeout_sec == 0 || *timeout_sec > MAX_WAIT_SECS {
                return Err(OpsError::InvalidArgument(format!(
                    "--timeout-sec must be between 1 and {MAX_WAIT_SECS}"
                )));
            }
            let filter = build_event_filter(
                kind.as_deref(),
                source.as_deref(),
                job.as_deref(),
                media.as_deref(),
            )?;
            let (cursor_seq, current_epoch) = events_ipc::initial_cursor(&ops.store, *after_seq)?;
            eprintln!("spool: cursor_seq={cursor_seq} boot_epoch={current_epoch}");

            let req = SubscribeRequest {
                after_seq: *after_seq,
                boot_epoch: *boot_epoch,
                kind: filter.kind,
                source: filter.source,
                job_id: filter.job_id,
                media_id: filter.media_id,
                label: Some("cli".to_owned()),
            };
            let outcome = ops.wait_for_event(&req, Duration::from_secs(*timeout_sec))?;
            if cli.json {
                write_json_output(&outcome)?;
            } else if outcome.lagged {
                write_line(&format!(
                    "lagged earliest_seq={} cursor_seq={} boot_epoch={}",
                    outcome.earliest_seq.unwrap_or(outcome.cursor_seq),
                    outcome.cursor_seq,
                    outcome.boot_epoch
                ))?;
            } else if let Some(event) = &outcome.event {
                write_line(&format_event_tsv(event))?;
            } else {
                write_line(&format!(
                    "timed_out cursor_seq={} boot_epoch={}",
                    outcome.cursor_seq, outcome.boot_epoch
                ))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Trigger {
            source,
            job,
            media,
            detail,
        } => {
            let job_id = job.as_deref().map(parse_job_id).transpose()?;
            let media_id = media.as_deref().map(parse_media_id).transpose()?;
            let outcome = ops.trigger(source, job_id, media_id, detail.as_deref())?;
            write_json_output(&outcome)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Hooks { action } => match action {
            HooksAction::Add {
                on,
                cmd,
                name,
                disabled,
            } => {
                let event_kind =
                    events_ipc::parse_event_kind(on).map_err(OpsError::InvalidArgument)?;
                let hook = ops.hooks_add(event_kind, cmd, name.as_deref(), !*disabled)?;
                if cli.json {
                    write_json_output(&hook)?;
                } else {
                    let state = if hook.enabled { "enabled" } else { "disabled" };
                    write_line(&format!(
                        "added hook {} ({state}, {}) -> {}",
                        hook.id,
                        hook.event_kind.as_str(),
                        hook.name
                    ))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            HooksAction::List => {
                let hooks = ops.hooks_list()?;
                if cli.json {
                    write_json_output(&hooks)?;
                } else if hooks.is_empty() {
                    write_line("no hooks")?;
                } else {
                    let lines: Vec<String> = hooks
                        .iter()
                        .map(|h| {
                            let state = if h.enabled { "enabled" } else { "disabled" };
                            let status = h.last_status.as_deref().unwrap_or("-");
                            format!(
                                "{} {:<8} {:<18} {:<24} {:<8} {}",
                                h.id,
                                state,
                                h.event_kind.as_str(),
                                h.name,
                                status,
                                h.command
                            )
                        })
                        .collect();
                    write_line(&lines.join("\n"))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            HooksAction::Enable { hook_id } => {
                let hook = ops.hooks_set_enabled(parse_hook_id(hook_id)?, true)?;
                if cli.json {
                    write_json_output(&hook)?;
                } else {
                    write_line(&format!("hook {} -> enabled", hook.id))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            HooksAction::Disable { hook_id } => {
                let hook = ops.hooks_set_enabled(parse_hook_id(hook_id)?, false)?;
                if cli.json {
                    write_json_output(&hook)?;
                } else {
                    write_line(&format!("hook {} -> disabled", hook.id))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            HooksAction::Rm { hook_id } => {
                let id = parse_hook_id(hook_id)?;
                ops.hooks_rm(id)?;
                if cli.json {
                    write_json_output(&serde_json::json!({
                        "hook_id": id,
                        "removed": true,
                    }))?;
                } else {
                    write_line(&format!("removed {id}"))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            HooksAction::Test { hook_id } => {
                let outcome = ops.hooks_test(parse_hook_id(hook_id)?)?;
                if cli.json {
                    write_json_output(&outcome)?;
                } else if outcome.ok {
                    match outcome.output.as_deref().filter(|s| !s.is_empty()) {
                        Some(out) => write_line(&format!("hook {} ok: {out}", outcome.hook_id))?,
                        None => write_line(&format!("hook {} ok", outcome.hook_id))?,
                    }
                } else {
                    let err = outcome.error.as_deref().unwrap_or("unknown error");
                    write_line(&format!("hook {} failed: {err}", outcome.hook_id))?;
                }
                Ok(if outcome.ok {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                })
            }
        },
        Command::Clip {
            target,
            from,
            to,
            output,
        } => {
            let clip = ops.clip(target, from, to, output.as_deref())?;
            if cli.json {
                write_json_output(&clip)?;
            } else {
                write_line(&format!(
                    "clip {} ({}s-{}s) -> {}",
                    clip.id, clip.start_seconds, clip.end_seconds, clip.file_path
                ))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Frames {
            target,
            every,
            at,
            chapters,
            contact_sheet,
            max_frames,
            width,
            output_dir,
        } => {
            let outcome = ops.frames(
                target,
                *every,
                at,
                *chapters,
                *contact_sheet,
                *max_frames,
                *width,
                output_dir.as_deref(),
            )?;
            if cli.json {
                write_json_output(&outcome)?;
            } else {
                let mut lines: Vec<String> = outcome
                    .frames
                    .iter()
                    .map(|f| match (f.timestamp_seconds, f.chapter.as_deref()) {
                        (Some(ts), Some(ch)) => format!("{ts}s [{ch}] {}", f.path),
                        (Some(ts), None) => format!("{ts}s {}", f.path),
                        (None, _) => f.path.clone(),
                    })
                    .collect();
                if let Some(ref sheet) = outcome.contact_sheet_path {
                    lines.push(format!("contact-sheet: {sheet}"));
                }
                write_line(&lines.join("\n"))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Queue { command } => match command {
            QueueCommand::List { state, limit } => {
                let state_filter = match state {
                    Some(raw) => Some(JobState::parse(raw).ok_or_else(|| {
                        OpsError::InvalidArgument(format!("invalid job state '{raw}'"))
                    })?),
                    None => None,
                };
                let jobs = ops.queue_list(state_filter, *limit)?;
                if cli.json {
                    write_json_output(&jobs)?;
                } else if jobs.is_empty() {
                    write_line("no jobs")?;
                } else {
                    let lines: Vec<String> = jobs
                        .iter()
                        .map(|j| {
                            format!(
                                "{} {:<15} {:<10} {}",
                                j.id,
                                j.state.as_str(),
                                j.preset.as_str(),
                                j.url
                            )
                        })
                        .collect();
                    write_line(&lines.join("\n"))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            QueueCommand::Cancel { job_id } => {
                let job = ops.queue_cancel(parse_job_id(job_id)?)?;
                if cli.json {
                    write_json_output(&job)?;
                } else {
                    write_line(&format!("job {} -> {}", job.id, job.state.as_str()))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            QueueCommand::Retry { job_id } => {
                let job = ops.queue_retry(parse_job_id(job_id)?)?;
                if cli.json {
                    write_json_output(&job)?;
                } else {
                    write_line(&format!("job {} -> {}", job.id, job.state.as_str()))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            QueueCommand::Rm { job_id } => {
                let id = parse_job_id(job_id)?;
                let removed = ops.queue_rm(id)?;
                if cli.json {
                    write_json_output(&serde_json::json!({
                        "job_id": id,
                        "removed": removed,
                    }))?;
                } else if removed {
                    write_line(&format!("removed {id}"))?;
                } else {
                    write_line(&format!("not found: {id}"))?;
                }
                Ok(if removed {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                })
            }
            QueueCommand::Clear { state } => {
                let state_filter = match state {
                    Some(raw) => Some(JobState::parse(raw).ok_or_else(|| {
                        OpsError::InvalidArgument(format!("invalid job state '{raw}'"))
                    })?),
                    None => None,
                };
                let cleared = ops.queue_clear(state_filter)?;
                if cli.json {
                    write_json_output(&serde_json::json!({
                        "cleared": cleared,
                        "state": state_filter.map(JobState::as_str),
                    }))?;
                } else {
                    let noun = if cleared == 1 { "job" } else { "jobs" };
                    write_line(&format!("cleared {cleared} {noun}"))?;
                }
                Ok(ExitCode::SUCCESS)
            }
        },
        Command::Library { command } => match command {
            LibraryCommand::List { limit } => {
                let items = ops.library_list(*limit)?;
                if cli.json {
                    write_json_output(&items)?;
                } else if items.is_empty() {
                    write_line("library is empty")?;
                } else {
                    let lines: Vec<String> = items
                        .iter()
                        .map(|m| format!("{} {} ({})", m.id, m.title, m.file_path))
                        .collect();
                    write_line(&lines.join("\n"))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            LibraryCommand::Search { query, limit } => {
                let hits = ops.library_search(query, *limit)?;
                if cli.json {
                    write_json_output(&hits)?;
                } else if hits.is_empty() {
                    write_line("no matches")?;
                } else {
                    let lines: Vec<String> = hits
                        .iter()
                        .map(|h| {
                            let tag = if h.language.is_empty() {
                                h.match_source.as_deref().unwrap_or("metadata")
                            } else {
                                h.language.as_str()
                            };
                            format!("{} [{tag}] {} — {}", h.media_id, h.title, h.snippet)
                        })
                        .collect();
                    write_line(&lines.join("\n"))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            LibraryCommand::Show { media_id } => {
                let resolved_id = ops.resolve_media_id(media_id)?;
                let outcome = ops.library_show(resolved_id)?;
                if cli.json {
                    write_json_output(&outcome)?;
                } else {
                    let mut lines = vec![
                        format!("id: {}", outcome.media.id),
                        format!("title: {}", outcome.media.title),
                        format!("url: {}", outcome.media.url),
                        format!("file: {}", outcome.media.file_path),
                        format!(
                            "transcript: {}",
                            outcome.transcript_language.as_deref().unwrap_or("none")
                        ),
                        format!("chapters: {}", outcome.media.chapters.len()),
                        format!("clips: {}", outcome.clips.len()),
                    ];
                    for (idx, ch) in outcome.media.chapters.iter().enumerate() {
                        lines.push(format!(
                            "  chapter {} ({}s): {}",
                            idx + 1,
                            ch.start_seconds,
                            ch.title
                        ));
                    }
                    for clip in &outcome.clips {
                        lines.push(format!(
                            "  {} ({}s-{}s) {}",
                            clip.id, clip.start_seconds, clip.end_seconds, clip.file_path
                        ));
                    }
                    write_line(&lines.join("\n"))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            LibraryCommand::Rm { media_id } => {
                let id = ops.resolve_media_id(media_id)?;
                let removed = ops.library_rm(id)?;
                if cli.json {
                    write_json_output(&serde_json::json!({
                        "media_id": id,
                        "removed": removed,
                    }))?;
                } else if removed {
                    write_line(&format!("removed {id}"))?;
                } else {
                    write_line(&format!("not found: {id}"))?;
                }
                Ok(if removed {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                })
            }
        },
        Command::Subs { command } => match command {
            SubsCommand::Add { url, preset, title } => {
                let sub = ops.subs_add(url, (*preset).into(), title.as_deref())?;
                if cli.json {
                    write_json_output(&sub)?;
                } else {
                    let label = sub.title.as_deref().unwrap_or(&sub.url);
                    write_line(&format!(
                        "subscribed {} ({}) -> {}",
                        sub.id,
                        sub.preset.as_str(),
                        label
                    ))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            SubsCommand::List => {
                let subs = ops.subs_list()?;
                if cli.json {
                    write_json_output(&subs)?;
                } else if subs.is_empty() {
                    write_line("no subscriptions")?;
                } else {
                    let lines: Vec<String> = subs
                        .iter()
                        .map(|s| {
                            let label = s.title.as_deref().unwrap_or("-");
                            format!("{} {:<10} {} ({label})", s.id, s.preset.as_str(), s.url)
                        })
                        .collect();
                    write_line(&lines.join("\n"))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            SubsCommand::Rm { id } => {
                let sub_id = parse_subscription_id(id)?;
                let removed = ops.subs_rm(sub_id)?;
                if cli.json {
                    write_json_output(&serde_json::json!({
                        "subscription_id": sub_id,
                        "removed": removed,
                    }))?;
                } else if removed {
                    write_line(&format!("removed {sub_id}"))?;
                } else {
                    write_line(&format!("not found: {sub_id}"))?;
                }
                Ok(if removed {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                })
            }
            SubsCommand::Poll { limit, route, grab } => {
                let report = ops.subs_poll(*limit, route.as_deref(), *grab)?;
                if cli.json {
                    write_json_output(&report)?;
                } else if report.items.is_empty() {
                    write_line("no subscriptions to poll")?;
                } else {
                    let lines: Vec<String> = report
                        .items
                        .iter()
                        .map(|item| {
                            item.error.as_ref().map_or_else(
                                || {
                                    format!(
                                        "{} new={} skipped={} grabbed={} {}",
                                        item.subscription_id,
                                        item.new_entries.len(),
                                        item.skipped_existing,
                                        item.grabbed.len(),
                                        item.url
                                    )
                                },
                                |err| {
                                    format!("{} error=\"{err}\" {}", item.subscription_id, item.url)
                                },
                            )
                        })
                        .collect();
                    write_line(&lines.join("\n"))?;
                }
                Ok(ExitCode::SUCCESS)
            }
        },
        Command::Doctor { update } => {
            let outcome = ops.doctor(*update)?;
            if cli.json {
                write_json_output(&outcome)?;
            } else {
                let mut lines = Vec::new();
                for status in &outcome.tools {
                    let state = if status.available {
                        "ok"
                    } else {
                        "MISSING/BROKEN"
                    };
                    let detail = status
                        .version
                        .as_deref()
                        .or(status.error.as_deref())
                        .unwrap_or("unknown");
                    let path = status.path.as_deref().unwrap_or("-");
                    lines.push(format!(
                        "{:<8} {:<14} {} ({})",
                        status.tool.binary_name(),
                        state,
                        detail,
                        path
                    ));
                }
                lines.push(format_doctor_cookie_line(&outcome.cookies));
                if let Some(u) = &outcome.update {
                    if u.ok {
                        lines.push(format!(
                            "update: ok ({})",
                            u.output.as_deref().unwrap_or("").trim()
                        ));
                    } else {
                        lines.push(format!(
                            "update: failed ({})",
                            u.error.as_deref().unwrap_or("unknown error")
                        ));
                    }
                }
                write_line(&lines.join("\n"))?;
            }
            Ok(if outcome.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Command::Cookies { action } => match action {
            CookiesCommand::Status => {
                let report = ops.cookies_status();
                if cli.json {
                    write_json_output(&report)?;
                } else {
                    write_line(&format_cookie_health_lines(&report).join("\n"))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            CookiesCommand::Set {
                browser,
                profile,
                file,
                policy,
            } => {
                let source = if let Some(path) = file {
                    CookieSource::File {
                        path: path.display().to_string(),
                    }
                } else if let Some(browser_arg) = browser {
                    CookieSource::from_browser((*browser_arg).into(), profile.clone())
                } else if policy.is_some() {
                    ops.load_cookie_config().source
                } else {
                    return Err(OpsError::InvalidArgument(
                        "pass --browser <BROWSER>, --file <PATH>, or --policy <auto|always>"
                            .to_owned(),
                    ));
                };
                let report = ops.cookies_set(&source, policy.map(Into::into))?;
                if cli.json {
                    write_json_output(&report)?;
                } else {
                    write_line(&format_cookie_health_lines(&report).join("\n"))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            CookiesCommand::Import { path, policy } => {
                let report = ops.cookies_import(path, policy.map(Into::into))?;
                if cli.json {
                    write_json_output(&report)?;
                } else {
                    write_line(&format_cookie_health_lines(&report).join("\n"))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            CookiesCommand::Clear => {
                let report = ops.cookies_clear()?;
                if cli.json {
                    write_json_output(&report)?;
                } else {
                    write_line(&format_cookie_health_lines(&report).join("\n"))?;
                }
                Ok(ExitCode::SUCCESS)
            }
        },
        Command::Mcp {
            command: McpCommand::Serve,
        } => {
            let stdin = io::stdin();
            let stdout = io::stdout();
            mcp::serve_stdio(ops, stdin.lock(), stdout)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Serve {
            bind,
            token,
            allow_remote,
            max_workers,
        } => {
            let resolved_token = serve::resolve_token(token.as_deref());
            serve::serve_blocking(
                &ops.paths,
                ops.agent.clone(),
                &serve::ServeConfig {
                    bind: *bind,
                    token: resolved_token,
                    allow_remote: *allow_remote,
                    max_workers: *max_workers,
                    auto_update_yt_dlp: serve::resolve_auto_update_enabled(),
                },
            )?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let ops = match open_ops(&cli) {
        Ok(ops) => ops,
        Err(err) => {
            emit_error(&cli, &err);
            return ExitCode::FAILURE;
        }
    };

    match dispatch(&cli, &ops) {
        Ok(code) => code,
        Err(err) => {
            emit_error(&cli, &err);
            ExitCode::FAILURE
        }
    }
}

fn emit_error(cli: &Cli, err: &OpsError) {
    let structured = err.to_structured();
    if cli.json {
        let encoded = serde_json::to_string(&structured).unwrap_or_else(|_| {
            serde_json::json!({ "ok": false, "code": structured.code, "error": structured.error })
                .to_string()
        });
        if let Err(io_err) = write_line(&encoded) {
            eprintln!("spool: failed to write error JSON to stdout: {io_err}");
        }
    } else {
        eprintln!("spool: {}", structured.error);
        if let Some(hint) = structured.hint {
            eprintln!("hint: {hint}");
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::error::ErrorKind;

    use super::*;

    #[test]
    fn cli_supports_version_flag() {
        let err = Cli::try_parse_from(["spool", "--version"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::DisplayVersion);

        let short_err = Cli::try_parse_from(["spool", "-V"]).unwrap_err();
        assert_eq!(short_err.kind(), ErrorKind::DisplayVersion);
    }

    #[test]
    fn cli_grab_accepts_multiple_urls_and_concurrency() {
        let cli = Cli::try_parse_from([
            "spool",
            "grab",
            "https://example.com/1",
            "https://example.com/2",
            "--concurrency",
            "4",
        ])
        .unwrap();
        let Command::Grab {
            urls, concurrency, ..
        } = cli.command
        else {
            panic!("expected Grab command, got {:?}", cli.command);
        };
        assert_eq!(urls, vec!["https://example.com/1", "https://example.com/2"]);
        assert_eq!(concurrency, 4);
    }

    #[test]
    fn cli_parses_wave2a_commands() {
        let tx = Cli::try_parse_from([
            "spool",
            "transcript",
            "01960000-0000-7000-8000-000000000001",
            "--refresh",
            "--from-audio",
            "--transcriber",
            "hex",
        ])
        .unwrap();
        assert!(matches!(
            tx.command,
            Command::Transcript {
                refresh: true,
                from_audio: true,
                ..
            }
        ));

        let ingest = Cli::try_parse_from([
            "spool",
            "transcript",
            "01960000-0000-7000-8000-000000000001",
            "--ingest",
            "-",
            "--source",
            "whisper",
        ])
        .unwrap();
        assert!(matches!(ingest.command, Command::Transcript { .. }));

        let audio = Cli::try_parse_from([
            "spool",
            "audio",
            "/tmp/video.mp4",
            "--format",
            "wav",
            "--mono-16k",
        ])
        .unwrap();
        assert!(matches!(
            audio.command,
            Command::Audio {
                mono_16k: true,
                format: AudioExtractFormatArg::Wav,
                ..
            }
        ));

        let events =
            Cli::try_parse_from(["spool", "events", "--follow", "--timeout-sec", "5"]).unwrap();
        assert!(matches!(
            events.command,
            Command::Events {
                follow: true,
                timeout_sec: Some(5),
                ..
            }
        ));

        let wait =
            Cli::try_parse_from(["spool", "wait", "--after-seq", "0", "--timeout-sec", "10"])
                .unwrap();
        assert!(matches!(
            wait.command,
            Command::Wait {
                after_seq: Some(0),
                timeout_sec: 10,
                ..
            }
        ));

        let trigger =
            Cli::try_parse_from(["spool", "trigger", "--source", "ci", "--detail", "ok"]).unwrap();
        assert!(matches!(trigger.command, Command::Trigger { .. }));
    }

    #[test]
    fn cli_events_prune_flag_validation() {
        let parsed = Cli::try_parse_from([
            "spool",
            "events",
            "--prune",
            "--retention-days",
            "7",
            "--max-rows",
            "1000",
        ])
        .unwrap();
        let Command::Events {
            limit,
            after_seq,
            kind,
            source,
            job,
            media,
            follow,
            timeout_sec,
            forever,
            prune,
            retention_days,
            max_rows,
            clear,
        } = parsed.command
        else {
            panic!("expected Events command, got {:?}", parsed.command);
        };
        assert!(prune);
        assert_eq!(retention_days, Some(7));
        assert_eq!(max_rows, Some(1_000));
        validate_events_prune_flags(
            prune,
            retention_days,
            max_rows,
            clear,
            follow,
            forever,
            timeout_sec,
            after_seq,
            kind.as_deref(),
            source.as_deref(),
            job.as_deref(),
            media.as_deref(),
            limit,
        )
        .unwrap();

        // --retention-days / --max-rows require --prune.
        assert!(
            validate_events_prune_flags(
                false,
                Some(7),
                None,
                false,
                false,
                false,
                None,
                None,
                None,
                None,
                None,
                None,
                None
            )
            .is_err()
        );
        assert!(
            validate_events_prune_flags(
                false,
                None,
                Some(50),
                false,
                false,
                false,
                None,
                None,
                None,
                None,
                None,
                None,
                None
            )
            .is_err()
        );

        // --prune rejects combining with --clear, --follow, --forever, --after-seq, filters, or --limit.
        assert!(
            validate_events_prune_flags(
                true, None, None, true, false, false, None, None, None, None, None, None, None
            )
            .is_err()
        );
        assert!(
            validate_events_prune_flags(
                true, None, None, false, true, false, None, None, None, None, None, None, None
            )
            .is_err()
        );
        assert!(
            validate_events_prune_flags(
                true, None, None, false, false, true, None, None, None, None, None, None, None
            )
            .is_err()
        );
        assert!(
            validate_events_prune_flags(
                true,
                None,
                None,
                false,
                false,
                false,
                None,
                Some(10),
                None,
                None,
                None,
                None,
                None
            )
            .is_err()
        );
        assert!(
            validate_events_prune_flags(
                true,
                None,
                None,
                false,
                false,
                false,
                None,
                None,
                Some("trigger"),
                None,
                None,
                None,
                None
            )
            .is_err()
        );
        assert!(
            validate_events_prune_flags(
                true,
                None,
                None,
                false,
                false,
                false,
                None,
                None,
                None,
                Some("cli"),
                None,
                None,
                None
            )
            .is_err()
        );
        assert!(
            validate_events_prune_flags(
                true,
                None,
                None,
                false,
                false,
                false,
                None,
                None,
                None,
                None,
                Some("job-1"),
                None,
                None
            )
            .is_err()
        );
        assert!(
            validate_events_prune_flags(
                true,
                None,
                None,
                false,
                false,
                false,
                None,
                None,
                None,
                None,
                None,
                Some("media-1"),
                None
            )
            .is_err()
        );
        assert!(
            validate_events_prune_flags(
                true,
                None,
                None,
                false,
                false,
                false,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(10)
            )
            .is_err()
        );
    }

    #[test]
    fn cli_cookie_override_resolution_and_subcommands() {
        assert_eq!(
            resolve_cli_cookie_override(None, None, None, false).unwrap(),
            None
        );
        assert_eq!(
            resolve_cli_cookie_override(None, None, None, true).unwrap(),
            Some(CookieSource::None)
        );
        assert_eq!(
            resolve_cli_cookie_override(Some(BrowserCookiesArg::None), None, None, false).unwrap(),
            Some(CookieSource::None)
        );
        assert_eq!(
            resolve_cli_cookie_override(None, None, Some(Path::new("/tmp/my-cookies.txt")), false)
                .unwrap(),
            Some(CookieSource::File {
                path: "/tmp/my-cookies.txt".to_owned()
            })
        );
        assert_eq!(
            resolve_cli_cookie_override(
                Some(BrowserCookiesArg::Brave),
                Some("Profile 1"),
                None,
                false
            )
            .unwrap(),
            Some(CookieSource::Browser {
                browser: BrowserCookies::Brave,
                profile: Some("Profile 1".to_owned()),
            })
        );
        assert!(resolve_cli_cookie_override(None, Some("Default"), None, false).is_err());

        let probe_inherit =
            Cli::try_parse_from(["spool", "probe", "https://example.com/v"]).unwrap();
        assert!(matches!(
            probe_inherit.command,
            Command::Probe {
                cookies_from_browser: None,
                cookie_profile: None,
                cookies_file: None,
                no_cookies: false,
                ..
            }
        ));

        let probe_no =
            Cli::try_parse_from(["spool", "probe", "https://example.com/v", "--no-cookies"])
                .unwrap();
        assert!(matches!(
            probe_no.command,
            Command::Probe {
                no_cookies: true,
                ..
            }
        ));

        let status = Cli::try_parse_from(["spool", "cookies", "status"]).unwrap();
        assert!(matches!(
            status.command,
            Command::Cookies {
                action: CookiesCommand::Status
            }
        ));
    }

    #[test]
    fn cli_parses_hooks_commands() {
        let add = Cli::try_parse_from([
            "spool",
            "hooks",
            "add",
            "--on",
            "media_added",
            "--cmd",
            "notify-send {media_id}",
            "--name",
            "Desktop alert",
            "--disabled",
        ])
        .unwrap();
        assert!(matches!(
            add.command,
            Command::Hooks {
                action: HooksAction::Add {
                    ref on,
                    ref cmd,
                    ref name,
                    disabled: true,
                }
            } if on == "media_added"
                && cmd == "notify-send {media_id}"
                && name.as_deref() == Some("Desktop alert")
        ));

        let list = Cli::try_parse_from(["spool", "hooks", "list"]).unwrap();
        assert!(matches!(
            list.command,
            Command::Hooks {
                action: HooksAction::List
            }
        ));

        let id = "01960000-0000-7000-8000-000000000001";
        let enable = Cli::try_parse_from(["spool", "hooks", "enable", id]).unwrap();
        assert!(matches!(
            enable.command,
            Command::Hooks {
                action: HooksAction::Enable { ref hook_id }
            } if hook_id == id
        ));

        let disable = Cli::try_parse_from(["spool", "hooks", "disable", id]).unwrap();
        assert!(matches!(
            disable.command,
            Command::Hooks {
                action: HooksAction::Disable { ref hook_id }
            } if hook_id == id
        ));

        let rm = Cli::try_parse_from(["spool", "hooks", "rm", id]).unwrap();
        assert!(matches!(
            rm.command,
            Command::Hooks {
                action: HooksAction::Rm { ref hook_id }
            } if hook_id == id
        ));

        let test_cmd = Cli::try_parse_from(["spool", "hooks", "test", id]).unwrap();
        assert!(matches!(
            test_cmd.command,
            Command::Hooks {
                action: HooksAction::Test { ref hook_id }
            } if hook_id == id
        ));
    }
}
