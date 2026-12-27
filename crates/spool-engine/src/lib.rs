//! Subprocess supervision boundary, external tool health checks, `yt-dlp`, and `ffmpeg` runners.

use std::path::PathBuf;

use spool_protocol::ToolKind;
use thiserror::Error;

pub mod doctor;
pub mod ffmpeg;
pub mod hooks;
pub mod process;
pub mod seams;
pub mod transcribe;
pub mod ytdlp;

pub use doctor::{
    ToolDoctor, ToolProbeReport, default_spool_bin_dir, is_bun_supported_by_ytdlp,
    parse_tool_version,
};
pub use ffmpeg::{
    AudioExtractFormat, FrameExtractOptions, build_extract_audio_args, build_single_frame_args,
    clip_media, extract_audio, extract_frames, extract_frames_with_duration, probe_media_codec,
};
pub use hooks::{
    DEFAULT_HOOK_TIMEOUT, HookContext, MAX_HOOK_OUTPUT_BYTES, expand_hook_argv, run_hook_command,
    validate_hook_command,
};
pub use process::{CommandOutput, CommandSpec, run_command, run_command_streaming};
pub use seams::{read_url_from_shelf, resolve_route_proxy, run_offload_grab, send_text_to_shelf};
pub use transcribe::{resolve_transcriber_spec, run_external_transcriber};
pub use ytdlp::{
    FetchedSubtitles, GrabResult, InlineMediaMeta, META_PRINT_TEMPLATE, PROGRESS_TEMPLATE,
    SinglePassGrabOutcome, build_format_args, build_grab_args, build_grab_args_full,
    build_grab_args_with_js_runtime, build_playlist_args, build_single_pass_grab_args,
    build_subtitle_args, build_subtitle_args_with_js_runtime, fetch_subtitles,
    fetch_subtitles_with_cookies, fetch_subtitles_with_js_runtime, fetch_thumbnail, grab_url,
    grab_url_full, grab_url_routed, grab_url_routed_with_js_runtime, grab_url_single_pass,
    grab_url_with_cookies, grab_url_with_output, list_playlist_entries, parse_filepath_from_stdout,
    parse_inline_meta_line, parse_playlist_ndjson, parse_probe_json, parse_progress_line,
    pick_matching_subtitle_lang, probe_url, probe_url_routed, probe_url_with_options,
    with_cookies_from_browser, with_ffmpeg_location, with_proxy_arg,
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
    #[error("I/O error while {context}: {detail}")]
    Io { context: String, detail: String },
    #[error("failed to parse {context}: {detail}")]
    ParseError { context: String, detail: String },
}
