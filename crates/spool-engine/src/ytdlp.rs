//! `yt-dlp` argument builders, JSON probe parser, progress parser, and runners.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;
use spool_protocol::{
    BrowserCookies, Chapter, CookieSource, FormatDescriptor, JobId, JobState, MediaProbe,
    OutputFormat, PlaylistEntry, Preset, ProgressEvent, ToolKind, VideoQuality,
};
use url::Url;

use crate::EngineError;
use crate::cookies::{enrich_ytdlp_error, preflight_cookie_source, stage_cookie_source};
use crate::process::{
    CommandOutput, CommandSpec, DEFAULT_MAX_STDERR_BYTES, DEFAULT_MAX_STDOUT_BYTES, run_command,
    run_command_streaming,
};

const PROGRESS_PREFIX: &str = "spool-progress:";
const META_PREFIX: &str = "spool-meta:";
const CHAPTERS_PREFIX: &str = "spool-chapters:";
const FILEPATH_PREFIX: &str = "spool-filepath:";
const FILEPATH_PRINT_TEMPLATE: &str = "after_move:spool-filepath:%(filepath)j";
const CONCURRENT_FRAGMENTS: &str = "4";
const DOWNLOAD_BUFFER_SIZE: &str = "16K";
const SUBTITLE_TIMEOUT: Duration = Duration::from_secs(120);
const PLAYLIST_TIMEOUT: Duration = Duration::from_secs(120);
const THUMBNAIL_TIMEOUT: Duration = Duration::from_secs(20);
const THUMBNAIL_MAX_BYTES: &str = "5242880";
const THUMBNAIL_MAX_BYTES_U64: u64 = 5 * 1024 * 1024;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Subtitle payload returned by [`fetch_subtitles`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedSubtitles {
    pub language: String,
    pub raw: String,
    pub path: PathBuf,
}

/// Download result returned by [`grab_url_with_output`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrabResult {
    pub output: CommandOutput,
    pub file_path: Option<PathBuf>,
}

/// Lightweight metadata emitted by `yt-dlp --print before_dl:...` prior to downloading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineMediaMeta {
    pub title: Option<String>,
    pub uploader: Option<String>,
    pub duration_seconds: Option<u64>,
    pub thumbnail_url: Option<String>,
    pub external_id: Option<String>,
}

/// Outcome returned by [`grab_url_single_pass`] combining the download result,
/// inline pre-download metadata, chapters, and optional full [`MediaProbe`] from `.info.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SinglePassGrabOutcome {
    pub grab: GrabResult,
    pub meta: Option<InlineMediaMeta>,
    pub chapters: Vec<Chapter>,
    pub probe: Option<MediaProbe>,
}

/// Deterministic `yt-dlp --progress-template` format parsed by [`parse_progress_line`].
pub const PROGRESS_TEMPLATE: &str = "spool-progress:%(progress.status)s|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.speed)s|%(progress.eta)s";

/// Deterministic `yt-dlp --print before_dl:...` format parsed by [`parse_inline_meta_line`].
/// Uses ASCII Unit Separator (`\x1f`) so titles containing colons, pipes, or brackets survive intact.
pub const META_PRINT_TEMPLATE: &str = "before_dl:spool-meta:%(title)s\x1f%(uploader)s\x1f%(channel)s\x1f%(duration)s\x1f%(thumbnail)s\x1f%(id)s";

/// Deterministic `yt-dlp --print before_dl:...` format parsed by [`parse_chapters_line`].
pub const CHAPTERS_PRINT_TEMPLATE: &str = "before_dl:spool-chapters:%(chapters)j";

fn validate_option_value<'a>(raw: &'a str, label: &str) -> Result<&'a str, EngineError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.chars().any(char::is_control) {
        return Err(EngineError::InvalidArgument(format!(
            "{label} must be non-empty, must not start with '-', and must not contain control characters"
        )));
    }
    Ok(trimmed)
}

fn validate_optional_proxy(proxy: Option<&str>) -> Result<Option<&str>, EngineError> {
    match proxy {
        Some(raw) if !raw.trim().is_empty() => Ok(Some(validate_option_value(raw, "proxy")?)),
        _ => Ok(None),
    }
}

fn validate_optional_ffmpeg(ffmpeg_path: Option<&Path>) -> Result<Option<&Path>, EngineError> {
    let Some(path) = ffmpeg_path.filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(None);
    };
    let raw = path.display().to_string();
    let _: &str = validate_option_value(&raw, "ffmpeg location")?;
    Ok(Some(path))
}

/// Inserts `--proxy <proxy>` before the `--` separator when `proxy` is `Some`, non-empty,
/// does not start with `-`, and contains no control characters.
#[must_use]
pub fn with_proxy_arg(mut args: Vec<String>, proxy: Option<&str>) -> Vec<String> {
    let Some(proxy) = proxy
        .map(str::trim)
        .filter(|p| !p.is_empty() && !p.starts_with('-') && !p.chars().any(char::is_control))
    else {
        return args;
    };
    let insert_at = args
        .iter()
        .rposition(|arg| arg == "--")
        .unwrap_or(args.len());
    args.insert(insert_at, "--proxy".to_owned());
    args.insert(insert_at + 1, proxy.to_owned());
    args
}

/// Inserts `--cookies-from-browser <browser>` before the `--` separator when enabled.
#[must_use]
pub fn with_cookies_from_browser(mut args: Vec<String>, cookies: BrowserCookies) -> Vec<String> {
    let Some(browser) = cookies.ytdlp_arg() else {
        return args;
    };
    let insert_at = args
        .iter()
        .rposition(|arg| arg == "--")
        .unwrap_or(args.len());
    args.insert(insert_at, "--cookies-from-browser".to_owned());
    args.insert(insert_at + 1, browser.to_owned());
    args
}

/// Inserts explicit cookie flags before the `--` separator, validating profile names and
/// cookie file paths against flag injection.
///
/// Always emits `--no-cookies` and/or `--no-cookies-from-browser` so user `yt-dlp` config
/// files (such as `~/.config/yt-dlp/config`) cannot leak unintended cookies. For Chromium
/// browser sources (`Chrome`, `Brave`, `Edge`), strips `--no-warnings` so macOS Keychain
/// decryption diagnostics remain visible on stderr.
pub fn with_cookie_source(
    mut args: Vec<String>,
    source: &CookieSource,
) -> Result<Vec<String>, EngineError> {
    let flags: Vec<String> = match source {
        CookieSource::None => {
            vec![
                "--no-cookies".to_owned(),
                "--no-cookies-from-browser".to_owned(),
            ]
        }
        CookieSource::Browser { browser, profile } => {
            let Some(browser_arg) = browser.ytdlp_arg() else {
                return with_cookie_source(args, &CookieSource::None);
            };
            let arg_value = match profile.as_deref() {
                Some(prof) => {
                    let valid = spool_core::validate_cookie_profile(prof)?;
                    format!("{browser_arg}:{valid}")
                }
                None => browser_arg.to_owned(),
            };
            if matches!(
                browser,
                BrowserCookies::Chrome | BrowserCookies::Brave | BrowserCookies::Edge
            ) {
                args.retain(|arg| arg != "--no-warnings");
            }
            vec![
                "--no-cookies".to_owned(),
                "--cookies-from-browser".to_owned(),
                arg_value,
            ]
        }
        CookieSource::File { path } => {
            let valid_path = validate_option_value(path, "cookie file")?;
            vec![
                "--no-cookies-from-browser".to_owned(),
                "--cookies".to_owned(),
                valid_path.to_owned(),
            ]
        }
    };
    let insert_at = args
        .iter()
        .rposition(|arg| arg == "--")
        .unwrap_or(args.len());
    args.splice(insert_at..insert_at, flags);
    Ok(args)
}

/// Inserts `--ffmpeg-location <path>` before the `--` separator when `ffmpeg_path` is `Some`,
/// non-empty, does not start with `-`, and contains no control characters.
#[must_use]
pub fn with_ffmpeg_location(mut args: Vec<String>, ffmpeg_path: Option<&Path>) -> Vec<String> {
    let Some(path) = ffmpeg_path.filter(|p| {
        if p.as_os_str().is_empty() {
            return false;
        }
        let s = p.display().to_string();
        !s.starts_with('-') && !s.chars().any(char::is_control)
    }) else {
        return args;
    };
    let insert_at = args
        .iter()
        .rposition(|arg| arg == "--")
        .unwrap_or(args.len());
    args.insert(insert_at, "--ffmpeg-location".to_owned());
    args.insert(insert_at + 1, path.display().to_string());
    args
}

/// Builds arguments for flat playlist or channel enumeration with `yt-dlp`.
#[must_use]
pub fn build_playlist_args(url: &Url, limit: usize, proxy: Option<&str>) -> Vec<String> {
    let args = vec![
        "--flat-playlist".to_owned(),
        "--dump-json".to_owned(),
        "--no-warnings".to_owned(),
        "--playlist-end".to_owned(),
        limit.to_string(),
        "--".to_owned(),
        url.as_str().to_owned(),
    ];
    with_proxy_arg(args, proxy)
}

/// Parses NDJSON output from `yt-dlp --flat-playlist --dump-json` into [`PlaylistEntry`] items.
#[must_use]
pub fn parse_playlist_ndjson(raw: &str) -> Vec<PlaylistEntry> {
    let mut entries = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(url) = str_field(&value, "webpage_url").or_else(|| str_field(&value, "url"))
        else {
            continue;
        };
        let id = str_field(&value, "id").unwrap_or_else(|| url.clone());
        let title = str_field(&value, "title").unwrap_or_else(|| id.clone());
        entries.push(PlaylistEntry { id, url, title });
    }
    entries
}

/// Lists entries from a playlist or channel URL without downloading media.
pub fn list_playlist_entries(
    yt_dlp_path: &Path,
    url: &Url,
    limit: usize,
    proxy: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<PlaylistEntry>, EngineError> {
    list_playlist_entries_with_cookie_source(
        yt_dlp_path,
        url,
        limit,
        proxy,
        &CookieSource::None,
        cancel,
    )
}

/// Lists entries from a playlist or channel URL with an optional [`CookieSource`].
pub fn list_playlist_entries_with_cookie_source(
    yt_dlp_path: &Path,
    url: &Url,
    limit: usize,
    proxy: Option<&str>,
    cookies: &CookieSource,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<PlaylistEntry>, EngineError> {
    let safe_proxy = validate_optional_proxy(proxy)?;
    preflight_cookie_source(cookies)?;
    let (staged_cookies, _staged_guard) = stage_cookie_source(cookies)?;
    let args = with_cookie_source(build_playlist_args(url, limit, safe_proxy), &staged_cookies)?;
    let spec = CommandSpec {
        program: yt_dlp_path.to_path_buf(),
        args,
        cwd: None,
        timeout: PLAYLIST_TIMEOUT,
        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
    };
    let output = run_command(&spec, cancel).map_err(|err| enrich_ytdlp_error(err, cookies))?;
    if output.stdout_truncated {
        return Err(EngineError::ParseError {
            context: "yt-dlp --flat-playlist output".to_owned(),
            detail: "output truncated".to_owned(),
        });
    }
    Ok(parse_playlist_ndjson(&output.stdout))
}

/// Builds arguments for probing a URL with `yt-dlp --dump-json`.
#[must_use]
pub fn build_probe_args(url: &Url) -> Vec<String> {
    vec![
        "--dump-json".to_owned(),
        "--no-playlist".to_owned(),
        "--no-warnings".to_owned(),
        "--".to_owned(),
        url.as_str().to_owned(),
    ]
}

/// Builds arguments for downloading a URL with `yt-dlp`.
#[must_use]
pub fn build_grab_args(
    url: &Url,
    preset: Preset,
    output_dir: &Path,
    clip: Option<(u64, u64)>,
    deno_path: Option<&Path>,
) -> Vec<String> {
    build_grab_args_with_js_runtime(
        url,
        preset,
        output_dir,
        clip,
        deno_path.map(|path| (ToolKind::Deno, path)),
    )
}

/// Builds `yt-dlp` format selection and post-processing arguments for a preset,
/// optional quality ceiling, and optional output container/audio format.
#[must_use]
pub fn build_format_args(
    preset: Preset,
    quality: Option<VideoQuality>,
    output_format: Option<OutputFormat>,
) -> Vec<String> {
    if preset == Preset::SubsOnly {
        return vec![
            "--skip-download".to_owned(),
            "--write-sub".to_owned(),
            "--write-auto-sub".to_owned(),
            "--sub-format".to_owned(),
            "vtt/srt/best".to_owned(),
        ];
    }

    let wants_audio = output_format.is_some_and(OutputFormat::is_audio)
        || quality == Some(VideoQuality::AudioOnly)
        || preset == Preset::Audio;

    if wants_audio {
        let mut args = vec![
            "-f".to_owned(),
            "bestaudio/best".to_owned(),
            "-x".to_owned(),
        ];
        if let Some(fmt) = output_format.filter(|f| f.is_audio()) {
            args.push("--audio-format".to_owned());
            args.push(fmt.as_str().to_owned());
            args.push("--audio-quality".to_owned());
            args.push("0".to_owned());
        } else if preset == Preset::Audio {
            args.push("--audio-format".to_owned());
            args.push("mp3".to_owned());
        }
        return args;
    }

    let max_height = match quality {
        Some(VideoQuality::Uhd4k) => Some(2160),
        Some(VideoQuality::Fhd1080p) => Some(1080),
        Some(VideoQuality::Hd720p) => Some(720),
        Some(VideoQuality::Sd480p) => Some(480),
        None if preset == Preset::Video1080p => Some(1080),
        Some(VideoQuality::Best | VideoQuality::AudioOnly) | None => None,
    };

    let mut args = Vec::new();
    match output_format {
        Some(OutputFormat::Mp4) => {
            let selector = max_height.map_or_else(
                || "bv*[ext=mp4]+ba[ext=m4a]/bv*+ba/b".to_owned(),
                |h| {
                    format!(
                        "bv*[height<={h}][ext=mp4]+ba[ext=m4a]/bv*[height<={h}]+ba/b[height<={h}]/b"
                    )
                },
            );
            args.push("-f".to_owned());
            args.push(selector);
            args.push("--merge-output-format".to_owned());
            args.push("mp4".to_owned());
        }
        Some(fmt @ (OutputFormat::Mkv | OutputFormat::Webm)) => {
            let selector = max_height.map_or_else(
                || "bv*+ba/b".to_owned(),
                |h| format!("bv*[height<={h}]+ba/b[height<={h}]/b"),
            );
            args.push("-f".to_owned());
            args.push(selector);
            args.push("--merge-output-format".to_owned());
            args.push(fmt.as_str().to_owned());
        }
        _ => {
            let selector = max_height.map_or_else(
                || "bv*+ba/b".to_owned(),
                |h| format!("bv*[height<={h}]+ba/b[height<={h}]/b"),
            );
            args.push("-f".to_owned());
            args.push(selector);
        }
    }
    args
}

/// Builds arguments for downloading a URL with `yt-dlp` including explicit quality,
/// output format, JS runtime, `ffmpeg` location, and proxy routing.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs keep the builder stateless and easy to test"
)]
pub fn build_grab_args_full(
    url: &Url,
    preset: Preset,
    quality: Option<VideoQuality>,
    output_format: Option<OutputFormat>,
    output_dir: &Path,
    clip: Option<(u64, u64)>,
    js_runtime: Option<(ToolKind, &Path)>,
    ffmpeg_path: Option<&Path>,
    proxy: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "--no-playlist".to_owned(),
        "--no-warnings".to_owned(),
        "--newline".to_owned(),
        "--progress".to_owned(),
        "--continue".to_owned(),
        "--progress-delta".to_owned(),
        "0.2".to_owned(),
        "--progress-template".to_owned(),
        PROGRESS_TEMPLATE.to_owned(),
        "-P".to_owned(),
        output_dir.display().to_string(),
    ];

    if preset != Preset::SubsOnly {
        args.push("-N".to_owned());
        args.push(CONCURRENT_FRAGMENTS.to_owned());
        args.push("--buffer-size".to_owned());
        args.push(DOWNLOAD_BUFFER_SIZE.to_owned());
    }

    if let Some((tool, path)) = js_runtime {
        args.push("--js-runtimes".to_owned());
        args.push(format!("{}:{}", tool.binary_name(), path.display()));
        args.push("--remote-components".to_owned());
        args.push("ejs:github".to_owned());
    }

    args.extend(build_format_args(preset, quality, output_format));

    if let Some((start_sec, end_sec)) = clip {
        args.push("--download-sections".to_owned());
        args.push(format!("*{start_sec}-{end_sec}"));
    }

    args.push("--".to_owned());
    args.push(url.as_str().to_owned());
    with_ffmpeg_location(with_proxy_arg(args, proxy), ffmpeg_path)
}

/// Builds arguments for downloading a URL with `yt-dlp` and an explicit JS runtime.
#[must_use]
pub fn build_grab_args_with_js_runtime(
    url: &Url,
    preset: Preset,
    output_dir: &Path,
    clip: Option<(u64, u64)>,
    js_runtime: Option<(ToolKind, &Path)>,
) -> Vec<String> {
    let mut args = vec![
        "--no-playlist".to_owned(),
        "--no-warnings".to_owned(),
        "--newline".to_owned(),
        "--progress".to_owned(),
        "--continue".to_owned(),
        "--progress-delta".to_owned(),
        "0.2".to_owned(),
        "--progress-template".to_owned(),
        PROGRESS_TEMPLATE.to_owned(),
        "-P".to_owned(),
        output_dir.display().to_string(),
    ];

    if preset != Preset::SubsOnly {
        args.push("-N".to_owned());
        args.push(CONCURRENT_FRAGMENTS.to_owned());
        args.push("--buffer-size".to_owned());
        args.push(DOWNLOAD_BUFFER_SIZE.to_owned());
    }

    if let Some((tool, path)) = js_runtime {
        args.push("--js-runtimes".to_owned());
        args.push(format!("{}:{}", tool.binary_name(), path.display()));
        args.push("--remote-components".to_owned());
        args.push("ejs:github".to_owned());
    }

    args.extend(build_format_args(preset, None, None));

    if let Some((start_sec, end_sec)) = clip {
        args.push("--download-sections".to_owned());
        args.push(format!("*{start_sec}-{end_sec}"));
    }

    args.push("--".to_owned());
    args.push(url.as_str().to_owned());
    args
}

/// Builds single-pass `yt-dlp` arguments emitting inline `before_dl` metadata,
/// `after_move` filepath, and optionally writing `.info.json` into `write_info_json_dir`.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs keep the builder stateless and easy to test"
)]
pub fn build_single_pass_grab_args(
    url: &Url,
    preset: Preset,
    quality: Option<VideoQuality>,
    output_format: Option<OutputFormat>,
    output_dir: &Path,
    clip: Option<(u64, u64)>,
    js_runtime: Option<(ToolKind, &Path)>,
    ffmpeg_path: Option<&Path>,
    proxy: Option<&str>,
    cookies: BrowserCookies,
    write_info_json_dir: Option<&Path>,
) -> Result<Vec<String>, EngineError> {
    build_single_pass_grab_args_with_cookie_source(
        url,
        preset,
        quality,
        output_format,
        output_dir,
        clip,
        js_runtime,
        ffmpeg_path,
        proxy,
        &CookieSource::from_browser(cookies, None),
        write_info_json_dir,
    )
}

/// Builds single-pass `yt-dlp` arguments with a [`CookieSource`] (browser, profile, or file).
#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs keep the builder stateless and easy to test"
)]
pub fn build_single_pass_grab_args_with_cookie_source(
    url: &Url,
    preset: Preset,
    quality: Option<VideoQuality>,
    output_format: Option<OutputFormat>,
    output_dir: &Path,
    clip: Option<(u64, u64)>,
    js_runtime: Option<(ToolKind, &Path)>,
    ffmpeg_path: Option<&Path>,
    proxy: Option<&str>,
    cookies: &CookieSource,
    write_info_json_dir: Option<&Path>,
) -> Result<Vec<String>, EngineError> {
    let safe_proxy = validate_optional_proxy(proxy)?;
    let safe_ffmpeg = validate_optional_ffmpeg(ffmpeg_path)?;
    let mut args = with_cookie_source(
        build_grab_args_full(
            url,
            preset,
            quality,
            output_format,
            output_dir,
            clip,
            js_runtime,
            safe_ffmpeg,
            safe_proxy,
        ),
        cookies,
    )?;

    let insert_at = args
        .iter()
        .rposition(|arg| arg == "--")
        .unwrap_or(args.len());
    let mut extra = vec![
        "--no-simulate".to_owned(),
        "--print".to_owned(),
        META_PRINT_TEMPLATE.to_owned(),
        "--print".to_owned(),
        CHAPTERS_PRINT_TEMPLATE.to_owned(),
        "--print".to_owned(),
        FILEPATH_PRINT_TEMPLATE.to_owned(),
    ];

    if let Some(info_dir) = write_info_json_dir {
        let dir_raw = info_dir.display().to_string();
        let safe_dir = validate_option_value(&dir_raw, "infojson directory")?;
        extra.push("--write-info-json".to_owned());
        extra.push("--no-write-playlist-metafiles".to_owned());
        extra.push("-P".to_owned());
        extra.push(format!("infojson:{safe_dir}"));
    }

    args.splice(insert_at..insert_at, extra);
    Ok(args)
}

/// Builds arguments for fetching subtitles with `yt-dlp --skip-download`.
#[must_use]
pub fn build_subtitle_args(
    url: &Url,
    language: &str,
    output_template: &Path,
    deno_path: Option<&Path>,
) -> Vec<String> {
    build_subtitle_args_with_js_runtime(
        url,
        language,
        output_template,
        deno_path.map(|path| (ToolKind::Deno, path)),
    )
}

/// Builds arguments for fetching subtitles with `yt-dlp --skip-download` and an explicit JS runtime.
#[must_use]
pub fn build_subtitle_args_with_js_runtime(
    url: &Url,
    language: &str,
    output_template: &Path,
    js_runtime: Option<(ToolKind, &Path)>,
) -> Vec<String> {
    let mut args = vec![
        "--skip-download".to_owned(),
        "--write-sub".to_owned(),
        "--write-auto-sub".to_owned(),
        "--sub-langs".to_owned(),
        language.to_owned(),
        "--sub-format".to_owned(),
        "vtt/srt/best".to_owned(),
        "--no-playlist".to_owned(),
        "--no-warnings".to_owned(),
    ];

    if let Some((tool, path)) = js_runtime {
        args.push("--js-runtimes".to_owned());
        args.push(format!("{}:{}", tool.binary_name(), path.display()));
        args.push("--remote-components".to_owned());
        args.push("ejs:github".to_owned());
    }

    args.push("-o".to_owned());
    args.push(output_template.display().to_string());
    args.push("--".to_owned());
    args.push(url.as_str().to_owned());
    args
}

/// Parses a `yt-dlp --dump-json` payload into a [`MediaProbe`].
pub fn parse_probe_json(raw: &str) -> Result<MediaProbe, EngineError> {
    let value: Value = serde_json::from_str(raw).map_err(|err| EngineError::ParseError {
        context: "yt-dlp --dump-json output".to_owned(),
        detail: err.to_string(),
    })?;

    let url = str_field(&value, "webpage_url")
        .or_else(|| str_field(&value, "original_url"))
        .or_else(|| str_field(&value, "url"))
        .unwrap_or_default();
    let id = str_field(&value, "id");
    let title = str_field(&value, "title").unwrap_or_else(|| "Untitled".to_owned());
    let uploader = str_field(&value, "uploader").or_else(|| str_field(&value, "channel"));
    let duration_seconds = value.get("duration").and_then(json_u64);
    let thumbnail_url = str_field(&value, "thumbnail");

    let chapters = value
        .get("chapters")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |items| {
            items
                .iter()
                .filter_map(|item| {
                    let start_seconds = item.get("start_time").and_then(json_u64)?;
                    let end_seconds = item.get("end_time").and_then(json_u64);
                    let title = str_field(item, "title").unwrap_or_default();
                    Some(Chapter {
                        title,
                        start_seconds,
                        end_seconds,
                    })
                })
                .collect()
        });

    let formats = value
        .get("formats")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |items| {
            items
                .iter()
                .filter_map(|item| {
                    let format_id = str_field(item, "format_id")?;
                    let ext = str_field(item, "ext").unwrap_or_default();
                    let resolution = str_field(item, "resolution").or_else(|| {
                        let w = item.get("width").and_then(json_u64)?;
                        let h = item.get("height").and_then(json_u64)?;
                        Some(format!("{w}x{h}"))
                    });
                    let vcodec = str_field(item, "vcodec");
                    let acodec = str_field(item, "acodec");
                    let filesize_bytes = item
                        .get("filesize")
                        .and_then(json_u64)
                        .or_else(|| item.get("filesize_approx").and_then(json_u64));
                    Some(FormatDescriptor {
                        format_id,
                        ext,
                        resolution,
                        vcodec,
                        acodec,
                        filesize_bytes,
                    })
                })
                .collect()
        });

    let mut sub_langs = BTreeSet::new();
    for key in ["subtitles", "automatic_captions"] {
        if let Some(map) = value.get(key).and_then(Value::as_object) {
            for lang in map.keys() {
                let trimmed = lang.trim();
                if !trimmed.is_empty() {
                    sub_langs.insert(trimmed.to_owned());
                }
            }
        }
    }

    Ok(MediaProbe {
        url,
        id,
        title,
        uploader,
        duration_seconds,
        thumbnail_url,
        chapters,
        formats,
        subtitle_languages: sub_langs.into_iter().collect(),
    })
}

/// Parses a single line emitted by `yt-dlp` using [`META_PRINT_TEMPLATE`].
///
/// Treats empty strings and `"NA"` as `None`, prefers `uploader` over `channel`, and rounds
/// fractional durations to the nearest whole second.
#[must_use]
pub fn parse_inline_meta_line(line: &str) -> Option<InlineMediaMeta> {
    let payload = line
        .trim_end_matches(['\r', '\n'])
        .strip_prefix(META_PREFIX)?;
    let mut parts = payload.split('\x1f');

    let title = clean_meta_field(parts.next()?);
    let uploader_primary = clean_meta_field(parts.next()?);
    let channel_fallback = clean_meta_field(parts.next()?);
    let duration_raw = parts.next()?.trim();
    let thumbnail_url = clean_meta_field(parts.next()?);
    let external_id = parts.next().and_then(clean_meta_field);

    let uploader = uploader_primary.or(channel_fallback);
    let duration_seconds = if duration_raw.is_empty()
        || duration_raw.eq_ignore_ascii_case("na")
        || duration_raw.eq_ignore_ascii_case("none")
    {
        None
    } else {
        duration_raw
            .parse::<f64>()
            .ok()
            .and_then(|val| f64_to_u64(val.round()))
    };

    Some(InlineMediaMeta {
        title,
        uploader,
        duration_seconds,
        thumbnail_url,
        external_id,
    })
}

/// Parses a single line emitted by `yt-dlp` using [`CHAPTERS_PRINT_TEMPLATE`].
///
/// Returns `Some(vec)` when the line carries the `spool-chapters:` prefix (empty vector when
/// `yt-dlp` emits `null`/`NA`), and `None` for unrelated stdout lines.
#[must_use]
pub fn parse_chapters_line(line: &str) -> Option<Vec<Chapter>> {
    let payload = line
        .trim_end_matches(['\r', '\n'])
        .strip_prefix(CHAPTERS_PREFIX)?
        .trim();
    if payload.is_empty()
        || payload.eq_ignore_ascii_case("null")
        || payload.eq_ignore_ascii_case("na")
        || payload.eq_ignore_ascii_case("none")
    {
        return Some(Vec::new());
    }
    let parsed: Value = serde_json::from_str(payload).ok()?;
    let items = parsed.as_array()?;
    let chapters = items
        .iter()
        .filter_map(|item| {
            let start_seconds = item.get("start_time").and_then(json_u64)?;
            let end_seconds = item.get("end_time").and_then(json_u64);
            let title = str_field(item, "title").unwrap_or_default();
            Some(Chapter {
                title,
                start_seconds,
                end_seconds,
            })
        })
        .collect();
    Some(chapters)
}

fn clean_meta_field(raw: &str) -> Option<String> {
    let cleaned = if raw.contains(['\r', '\n']) {
        raw.replace(['\r', '\n'], "")
    } else {
        raw.to_owned()
    };
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed == "NA" {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Parses a single line emitted by `yt-dlp` using [`PROGRESS_TEMPLATE`].
#[must_use]
pub fn parse_progress_line(job_id: JobId, line: &str) -> Option<ProgressEvent> {
    let payload = line.trim().strip_prefix(PROGRESS_PREFIX)?;
    let mut parts = payload.split('|');

    let status = parts.next()?.trim();
    let downloaded_raw = parts.next()?.trim();
    let total_raw = parts.next()?.trim();
    let estimate_raw = parts.next()?.trim();
    let speed_raw = parts.next()?.trim();
    let eta_raw = parts.next()?.trim();

    let state = match status {
        "finished" => JobState::PostProcessing,
        "error" => JobState::Failed,
        _ => JobState::Downloading,
    };

    let bytes_downloaded = parse_optional_u64(downloaded_raw).unwrap_or(0);
    let total_bytes = parse_optional_u64(total_raw).or_else(|| parse_optional_u64(estimate_raw));
    let speed_bytes_per_sec = parse_optional_u64(speed_raw);
    let eta_seconds = parse_optional_u64(eta_raw);

    let percent = if status == "finished" {
        Some(100)
    } else if let Some(total) = total_bytes
        && total > 0
    {
        let raw_pct = bytes_downloaded.saturating_mul(100) / total;
        u8::try_from(raw_pct.min(100)).ok()
    } else {
        None
    };

    let message = if status == "finished" {
        Some("Merging & finalising...".to_owned())
    } else {
        None
    };

    Some(ProgressEvent {
        job_id,
        state,
        percent,
        bytes_downloaded,
        total_bytes,
        speed_bytes_per_sec,
        eta_seconds,
        message,
    })
}

/// Runs `yt-dlp --dump-json` for `url` and parses the resulting [`MediaProbe`].
pub fn probe_url(
    yt_dlp: &Path,
    url: &Url,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<MediaProbe, EngineError> {
    probe_url_routed(yt_dlp, url, None, timeout, cancel)
}

/// Runs `yt-dlp --dump-json` for `url` with an optional `--proxy` route.
pub fn probe_url_routed(
    yt_dlp: &Path,
    url: &Url,
    proxy: Option<&str>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<MediaProbe, EngineError> {
    probe_url_with_options(yt_dlp, url, proxy, BrowserCookies::None, timeout, cancel)
}

/// Runs `yt-dlp --dump-json` for `url` with optional `--proxy` and `--cookies-from-browser` options.
pub fn probe_url_with_options(
    yt_dlp: &Path,
    url: &Url,
    proxy: Option<&str>,
    cookies: BrowserCookies,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<MediaProbe, EngineError> {
    probe_url_with_cookie_source(
        yt_dlp,
        url,
        proxy,
        &CookieSource::from_browser(cookies, None),
        timeout,
        cancel,
    )
}

/// Runs `yt-dlp --dump-json` for `url` with optional `--proxy` and [`CookieSource`].
pub fn probe_url_with_cookie_source(
    yt_dlp: &Path,
    url: &Url,
    proxy: Option<&str>,
    cookies: &CookieSource,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<MediaProbe, EngineError> {
    probe_url_with_cookie_source_and_js_runtime(yt_dlp, url, proxy, None, cookies, timeout, cancel)
}

fn probe_url_with_cookie_source_and_js_runtime(
    yt_dlp: &Path,
    url: &Url,
    proxy: Option<&str>,
    js_runtime: Option<(ToolKind, &Path)>,
    cookies: &CookieSource,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<MediaProbe, EngineError> {
    let safe_proxy = validate_optional_proxy(proxy)?;
    preflight_cookie_source(cookies)?;
    let (staged_cookies, _staged_guard) = stage_cookie_source(cookies)?;
    let mut args = build_probe_args(url);
    if let Some((tool, path)) = js_runtime {
        let insert_at = args
            .iter()
            .rposition(|arg| arg == "--")
            .unwrap_or(args.len());
        args.splice(
            insert_at..insert_at,
            [
                "--js-runtimes".to_owned(),
                format!("{}:{}", tool.binary_name(), path.display()),
                "--remote-components".to_owned(),
                "ejs:github".to_owned(),
            ],
        );
    }
    let spec = CommandSpec {
        program: yt_dlp.to_path_buf(),
        args: with_cookie_source(with_proxy_arg(args, safe_proxy), &staged_cookies)?,
        cwd: None,
        timeout,
        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
    };
    let output = run_command(&spec, cancel).map_err(|err| enrich_ytdlp_error(err, cookies))?;
    if output.stdout_truncated {
        return Err(EngineError::ParseError {
            context: "yt-dlp --dump-json output".to_owned(),
            detail: "output truncated".to_owned(),
        });
    }
    parse_probe_json(&output.stdout)
}

/// Runs `yt-dlp` to download `url` while emitting parsed [`ProgressEvent`] updates.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs keep the runner stateless and easy to test without a builder"
)]
pub fn grab_url<F>(
    yt_dlp: &Path,
    job_id: JobId,
    url: &Url,
    preset: Preset,
    output_dir: &Path,
    clip: Option<(u64, u64)>,
    deno_path: Option<&Path>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    mut on_progress: F,
) -> Result<CommandOutput, EngineError>
where
    F: FnMut(ProgressEvent),
{
    let spec = CommandSpec {
        program: yt_dlp.to_path_buf(),
        args: build_grab_args(url, preset, output_dir, clip, deno_path),
        cwd: None,
        timeout,
        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
    };

    run_command_streaming(&spec, cancel, |line| {
        if let Some(event) = parse_progress_line(job_id, line) {
            on_progress(event);
        }
    })
}

/// Runs `yt-dlp` to download `url`, prints the final filepath after post-processing,
/// and emits parsed [`ProgressEvent`] updates.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs keep the runner stateless and easy to test without a builder"
)]
pub fn grab_url_with_output<F>(
    yt_dlp: &Path,
    job_id: JobId,
    url: &Url,
    preset: Preset,
    output_dir: &Path,
    clip: Option<(u64, u64)>,
    deno_path: Option<&Path>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    on_progress: F,
) -> Result<GrabResult, EngineError>
where
    F: FnMut(ProgressEvent),
{
    grab_url_routed(
        yt_dlp,
        job_id,
        url,
        preset,
        output_dir,
        clip,
        deno_path,
        None,
        timeout,
        cancel,
        on_progress,
    )
}

/// Runs `yt-dlp` to download `url` with an optional `--proxy` route, prints the final filepath
/// after post-processing, and emits parsed [`ProgressEvent`] updates.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs keep the runner stateless and easy to test without a builder"
)]
pub fn grab_url_routed<F>(
    yt_dlp: &Path,
    job_id: JobId,
    url: &Url,
    preset: Preset,
    output_dir: &Path,
    clip: Option<(u64, u64)>,
    deno_path: Option<&Path>,
    proxy: Option<&str>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    on_progress: F,
) -> Result<GrabResult, EngineError>
where
    F: FnMut(ProgressEvent),
{
    grab_url_routed_with_js_runtime(
        yt_dlp,
        job_id,
        url,
        preset,
        output_dir,
        clip,
        deno_path.map(|path| (ToolKind::Deno, path)),
        None,
        proxy,
        timeout,
        cancel,
        on_progress,
    )
}

/// Runs `yt-dlp` to download `url` with an explicit JS runtime and optional `--proxy` route.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs keep the runner stateless and easy to test without a builder"
)]
pub fn grab_url_routed_with_js_runtime<F>(
    yt_dlp: &Path,
    job_id: JobId,
    url: &Url,
    preset: Preset,
    output_dir: &Path,
    clip: Option<(u64, u64)>,
    js_runtime: Option<(ToolKind, &Path)>,
    ffmpeg_path: Option<&Path>,
    proxy: Option<&str>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    mut on_progress: F,
) -> Result<GrabResult, EngineError>
where
    F: FnMut(ProgressEvent),
{
    let safe_proxy = validate_optional_proxy(proxy)?;
    let safe_ffmpeg = validate_optional_ffmpeg(ffmpeg_path)?;
    let mut args = with_ffmpeg_location(
        with_proxy_arg(
            build_grab_args_with_js_runtime(url, preset, output_dir, clip, js_runtime),
            safe_proxy,
        ),
        safe_ffmpeg,
    );
    let insert_at = args.len().saturating_sub(2);
    args.insert(insert_at, "--no-simulate".to_owned());
    args.insert(insert_at + 1, "--print".to_owned());
    args.insert(insert_at + 2, FILEPATH_PRINT_TEMPLATE.to_owned());

    let spec = CommandSpec {
        program: yt_dlp.to_path_buf(),
        args,
        cwd: None,
        timeout,
        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
    };

    let output = run_command_streaming(&spec, cancel, |line| {
        if let Some(event) = parse_progress_line(job_id, line) {
            on_progress(event);
        }
    })?;
    let file_path = parse_filepath_from_stdout(&output.stdout);
    Ok(GrabResult { output, file_path })
}

/// Runs `yt-dlp` to download `url` with explicit quality, output format, JS runtime,
/// `ffmpeg` location, and optional `--proxy` route.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs keep the runner stateless and easy to test without a builder"
)]
pub fn grab_url_full<F>(
    yt_dlp: &Path,
    job_id: JobId,
    url: &Url,
    preset: Preset,
    quality: Option<VideoQuality>,
    output_format: Option<OutputFormat>,
    output_dir: &Path,
    clip: Option<(u64, u64)>,
    js_runtime: Option<(ToolKind, &Path)>,
    ffmpeg_path: Option<&Path>,
    proxy: Option<&str>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    on_progress: F,
) -> Result<GrabResult, EngineError>
where
    F: FnMut(ProgressEvent),
{
    grab_url_with_cookies(
        yt_dlp,
        job_id,
        url,
        preset,
        quality,
        output_format,
        output_dir,
        clip,
        js_runtime,
        ffmpeg_path,
        proxy,
        BrowserCookies::None,
        timeout,
        cancel,
        on_progress,
    )
}

/// Runs `yt-dlp` to download `url` with explicit quality, output format, JS runtime,
/// `ffmpeg` location, optional `--proxy` route, and optional `--cookies-from-browser`.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs keep the runner stateless and easy to test without a builder"
)]
pub fn grab_url_with_cookies<F>(
    yt_dlp: &Path,
    job_id: JobId,
    url: &Url,
    preset: Preset,
    quality: Option<VideoQuality>,
    output_format: Option<OutputFormat>,
    output_dir: &Path,
    clip: Option<(u64, u64)>,
    js_runtime: Option<(ToolKind, &Path)>,
    ffmpeg_path: Option<&Path>,
    proxy: Option<&str>,
    cookies: BrowserCookies,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    on_progress: F,
) -> Result<GrabResult, EngineError>
where
    F: FnMut(ProgressEvent),
{
    let outcome = grab_url_single_pass(
        yt_dlp,
        job_id,
        url,
        preset,
        quality,
        output_format,
        output_dir,
        clip,
        js_runtime,
        ffmpeg_path,
        proxy,
        cookies,
        None,
        timeout,
        cancel,
        on_progress,
        |_| {},
    )?;
    Ok(outcome.grab)
}

/// Runs `yt-dlp` once to emit pre-download inline metadata via `on_meta`, stream progress
/// updates via `on_progress`, download media, and optionally parse a full [`MediaProbe`]
/// from a `.info.json` file written into `write_info_json_dir`.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs keep the runner stateless and easy to test without a builder"
)]
pub fn grab_url_single_pass<FP, FM>(
    yt_dlp: &Path,
    job_id: JobId,
    url: &Url,
    preset: Preset,
    quality: Option<VideoQuality>,
    output_format: Option<OutputFormat>,
    output_dir: &Path,
    clip: Option<(u64, u64)>,
    js_runtime: Option<(ToolKind, &Path)>,
    ffmpeg_path: Option<&Path>,
    proxy: Option<&str>,
    cookies: BrowserCookies,
    write_info_json_dir: Option<&Path>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    on_progress: FP,
    on_meta: FM,
) -> Result<SinglePassGrabOutcome, EngineError>
where
    FP: FnMut(ProgressEvent),
    FM: FnMut(InlineMediaMeta),
{
    grab_url_single_pass_with_cookie_source(
        yt_dlp,
        job_id,
        url,
        preset,
        quality,
        output_format,
        output_dir,
        clip,
        js_runtime,
        ffmpeg_path,
        proxy,
        &CookieSource::from_browser(cookies, None),
        write_info_json_dir,
        timeout,
        cancel,
        on_progress,
        on_meta,
    )
}

/// Runs `yt-dlp` once with a [`CookieSource`] (browser, profile, or `cookies.txt` file),
/// performing preflight cookie checks and classifying `yt-dlp` errors.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs keep the runner stateless and easy to test without a builder"
)]
pub fn grab_url_single_pass_with_cookie_source<FP, FM>(
    yt_dlp: &Path,
    job_id: JobId,
    url: &Url,
    preset: Preset,
    quality: Option<VideoQuality>,
    output_format: Option<OutputFormat>,
    output_dir: &Path,
    clip: Option<(u64, u64)>,
    js_runtime: Option<(ToolKind, &Path)>,
    ffmpeg_path: Option<&Path>,
    proxy: Option<&str>,
    cookies: &CookieSource,
    write_info_json_dir: Option<&Path>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    mut on_progress: FP,
    mut on_meta: FM,
) -> Result<SinglePassGrabOutcome, EngineError>
where
    FP: FnMut(ProgressEvent),
    FM: FnMut(InlineMediaMeta),
{
    preflight_cookie_source(cookies)?;
    let (staged_cookies, _staged_guard) = stage_cookie_source(cookies)?;
    let args = build_single_pass_grab_args_with_cookie_source(
        url,
        preset,
        quality,
        output_format,
        output_dir,
        clip,
        js_runtime,
        ffmpeg_path,
        proxy,
        &staged_cookies,
        write_info_json_dir,
    )?;

    let spec = CommandSpec {
        program: yt_dlp.to_path_buf(),
        args,
        cwd: None,
        timeout,
        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
    };

    let mut meta = None;
    let mut inline_chapters: Vec<Chapter> = Vec::new();
    let output = run_command_streaming(&spec, cancel, |line| {
        if let Some(event) = parse_progress_line(job_id, line) {
            on_progress(event);
        } else if let Some(parsed_meta) = parse_inline_meta_line(line) {
            meta = Some(parsed_meta.clone());
            on_meta(parsed_meta);
        } else if let Some(parsed_chapters) = parse_chapters_line(line) {
            inline_chapters = parsed_chapters;
        }
    })
    .map_err(|err| enrich_ytdlp_error(err, cookies))?;
    let file_path = parse_filepath_from_stdout(&output.stdout);
    let probe = write_info_json_dir.and_then(read_info_json_probe);
    let chapters = if inline_chapters.is_empty() {
        probe.as_ref().map_or_else(Vec::new, |p| p.chapters.clone())
    } else {
        inline_chapters
    };
    Ok(SinglePassGrabOutcome {
        grab: GrabResult { output, file_path },
        meta,
        chapters,
        probe,
    })
}

fn read_info_json_probe(info_dir: &Path) -> Option<MediaProbe> {
    let entries = std::fs::read_dir(info_dir).ok()?;
    let mut candidates: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(std::ffi::OsStr::to_str)
                    .is_some_and(|name| name.ends_with(".info.json"))
        })
        .collect();
    candidates.sort();
    for path in candidates {
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(probe) = parse_probe_json(&raw)
        {
            return Some(probe);
        }
    }
    None
}

/// Extracts the final downloaded filepath from `yt-dlp --print after_move:spool-filepath:%(filepath)j` stdout.
///
/// Prefers the exact `spool-filepath:` JSON-encoded sentinel so filenames starting with `[` or
/// containing spaces/brackets round-trip losslessly, falling back to plain lines when absent.
#[must_use]
pub fn parse_filepath_from_stdout(stdout: &str) -> Option<PathBuf> {
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if let Some(json_str) = trimmed.strip_prefix(FILEPATH_PREFIX)
            && let Ok(path) = serde_json::from_str::<String>(json_str.trim())
            && !path.is_empty()
        {
            return Some(PathBuf::from(path));
        }
    }
    stdout
        .lines()
        .map(str::trim)
        .rfind(|line| {
            !line.is_empty()
                && !line.starts_with(PROGRESS_PREFIX)
                && !line.starts_with(META_PREFIX)
                && !line.starts_with(CHAPTERS_PREFIX)
                && !line.starts_with('[')
        })
        .map(PathBuf::from)
}

/// Runs `yt-dlp` to download subtitles for `url` into `work_dir` and returns the subtitle text.
pub fn fetch_subtitles(
    yt_dlp_path: &Path,
    url: &Url,
    language: &str,
    work_dir: &Path,
    deno_path: Option<&Path>,
    cancel: Option<&AtomicBool>,
) -> Result<FetchedSubtitles, EngineError> {
    fetch_subtitles_with_js_runtime(
        yt_dlp_path,
        url,
        language,
        work_dir,
        deno_path.map(|path| (ToolKind::Deno, path)),
        cancel,
    )
}

/// Runs `yt-dlp` to download subtitles for `url` using an explicit JS runtime.
pub fn fetch_subtitles_with_js_runtime(
    yt_dlp_path: &Path,
    url: &Url,
    language: &str,
    work_dir: &Path,
    js_runtime: Option<(ToolKind, &Path)>,
    cancel: Option<&AtomicBool>,
) -> Result<FetchedSubtitles, EngineError> {
    fetch_subtitles_with_cookies(
        yt_dlp_path,
        url,
        language,
        work_dir,
        js_runtime,
        BrowserCookies::None,
        cancel,
    )
}

/// Picks the best exact subtitle language tag from `available` matching `requested`.
///
/// Priority order:
/// 1. Exact case-insensitive match (e.g. `"en"` -> `"en"` or `"EN"`)
/// 2. `{lang}-orig` then `{lang}_orig`
/// 3. `{lang}-US` (case-insensitive)
/// 4. `{lang}-GB` (case-insensitive)
/// 5. First `{lang}-*` or `{lang}_*` variant (ignoring tags where `lang` is not the prefix,
///    such as `"ab-en"` or `"eng"`).
#[must_use]
pub fn pick_matching_subtitle_lang(requested: &str, available: &[String]) -> Option<String> {
    let req = requested.trim();
    if req.is_empty() {
        return None;
    }

    let mut best: Option<(u8, &str)> = None;
    for raw_tag in available {
        let tag = raw_tag.trim();
        if tag.is_empty() {
            continue;
        }
        let rank = if tag.eq_ignore_ascii_case(req) {
            0
        } else if let Some(rest) = strip_ascii_prefix_ignore_case(tag, req) {
            if let Some(sub) = rest.strip_prefix('-') {
                if sub.is_empty() {
                    continue;
                }
                if sub.eq_ignore_ascii_case("orig") {
                    1
                } else if sub.eq_ignore_ascii_case("us") {
                    3
                } else if sub.eq_ignore_ascii_case("gb") {
                    4
                } else {
                    5
                }
            } else if let Some(sub) = rest.strip_prefix('_') {
                if sub.is_empty() {
                    continue;
                }
                if sub.eq_ignore_ascii_case("orig") {
                    2
                } else {
                    5
                }
            } else {
                continue;
            }
        } else {
            continue;
        };

        if best.is_none_or(|(best_rank, _)| rank < best_rank) {
            best = Some((rank, tag));
            if rank == 0 {
                break;
            }
        }
    }

    best.map(|(_, tag)| tag.to_owned())
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

fn is_bare_subtitle_lang(lang: &str) -> bool {
    !lang.is_empty() && !lang.contains([',', '-', '_', '.'])
}

/// Runs `yt-dlp` to download subtitles for `url` using an explicit JS runtime and optional
/// `--cookies-from-browser`.
///
/// When an exact bare base code (such as `"en"`) produces no subtitle file, probes available
/// subtitle tags and retries once with the best exact matching regional variant (such as `"en-US"`).
pub fn fetch_subtitles_with_cookies(
    yt_dlp_path: &Path,
    url: &Url,
    language: &str,
    work_dir: &Path,
    js_runtime: Option<(ToolKind, &Path)>,
    cookies: BrowserCookies,
    cancel: Option<&AtomicBool>,
) -> Result<FetchedSubtitles, EngineError> {
    fetch_subtitles_with_cookie_source(
        yt_dlp_path,
        url,
        language,
        work_dir,
        js_runtime,
        &CookieSource::from_browser(cookies, None),
        cancel,
    )
}

/// Runs `yt-dlp` to download subtitles for `url` using an explicit JS runtime and [`CookieSource`].
///
/// Performs preflight cookie checks, classifies `yt-dlp` errors, and retries once with the best
/// regional variant when a bare base code (such as `"en"`) produces no subtitle file.
pub fn fetch_subtitles_with_cookie_source(
    yt_dlp_path: &Path,
    url: &Url,
    language: &str,
    work_dir: &Path,
    js_runtime: Option<(ToolKind, &Path)>,
    cookies: &CookieSource,
    cancel: Option<&AtomicBool>,
) -> Result<FetchedSubtitles, EngineError> {
    let valid_lang = spool_core::validate_sub_langs(language)?;
    preflight_cookie_source(cookies)?;
    let output_template = work_dir.join("%(id)s.%(ext)s");
    let run_sub_fetch = |sub_lang: &str| -> Result<(), EngineError> {
        let (staged_cookies, _staged_guard) = stage_cookie_source(cookies)?;
        let args = with_cookie_source(
            build_subtitle_args_with_js_runtime(url, sub_lang, &output_template, js_runtime),
            &staged_cookies,
        )?;
        let spec = CommandSpec {
            program: yt_dlp_path.to_path_buf(),
            args,
            cwd: None,
            timeout: SUBTITLE_TIMEOUT,
            max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
            max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
        };
        let _: CommandOutput =
            run_command(&spec, cancel).map_err(|err| enrich_ytdlp_error(err, cookies))?;
        Ok(())
    };

    run_sub_fetch(valid_lang)?;

    let mut chosen_lang = valid_lang.to_owned();
    let mut found_path = find_subtitle_file(work_dir, valid_lang)?;

    if found_path.is_none() && is_bare_subtitle_lang(valid_lang) {
        let probe_result = probe_url_with_cookie_source_and_js_runtime(
            yt_dlp_path,
            url,
            None,
            js_runtime,
            cookies,
            SUBTITLE_TIMEOUT,
            cancel,
        );
        match probe_result {
            Ok(probe) => {
                if let Some(matched) =
                    pick_matching_subtitle_lang(valid_lang, &probe.subtitle_languages)
                    && matched != valid_lang
                    && let Ok(safe_matched) = spool_core::validate_sub_langs(&matched)
                {
                    run_sub_fetch(safe_matched)?;
                    chosen_lang = safe_matched.to_owned();
                    found_path = find_subtitle_file(work_dir, safe_matched)?;
                }
            }
            Err(err @ EngineError::Cancelled { .. }) => return Err(err),
            Err(_) => {}
        }
    }

    let path = found_path.ok_or_else(|| EngineError::ParseError {
        context: "subtitles".to_owned(),
        detail: "no subtitles available for requested language".to_owned(),
    })?;

    let raw = std::fs::read_to_string(&path).map_err(|err| EngineError::Io {
        context: format!("reading subtitle file '{}'", path.display()),
        detail: err.to_string(),
    })?;

    let detected_lang = extract_subtitle_language(&path).unwrap_or(chosen_lang);

    Ok(FetchedSubtitles {
        language: detected_lang,
        raw,
        path,
    })
}

/// Downloads a thumbnail image over HTTP(S) to `dest_path` using an atomic sibling rename.
#[expect(
    clippy::disallowed_methods,
    reason = "home(thumb-cache): atomic thumbnail cache write"
)]
pub fn fetch_thumbnail(thumbnail_url: &str, dest_path: &Path) -> Result<PathBuf, EngineError> {
    let url = spool_core::validate_media_url(thumbnail_url)?;

    if let Some(parent) = dest_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| EngineError::Io {
            context: format!("creating thumbnail directory '{}'", parent.display()),
            detail: err.to_string(),
        })?;
    }

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = dest_path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .map_or_else(
            || format!("thumb.tmp.{}.{seq}", std::process::id()),
            |name| format!("{name}.tmp.{}.{seq}", std::process::id()),
        );
    let tmp_path = dest_path.with_file_name(tmp_name);

    let spec = CommandSpec {
        program: PathBuf::from("curl"),
        args: vec![
            "-fsSL".to_owned(),
            "--proto".to_owned(),
            "=http,https".to_owned(),
            "--proto-redir".to_owned(),
            "=http,https".to_owned(),
            "--max-time".to_owned(),
            "15".to_owned(),
            "--max-filesize".to_owned(),
            THUMBNAIL_MAX_BYTES.to_owned(),
            "-o".to_owned(),
            tmp_path.display().to_string(),
            "--".to_owned(),
            url.as_str().to_owned(),
        ],
        cwd: None,
        timeout: THUMBNAIL_TIMEOUT,
        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
    };

    if let Err(err) = run_command(&spec, None) {
        drop(std::fs::remove_file(&tmp_path));
        return Err(err);
    }

    let size_bytes = match std::fs::metadata(&tmp_path) {
        Ok(meta) => meta.len(),
        Err(err) => {
            drop(std::fs::remove_file(&tmp_path));
            return Err(EngineError::Io {
                context: format!("inspecting thumbnail '{}'", tmp_path.display()),
                detail: err.to_string(),
            });
        }
    };
    if size_bytes > THUMBNAIL_MAX_BYTES_U64 {
        drop(std::fs::remove_file(&tmp_path));
        return Err(EngineError::Io {
            context: format!("validating thumbnail '{}'", tmp_path.display()),
            detail: format!(
                "thumbnail size {size_bytes} bytes exceeds {THUMBNAIL_MAX_BYTES_U64} byte limit"
            ),
        });
    }

    if let Err(err) = std::fs::rename(&tmp_path, dest_path) {
        drop(std::fs::remove_file(&tmp_path));
        return Err(EngineError::Io {
            context: format!(
                "moving thumbnail '{}' to '{}'",
                tmp_path.display(),
                dest_path.display()
            ),
            detail: err.to_string(),
        });
    }

    Ok(dest_path.to_path_buf())
}

fn find_subtitle_file(
    work_dir: &Path,
    preferred_lang: &str,
) -> Result<Option<PathBuf>, EngineError> {
    let entries = std::fs::read_dir(work_dir).map_err(|err| EngineError::Io {
        context: format!("reading subtitle directory '{}'", work_dir.display()),
        detail: err.to_string(),
    })?;

    let mut vtt_files = Vec::new();
    let mut srt_files = Vec::new();

    for entry in entries {
        let entry = entry.map_err(|err| EngineError::Io {
            context: format!("iterating subtitle directory '{}'", work_dir.display()),
            detail: err.to_string(),
        })?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        match path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("vtt") => vtt_files.push(path),
            Some("srt") => srt_files.push(path),
            _ => {}
        }
    }

    vtt_files.sort();
    srt_files.sort();

    let preferred = preferred_lang.trim();
    let pick_by = |files: &[PathBuf], matcher: &dyn Fn(&str) -> bool| -> Option<PathBuf> {
        files
            .iter()
            .find(|p| extract_subtitle_language(p).is_some_and(|lang| matcher(&lang)))
            .cloned()
    };

    if !preferred.is_empty() {
        let exact = |lang: &str| lang == preferred;
        let ci = |lang: &str| lang.eq_ignore_ascii_case(preferred);
        if let Some(found) = pick_by(&vtt_files, &exact)
            .or_else(|| pick_by(&vtt_files, &ci))
            .or_else(|| pick_by(&srt_files, &exact))
            .or_else(|| pick_by(&srt_files, &ci))
        {
            return Ok(Some(found));
        }
    }

    Ok(vtt_files
        .into_iter()
        .next()
        .or_else(|| srt_files.into_iter().next()))
}

fn extract_subtitle_language(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let (_, lang) = stem.rsplit_once('.')?;
    let trimmed = lang.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn str_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn json_u64(value: &Value) -> Option<u64> {
    if let Some(v) = value.as_u64() {
        return Some(v);
    }
    let f = value.as_f64()?;
    f64_to_u64(f)
}

fn parse_optional_u64(raw: &str) -> Option<u64> {
    if raw.is_empty() || raw.eq_ignore_ascii_case("na") || raw.eq_ignore_ascii_case("none") {
        return None;
    }
    if let Ok(v) = raw.parse::<u64>() {
        return Some(v);
    }
    let f = raw.parse::<f64>().ok()?;
    f64_to_u64(f)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "guarded by is_finite() and >= 0.0 and < u64::MAX as f64"
)]
fn f64_to_u64(value: f64) -> Option<u64> {
    if !value.is_finite() || value < 0.0 || value > 1.844_674_407_370_955e19 {
        return None;
    }
    Some(value as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_probe_json_with_chapters_formats_and_sorted_subtitles() {
        let raw = r#"{
            "id": "abc123",
            "webpage_url": "https://example.com/watch?v=abc123",
            "title": "Sample Talk",
            "uploader": "Jane Doe",
            "duration": 185.7,
            "thumbnail": "https://example.com/thumb.jpg",
            "chapters": [
                { "title": "Intro", "start_time": 0, "end_time": 30 },
                { "title": "Demo", "start_time": 30.2, "end_time": 185.0 }
            ],
            "formats": [
                { "format_id": "22", "ext": "mp4", "width": 1280, "height": 720, "vcodec": "avc1", "acodec": "mp4a", "filesize": 1024 },
                { "format_id": "140", "ext": "m4a", "resolution": "audio only", "vcodec": "none", "acodec": "mp4a", "filesize_approx": 512 }
            ],
            "subtitles": { "es": [], "en": [] },
            "automatic_captions": { "en": [], "fr": [] }
        }"#;

        let probe = parse_probe_json(raw).expect("valid probe json");
        assert_eq!(probe.id.as_deref(), Some("abc123"));
        assert_eq!(probe.url, "https://example.com/watch?v=abc123");
        assert_eq!(probe.title, "Sample Talk");
        assert_eq!(probe.uploader.as_deref(), Some("Jane Doe"));
        assert_eq!(probe.duration_seconds, Some(185));
        assert_eq!(probe.chapters.len(), 2);
        assert_eq!(probe.chapters[1].start_seconds, 30);
        assert_eq!(probe.formats.len(), 2);
        assert_eq!(probe.formats[0].resolution.as_deref(), Some("1280x720"));
        assert_eq!(probe.formats[1].filesize_bytes, Some(512));
        assert_eq!(probe.subtitle_languages, vec!["en", "es", "fr"]);
    }

    #[test]
    fn parses_progress_lines_with_numbers_estimates_and_na() {
        let job_id = JobId::new();

        let exact = parse_progress_line(job_id, "spool-progress:downloading|512|1024|NA|256.5|2.0")
            .expect("should parse exact progress");
        assert_eq!(exact.state, JobState::Downloading);
        assert_eq!(exact.bytes_downloaded, 512);
        assert_eq!(exact.total_bytes, Some(1024));
        assert_eq!(exact.percent, Some(50));
        assert_eq!(exact.speed_bytes_per_sec, Some(256));
        assert_eq!(exact.eta_seconds, Some(2));

        let estimate = parse_progress_line(job_id, "spool-progress:downloading|250|NA|1000|NA|NA")
            .expect("should parse estimate progress");
        assert_eq!(estimate.total_bytes, Some(1000));
        assert_eq!(estimate.percent, Some(25));
        assert_eq!(estimate.speed_bytes_per_sec, None);
        assert_eq!(estimate.eta_seconds, None);

        let finished = parse_progress_line(job_id, "spool-progress:finished|1024|1024|NA|NA|NA")
            .expect("should parse finished progress");
        assert_eq!(finished.state, JobState::PostProcessing);
        assert_eq!(finished.percent, Some(100));
        assert_eq!(finished.message.as_deref(), Some("Merging & finalising..."));

        assert!(parse_progress_line(job_id, "[download] unrelated log line").is_none());
    }

    #[test]
    fn build_args_always_place_double_dash_before_url() {
        let url = Url::parse("https://example.com/watch?v=1").unwrap();

        let probe_args = build_probe_args(&url);
        assert!(probe_args.contains(&"--no-playlist".to_owned()));
        let probe_len = probe_args.len();
        assert_eq!(probe_args[probe_len - 2], "--");
        assert_eq!(probe_args[probe_len - 1], url.as_str());

        let grab_args = build_grab_args(
            &url,
            Preset::Video1080p,
            Path::new("/tmp/out"),
            Some((10, 30)),
            Some(Path::new("/opt/homebrew/bin/deno")),
        );
        assert!(grab_args.contains(&"--no-playlist".to_owned()));
        assert!(grab_args.contains(&"--newline".to_owned()));
        assert!(grab_args.contains(&"--download-sections".to_owned()));
        assert!(grab_args.contains(&"*10-30".to_owned()));
        assert!(grab_args.contains(&"deno:/opt/homebrew/bin/deno".to_owned()));
        let grab_len = grab_args.len();
        assert_eq!(grab_args[grab_len - 2], "--");
        assert_eq!(grab_args[grab_len - 1], url.as_str());
    }

    #[test]
    fn build_subtitle_args_sets_expected_flags_and_double_dash() {
        let url = Url::parse("https://example.com/watch?v=sub1").unwrap();
        let template = Path::new("/tmp/work/%(id)s.%(ext)s");
        let deno = Path::new("/opt/homebrew/bin/deno");

        let args = build_subtitle_args(&url, "en", template, Some(deno));
        assert_eq!(
            args,
            vec![
                "--skip-download",
                "--write-sub",
                "--write-auto-sub",
                "--sub-langs",
                "en",
                "--sub-format",
                "vtt/srt/best",
                "--no-playlist",
                "--no-warnings",
                "--js-runtimes",
                "deno:/opt/homebrew/bin/deno",
                "--remote-components",
                "ejs:github",
                "-o",
                "/tmp/work/%(id)s.%(ext)s",
                "--",
                "https://example.com/watch?v=sub1",
            ]
        );

        let args_no_deno = build_subtitle_args(&url, "fr", template, None);
        assert!(!args_no_deno.contains(&"--js-runtimes".to_owned()));

        let bun = Path::new("/Users/test/.bun/bin/bun");
        let grab_bun = build_grab_args_with_js_runtime(
            &url,
            Preset::Best,
            Path::new("/tmp/out"),
            None,
            Some((ToolKind::Bun, bun)),
        );
        assert!(grab_bun.contains(&"bun:/Users/test/.bun/bin/bun".to_owned()));

        let sub_node = build_subtitle_args_with_js_runtime(
            &url,
            "en",
            template,
            Some((ToolKind::Node, Path::new("/opt/homebrew/bin/node"))),
        );
        assert!(sub_node.contains(&"node:/opt/homebrew/bin/node".to_owned()));
    }

    #[test]
    fn parse_filepath_from_stdout_prefers_json_sentinel_with_brackets_and_spaces() {
        let stdout = "\
[youtube] Extracting URL: https://example.com/watch?v=1
spool-progress:finished|1024|1024|NA|NA|NA
spool-filepath:\"/tmp/out/[2026] Sample Video (HD).mp4\"
";
        assert_eq!(
            parse_filepath_from_stdout(stdout),
            Some(PathBuf::from("/tmp/out/[2026] Sample Video (HD).mp4"))
        );

        let fallback = "\
[youtube] Extracting URL: https://example.com/watch?v=1
spool-progress:downloading|512|1024|NA|100|5
spool-progress:finished|1024|1024|NA|NA|NA
/tmp/out/Sample Video.mp4
";
        assert_eq!(
            parse_filepath_from_stdout(fallback),
            Some(PathBuf::from("/tmp/out/Sample Video.mp4"))
        );
        assert_eq!(parse_filepath_from_stdout("[download] done\n"), None);
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates a fake yt-dlp script inside a TempDir"
    )]
    fn fetch_subtitles_reads_vtt_and_extracts_language() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let script_path = dir.path().join("fake-yt-dlp.sh");
        let work_dir = dir.path().join("work");
        std::fs::create_dir_all(&work_dir).unwrap();

        let sub_path = work_dir.join("abc123.en.vtt");
        let body = format!(
            "#!/bin/sh\ncat <<'EOF' > '{}'\nWEBVTT\n\n00:00:00.000 --> 00:00:02.000\nHello world\nEOF\n",
            sub_path.display()
        );
        std::fs::write(&script_path, body).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        let url = Url::parse("https://example.com/watch?v=abc123").unwrap();
        let fetched = fetch_subtitles(&script_path, &url, "en", &work_dir, None, None)
            .expect("should fetch subtitles");

        assert_eq!(fetched.language, "en");
        assert_eq!(fetched.path, sub_path);
        assert!(fetched.raw.contains("Hello world"));
    }

    #[test]
    fn pick_matching_subtitle_lang_follows_priority_and_prefix_rules() {
        let s = |v: &str| v.to_owned();

        assert_eq!(
            pick_matching_subtitle_lang("en", &[s("en-US"), s("fr"), s("en")]),
            Some(s("en"))
        );
        assert_eq!(
            pick_matching_subtitle_lang("en", &[s("en-US"), s("EN")]),
            Some(s("EN"))
        );
        assert_eq!(
            pick_matching_subtitle_lang("en", &[s("en-US"), s("en-orig")]),
            Some(s("en-orig"))
        );
        assert_eq!(
            pick_matching_subtitle_lang("en", &[s("en_orig"), s("en-orig")]),
            Some(s("en-orig"))
        );
        assert_eq!(
            pick_matching_subtitle_lang("en", &[s("en-GB"), s("en_orig")]),
            Some(s("en_orig"))
        );
        assert_eq!(
            pick_matching_subtitle_lang("en", &[s("en-GB"), s("en-US")]),
            Some(s("en-US"))
        );
        assert_eq!(
            pick_matching_subtitle_lang("en", &[s("en-AU"), s("en-GB")]),
            Some(s("en-GB"))
        );
        assert_eq!(
            pick_matching_subtitle_lang("en", &[s("en-AU"), s("en-CA")]),
            Some(s("en-AU"))
        );
        assert_eq!(
            pick_matching_subtitle_lang("en", &[s("ab-en"), s("eng"), s("en-"), s("fr")]),
            None
        );
        assert_eq!(pick_matching_subtitle_lang("  ", &[s("en")]), None);
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates a fake yt-dlp script inside a TempDir"
    )]
    fn fetch_subtitles_retries_with_regional_variant_when_exact_bare_code_misses() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let script_path = dir.path().join("fake-yt-dlp-regional.sh");
        let work_dir = dir.path().join("work");
        let log_path = dir.path().join("calls.log");
        std::fs::create_dir_all(&work_dir).unwrap();

        let sub_path = work_dir.join("8oxekrSRzWc.en-US.vtt");
        let body = format!(
            "#!/bin/sh
echo \"$*\" >> '{log}'
case \"$*\" in
  *--dump-json*)
    printf '{{\"id\":\"8oxekrSRzWc\",\"webpage_url\":\"https://example.com/watch?v=8oxekrSRzWc\",\"title\":\"Regional\",\"subtitles\":{{\"en-US\":[],\"es\":[]}}}}\\n'
    exit 0
    ;;
  *\"--sub-langs en-US\"*)
    cat <<'EOF' > '{sub}'
WEBVTT

00:00:00.000 --> 00:00:02.000
Hello regional world
EOF
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
",
            log = log_path.display(),
            sub = sub_path.display()
        );
        std::fs::write(&script_path, body).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        let url = Url::parse("https://example.com/watch?v=8oxekrSRzWc").unwrap();
        let fetched = fetch_subtitles_with_cookies(
            &script_path,
            &url,
            "en",
            &work_dir,
            Some((ToolKind::Deno, Path::new("/opt/homebrew/bin/deno"))),
            BrowserCookies::None,
            None,
        )
        .expect("should fall back to en-US");

        assert_eq!(fetched.language, "en-US");
        assert_eq!(fetched.path, sub_path);
        assert!(fetched.raw.contains("Hello regional world"));

        let calls = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = calls.lines().collect();
        assert_eq!(lines.len(), 3, "expected exact fetch, probe, retry fetch");
        assert!(lines[0].contains("--sub-langs en "));
        assert!(lines[1].contains("--dump-json"));
        assert!(lines[1].contains("--js-runtimes deno:/opt/homebrew/bin/deno"));
        assert!(lines[2].contains("--sub-langs en-US"));
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates a fake yt-dlp script inside a TempDir"
    )]
    fn find_subtitle_file_prefers_requested_language_tag() {
        let dir = TempDir::new().unwrap();
        let es_vtt = dir.path().join("vid.es.vtt");
        let en_srt = dir.path().join("vid.en.srt");
        let en_us_vtt = dir.path().join("vid.en-US.vtt");
        std::fs::write(&es_vtt, "WEBVTT\n").unwrap();
        std::fs::write(&en_srt, "1\n").unwrap();
        std::fs::write(&en_us_vtt, "WEBVTT\n").unwrap();

        assert_eq!(find_subtitle_file(dir.path(), "en").unwrap(), Some(en_srt));
        assert_eq!(
            find_subtitle_file(dir.path(), "en-US").unwrap(),
            Some(en_us_vtt.clone())
        );
        assert_eq!(
            find_subtitle_file(dir.path(), "fr").unwrap(),
            Some(en_us_vtt)
        );
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates a fake yt-dlp script inside a TempDir"
    )]
    fn fetch_subtitles_errors_when_no_file_written() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let script_path = dir.path().join("fake-yt-dlp-empty.sh");
        let work_dir = dir.path().join("work");
        std::fs::create_dir_all(&work_dir).unwrap();

        std::fs::write(&script_path, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        let url = Url::parse("https://example.com/watch?v=missing").unwrap();
        let err = fetch_subtitles(&script_path, &url, "en", &work_dir, None, None)
            .expect_err("should fail when no subtitle file is produced");
        assert!(matches!(
            err,
            EngineError::ParseError { detail, .. }
            if detail == "no subtitles available for requested language"
        ));
    }

    #[cfg(unix)]
    use tempfile::TempDir;

    #[test]
    fn with_proxy_arg_inserts_before_double_dash() {
        let url = Url::parse("https://example.com/watch?v=1").unwrap();
        let base = build_probe_args(&url);
        assert_eq!(with_proxy_arg(base.clone(), None), base);
        assert_eq!(with_proxy_arg(base.clone(), Some("   ")), base);

        let routed = with_proxy_arg(base, Some("socks5h://127.0.0.1:1080"));
        let len = routed.len();
        assert_eq!(routed[len - 4], "--proxy");
        assert_eq!(routed[len - 3], "socks5h://127.0.0.1:1080");
        assert_eq!(routed[len - 2], "--");
        assert_eq!(routed[len - 1], url.as_str());
    }

    #[test]
    fn with_cookies_from_browser_inserts_before_double_dash() {
        let url = Url::parse("https://example.com/watch?v=1").unwrap();
        let base = build_probe_args(&url);
        assert_eq!(
            with_cookies_from_browser(base.clone(), BrowserCookies::None),
            base
        );

        let with_cookies = with_cookies_from_browser(base, BrowserCookies::Brave);
        let len = with_cookies.len();
        assert_eq!(with_cookies[len - 4], "--cookies-from-browser");
        assert_eq!(with_cookies[len - 3], "brave");
        assert_eq!(with_cookies[len - 2], "--");
        assert_eq!(with_cookies[len - 1], url.as_str());
    }

    #[test]
    fn with_cookie_source_handles_none_browser_profile_file_and_rejects_injection() {
        let url = Url::parse("https://example.com/watch?v=1").unwrap();
        let base = build_probe_args(&url);

        let none = with_cookie_source(base.clone(), &CookieSource::None).expect("none source");
        let len = none.len();
        assert_eq!(none[len - 4], "--no-cookies");
        assert_eq!(none[len - 3], "--no-cookies-from-browser");
        assert_eq!(none[len - 2], "--");
        assert_eq!(none[len - 1], url.as_str());
        assert!(none.contains(&"--no-warnings".to_owned()));

        let browser_none = with_cookie_source(
            base.clone(),
            &CookieSource::Browser {
                browser: BrowserCookies::None,
                profile: None,
            },
        )
        .expect("browser none");
        assert_eq!(browser_none, none);

        let browser_only = with_cookie_source(
            base.clone(),
            &CookieSource::from_browser(BrowserCookies::Firefox, None),
        )
        .expect("browser without profile");
        let len = browser_only.len();
        assert_eq!(browser_only[len - 5], "--no-cookies");
        assert_eq!(browser_only[len - 4], "--cookies-from-browser");
        assert_eq!(browser_only[len - 3], "firefox");
        assert_eq!(browser_only[len - 2], "--");
        assert_eq!(browser_only[len - 1], url.as_str());
        assert!(browser_only.contains(&"--no-warnings".to_owned()));

        let safari = with_cookie_source(
            base.clone(),
            &CookieSource::from_browser(BrowserCookies::Safari, None),
        )
        .expect("safari source");
        assert!(safari.contains(&"--no-warnings".to_owned()));
        assert!(safari.contains(&"--no-cookies".to_owned()));

        for chromium in [
            BrowserCookies::Chrome,
            BrowserCookies::Brave,
            BrowserCookies::Edge,
        ] {
            let browser_profile = with_cookie_source(
                base.clone(),
                &CookieSource::from_browser(chromium, Some("Profile 1".to_owned())),
            )
            .expect("chromium browser with profile");
            let len = browser_profile.len();
            assert_eq!(browser_profile[len - 5], "--no-cookies");
            assert_eq!(browser_profile[len - 4], "--cookies-from-browser");
            assert_eq!(
                browser_profile[len - 3],
                format!("{}:Profile 1", chromium.ytdlp_arg().unwrap())
            );
            assert_eq!(browser_profile[len - 2], "--");
            assert_eq!(browser_profile[len - 1], url.as_str());
            assert!(
                !browser_profile.contains(&"--no-warnings".to_owned()),
                "{chromium:?} must keep warnings enabled for Keychain diagnostics"
            );
        }

        let file_source = with_cookie_source(
            base.clone(),
            &CookieSource::from_file("/tmp/spool/cookies.txt"),
        )
        .expect("file source");
        let len = file_source.len();
        assert_eq!(file_source[len - 5], "--no-cookies-from-browser");
        assert_eq!(file_source[len - 4], "--cookies");
        assert_eq!(file_source[len - 3], "/tmp/spool/cookies.txt");
        assert_eq!(file_source[len - 2], "--");
        assert_eq!(file_source[len - 1], url.as_str());
        assert!(file_source.contains(&"--no-warnings".to_owned()));

        let bad_profile = with_cookie_source(
            base.clone(),
            &CookieSource::from_browser(BrowserCookies::Chrome, Some("../evil".to_owned())),
        )
        .expect_err("profile traversal must fail");
        assert!(matches!(bad_profile, EngineError::InvalidUrl(_)));

        let bad_profile_colon = with_cookie_source(
            base.clone(),
            &CookieSource::from_browser(BrowserCookies::Chrome, Some("a:b".to_owned())),
        )
        .expect_err("profile colon must fail");
        assert!(matches!(bad_profile_colon, EngineError::InvalidUrl(_)));

        let bad_file = with_cookie_source(base, &CookieSource::from_file("--exec"))
            .expect_err("flag-like cookie file must fail");
        assert!(matches!(bad_file, EngineError::InvalidArgument(_)));
    }

    #[test]
    fn with_ffmpeg_location_inserts_before_double_dash() {
        let url = Url::parse("https://example.com/watch?v=1").unwrap();
        let base = build_grab_args(&url, Preset::Best, Path::new("/tmp/out"), None, None);
        assert_eq!(with_ffmpeg_location(base.clone(), None), base);
        assert_eq!(
            with_ffmpeg_location(base.clone(), Some(Path::new(""))),
            base
        );

        let with_ff = with_ffmpeg_location(base, Some(Path::new("/opt/homebrew/bin/ffmpeg")));
        let len = with_ff.len();
        assert_eq!(with_ff[len - 4], "--ffmpeg-location");
        assert_eq!(with_ff[len - 3], "/opt/homebrew/bin/ffmpeg");
        assert_eq!(with_ff[len - 2], "--");
        assert_eq!(with_ff[len - 1], url.as_str());
    }

    #[test]
    fn build_playlist_args_sets_flat_playlist_limit_and_optional_proxy() {
        let url = Url::parse("https://example.com/@chan/videos").unwrap();
        let args = build_playlist_args(&url, 15, Some("http://127.0.0.1:8080"));
        assert_eq!(
            args,
            vec![
                "--flat-playlist",
                "--dump-json",
                "--no-warnings",
                "--playlist-end",
                "15",
                "--proxy",
                "http://127.0.0.1:8080",
                "--",
                "https://example.com/@chan/videos",
            ]
        );
    }

    #[test]
    fn parse_playlist_ndjson_handles_blank_lines_and_fallbacks() {
        let raw = r#"
{"id":"a1","webpage_url":"https://example.com/watch?v=a1","title":"First"}

{"id":"b2","url":"https://example.com/watch?v=b2"}
not json at all
{"title":"missing url"}
"#;
        let entries = parse_playlist_ndjson(raw);
        assert_eq!(
            entries,
            vec![
                PlaylistEntry {
                    id: "a1".to_owned(),
                    url: "https://example.com/watch?v=a1".to_owned(),
                    title: "First".to_owned(),
                },
                PlaylistEntry {
                    id: "b2".to_owned(),
                    url: "https://example.com/watch?v=b2".to_owned(),
                    title: "b2".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn build_format_args_handles_quality_and_output_format() {
        assert_eq!(
            build_format_args(
                Preset::Best,
                Some(VideoQuality::Fhd1080p),
                Some(OutputFormat::Mp4)
            ),
            vec![
                "-f",
                "bv*[height<=1080][ext=mp4]+ba[ext=m4a]/bv*[height<=1080]+ba/b[height<=1080]/b",
                "--merge-output-format",
                "mp4",
            ]
        );

        assert_eq!(
            build_format_args(
                Preset::Best,
                Some(VideoQuality::Hd720p),
                Some(OutputFormat::Mkv)
            ),
            vec![
                "-f",
                "bv*[height<=720]+ba/b[height<=720]/b",
                "--merge-output-format",
                "mkv",
            ]
        );

        assert_eq!(
            build_format_args(Preset::Best, None, Some(OutputFormat::Mp3)),
            vec![
                "-f",
                "bestaudio/best",
                "-x",
                "--audio-format",
                "mp3",
                "--audio-quality",
                "0",
            ]
        );

        assert_eq!(
            build_format_args(
                Preset::Best,
                Some(VideoQuality::Uhd4k),
                Some(OutputFormat::Auto)
            ),
            vec!["-f", "bv*[height<=2160]+ba/b[height<=2160]/b"]
        );

        assert_eq!(
            build_format_args(
                Preset::SubsOnly,
                Some(VideoQuality::Fhd1080p),
                Some(OutputFormat::Mp4)
            ),
            vec![
                "--skip-download",
                "--write-sub",
                "--write-auto-sub",
                "--sub-format",
                "vtt/srt/best",
            ]
        );

        assert_eq!(
            build_format_args(Preset::Audio, None, None),
            vec!["-f", "bestaudio/best", "-x", "--audio-format", "mp3",]
        );
    }

    #[test]
    fn build_grab_args_full_places_double_dash_before_url() {
        let url = Url::parse("https://example.com/watch?v=full").unwrap();
        let args = build_grab_args_full(
            &url,
            Preset::Best,
            Some(VideoQuality::Fhd1080p),
            Some(OutputFormat::Mp4),
            Path::new("/tmp/out"),
            Some((5, 20)),
            Some((ToolKind::Deno, Path::new("/opt/homebrew/bin/deno"))),
            Some(Path::new("/opt/homebrew/bin/ffmpeg")),
            Some("http://127.0.0.1:8080"),
        );
        assert!(args.contains(&"--no-warnings".to_owned()));
        assert!(args.windows(2).any(|w| w == ["-N", "4"]));
        assert!(args.windows(2).any(|w| w == ["--buffer-size", "16K"]));
        assert!(args.contains(&"--progress".to_owned()));
        assert!(args.contains(&"--continue".to_owned()));
        assert!(args.contains(&"--progress-delta".to_owned()));
        assert!(args.contains(&"0.2".to_owned()));
        assert!(args.contains(&"--merge-output-format".to_owned()));
        assert!(args.contains(&"mp4".to_owned()));
        assert!(args.contains(&"--proxy".to_owned()));
        assert!(args.contains(&"--ffmpeg-location".to_owned()));
        let len = args.len();
        assert_eq!(args[len - 2], "--");
        assert_eq!(args[len - 1], url.as_str());

        let subs_args = build_grab_args_full(
            &url,
            Preset::SubsOnly,
            None,
            None,
            Path::new("/tmp/out"),
            None,
            None,
            None,
            None,
        );
        assert!(subs_args.contains(&"--no-warnings".to_owned()));
        assert!(!subs_args.contains(&"-N".to_owned()));
        assert!(!subs_args.contains(&"--buffer-size".to_owned()));

        let subs_runtime = build_grab_args_with_js_runtime(
            &url,
            Preset::SubsOnly,
            Path::new("/tmp/out"),
            None,
            None,
        );
        assert!(subs_runtime.contains(&"--no-warnings".to_owned()));
        assert!(!subs_runtime.contains(&"-N".to_owned()));
        assert!(!subs_runtime.contains(&"--buffer-size".to_owned()));

        let best_runtime =
            build_grab_args_with_js_runtime(&url, Preset::Best, Path::new("/tmp/out"), None, None);
        assert!(best_runtime.windows(2).any(|w| w == ["-N", "4"]));
        assert!(
            best_runtime
                .windows(2)
                .any(|w| w == ["--buffer-size", "16K"])
        );
    }

    #[test]
    fn build_single_pass_grab_args_includes_meta_and_optional_infojson() {
        let url = Url::parse("https://example.com/watch?v=single").unwrap();
        let args = build_single_pass_grab_args(
            &url,
            Preset::Best,
            None,
            None,
            Path::new("/tmp/out"),
            None,
            None,
            None,
            None,
            BrowserCookies::None,
            Some(Path::new("/tmp/info")),
        )
        .expect("single-pass args build cleanly");
        assert!(args.contains(&"--no-warnings".to_owned()));
        assert!(args.windows(2).any(|w| w == ["-N", "4"]));
        assert!(args.contains(&"--no-simulate".to_owned()));
        assert!(
            args.windows(2)
                .any(|w| w == ["--print", META_PRINT_TEMPLATE])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--print", FILEPATH_PRINT_TEMPLATE])
        );
        assert!(args.contains(&"--write-info-json".to_owned()));
        assert!(args.contains(&"--no-write-playlist-metafiles".to_owned()));
        assert!(args.windows(2).any(|w| w == ["-P", "infojson:/tmp/info"]));
        let len = args.len();
        assert_eq!(args[len - 2], "--");
        assert_eq!(args[len - 1], url.as_str());

        let err = build_single_pass_grab_args(
            &url,
            Preset::Best,
            None,
            None,
            Path::new("/tmp/out"),
            None,
            None,
            None,
            None,
            BrowserCookies::None,
            Some(Path::new("-bad-dir")),
        )
        .expect_err("flag-like infojson dir must fail");
        assert!(matches!(err, EngineError::InvalidArgument(_)));
    }

    #[test]
    fn parse_inline_meta_line_handles_special_chars_na_and_float_duration() {
        let full = "spool-meta:Demo: Part 1 | [HD] (2026)\x1fAlice\x1fAlice Channel\x1f123.6\x1fhttps://example.com/t.jpg\x1fvid99\r\n";
        assert_eq!(
            parse_inline_meta_line(full),
            Some(InlineMediaMeta {
                title: Some("Demo: Part 1 | [HD] (2026)".to_owned()),
                uploader: Some("Alice".to_owned()),
                duration_seconds: Some(124),
                thumbnail_url: Some("https://example.com/t.jpg".to_owned()),
                external_id: Some("vid99".to_owned()),
            })
        );

        let fallback_channel = "spool-meta:Talk\x1fNA\x1fFallback Channel\x1f45\x1fNA";
        assert_eq!(
            parse_inline_meta_line(fallback_channel),
            Some(InlineMediaMeta {
                title: Some("Talk".to_owned()),
                uploader: Some("Fallback Channel".to_owned()),
                duration_seconds: Some(45),
                thumbnail_url: None,
                external_id: None,
            })
        );

        let all_missing = "spool-meta:\x1fNA\x1f\x1fNA\x1f\x1fNA";
        assert_eq!(
            parse_inline_meta_line(all_missing),
            Some(InlineMediaMeta {
                title: None,
                uploader: None,
                duration_seconds: None,
                thumbnail_url: None,
                external_id: None,
            })
        );

        assert!(parse_inline_meta_line("[download] 12.3%").is_none());
        assert!(parse_inline_meta_line("spool-meta:only-one-field").is_none());
    }

    #[test]
    fn parse_chapters_line_handles_chapters_and_null() {
        let raw = r#"spool-chapters:[{"start_time":0,"end_time":90,"title":"Intro"},{"start_time":90,"title":"Body"}]"#;
        let chapters = parse_chapters_line(raw).expect("chapters parsed");
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0].title, "Intro");
        assert_eq!(chapters[0].end_seconds, Some(90));
        assert_eq!(chapters[1].start_seconds, 90);
        assert_eq!(chapters[1].end_seconds, None);

        assert_eq!(parse_chapters_line("spool-chapters:null"), Some(Vec::new()));
        assert_eq!(parse_chapters_line("spool-chapters:NA"), Some(Vec::new()));
        assert_eq!(parse_chapters_line("[download] 50%"), None);
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates a fake yt-dlp script inside a TempDir"
    )]
    fn grab_url_single_pass_streams_meta_before_progress_and_reads_info_json() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let info_dir = dir.path().join("info");
        std::fs::create_dir_all(&info_dir).unwrap();
        let script_path = dir.path().join("fake-yt-dlp-single.sh");
        let info_json = info_dir.join("vid1.info.json");
        let body = format!(
            "#!/bin/sh\nprintf 'spool-meta:My Video\\037Uploader\\037Channel\\03799.6\\037https://example.com/th.jpg\\n'\nprintf 'spool-progress:downloading|50|100|NA|10|5\\n'\nprintf 'spool-filepath:\"/tmp/out/vid1.mp4\"\\n'\ncat <<'EOF' > '{}'\n{{\"id\":\"vid1\",\"webpage_url\":\"https://example.com/watch?v=vid1\",\"title\":\"My Video\",\"uploader\":\"Uploader\",\"duration\":100}}\nEOF\n",
            info_json.display()
        );
        std::fs::write(&script_path, body).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        let url = Url::parse("https://example.com/watch?v=vid1").unwrap();
        let mut meta_seen = Vec::new();
        let mut progress_seen = Vec::new();
        let outcome = grab_url_single_pass(
            &script_path,
            JobId::new(),
            &url,
            Preset::Best,
            None,
            None,
            dir.path(),
            None,
            None,
            None,
            None,
            BrowserCookies::None,
            Some(&info_dir),
            Duration::from_secs(10),
            None,
            |ev| progress_seen.push(ev),
            |m| meta_seen.push(m),
        )
        .expect("single-pass grab should succeed");

        assert_eq!(meta_seen.len(), 1);
        assert_eq!(meta_seen[0].title.as_deref(), Some("My Video"));
        assert_eq!(meta_seen[0].duration_seconds, Some(100));
        assert_eq!(outcome.meta, Some(meta_seen[0].clone()));
        assert_eq!(progress_seen.len(), 1);
        assert_eq!(
            outcome.grab.file_path,
            Some(PathBuf::from("/tmp/out/vid1.mp4"))
        );
        assert_eq!(
            outcome.probe.as_ref().and_then(|p| p.id.as_deref()),
            Some("vid1")
        );
    }

    #[test]
    fn fetch_thumbnail_rejects_non_http_urls() {
        let dir = TempDir::new().unwrap();
        let dest = dir.path().join("thumb.img");
        let err =
            fetch_thumbnail("file:///etc/passwd", &dest).expect_err("file:// URL must be rejected");
        assert!(matches!(err, EngineError::InvalidUrl(_)));
    }
}
