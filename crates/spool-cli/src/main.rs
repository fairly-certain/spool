#![expect(
    clippy::print_stderr,
    reason = "binary crate logs fatal/operational diagnostics to stderr"
)]

//! Spool CLI and stdio MCP server entry point.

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

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use spool_engine::ToolDoctor;
use spool_protocol::{
    BrowserCookies, JobId, JobState, MediaId, OutputFormat, Preset, SubscriptionId, VideoQuality,
};
use spool_store::SpoolStore;
use uuid::Uuid;

use crate::ops::{GrabRequest, OpsError, SpoolOps, TranscriptFormat, parse_range};
use crate::paths::SpoolPaths;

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
        /// Optional proxy URL or named route (via `SPOOL_ROUTE_<NAME>`).
        #[arg(long)]
        route: Option<String>,
        /// Optional browser to read cookies from for authenticated media.
        #[arg(long, value_enum, default_value_t = BrowserCookiesArg::None)]
        cookies_from_browser: BrowserCookiesArg,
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
        /// Optional browser to read cookies from for authenticated media.
        #[arg(long, value_enum, default_value_t = BrowserCookiesArg::None)]
        cookies_from_browser: BrowserCookiesArg,
        /// Read the most recent HTTP(S) URL from Shelf.
        #[arg(long)]
        from_shelf: bool,
        /// Send the downloaded output path back to Shelf.
        #[arg(long)]
        to_shelf: bool,
        /// Offload the grab to a remote provider via `sw`.
        #[arg(long)]
        offload: Option<String>,
    },
    /// Fetch or display a cleaned transcript.
    Transcript {
        /// `MediaId` UUID or HTTP(S) URL.
        target: String,
        #[arg(long, default_value = "en")]
        lang: String,
        #[arg(long, value_enum, default_value_t = TranscriptFormatArg::Text)]
        format: TranscriptFormatArg,
        /// Maximum number of characters to emit.
        #[arg(long)]
        max_chars: Option<usize>,
        /// Optional timestamp range filter (START-END).
        #[arg(long)]
        range: Option<String>,
        /// Optional browser to read cookies from for authenticated media.
        #[arg(long, value_enum, default_value_t = BrowserCookiesArg::None)]
        cookies_from_browser: BrowserCookiesArg,
        /// Send the cleaned transcript text to Shelf.
        #[arg(long)]
        to_shelf: bool,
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
        /// `MediaId` UUID or local media file path.
        target: String,
        /// Extract one frame every N seconds.
        #[arg(long)]
        every: Option<u64>,
        /// Comma-separated timestamps (SS, MM:SS, or HH:MM:SS).
        #[arg(long, value_delimiter = ',')]
        at: Vec<String>,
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
    /// Model Context Protocol (MCP) server commands.
    Mcp {
        #[command(subcommand)]
        command: McpCommand,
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
enum TranscriptFormatArg {
    Text,
    Timestamped,
    Json,
}

impl From<TranscriptFormatArg> for TranscriptFormat {
    fn from(value: TranscriptFormatArg) -> Self {
        match value {
            TranscriptFormatArg::Text => Self::Text,
            TranscriptFormatArg::Timestamped => Self::Timestamped,
            TranscriptFormatArg::Json => Self::Json,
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
    /// Full-text search across cached transcripts.
    Search {
        query: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show metadata, clips, and transcript status for a media item.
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

fn dispatch(cli: &Cli, ops: &SpoolOps) -> Result<ExitCode, OpsError> {
    match &cli.command {
        Command::Probe {
            url,
            route,
            cookies_from_browser,
        } => {
            let probe = ops.probe(url, route.as_deref(), (*cookies_from_browser).into())?;
            if cli.json {
                write_json_output(&probe)?;
            } else {
                let mut lines = vec![format!("title: {}", probe.title)];
                if let Some(uploader) = &probe.uploader {
                    lines.push(format!("uploader: {uploader}"));
                }
                if let Some(dur) = probe.duration_seconds {
                    lines.push(format!("duration: {dur}s"));
                }
                lines.push(format!("formats: {}", probe.formats.len()));
                if !probe.subtitle_languages.is_empty() {
                    lines.push(format!(
                        "subtitles: {}",
                        probe.subtitle_languages.join(", ")
                    ));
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
            from_shelf,
            to_shelf,
            offload,
        } => {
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
                let outcome = ops.grab(GrabRequest {
                    url: resolved_url,
                    preset: (*preset).into(),
                    quality: quality.map(Into::into),
                    output_format: format.map(Into::into),
                    clip: clip_pair,
                    output_dir: output_dir.as_deref(),
                    route: route.as_deref(),
                    cookies: (*cookies_from_browser).into(),
                    include_full_probe: cli.json,
                })?;
                if *to_shelf && let Some(ref file_path) = outcome.file_path {
                    SpoolOps::send_text_to_shelf(file_path, "Spool Download")?;
                }
                if cli.json {
                    write_json_output(&outcome)?;
                } else {
                    let path = outcome.file_path.as_deref().unwrap_or("-");
                    write_line(&format!("job {} completed -> {path}", outcome.job.id))?;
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
                (*cookies_from_browser).into(),
                cli.json,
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
                            write_line(&format!("job {} completed -> {path}", outcome.job.id))?;
                        }
                        json_results.push(serde_json::json!({
                            "url": url,
                            "ok": true,
                            "job": outcome.job,
                            "media": outcome.media,
                            "file_path": outcome.file_path,
                            "probe": outcome.probe,
                        }));
                    }
                    Err(err) => {
                        any_failed = true;
                        if !cli.json {
                            eprintln!("spool: {url}: {err}");
                        }
                        json_results.push(serde_json::json!({
                            "url": url,
                            "ok": false,
                            "error": err.to_string(),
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
            range,
            cookies_from_browser,
            to_shelf,
        } => {
            let range_pair = range.as_deref().map(parse_range).transpose()?;
            let outcome = ops.transcript(
                target,
                lang,
                (*format).into(),
                *max_chars,
                range_pair,
                (*cookies_from_browser).into(),
            )?;
            if *to_shelf {
                SpoolOps::send_text_to_shelf(&outcome.plain_text, "Spool Transcript")?;
            }
            if cli.json {
                write_json_output(&outcome)?;
            } else {
                write_line(&outcome.formatted)?;
                if outcome.truncated {
                    eprintln!(
                        "spool: transcript truncated ({} total chars)",
                        outcome.total_chars
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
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
            max_frames,
            width,
            output_dir,
        } => {
            let outcome = ops.frames(
                target,
                *every,
                at,
                *max_frames,
                *width,
                output_dir.as_deref(),
            )?;
            if cli.json {
                write_json_output(&outcome)?;
            } else {
                write_line(&outcome.frames.join("\n"))?;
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
                            format!(
                                "{} [{}] {} — {}",
                                h.media_id, h.language, h.title, h.snippet
                            )
                        })
                        .collect();
                    write_line(&lines.join("\n"))?;
                }
                Ok(ExitCode::SUCCESS)
            }
            LibraryCommand::Show { media_id } => {
                let outcome = ops.library_show(parse_media_id(media_id)?)?;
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
                        format!("clips: {}", outcome.clips.len()),
                    ];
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
                let id = parse_media_id(media_id)?;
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
        Command::Mcp {
            command: McpCommand::Serve,
        } => {
            let stdin = io::stdin();
            let stdout = io::stdout();
            mcp::serve_stdio(ops, stdin.lock(), stdout.lock())?;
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
    if cli.json {
        let payload = serde_json::json!({ "ok": false, "error": err.to_string() });
        if let Err(io_err) = write_line(&payload.to_string()) {
            eprintln!("spool: failed to write error JSON to stdout: {io_err}");
        }
    } else {
        eprintln!("spool: {err}");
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
}
