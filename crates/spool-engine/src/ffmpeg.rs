//! `ffmpeg` argument builders and runners for clipping and bounded keyframe extraction.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use spool_core::validate_clip_range;

use crate::EngineError;
use crate::process::{
    CommandOutput, CommandSpec, DEFAULT_MAX_STDERR_BYTES, DEFAULT_MAX_STDOUT_BYTES, run_command,
};

const MAX_PARALLEL_FRAME_WORKERS: usize = 4;
const FAST_SEEK_INTERVAL_THRESHOLD_SECONDS: u64 = 15;
const FAST_SEEK_MIN_DURATION_SECONDS: f64 = 60.0;
const FAST_SEEK_MIN_EXPECTED_FRAMES: usize = 3;

/// A single extracted frame image paired with its media timestamp (when known).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedFrame {
    pub path: PathBuf,
    pub timestamp_seconds: Option<u64>,
}

/// Options controlling bounded frame extraction with `ffmpeg`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameExtractOptions {
    pub every_seconds: Option<u64>,
    pub timestamps_seconds: Vec<u64>,
    pub max_frames: usize,
    pub width: u32,
}

impl Default for FrameExtractOptions {
    fn default() -> Self {
        Self {
            every_seconds: None,
            timestamps_seconds: Vec::new(),
            max_frames: 12,
            width: 1280,
        }
    }
}

fn validate_ffmpeg_path(path: &Path, label: &str) -> Result<String, EngineError> {
    let raw = path.display().to_string();
    if raw.is_empty() || raw.starts_with('-') || raw.chars().any(char::is_control) {
        return Err(EngineError::InvalidArgument(format!(
            "{label} must be non-empty, must not start with '-', and must not contain control characters"
        )));
    }
    Ok(raw)
}

fn is_iso_bmff_container(path: &Path) -> bool {
    path.extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("mp4")
                || ext.eq_ignore_ascii_case("m4a")
                || ext.eq_ignore_ascii_case("m4v")
                || ext.eq_ignore_ascii_case("mov")
        })
}

/// Builds `ffmpeg` arguments for stream-copying a validated `[start_sec, end_sec]` clip.
pub fn build_clip_args(
    input: &Path,
    output: &Path,
    start_sec: u64,
    end_sec: u64,
) -> Result<Vec<String>, EngineError> {
    validate_clip_range(start_sec, end_sec, None)?;
    let input_str = validate_ffmpeg_path(input, "input path")?;
    let output_str = validate_ffmpeg_path(output, "output path")?;

    let mut args = vec![
        "-hide_banner".to_owned(),
        "-loglevel".to_owned(),
        "error".to_owned(),
        "-y".to_owned(),
        "-protocol_whitelist".to_owned(),
        "file".to_owned(),
        "-ss".to_owned(),
        start_sec.to_string(),
        "-to".to_owned(),
        end_sec.to_string(),
        "-i".to_owned(),
        input_str,
        "-c".to_owned(),
        "copy".to_owned(),
        "-avoid_negative_ts".to_owned(),
        "make_zero".to_owned(),
    ];

    if is_iso_bmff_container(output) {
        args.push("-movflags".to_owned());
        args.push("+faststart".to_owned());
    }

    args.push(output_str);
    Ok(args)
}

/// Builds `ffmpeg` arguments for extracting a single frame via fast keyframe input seeking.
///
/// Omits `-ss` when `timestamp_seconds == 0` so frame 0 is guaranteed.
pub fn build_single_frame_args(
    input: &Path,
    output: &Path,
    timestamp_seconds: u64,
    width: u32,
) -> Result<Vec<String>, EngineError> {
    if width == 0 {
        return Err(EngineError::InvalidArgument(
            "width must be at least 1".to_owned(),
        ));
    }
    let input_str = validate_ffmpeg_path(input, "input path")?;
    let output_str = validate_ffmpeg_path(output, "output path")?;

    let mut args = vec![
        "-hide_banner".to_owned(),
        "-loglevel".to_owned(),
        "error".to_owned(),
        "-y".to_owned(),
        "-protocol_whitelist".to_owned(),
        "file".to_owned(),
    ];
    if timestamp_seconds > 0 {
        args.push("-ss".to_owned());
        args.push(timestamp_seconds.to_string());
    }
    args.push("-i".to_owned());
    args.push(input_str);
    args.push("-frames:v".to_owned());
    args.push("1".to_owned());
    args.push("-vf".to_owned());
    args.push(format!("scale='min({width},iw)':-2"));
    args.push("-q:v".to_owned());
    args.push("2".to_owned());
    args.push(output_str);
    Ok(args)
}

/// Builds `ffmpeg` arguments for bounded keyframe or interval frame extraction.
pub fn build_frames_args(
    input: &Path,
    output_pattern: &Path,
    opts: &FrameExtractOptions,
) -> Result<Vec<String>, EngineError> {
    if opts.max_frames == 0 {
        return Err(EngineError::InvalidArgument(
            "max_frames must be at least 1".to_owned(),
        ));
    }
    if opts.width == 0 {
        return Err(EngineError::InvalidArgument(
            "width must be at least 1".to_owned(),
        ));
    }
    let input_str = validate_ffmpeg_path(input, "input path")?;
    let output_str = validate_ffmpeg_path(output_pattern, "output pattern")?;

    let scale = format!("scale='min({},iw)':-2", opts.width);
    let mut args = vec![
        "-hide_banner".to_owned(),
        "-loglevel".to_owned(),
        "error".to_owned(),
        "-y".to_owned(),
        "-protocol_whitelist".to_owned(),
        "file".to_owned(),
        "-i".to_owned(),
        input_str,
    ];

    if !opts.timestamps_seconds.is_empty() {
        if opts.timestamps_seconds.len() > opts.max_frames {
            return Err(EngineError::InvalidArgument(format!(
                "requested {} timestamps, exceeding max_frames ({})",
                opts.timestamps_seconds.len(),
                opts.max_frames
            )));
        }
        let expr = opts
            .timestamps_seconds
            .iter()
            .map(|ts| {
                if *ts == 0 {
                    "eq(n\\,0)".to_owned()
                } else {
                    format!("lt(prev_t\\,{ts})*gte(t\\,{ts})")
                }
            })
            .collect::<Vec<_>>()
            .join("+");
        args.push("-vf".to_owned());
        args.push(format!("select='{expr}',{scale}"));
        args.push("-fps_mode".to_owned());
        args.push("vfr".to_owned());
        args.push("-frames:v".to_owned());
        args.push(opts.timestamps_seconds.len().to_string());
    } else if let Some(every) = opts.every_seconds {
        if every == 0 {
            return Err(EngineError::InvalidArgument(
                "every_seconds must be at least 1".to_owned(),
            ));
        }
        args.push("-vf".to_owned());
        args.push(format!("fps=1/{every},{scale}"));
        args.push("-frames:v".to_owned());
        args.push(opts.max_frames.to_string());
    } else {
        args.push("-vf".to_owned());
        args.push(scale);
        args.push("-frames:v".to_owned());
        args.push(opts.max_frames.to_string());
    }

    args.push(output_str);
    Ok(args)
}

/// Clips a local media file between `start_sec` and `end_sec` using `ffmpeg`.
pub fn clip_media(
    ffmpeg: &Path,
    input: &Path,
    output: &Path,
    start_sec: u64,
    end_sec: u64,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<CommandOutput, EngineError> {
    let args = build_clip_args(input, output, start_sec, end_sec)?;
    let spec = CommandSpec {
        program: ffmpeg.to_path_buf(),
        args,
        cwd: None,
        timeout,
        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
    };
    run_command(&spec, cancel)
}

/// Extracts bounded frames from a local media file using `ffmpeg`.
///
/// Uses bounded-parallel fast keyframe input seeking (`-ss` before `-i`) for explicit timestamps
/// and sparse intervals (`every_seconds >= 15`) when `output_pattern` contains a printf frame
/// specifier such as `frame-%03d.jpg`. Falls back to single-pass decoding for dense intervals or
/// short clips.
pub fn extract_frames(
    ffmpeg: &Path,
    input: &Path,
    output_pattern: &Path,
    opts: &FrameExtractOptions,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<CommandOutput, EngineError> {
    extract_frames_with_duration(ffmpeg, input, output_pattern, opts, None, timeout, cancel)
}

/// Extracts bounded frames from a local media file using `ffmpeg`, optionally reusing a
/// caller-supplied `known_duration_seconds` to avoid spawning `ffprobe`.
///
/// Uses single-pass `fps=1/{every}` when `every_seconds < 15`, when duration is `< 60` seconds,
/// or when the expected frame count is `<= 2`, avoiding multi-process spawn overhead on short
/// clips while keeping bounded-parallel `-ss` seeking for longer sparse videos.
pub fn extract_frames_with_duration(
    ffmpeg: &Path,
    input: &Path,
    output_pattern: &Path,
    opts: &FrameExtractOptions,
    known_duration_seconds: Option<u64>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<CommandOutput, EngineError> {
    if opts.max_frames == 0 {
        return Err(EngineError::InvalidArgument(
            "max_frames must be at least 1".to_owned(),
        ));
    }
    if opts.width == 0 {
        return Err(EngineError::InvalidArgument(
            "width must be at least 1".to_owned(),
        ));
    }
    let _: String = validate_ffmpeg_path(input, "input path")?;
    let _: String = validate_ffmpeg_path(output_pattern, "output pattern")?;

    if !opts.timestamps_seconds.is_empty() && has_frame_index_placeholder(output_pattern) {
        let mut timestamps = opts.timestamps_seconds.clone();
        timestamps.sort_unstable();
        timestamps.dedup();
        if timestamps.len() > opts.max_frames {
            return Err(EngineError::InvalidArgument(format!(
                "requested {} timestamps, exceeding max_frames ({})",
                timestamps.len(),
                opts.max_frames
            )));
        }
        return extract_frames_at_timestamps(
            ffmpeg,
            input,
            output_pattern,
            &timestamps,
            opts.width,
            timeout,
            cancel,
            true,
        );
    }

    if let Some(every) = opts.every_seconds
        && every >= FAST_SEEK_INTERVAL_THRESHOLD_SECONDS
        && has_frame_index_placeholder(output_pattern)
    {
        let duration = known_duration_seconds.map_or_else(
            || probe_media_duration_seconds(ffmpeg, input, cancel),
            |dur| Some(u64_to_f64(dur)),
        );
        let timestamps = build_interval_timestamps(every, opts.max_frames, duration);
        if should_use_fast_seek_for_interval(every, duration, timestamps.len()) {
            return extract_frames_at_timestamps(
                ffmpeg,
                input,
                output_pattern,
                &timestamps,
                opts.width,
                timeout,
                cancel,
                false,
            );
        }
    }

    let args = build_frames_args(input, output_pattern, opts)?;
    let spec = CommandSpec {
        program: ffmpeg.to_path_buf(),
        args,
        cwd: None,
        timeout,
        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
    };
    run_command(&spec, cancel)
}

/// Extracts bounded frames and returns each produced file paired with its timestamp (in seconds)
/// when deterministic timestamps are available (`timestamps_seconds` or `every_seconds`).
pub fn extract_frames_detailed(
    ffmpeg: &Path,
    input: &Path,
    output_pattern: &Path,
    opts: &FrameExtractOptions,
    known_duration_seconds: Option<u64>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<ExtractedFrame>, EngineError> {
    let planned_timestamps: Option<Vec<u64>> = if !opts.timestamps_seconds.is_empty() {
        let mut ts = opts.timestamps_seconds.clone();
        ts.sort_unstable();
        ts.dedup();
        Some(ts)
    } else if let Some(every) = opts.every_seconds {
        let duration = known_duration_seconds.map(u64_to_f64);
        Some(build_interval_timestamps(every, opts.max_frames, duration))
    } else {
        None
    };

    drop(extract_frames_with_duration(
        ffmpeg,
        input,
        output_pattern,
        opts,
        known_duration_seconds,
        timeout,
        cancel,
    )?);

    let out_dir = output_pattern
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut paths: Vec<PathBuf> = std::fs::read_dir(out_dir)
        .map_err(|err| EngineError::Io {
            context: format!("reading frame directory '{}'", out_dir.display()),
            detail: err.to_string(),
        })?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(std::ffi::OsStr::to_str)
                    .is_some_and(|e| {
                        e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg")
                    })
                && !path
                    .file_name()
                    .and_then(std::ffi::OsStr::to_str)
                    .is_some_and(|n| n.eq_ignore_ascii_case("contact-sheet.jpg"))
        })
        .collect();
    paths.sort();

    let mut out = Vec::with_capacity(paths.len());
    for (idx, path) in paths.into_iter().enumerate() {
        let timestamp_seconds = planned_timestamps
            .as_ref()
            .and_then(|ts| ts.get(idx).copied());
        out.push(ExtractedFrame {
            path,
            timestamp_seconds,
        });
    }
    Ok(out)
}

/// Builds `ffmpeg` arguments to stitch extracted frames into a compact tiled JPEG contact sheet.
pub fn build_contact_sheet_args(
    frame_paths: &[PathBuf],
    output: &Path,
    tile_width: u32,
) -> Result<Vec<String>, EngineError> {
    if frame_paths.is_empty() {
        return Err(EngineError::InvalidArgument(
            "cannot build contact sheet from zero frames".to_owned(),
        ));
    }
    if tile_width == 0 {
        return Err(EngineError::InvalidArgument(
            "tile_width must be at least 1".to_owned(),
        ));
    }
    let output_str = validate_ffmpeg_path(output, "contact sheet output path")?;
    let count = frame_paths.len();
    let cols = if count <= 2 {
        count
    } else if count <= 4 {
        2
    } else if count <= 9 {
        3
    } else {
        4
    };
    let rows = count.div_ceil(cols);

    let mut args = vec![
        "-hide_banner".to_owned(),
        "-loglevel".to_owned(),
        "error".to_owned(),
        "-y".to_owned(),
        "-protocol_whitelist".to_owned(),
        "file".to_owned(),
    ];

    for (idx, path) in frame_paths.iter().enumerate() {
        let p = validate_ffmpeg_path(path, &format!("frame input {idx}"))?;
        args.push("-i".to_owned());
        args.push(p);
    }

    let mut filter = String::new();
    let tile_h = (tile_width * 9 / 16).max(64);
    for idx in 0..count {
        if !filter.is_empty() {
            filter.push(';');
        }
        filter.push_str(&format!(
            "[{idx}:v]scale={tile_width}:{tile_h}:force_original_aspect_ratio=decrease,pad={tile_width}:{tile_h}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1[v{idx}]"
        ));
    }
    filter.push(';');
    for idx in 0..count {
        filter.push_str(&format!("[v{idx}]"));
    }
    filter.push_str(&format!(
        "concat=n={count}:v=1:a=0,tile={cols}x{rows}:padding=6:margin=6:color=black[sheet]"
    ));

    args.push("-filter_complex".to_owned());
    args.push(filter);
    args.push("-map".to_owned());
    args.push("[sheet]".to_owned());
    args.push("-frames:v".to_owned());
    args.push("1".to_owned());
    args.push("-q:v".to_owned());
    args.push("3".to_owned());
    args.push(output_str);
    Ok(args)
}

/// Stitches extracted frame images into a single tiled JPEG contact sheet for vision agents.
pub fn create_contact_sheet(
    ffmpeg: &Path,
    frame_paths: &[PathBuf],
    output: &Path,
    tile_width: u32,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<PathBuf, EngineError> {
    let args = build_contact_sheet_args(frame_paths, output, tile_width)?;
    let spec = CommandSpec {
        program: ffmpeg.to_path_buf(),
        args,
        cwd: None,
        timeout,
        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
    };
    run_command(&spec, cancel)?;
    let meta = std::fs::metadata(output).map_err(|err| EngineError::Io {
        context: format!("verifying contact sheet '{}'", output.display()),
        detail: err.to_string(),
    })?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(EngineError::Io {
            context: format!("verifying contact sheet '{}'", output.display()),
            detail: "contact sheet file is empty".to_owned(),
        });
    }
    Ok(output.to_path_buf())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "media duration in seconds is well below 2^53 in practice"
)]
const fn u64_to_f64(value: u64) -> f64 {
    value as f64
}

fn should_use_fast_seek_for_interval(
    every_seconds: u64,
    duration_seconds: Option<f64>,
    expected_frames: usize,
) -> bool {
    if every_seconds < FAST_SEEK_INTERVAL_THRESHOLD_SECONDS {
        return false;
    }
    if duration_seconds.is_some_and(|dur| dur < FAST_SEEK_MIN_DURATION_SECONDS) {
        return false;
    }
    expected_frames >= FAST_SEEK_MIN_EXPECTED_FRAMES
}

/// Extracts frames at explicit sorted timestamps using fast input seeking and returns the
/// ordered list of written frame paths.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs keep the frame runner stateless and easy to test"
)]
fn extract_frames_at_timestamps(
    ffmpeg: &Path,
    input: &Path,
    output_pattern: &Path,
    timestamps: &[u64],
    width: u32,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    require_all: bool,
) -> Result<CommandOutput, EngineError> {
    if timestamps.is_empty() {
        return Ok(CommandOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
        });
    }

    let mut targets = Vec::with_capacity(timestamps.len());
    for (idx, &ts) in timestamps.iter().enumerate() {
        let path = format_frame_output_path(output_pattern, idx + 1).ok_or_else(|| {
            EngineError::InvalidArgument(format!(
                "output pattern '{}' does not contain a supported frame index placeholder",
                output_pattern.display()
            ))
        })?;
        targets.push((ts, path));
    }

    let worker_count = targets.len().min(MAX_PARALLEL_FRAME_WORKERS);
    let next_idx = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let first_err: Mutex<Option<EngineError>> = Mutex::new(None);

    let is_stopped =
        || stop.load(Ordering::Relaxed) || cancel.is_some_and(|c| c.load(Ordering::Relaxed));

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    if is_stopped() {
                        break;
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    let Some((ts, out_path)) = targets.get(idx) else {
                        break;
                    };

                    let args = match build_single_frame_args(input, out_path, *ts, width) {
                        Ok(args) => args,
                        Err(err) => {
                            stop.store(true, Ordering::Relaxed);
                            if let Ok(mut slot) = first_err.lock()
                                && slot.is_none()
                            {
                                *slot = Some(err);
                            }
                            break;
                        }
                    };
                    let spec = CommandSpec {
                        program: ffmpeg.to_path_buf(),
                        args,
                        cwd: None,
                        timeout,
                        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
                        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
                    };

                    match run_command(&spec, cancel) {
                        Ok(_) => {
                            let valid = std::fs::metadata(out_path)
                                .is_ok_and(|meta| meta.is_file() && meta.len() > 0);
                            if !valid {
                                drop(std::fs::remove_file(out_path));
                                if require_all {
                                    stop.store(true, Ordering::Relaxed);
                                    if let Ok(mut slot) = first_err.lock()
                                        && slot.is_none()
                                    {
                                        *slot = Some(EngineError::Io {
                                            context: format!(
                                                "verifying extracted frame '{}'",
                                                out_path.display()
                                            ),
                                            detail: format!(
                                                "expected non-empty frame file at timestamp {ts}s"
                                            ),
                                        });
                                    }
                                    break;
                                }
                            }
                        }
                        Err(EngineError::Cancelled { program }) => {
                            stop.store(true, Ordering::Relaxed);
                            if let Ok(mut slot) = first_err.lock()
                                && slot.is_none()
                            {
                                *slot = Some(EngineError::Cancelled { program });
                            }
                            break;
                        }
                        Err(err) => {
                            drop(std::fs::remove_file(out_path));
                            if !require_all && *ts > 0 {
                                // Seek past EOF during interval probing is expected; ignore empty tail frame.
                                continue;
                            }
                            stop.store(true, Ordering::Relaxed);
                            if let Ok(mut slot) = first_err.lock()
                                && slot.is_none()
                            {
                                *slot = Some(err);
                            }
                            break;
                        }
                    }
                }
            });
        }
    });

    if let Ok(mut slot) = first_err.lock()
        && let Some(err) = slot.take()
    {
        return Err(err);
    }

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(EngineError::Cancelled {
            program: ffmpeg.to_path_buf(),
        });
    }

    let produced_any = targets
        .iter()
        .any(|(_, p)| std::fs::metadata(p).is_ok_and(|meta| meta.is_file() && meta.len() > 0));
    if !produced_any {
        return Err(EngineError::Io {
            context: format!("extracting frames from '{}'", input.display()),
            detail: "no frames were produced".to_owned(),
        });
    }

    Ok(CommandOutput {
        exit_code: 0,
        stdout: String::new(),
        stderr: String::new(),
        stdout_truncated: false,
        stderr_truncated: false,
    })
}

fn build_interval_timestamps(
    every_seconds: u64,
    max_frames: usize,
    duration_seconds: Option<f64>,
) -> Vec<u64> {
    if every_seconds == 0 || max_frames == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(max_frames);
    for idx in 0..max_frames {
        let ts = every_seconds.saturating_mul(u64::try_from(idx).unwrap_or(u64::MAX));
        if let Some(dur) = duration_seconds
            && idx > 0
            && (ts as f64) >= dur
        {
            break;
        }
        out.push(ts);
    }
    out
}

/// Supported audio output formats for [`extract_audio`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioExtractFormat {
    Wav,
    M4a,
    Mp3,
    Flac,
}

impl AudioExtractFormat {
    /// Returns the canonical lowercase format name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wav => "wav",
            Self::M4a => "m4a",
            Self::Mp3 => "mp3",
            Self::Flac => "flac",
        }
    }

    /// Returns the file extension (without leading dot) for this format.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        self.as_str()
    }
}

impl fmt::Display for AudioExtractFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AudioExtractFormat {
    type Err = EngineError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "wav" => Ok(Self::Wav),
            "m4a" => Ok(Self::M4a),
            "mp3" => Ok(Self::Mp3),
            "flac" => Ok(Self::Flac),
            other => Err(EngineError::InvalidArgument(format!(
                "unsupported audio extract format '{other}'; expected wav, m4a, mp3, or flac"
            ))),
        }
    }
}

/// Builds `ffmpeg` arguments for extracting audio from a local media file.
///
/// When `mono_16k` is `true`, resamples to 16 kHz mono (`-ar 16000 -ac 1`) for Whisper / STT.
pub fn build_extract_audio_args(
    input: &Path,
    output: &Path,
    format: AudioExtractFormat,
    mono_16k: bool,
) -> Result<Vec<String>, EngineError> {
    let input_str = validate_ffmpeg_path(input, "input path")?;
    let output_str = validate_ffmpeg_path(output, "output path")?;

    let mut args = vec![
        "-hide_banner".to_owned(),
        "-loglevel".to_owned(),
        "error".to_owned(),
        "-y".to_owned(),
        "-protocol_whitelist".to_owned(),
        "file".to_owned(),
        "-i".to_owned(),
        input_str,
        "-vn".to_owned(),
    ];

    if mono_16k {
        args.push("-ar".to_owned());
        args.push("16000".to_owned());
        args.push("-ac".to_owned());
        args.push("1".to_owned());
    }

    match format {
        AudioExtractFormat::Wav => {
            args.push("-c:a".to_owned());
            args.push("pcm_s16le".to_owned());
        }
        AudioExtractFormat::M4a => {
            args.push("-c:a".to_owned());
            args.push("aac".to_owned());
            args.push("-b:a".to_owned());
            args.push("192k".to_owned());
            args.push("-movflags".to_owned());
            args.push("+faststart".to_owned());
        }
        AudioExtractFormat::Mp3 => {
            args.push("-c:a".to_owned());
            args.push("libmp3lame".to_owned());
            args.push("-q:a".to_owned());
            args.push("2".to_owned());
        }
        AudioExtractFormat::Flac => {
            args.push("-c:a".to_owned());
            args.push("flac".to_owned());
        }
    }

    args.push(output_str);
    Ok(args)
}

/// Extracts an audio track from a local media file using `ffmpeg`.
///
/// Creates parent directories if needed and verifies the produced output file is non-empty.
pub fn extract_audio(
    ffmpeg_path: &Path,
    input: &Path,
    output: &Path,
    format: AudioExtractFormat,
    mono_16k: bool,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<PathBuf, EngineError> {
    let args = build_extract_audio_args(input, output, format, mono_16k)?;
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| EngineError::Io {
            context: format!("creating audio output directory '{}'", parent.display()),
            detail: err.to_string(),
        })?;
    }

    let spec = CommandSpec {
        program: ffmpeg_path.to_path_buf(),
        args,
        cwd: None,
        timeout,
        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
    };
    run_command(&spec, cancel)?;

    let meta = std::fs::metadata(output).map_err(|err| EngineError::Io {
        context: format!("verifying extracted audio '{}'", output.display()),
        detail: err.to_string(),
    })?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(EngineError::Io {
            context: format!("verifying extracted audio '{}'", output.display()),
            detail: "extracted audio file is empty".to_owned(),
        });
    }

    Ok(output.to_path_buf())
}

/// Probes the primary codec name of a local media file using `ffprobe`.
///
/// Checks the first video stream (`v:0`) first, falling back to the first audio stream (`a:0`)
/// for audio-only containers. Returns the trimmed lowercase codec name (for example `"h264"`,
/// `"av1"`, or `"pcm_s16le"`).
#[must_use]
pub fn probe_media_codec(
    ffmpeg_or_ffprobe_path: &Path,
    input: &Path,
    cancel: Option<&AtomicBool>,
) -> Option<String> {
    let input_str = validate_ffmpeg_path(input, "input path").ok()?;
    let ffprobe = resolve_ffprobe_path(ffmpeg_or_ffprobe_path);

    let probe_stream = |selector: &str| -> Option<String> {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return None;
        }
        let spec = CommandSpec {
            program: ffprobe.clone(),
            args: vec![
                "-v".to_owned(),
                "error".to_owned(),
                "-protocol_whitelist".to_owned(),
                "file".to_owned(),
                "-select_streams".to_owned(),
                selector.to_owned(),
                "-show_entries".to_owned(),
                "stream=codec_name".to_owned(),
                "-of".to_owned(),
                "default=noprint_wrappers=1:nokey=1".to_owned(),
                "--".to_owned(),
                input_str.clone(),
            ],
            cwd: None,
            timeout: Duration::from_secs(10),
            max_stdout_bytes: 4096,
            max_stderr_bytes: 4096,
        };
        let out = run_command(&spec, cancel).ok()?;
        out.stdout
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_ascii_lowercase)
    };

    probe_stream("v:0").or_else(|| probe_stream("a:0"))
}

fn resolve_ffprobe_path(ffmpeg_or_ffprobe_path: &Path) -> PathBuf {
    let file_name = ffmpeg_or_ffprobe_path
        .file_name()
        .and_then(std::ffi::OsStr::to_str);
    if file_name.is_some_and(|name| {
        name.eq_ignore_ascii_case("ffprobe") || name.eq_ignore_ascii_case("ffprobe.exe")
    }) {
        return ffmpeg_or_ffprobe_path.to_path_buf();
    }
    let sibling_name = if file_name.is_some_and(|name| name.to_ascii_lowercase().ends_with(".exe"))
    {
        "ffprobe.exe"
    } else {
        "ffprobe"
    };
    let sibling = ffmpeg_or_ffprobe_path.with_file_name(sibling_name);
    if sibling.is_file() {
        sibling
    } else {
        PathBuf::from("ffprobe")
    }
}

fn probe_media_duration_seconds(
    ffmpeg: &Path,
    input: &Path,
    cancel: Option<&AtomicBool>,
) -> Option<f64> {
    let ffprobe = resolve_ffprobe_path(ffmpeg);
    let input_str = validate_ffmpeg_path(input, "input path").ok()?;
    let spec = CommandSpec {
        program: ffprobe,
        args: vec![
            "-v".to_owned(),
            "error".to_owned(),
            "-show_entries".to_owned(),
            "format=duration".to_owned(),
            "-of".to_owned(),
            "default=noprint_wrappers=1:nokey=1".to_owned(),
            "-protocol_whitelist".to_owned(),
            "file".to_owned(),
            "-i".to_owned(),
            input_str,
        ],
        cwd: None,
        timeout: Duration::from_secs(10),
        max_stdout_bytes: 4096,
        max_stderr_bytes: 4096,
    };
    let out = run_command(&spec, cancel).ok()?;
    let parsed: f64 = out.stdout.trim().parse().ok()?;
    (parsed.is_finite() && parsed > 0.0).then_some(parsed)
}

fn has_frame_index_placeholder(pattern: &Path) -> bool {
    format_frame_output_path(pattern, 1).is_some()
}

fn format_frame_output_path(pattern: &Path, index_one_based: usize) -> Option<PathBuf> {
    let file_name = pattern.file_name()?.to_str()?;
    let mut chars = file_name.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        if ch != '%' {
            continue;
        }
        if matches!(chars.peek(), Some((_, '%'))) {
            let _: Option<(usize, char)> = chars.next();
            continue;
        }
        let mut width: usize = 0;
        let mut end = None;
        for (pos, spec_ch) in chars.by_ref() {
            if spec_ch == '0' && width == 0 {
                continue;
            }
            if let Some(digit) = spec_ch.to_digit(10) {
                width = width.saturating_mul(10).saturating_add(digit as usize);
                continue;
            }
            if spec_ch == 'd' {
                end = Some(pos + spec_ch.len_utf8());
            }
            break;
        }
        if let Some(end_pos) = end {
            let formatted = if width > 0 {
                format!("{index_one_based:0width$}")
            } else {
                index_one_based.to_string()
            };
            let new_name = format!(
                "{}{}{}",
                &file_name[..start],
                formatted,
                &file_name[end_pos..]
            );
            return Some(pattern.with_file_name(new_name));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_args_validate_range_before_building() {
        let err = build_clip_args(Path::new("in.mp4"), Path::new("out.mp4"), 30, 30)
            .expect_err("equal start and end must fail");
        assert!(matches!(err, EngineError::InvalidUrl(_)));

        let err = build_clip_args(Path::new("in.mp4"), Path::new("out.mp4"), 40, 10)
            .expect_err("end before start must fail");
        assert!(matches!(err, EngineError::InvalidUrl(_)));

        let args = build_clip_args(Path::new("in.mp4"), Path::new("out.mp4"), 10, 25)
            .expect("valid range succeeds");
        assert!(args.contains(&"-ss".to_owned()));
        assert!(args.contains(&"10".to_owned()));
        assert!(args.contains(&"-to".to_owned()));
        assert!(args.contains(&"25".to_owned()));
        assert!(
            args.windows(2)
                .any(|w| w == ["-avoid_negative_ts", "make_zero"])
        );
        assert!(args.windows(2).any(|w| w == ["-movflags", "+faststart"]));

        let mkv_args = build_clip_args(Path::new("in.mp4"), Path::new("out.mkv"), 10, 25)
            .expect("mkv clip succeeds");
        assert!(
            mkv_args
                .windows(2)
                .any(|w| w == ["-avoid_negative_ts", "make_zero"])
        );
        assert!(!mkv_args.contains(&"-movflags".to_owned()));

        let mov_args = build_clip_args(Path::new("in.mp4"), Path::new("out.MOV"), 0, 5)
            .expect("uppercase mov clip succeeds");
        assert!(
            mov_args
                .windows(2)
                .any(|w| w == ["-movflags", "+faststart"])
        );
    }

    #[test]
    fn build_single_frame_args_omits_ss_at_zero_and_seeks_otherwise() {
        let zero =
            build_single_frame_args(Path::new("in.mp4"), Path::new("frame-001.jpg"), 0, 1280)
                .expect("zero ts succeeds");
        assert!(!zero.contains(&"-ss".to_owned()));
        assert!(zero.windows(2).any(|w| w == ["-frames:v", "1"]));
        assert!(zero.windows(2).any(|w| w == ["-q:v", "2"]));
        assert!(zero.contains(&"scale='min(1280,iw)':-2".to_owned()));
        assert_eq!(zero.last().map(String::as_str), Some("frame-001.jpg"));

        let seek =
            build_single_frame_args(Path::new("in.mp4"), Path::new("frame-002.jpg"), 45, 640)
                .expect("seek ts succeeds");
        let ss_pos = seek.iter().position(|a| a == "-ss").expect("-ss present");
        let i_pos = seek.iter().position(|a| a == "-i").expect("-i present");
        assert!(ss_pos < i_pos, "-ss must precede -i for fast input seeking");
        assert_eq!(seek[ss_pos + 1], "45");
        assert!(seek.contains(&"scale='min(640,iw)':-2".to_owned()));

        assert!(matches!(
            build_single_frame_args(Path::new("-bad.mp4"), Path::new("out.jpg"), 5, 640),
            Err(EngineError::InvalidArgument(_))
        ));
    }

    #[test]
    fn format_frame_output_path_handles_printf_placeholders() {
        assert_eq!(
            format_frame_output_path(Path::new("/tmp/out/frame-%03d.jpg"), 1),
            Some(PathBuf::from("/tmp/out/frame-001.jpg"))
        );
        assert_eq!(
            format_frame_output_path(Path::new("/tmp/out/frame-%d.jpg"), 12),
            Some(PathBuf::from("/tmp/out/frame-12.jpg"))
        );
        assert_eq!(
            format_frame_output_path(Path::new("/tmp/out/single.jpg"), 1),
            None
        );
    }

    #[test]
    fn build_interval_timestamps_respects_max_frames_and_duration() {
        assert_eq!(build_interval_timestamps(15, 4, None), vec![0, 15, 30, 45]);
        assert_eq!(
            build_interval_timestamps(15, 10, Some(35.0)),
            vec![0, 15, 30]
        );
        assert_eq!(build_interval_timestamps(60, 5, Some(10.0)), vec![0]);
    }

    #[test]
    fn extract_frames_real_ffmpeg_smoke_test_if_available() {
        let ffmpeg = Path::new("/opt/homebrew/bin/ffmpeg");
        if !ffmpeg.is_file() {
            return;
        }
        let dir = tempfile::TempDir::new().unwrap();
        let video = dir.path().join("sample.mp4");
        let make = CommandSpec {
            program: ffmpeg.to_path_buf(),
            args: vec![
                "-hide_banner".to_owned(),
                "-loglevel".to_owned(),
                "error".to_owned(),
                "-y".to_owned(),
                "-f".to_owned(),
                "lavfi".to_owned(),
                "-i".to_owned(),
                "testsrc=duration=3:size=320x240:rate=10".to_owned(),
                "-c:v".to_owned(),
                "libx264".to_owned(),
                "-pix_fmt".to_owned(),
                "yuv420p".to_owned(),
                video.display().to_string(),
            ],
            cwd: None,
            timeout: Duration::from_secs(15),
            max_stdout_bytes: 4096,
            max_stderr_bytes: 4096,
        };
        if run_command(&make, None).is_err() {
            return;
        }

        let pattern = dir.path().join("frame-%03d.jpg");
        let opts = FrameExtractOptions {
            every_seconds: None,
            timestamps_seconds: vec![2, 0, 1, 1],
            max_frames: 6,
            width: 160,
        };
        extract_frames(
            ffmpeg,
            &video,
            &pattern,
            &opts,
            Duration::from_secs(15),
            None,
        )
        .expect("fast seek frame extraction should succeed");
        for idx in 1..=3 {
            let path = dir.path().join(format!("frame-{idx:03}.jpg"));
            assert!(
                std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() > 0),
                "expected non-empty frame {}",
                path.display()
            );
        }
        assert!(!dir.path().join("frame-004.jpg").exists());

        let clipped = dir.path().join("clip.mp4");
        clip_media(
            ffmpeg,
            &video,
            &clipped,
            0,
            2,
            Duration::from_secs(15),
            None,
        )
        .expect("faststart clip should succeed");
        assert!(std::fs::metadata(&clipped).is_ok_and(|m| m.is_file() && m.len() > 0));
    }

    #[test]
    fn frames_args_enforce_max_frames_bound() {
        let default_opts = FrameExtractOptions::default();
        assert_eq!(default_opts.max_frames, 12);
        assert_eq!(default_opts.width, 1280);

        let too_many = FrameExtractOptions {
            every_seconds: None,
            timestamps_seconds: vec![1, 2, 3, 4],
            max_frames: 2,
            width: 1280,
        };
        let err = build_frames_args(Path::new("in.mp4"), Path::new("frame-%02d.jpg"), &too_many)
            .expect_err("exceeding max_frames must fail");
        assert!(matches!(err, EngineError::InvalidArgument(_)));

        let interval = FrameExtractOptions {
            every_seconds: Some(15),
            timestamps_seconds: Vec::new(),
            max_frames: 6,
            width: 640,
        };
        let args = build_frames_args(Path::new("in.mp4"), Path::new("frame-%02d.jpg"), &interval)
            .expect("interval options succeed");
        assert!(args.contains(&"fps=1/15,scale='min(640,iw)':-2".to_owned()));
        assert!(args.contains(&"6".to_owned()));
    }

    #[test]
    fn frames_args_use_fps_mode_vfr_and_special_case_timestamp_zero() {
        let opts = FrameExtractOptions {
            every_seconds: None,
            timestamps_seconds: vec![0, 5],
            max_frames: 4,
            width: 1280,
        };
        let args = build_frames_args(Path::new("in.mp4"), Path::new("frame-%02d.jpg"), &opts)
            .expect("timestamp zero succeeds");
        assert!(args.windows(2).any(|w| w == ["-fps_mode", "vfr"]));
        assert!(!args.contains(&"-vsync".to_owned()));
        assert!(
            args.windows(2)
                .any(|w| w == ["-protocol_whitelist", "file"])
        );
        assert!(
            args.iter()
                .any(|a| a.contains("eq(n\\,0)+lt(prev_t\\,5)*gte(t\\,5)"))
        );
    }

    #[test]
    fn contact_sheet_args_build_grid_and_reject_empty() {
        let err = build_contact_sheet_args(&[], Path::new("sheet.jpg"), 320)
            .expect_err("empty frames must fail");
        assert!(matches!(err, EngineError::InvalidArgument(_)));

        let frames = vec![
            PathBuf::from("frame-001.jpg"),
            PathBuf::from("frame-002.jpg"),
            PathBuf::from("frame-003.jpg"),
            PathBuf::from("frame-004.jpg"),
        ];
        let args = build_contact_sheet_args(&frames, Path::new("contact-sheet.jpg"), 320)
            .expect("contact sheet args build");
        assert!(
            args.windows(2)
                .any(|w| w == ["-protocol_whitelist", "file"])
        );
        assert!(args.iter().any(|a| a.contains("tile=2x2")));
        assert!(args.iter().any(|a| a.contains("concat=n=4:v=1:a=0")));
        assert_eq!(args.last().map(String::as_str), Some("contact-sheet.jpg"));
    }

    #[test]
    fn ffmpeg_args_reject_leading_dash_and_control_chars() {
        assert!(matches!(
            build_clip_args(Path::new("-malicious.mp4"), Path::new("out.mp4"), 0, 5),
            Err(EngineError::InvalidArgument(_))
        ));
        assert!(matches!(
            build_clip_args(Path::new("in.mp4"), Path::new("-out.mp4"), 0, 5),
            Err(EngineError::InvalidArgument(_))
        ));
        assert!(matches!(
            build_frames_args(
                Path::new("-malicious.mp4"),
                Path::new("frame-%02d.jpg"),
                &FrameExtractOptions::default(),
            ),
            Err(EngineError::InvalidArgument(_))
        ));
        assert!(matches!(
            build_frames_args(
                Path::new("in.mp4"),
                Path::new("bad\nname.jpg"),
                &FrameExtractOptions::default(),
            ),
            Err(EngineError::InvalidArgument(_))
        ));
    }

    #[test]
    fn fast_seek_threshold_guards_dense_short_and_tiny_extractions() {
        assert!(!should_use_fast_seek_for_interval(10, Some(300.0), 10));
        assert!(!should_use_fast_seek_for_interval(15, Some(59.0), 4));
        assert!(!should_use_fast_seek_for_interval(30, Some(120.0), 2));
        assert!(!should_use_fast_seek_for_interval(30, None, 2));
        assert!(should_use_fast_seek_for_interval(15, Some(60.0), 4));
        assert!(should_use_fast_seek_for_interval(15, None, 3));
    }

    #[test]
    fn audio_extract_format_round_trips_and_builds_expected_args() {
        for (raw, expected) in [
            ("wav", AudioExtractFormat::Wav),
            ("M4A", AudioExtractFormat::M4a),
            (" mp3 ", AudioExtractFormat::Mp3),
            ("flac", AudioExtractFormat::Flac),
        ] {
            let parsed: AudioExtractFormat = raw.parse().expect("valid audio format");
            assert_eq!(parsed, expected);
            assert_eq!(parsed.to_string(), parsed.as_str());
            assert_eq!(parsed.extension(), parsed.as_str());
        }
        assert!("ogg".parse::<AudioExtractFormat>().is_err());

        let wav = build_extract_audio_args(
            Path::new("in.mp4"),
            Path::new("out.wav"),
            AudioExtractFormat::Wav,
            true,
        )
        .expect("wav args succeed");
        assert!(wav.windows(2).any(|w| w == ["-protocol_whitelist", "file"]));
        assert!(wav.contains(&"-vn".to_owned()));
        assert!(wav.windows(2).any(|w| w == ["-ar", "16000"]));
        assert!(wav.windows(2).any(|w| w == ["-ac", "1"]));
        assert!(wav.windows(2).any(|w| w == ["-c:a", "pcm_s16le"]));
        assert_eq!(wav.last().map(String::as_str), Some("out.wav"));

        let m4a = build_extract_audio_args(
            Path::new("in.mp4"),
            Path::new("out.m4a"),
            AudioExtractFormat::M4a,
            false,
        )
        .expect("m4a args succeed");
        assert!(!m4a.contains(&"-ar".to_owned()));
        assert!(m4a.windows(2).any(|w| w == ["-c:a", "aac"]));
        assert!(m4a.windows(2).any(|w| w == ["-b:a", "192k"]));
        assert!(m4a.windows(2).any(|w| w == ["-movflags", "+faststart"]));

        let mp3 = build_extract_audio_args(
            Path::new("in.mp4"),
            Path::new("out.mp3"),
            AudioExtractFormat::Mp3,
            false,
        )
        .expect("mp3 args succeed");
        assert!(mp3.windows(2).any(|w| w == ["-c:a", "libmp3lame"]));
        assert!(mp3.windows(2).any(|w| w == ["-q:a", "2"]));

        let flac = build_extract_audio_args(
            Path::new("in.mp4"),
            Path::new("out.flac"),
            AudioExtractFormat::Flac,
            false,
        )
        .expect("flac args succeed");
        assert!(flac.windows(2).any(|w| w == ["-c:a", "flac"]));

        assert!(matches!(
            build_extract_audio_args(
                Path::new("-bad.mp4"),
                Path::new("out.wav"),
                AudioExtractFormat::Wav,
                true,
            ),
            Err(EngineError::InvalidArgument(_))
        ));
        assert!(matches!(
            build_extract_audio_args(
                Path::new("in.mp4"),
                Path::new("bad\n.wav"),
                AudioExtractFormat::Wav,
                true,
            ),
            Err(EngineError::InvalidArgument(_))
        ));
    }

    #[test]
    fn probe_media_codec_and_extract_audio_real_ffmpeg_smoke_test_if_available() {
        let ffmpeg = [
            "/opt/homebrew/bin/ffmpeg",
            "/usr/local/bin/ffmpeg",
            "/usr/bin/ffmpeg",
        ]
        .into_iter()
        .map(Path::new)
        .find(|p| p.is_file());
        let Some(ffmpeg) = ffmpeg else {
            return;
        };

        let dir = tempfile::TempDir::new().unwrap();
        let video = dir.path().join("sample.mp4");
        let make = CommandSpec {
            program: ffmpeg.to_path_buf(),
            args: vec![
                "-hide_banner".to_owned(),
                "-loglevel".to_owned(),
                "error".to_owned(),
                "-y".to_owned(),
                "-f".to_owned(),
                "lavfi".to_owned(),
                "-i".to_owned(),
                "testsrc=duration=1:size=160x120:rate=10".to_owned(),
                "-f".to_owned(),
                "lavfi".to_owned(),
                "-i".to_owned(),
                "sine=frequency=440:duration=1".to_owned(),
                "-c:v".to_owned(),
                "libx264".to_owned(),
                "-pix_fmt".to_owned(),
                "yuv420p".to_owned(),
                "-c:a".to_owned(),
                "aac".to_owned(),
                "-shortest".to_owned(),
                video.display().to_string(),
            ],
            cwd: None,
            timeout: Duration::from_secs(15),
            max_stdout_bytes: 4096,
            max_stderr_bytes: 4096,
        };
        if run_command(&make, None).is_err() {
            return;
        }

        assert_eq!(
            probe_media_codec(ffmpeg, &video, None).as_deref(),
            Some("h264")
        );

        let wav = dir.path().join("nested").join("audio.wav");
        let produced = extract_audio(
            ffmpeg,
            &video,
            &wav,
            AudioExtractFormat::Wav,
            true,
            Duration::from_secs(15),
            None,
        )
        .expect("extract_audio wav should succeed");
        assert_eq!(produced, wav);
        assert_eq!(
            probe_media_codec(ffmpeg, &wav, None).as_deref(),
            Some("pcm_s16le")
        );
    }
}
