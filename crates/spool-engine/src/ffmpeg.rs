//! `ffmpeg` argument builders and runners for clipping and bounded keyframe extraction.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use spool_core::validate_clip_range;

use crate::EngineError;
use crate::process::{
    CommandOutput, CommandSpec, DEFAULT_MAX_STDERR_BYTES, DEFAULT_MAX_STDOUT_BYTES, run_command,
};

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

/// Builds `ffmpeg` arguments for stream-copying a validated `[start_sec, end_sec]` clip.
pub fn build_clip_args(
    input: &Path,
    output: &Path,
    start_sec: u64,
    end_sec: u64,
) -> Result<Vec<String>, EngineError> {
    validate_clip_range(start_sec, end_sec, None)?;

    Ok(vec![
        "-hide_banner".to_owned(),
        "-loglevel".to_owned(),
        "error".to_owned(),
        "-y".to_owned(),
        "-ss".to_owned(),
        start_sec.to_string(),
        "-to".to_owned(),
        end_sec.to_string(),
        "-i".to_owned(),
        input.display().to_string(),
        "-c".to_owned(),
        "copy".to_owned(),
        output.display().to_string(),
    ])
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

    let scale = format!("scale='min({},iw)':-2", opts.width);
    let mut args = vec![
        "-hide_banner".to_owned(),
        "-loglevel".to_owned(),
        "error".to_owned(),
        "-y".to_owned(),
        "-i".to_owned(),
        input.display().to_string(),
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
            .map(|ts| format!("lt(prev_t\\,{ts})*gte(t\\,{ts})"))
            .collect::<Vec<_>>()
            .join("+");
        args.push("-vf".to_owned());
        args.push(format!("select='{expr}',{scale}"));
        args.push("-vsync".to_owned());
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

    args.push(output_pattern.display().to_string());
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
pub fn extract_frames(
    ffmpeg: &Path,
    input: &Path,
    output_pattern: &Path,
    opts: &FrameExtractOptions,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<CommandOutput, EngineError> {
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
}
