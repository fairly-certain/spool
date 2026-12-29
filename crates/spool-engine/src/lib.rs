//! Subprocess supervision boundary, external tool health checks, `yt-dlp`, and `ffmpeg` runners.

use std::path::PathBuf;

use spool_protocol::ToolKind;
use thiserror::Error;

pub mod cookies;
pub mod doctor;
pub mod ffmpeg;
pub mod hooks;
pub mod platform;
pub mod process;
pub mod seams;
pub mod transcribe;
pub mod wakelock;
pub mod ytdlp;

pub use cookies::{
    MAX_COOKIE_FILE_BYTES, browser_data_path, check_cookie_access, check_cookie_access_with_ad_hoc,
    clear_cookie_file, discover_chromium_profiles, discover_firefox_profiles, enrich_ytdlp_error,
    import_cookie_file, is_current_app_ad_hoc_signed, open_full_disk_access_settings,
    preflight_cookie_source,
};
pub use doctor::{
    ToolDoctor, ToolProbeReport, default_spool_bin_dir, is_bun_supported_by_ytdlp,
    parse_tool_version,
};
pub use ffmpeg::{
    AudioExtractFormat, ExtractedFrame, FrameExtractOptions, build_contact_sheet_args,
    build_extract_audio_args, build_single_frame_args, clip_media, create_contact_sheet,
    extract_audio, extract_frames, extract_frames_detailed, extract_frames_with_duration,
    probe_media_codec,
};
pub use hooks::{
    DEFAULT_HOOK_TIMEOUT, HookContext, MAX_HOOK_OUTPUT_BYTES, expand_hook_argv, run_hook_command,
    validate_hook_command,
};
pub use platform::{OpenPathOutcome, open_or_reveal_path};
pub use process::{CommandOutput, CommandSpec, run_command, run_command_streaming};
pub use seams::{read_url_from_shelf, resolve_route_proxy, run_offload_grab, send_text_to_shelf};
pub use transcribe::{resolve_transcriber_spec, run_external_transcriber};
pub use wakelock::{
    DefaultWakeLockBackend, IDLE_RELEASE_DURATION, TermuxWakeLock, WakeLockBackend,
};
pub use ytdlp::{
    CHAPTERS_PRINT_TEMPLATE, FetchedSubtitles, GrabResult, InlineMediaMeta, META_PRINT_TEMPLATE,
    PROGRESS_TEMPLATE, SinglePassGrabOutcome, build_format_args, build_grab_args,
    build_grab_args_full, build_grab_args_with_js_runtime, build_playlist_args,
    build_single_pass_grab_args, build_single_pass_grab_args_with_cookie_source,
    build_subtitle_args, build_subtitle_args_with_js_runtime, fetch_subtitles,
    fetch_subtitles_with_cookie_source, fetch_subtitles_with_cookies,
    fetch_subtitles_with_js_runtime, fetch_thumbnail, grab_url, grab_url_full, grab_url_routed,
    grab_url_routed_with_js_runtime, grab_url_single_pass, grab_url_single_pass_with_cookie_source,
    grab_url_with_cookies, grab_url_with_output, list_playlist_entries,
    list_playlist_entries_with_cookie_source, parse_chapters_line, parse_filepath_from_stdout,
    parse_inline_meta_line, parse_playlist_ndjson, parse_probe_json, parse_progress_line,
    pick_matching_subtitle_lang, probe_url, probe_url_routed, probe_url_with_cookie_source,
    probe_url_with_options, with_cookie_source, with_cookies_from_browser, with_ffmpeg_location,
    with_proxy_arg,
};

/// Engine errors returned by `spool-engine`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EngineError {
    #[error("invalid media URL or range: {0}")]
    InvalidUrl(#[from] spool_core::CoreError),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("tool '{tool:?}' is unavailable: {detail}")]
    ToolUnavailable { tool: ToolKind, detail: String },
    #[error("failed to start '{program}': {detail}")]
    SpawnFailed { program: PathBuf, detail: String },
    #[error("command '{program}' timed out after {timeout_ms}ms")]
    TimedOut { program: PathBuf, timeout_ms: u64 },
    #[error("command '{program}' was cancelled")]
    Cancelled { program: PathBuf },
    #[error("command '{program}' exited with code {exit_code}: {stderr}")]
    ProcessFailed {
        program: PathBuf,
        exit_code: i32,
        stderr: String,
    },
    #[error("authentication required{}: {detail}", site.as_deref().map_or_default(|s| format!(" ({s})")))]
    AuthRequired {
        site: Option<String>,
        detail: String,
    },
    #[error("cookie access error: {detail}")]
    CookieAccessDenied { detail: String },
    #[error("I/O error while {context}: {detail}")]
    Io { context: String, detail: String },
    #[error("failed to parse {context}: {detail}")]
    ParseError { context: String, detail: String },
}
