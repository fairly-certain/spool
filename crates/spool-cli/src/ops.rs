//! Shared application operations backing both the `spool` CLI and stdio MCP server.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use spool_core::{
    CoreError, clean_subtitles, parse_timestamp_seconds, sanitize_filename, validate_clip_range,
    validate_media_url,
};
use spool_engine::{EngineError, FrameExtractOptions, ToolDoctor};
use spool_protocol::{
    BrowserCookies, ClipId, ClipRecord, JobId, JobRecord, JobState, MediaId, MediaProbe,
    MediaRecord, OutputFormat, PlaylistEntry, Preset, SubscriptionId, SubscriptionRecord, ToolKind,
    ToolStatus, TranscriptSegment, VideoQuality,
};
use spool_store::{SpoolStore, StoreError};
use uuid::Uuid;

use crate::paths::SpoolPaths;

const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const GRAB_TIMEOUT: Duration = Duration::from_secs(3_600);
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(600);

/// Wall-clock timestamp helper isolated to satisfy `clippy::disallowed_methods`.
#[expect(
    clippy::disallowed_methods,
    reason = "home(cli-clock): wall clock timestamp for CLI/MCP operations"
)]
pub(crate) fn now_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    i64::try_from(millis).unwrap_or(i64::MAX)
}

/// Errors produced by CLI/MCP operations.
#[derive(Debug, thiserror::Error)]
pub(crate) enum OpsError {
    #[error("{0}")]
    Core(#[from] CoreError),
    #[error("{0}")]
    Store(#[from] StoreError),
    #[error("{0}")]
    Engine(#[from] EngineError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("not found: {0}")]
    NotFound(String),
}

/// Output format for transcript queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TranscriptFormat {
    Text,
    Timestamped,
    Json,
}

impl TranscriptFormat {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "text" | "plain" => Some(Self::Text),
            "timestamped" | "ts" => Some(Self::Timestamped),
            "json" => Some(Self::Json),
            _ => None,
        }
    }
}

/// Parameters for [`SpoolOps::grab`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct GrabRequest<'a> {
    pub url: &'a str,
    pub preset: Preset,
    pub quality: Option<VideoQuality>,
    pub output_format: Option<OutputFormat>,
    pub clip: Option<(&'a str, &'a str)>,
    pub output_dir: Option<&'a Path>,
    pub route: Option<&'a str>,
    pub cookies: BrowserCookies,
}

/// Result returned by [`SpoolOps::grab`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct GrabOutcome {
    pub job: JobRecord,
    pub media: Option<MediaRecord>,
    pub file_path: Option<String>,
    pub probe: Option<MediaProbe>,
}

/// Result returned by [`SpoolOps::transcript`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct TranscriptOutcome {
    pub source: String,
    pub media_id: Option<MediaId>,
    pub language: String,
    pub format: TranscriptFormat,
    pub plain_text: String,
    pub formatted: String,
    pub segments: Vec<TranscriptSegment>,
    pub truncated: bool,
    pub total_chars: usize,
}

/// Result returned by [`SpoolOps::frames`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct FramesOutcome {
    pub source: String,
    pub output_dir: String,
    pub frames: Vec<String>,
}

/// Result returned by [`SpoolOps::library_show`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct LibraryShowOutcome {
    pub media: MediaRecord,
    pub clips: Vec<ClipRecord>,
    pub has_transcript: bool,
    pub transcript_language: Option<String>,
}

/// Update result sub-payload for [`DoctorOutcome`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct DoctorUpdateOutcome {
    pub ok: bool,
    pub output: Option<String>,
    pub error: Option<String>,
}

/// Result returned by [`SpoolOps::doctor`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct DoctorOutcome {
    pub ok: bool,
    pub tools: Vec<ToolStatus>,
    pub update: Option<DoctorUpdateOutcome>,
}

/// Result returned by [`SpoolOps::clip`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ClipOutcome {
    pub id: ClipId,
    pub media_id: Option<MediaId>,
    pub start_seconds: u64,
    pub end_seconds: u64,
    pub file_path: String,
    pub created_at_ms: i64,
}

/// Per-subscription poll summary in [`SubPollItem`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SubPollItem {
    pub subscription_id: SubscriptionId,
    pub url: String,
    pub title: Option<String>,
    pub new_entries: Vec<PlaylistEntry>,
    pub skipped_existing: usize,
    pub grabbed: Vec<String>,
    pub error: Option<String>,
}

/// Result returned by [`SpoolOps::subs_poll`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SubPollReport {
    pub polled: usize,
    pub items: Vec<SubPollItem>,
}

/// Best-effort Unix socket ping telling a running `Spool.app` to reload its store snapshot.
#[cfg(unix)]
pub(crate) fn notify_desktop(paths: &SpoolPaths) {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    let sock_path = paths.data_dir.join("spool.sock");
    let Ok(mut stream) = UnixStream::connect(&sock_path) else {
        return;
    };
    drop(stream.set_nonblocking(true));
    drop(stream.write_all(b"reload\n"));
}

#[cfg(not(unix))]
pub(crate) fn notify_desktop(_paths: &SpoolPaths) {}

fn find_suite_bin(name: &str) -> Result<PathBuf, OpsError> {
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        let local_bin = PathBuf::from(home).join(".local").join("bin").join(name);
        if local_bin.is_file() {
            return Ok(local_bin);
        }
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(OpsError::NotFound(format!(
        "'{name}' binary not found in ~/.local/bin or PATH"
    )))
}

fn resolve_proxy(route: Option<&str>) -> Result<Option<String>, OpsError> {
    match route {
        Some(raw) => Ok(Some(spool_engine::resolve_route_proxy(raw)?)),
        None => Ok(None),
    }
}

/// Stateful coordinator owning the SQLite store, tool doctor, resolved paths, and optional agent name.
#[derive(Debug)]
pub(crate) struct SpoolOps {
    pub(crate) store: SpoolStore,
    pub(crate) doctor: ToolDoctor,
    pub(crate) paths: SpoolPaths,
    pub(crate) agent: Option<String>,
}

impl SpoolOps {
    pub(crate) fn new(
        store: SpoolStore,
        doctor: ToolDoctor,
        paths: SpoolPaths,
        agent: Option<String>,
    ) -> Self {
        Self {
            store,
            doctor,
            paths,
            agent: agent.and_then(|a| {
                let trimmed = a.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }),
        }
    }

    fn audit(&self, action: &str, target: &str) {
        if let Some(agent_name) = &self.agent
            && let Err(err) = self
                .store
                .record_agent_audit(agent_name, action, target, now_ms())
        {
            eprintln!("spool: failed to record agent audit: {err}");
        }
    }

    fn require_tool(&self, tool: ToolKind) -> Result<PathBuf, OpsError> {
        self.doctor.resolve_binary(tool).ok_or_else(|| {
            OpsError::Engine(EngineError::ToolUnavailable {
                tool,
                detail: format!(
                    "{} not found in search paths; run `spool doctor`",
                    tool.binary_name()
                ),
            })
        })
    }

    /// Probes metadata for a URL without downloading media.
    pub(crate) fn probe(
        &self,
        raw_url: &str,
        route: Option<&str>,
        cookies: BrowserCookies,
    ) -> Result<MediaProbe, OpsError> {
        let url = validate_media_url(raw_url)?;
        let proxy = resolve_proxy(route)?;
        self.audit("probe", url.as_str());
        let yt_dlp = self.require_tool(ToolKind::YtDlp)?;
        Ok(spool_engine::probe_url_with_options(
            &yt_dlp,
            &url,
            proxy.as_deref(),
            cookies,
            PROBE_TIMEOUT,
            None,
        )?)
    }

    /// Reads the most recent HTTP(S) URL from Shelf.
    pub(crate) fn read_url_from_shelf(&self) -> Result<String, OpsError> {
        let shelf_bin = find_suite_bin("shelf")?;
        Ok(spool_engine::read_url_from_shelf(&shelf_bin)?)
    }

    /// Sends text or a downloaded filepath to Shelf.
    pub(crate) fn send_text_to_shelf(&self, text: &str, label: &str) -> Result<(), OpsError> {
        let shelf_bin = find_suite_bin("shelf")?;
        Ok(spool_engine::send_text_to_shelf(&shelf_bin, text, label)?)
    }

    /// Offloads a grab to a remote provider via `sw`.
    pub(crate) fn grab_offload(
        &self,
        raw_url: &str,
        preset: Preset,
        provider: &str,
    ) -> Result<String, OpsError> {
        let url = validate_media_url(raw_url)?;
        self.audit("grab.offload", url.as_str());
        let sw_bin = find_suite_bin("sw")?;
        Ok(spool_engine::run_offload_grab(
            &sw_bin, provider, &url, preset,
        )?)
    }

    /// Queues, probes, downloads, and records a media item in SQLite.
    pub(crate) fn grab(&self, req: GrabRequest<'_>) -> Result<GrabOutcome, OpsError> {
        let url = validate_media_url(req.url)?;
        let proxy = resolve_proxy(req.route)?;
        let clip_range = match req.clip {
            Some((from_raw, to_raw)) => {
                let start = parse_timestamp_seconds(from_raw)?;
                let end = parse_timestamp_seconds(to_raw)?;
                validate_clip_range(start, end, None)?;
                Some((start, end))
            }
            None => None,
        };
        self.audit("grab", url.as_str());

        let created_at = now_ms();
        let job_id = JobId::new();
        let initial_job = JobRecord {
            id: job_id,
            url: url.as_str().to_owned(),
            preset: req.preset,
            quality: req.quality,
            output_format: req.output_format,
            cookies: req.cookies,
            state: JobState::Queued,
            source_agent: self.agent.clone(),
            media_id: None,
            output_path: None,
            error: None,
            title: None,
            uploader: None,
            duration_seconds: None,
            thumbnail_path: None,
            created_at_ms: created_at,
            updated_at_ms: created_at,
        };
        self.store.insert_job(&initial_job)?;

        let fail_job = |err_msg: &str| {
            if let Err(err) = self.store.transition_job(
                job_id,
                JobState::Failed,
                None,
                None,
                Some(err_msg),
                now_ms(),
            ) {
                eprintln!("spool: failed to mark job {job_id} as failed: {err}");
            }
        };

        let yt_dlp = match self.require_tool(ToolKind::YtDlp) {
            Ok(path) => path,
            Err(err) => {
                fail_job(&err.to_string());
                return Err(err);
            }
        };
        let js_runtime = self.doctor.resolve_js_runtime();
        let ffmpeg_status = self.doctor.probe_one(ToolKind::Ffmpeg);
        let ffmpeg_path = ffmpeg_status
            .available
            .then_some(ffmpeg_status.path)
            .flatten()
            .map(PathBuf::from);

        let target_dir = req.output_dir.unwrap_or(&self.paths.library_dir);
        if let Err(err) = fs::create_dir_all(target_dir) {
            let msg = format!(
                "failed to create output directory '{}': {err}",
                target_dir.display()
            );
            fail_job(&msg);
            return Err(OpsError::Io(err));
        }

        let _ = self
            .store
            .transition_job(job_id, JobState::Probing, None, None, None, now_ms())?;

        let probe = match spool_engine::probe_url_with_options(
            &yt_dlp,
            &url,
            proxy.as_deref(),
            req.cookies,
            PROBE_TIMEOUT,
            None,
        ) {
            Ok(p) => p,
            Err(err) => {
                let msg = err.to_string();
                fail_job(&msg);
                return Err(OpsError::Engine(err));
            }
        };

        let thumbnail_path = probe.thumbnail_url.as_deref().and_then(|thumb_url| {
            let dest = self
                .paths
                .data_dir
                .join("thumbs")
                .join(format!("{job_id}.img"));
            spool_engine::fetch_thumbnail(thumb_url, &dest)
                .ok()
                .map(|p| p.display().to_string())
        });
        if let Err(err) = self.store.update_job_metadata(
            job_id,
            Some(&probe.title),
            probe.uploader.as_deref(),
            probe.duration_seconds,
            thumbnail_path.as_deref(),
            now_ms(),
        ) {
            eprintln!("spool: failed to update job metadata for {job_id}: {err}");
        }

        let _ =
            self.store
                .transition_job(job_id, JobState::Downloading, None, None, None, now_ms())?;

        let grab_result = match spool_engine::grab_url_with_cookies(
            &yt_dlp,
            job_id,
            &url,
            req.preset,
            req.quality,
            req.output_format,
            target_dir,
            clip_range,
            js_runtime
                .as_ref()
                .map(|(tool, path)| (*tool, path.as_path())),
            ffmpeg_path.as_deref(),
            proxy.as_deref(),
            req.cookies,
            GRAB_TIMEOUT,
            None,
            |_event| {},
        ) {
            Ok(res) => res,
            Err(err) => {
                let msg = err.to_string();
                fail_job(&msg);
                return Err(OpsError::Engine(err));
            }
        };

        let file_path_str = grab_result.file_path.map(|p| p.display().to_string());
        let media = if req.preset == Preset::SubsOnly {
            None
        } else {
            let Some(ref path_str) = file_path_str else {
                let msg = "yt-dlp exited successfully but did not report an output file path";
                fail_job(msg);
                return Err(OpsError::Engine(EngineError::ParseError {
                    context: "yt-dlp output filepath".to_owned(),
                    detail: msg.to_owned(),
                }));
            };
            let meta = match fs::metadata(path_str) {
                Ok(m) if m.is_file() => m,
                Ok(_) => {
                    let msg = format!("reported output path is not a file: {path_str}");
                    fail_job(&msg);
                    return Err(OpsError::NotFound(msg));
                }
                Err(err) => {
                    let msg = format!("reported output file missing on disk ({path_str}): {err}");
                    fail_job(&msg);
                    return Err(OpsError::Io(err));
                }
            };
            let media_record = MediaRecord {
                id: MediaId::new(),
                url: url.as_str().to_owned(),
                title: probe.title.clone(),
                uploader: probe.uploader.clone(),
                duration_seconds: probe.duration_seconds,
                file_path: path_str.clone(),
                codec: None,
                size_bytes: meta.len(),
                thumbnail_path,
                created_at_ms: now_ms(),
            };
            self.store.insert_media(&media_record)?;
            Some(media_record)
        };

        let job = self.store.transition_job(
            job_id,
            JobState::Completed,
            file_path_str.as_deref(),
            media.as_ref().map(|m| m.id),
            None,
            now_ms(),
        )?;

        notify_desktop(&self.paths);

        Ok(GrabOutcome {
            job,
            media,
            file_path: file_path_str,
            probe: Some(probe),
        })
    }

    /// Loads a cached transcript by [`MediaId`] or fetches and cleans subtitles from a URL.
    pub(crate) fn transcript(
        &self,
        target: &str,
        language: &str,
        format: TranscriptFormat,
        max_chars: Option<usize>,
        range: Option<(&str, &str)>,
        cookies: BrowserCookies,
    ) -> Result<TranscriptOutcome, OpsError> {
        let trimmed = target.trim();
        let range_ms = match range {
            Some((from_raw, to_raw)) => {
                let start_s = parse_timestamp_seconds(from_raw)?;
                let end_s = parse_timestamp_seconds(to_raw)?;
                validate_clip_range(start_s, end_s, None)?;
                Some((start_s.saturating_mul(1000), end_s.saturating_mul(1000)))
            }
            None => None,
        };

        self.audit("transcript", trimmed);

        let (media_id, resolved_lang, all_segments) = if let Ok(uuid) = Uuid::parse_str(trimmed) {
            let id = MediaId(uuid);
            let record = match self.store.get_transcript(id, Some(language))? {
                Some(found) => found,
                None => self
                    .store
                    .get_transcript(id, None)?
                    .ok_or_else(|| OpsError::NotFound(format!("no cached transcript for {id}")))?,
            };
            (Some(id), record.language, record.segments)
        } else {
            let url = validate_media_url(trimmed)?;
            let yt_dlp = self.require_tool(ToolKind::YtDlp)?;
            let js_runtime = self.doctor.resolve_js_runtime();
            let temp_dir = tempfile::tempdir()?;
            let fetched = spool_engine::fetch_subtitles_with_cookies(
                &yt_dlp,
                &url,
                language,
                temp_dir.path(),
                js_runtime
                    .as_ref()
                    .map(|(tool, path)| (*tool, path.as_path())),
                cookies,
                None,
            )?;
            let (segments, _plain) = clean_subtitles(&fetched.raw);
            (None, fetched.language, segments)
        };

        let segments: Vec<TranscriptSegment> = match range_ms {
            Some((start_ms, end_ms)) => all_segments
                .into_iter()
                .filter(|seg| seg.end_ms > start_ms && seg.start_ms < end_ms)
                .collect(),
            None => all_segments,
        };

        let plain_text = segments
            .iter()
            .map(|seg| seg.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        let rendered = match format {
            TranscriptFormat::Text => plain_text.clone(),
            TranscriptFormat::Timestamped => segments
                .iter()
                .map(|seg| format!("[{}] {}", format_timestamp_ms(seg.start_ms), seg.text))
                .collect::<Vec<_>>()
                .join("\n"),
            TranscriptFormat::Json => {
                serde_json::to_string_pretty(&segments).unwrap_or_else(|_| "[]".to_owned())
            }
        };

        let (formatted, truncated, total_chars) = truncate_chars(&rendered, max_chars);

        Ok(TranscriptOutcome {
            source: trimmed.to_owned(),
            media_id,
            language: resolved_lang,
            format,
            plain_text,
            formatted,
            segments,
            truncated,
            total_chars,
        })
    }

    /// Cuts a `[from, to]` segment from a library item or local media file.
    pub(crate) fn clip(
        &self,
        target: &str,
        from: &str,
        to: &str,
        output: Option<&Path>,
    ) -> Result<ClipOutcome, OpsError> {
        let start_sec = parse_timestamp_seconds(from)?;
        let end_sec = parse_timestamp_seconds(to)?;
        let (media_id, input_path, duration) = self.resolve_media_target(target)?;
        validate_clip_range(start_sec, end_sec, duration)?;
        self.audit("clip", target.trim());

        let ffmpeg = self.require_tool(ToolKind::Ffmpeg)?;
        let output_path = match output {
            Some(path) => path.to_path_buf(),
            None => default_clip_output_path(&input_path, start_sec, end_sec),
        };
        if let Some(parent) = output_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let _ = spool_engine::clip_media(
            &ffmpeg,
            &input_path,
            &output_path,
            start_sec,
            end_sec,
            FFMPEG_TIMEOUT,
            None,
        )?;

        let outcome = ClipOutcome {
            id: ClipId::new(),
            media_id,
            start_seconds: start_sec,
            end_seconds: end_sec,
            file_path: output_path.display().to_string(),
            created_at_ms: now_ms(),
        };

        if let Some(id) = media_id {
            self.store.insert_clip(&ClipRecord {
                id: outcome.id,
                media_id: id,
                start_seconds: outcome.start_seconds,
                end_seconds: outcome.end_seconds,
                file_path: outcome.file_path.clone(),
                created_at_ms: outcome.created_at_ms,
            })?;
        }

        notify_desktop(&self.paths);

        Ok(outcome)
    }

    /// Extracts bounded JPEG keyframes from a library item or local media file.
    pub(crate) fn frames(
        &self,
        target: &str,
        every_seconds: Option<u64>,
        timestamps: &[String],
        max_frames: usize,
        width: u32,
        output_dir: Option<&Path>,
    ) -> Result<FramesOutcome, OpsError> {
        let (media_id, input_path, _duration) = self.resolve_media_target(target)?;
        self.audit("frames", target.trim());

        let mut timestamps_seconds = Vec::with_capacity(timestamps.len());
        for raw in timestamps {
            timestamps_seconds.push(parse_timestamp_seconds(raw)?);
        }

        let ffmpeg = self.require_tool(ToolKind::Ffmpeg)?;
        let out_dir = match output_dir {
            Some(dir) => dir.to_path_buf(),
            None => {
                let stem = input_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(sanitize_filename)
                    .unwrap_or_else(|| "media".to_owned());
                let suffix = media_id
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| now_ms().to_string());
                self.paths
                    .library_dir
                    .join("frames")
                    .join(format!("{stem}-{suffix}"))
            }
        };
        fs::create_dir_all(&out_dir)?;

        let pattern = out_dir.join("frame-%03d.jpg");
        let opts = FrameExtractOptions {
            every_seconds,
            timestamps_seconds,
            max_frames,
            width,
        };
        let _ = spool_engine::extract_frames(
            &ffmpeg,
            &input_path,
            &pattern,
            &opts,
            FFMPEG_TIMEOUT,
            None,
        )?;

        let mut frames = Vec::new();
        for entry in fs::read_dir(&out_dir)? {
            let entry = entry?;
            let path = entry.path();
            let is_jpg = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"));
            if path.is_file() && is_jpg {
                frames.push(path.display().to_string());
            }
        }
        frames.sort();

        Ok(FramesOutcome {
            source: input_path.display().to_string(),
            output_dir: out_dir.display().to_string(),
            frames,
        })
    }

    /// Lists queued/historical jobs ordered newest first.
    pub(crate) fn queue_list(
        &self,
        state: Option<JobState>,
        limit: usize,
    ) -> Result<Vec<JobRecord>, OpsError> {
        Ok(self.store.list_jobs(state, limit)?)
    }

    /// Transitions a job to `cancelled`.
    pub(crate) fn queue_cancel(&self, job_id: JobId) -> Result<JobRecord, OpsError> {
        self.audit("queue.cancel", &job_id.to_string());
        let job =
            self.store
                .transition_job(job_id, JobState::Cancelled, None, None, None, now_ms())?;
        notify_desktop(&self.paths);
        Ok(job)
    }

    /// Transitions a failed or cancelled job back to `queued`.
    pub(crate) fn queue_retry(&self, job_id: JobId) -> Result<JobRecord, OpsError> {
        self.audit("queue.retry", &job_id.to_string());
        let job =
            self.store
                .transition_job(job_id, JobState::Queued, None, None, None, now_ms())?;
        notify_desktop(&self.paths);
        Ok(job)
    }

    /// Removes a single job row from the queue without deleting media files.
    pub(crate) fn queue_rm(&self, job_id: JobId) -> Result<bool, OpsError> {
        self.audit("queue.rm", &job_id.to_string());
        let removed = self.store.delete_job(job_id)?;
        if removed {
            notify_desktop(&self.paths);
        }
        Ok(removed)
    }

    /// Clears jobs matching `state`, or all terminal/inactive states when `state` is `None`.
    pub(crate) fn queue_clear(&self, state: Option<JobState>) -> Result<usize, OpsError> {
        let target = state.map_or("terminal", JobState::as_str);
        self.audit("queue.clear", target);
        let cleared = match state {
            Some(single) => self.store.clear_jobs(&[single])?,
            None => self.store.clear_jobs(&[
                JobState::Completed,
                JobState::Failed,
                JobState::Cancelled,
            ])?,
        };
        if cleared > 0 {
            notify_desktop(&self.paths);
        }
        Ok(cleared)
    }

    /// Lists media items in the local library ordered newest first.
    pub(crate) fn library_list(&self, limit: usize) -> Result<Vec<MediaRecord>, OpsError> {
        Ok(self.store.list_media(limit)?)
    }

    /// Runs a safe FTS5 full-text search across cached transcripts.
    pub(crate) fn library_search(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<spool_protocol::TranscriptSearchHit>, OpsError> {
        if query.trim().is_empty() {
            return Err(OpsError::InvalidArgument(
                "search query must not be empty".to_owned(),
            ));
        }
        Ok(self.store.search_transcripts(query, limit)?)
    }

    /// Shows a media item together with its clips and transcript availability.
    pub(crate) fn library_show(&self, media_id: MediaId) -> Result<LibraryShowOutcome, OpsError> {
        let media = self
            .store
            .get_media(media_id)?
            .ok_or_else(|| OpsError::NotFound(format!("media item not found: {media_id}")))?;
        let clips = self.store.list_clips(media_id)?;
        let transcript = self.store.get_transcript(media_id, None)?;
        Ok(LibraryShowOutcome {
            media,
            clips,
            has_transcript: transcript.is_some(),
            transcript_language: transcript.map(|t| t.language),
        })
    }

    /// Removes a media item and cascades to its transcripts and clips.
    pub(crate) fn library_rm(&self, media_id: MediaId) -> Result<bool, OpsError> {
        self.audit("library.rm", &media_id.to_string());
        let removed = self.store.delete_media(media_id)?;
        if removed {
            notify_desktop(&self.paths);
        }
        Ok(removed)
    }

    /// Adds a channel or playlist subscription to SQLite.
    pub(crate) fn subs_add(
        &self,
        raw_url: &str,
        preset: Preset,
        title: Option<&str>,
    ) -> Result<SubscriptionRecord, OpsError> {
        let url = validate_media_url(raw_url)?;
        self.audit("subs.add", url.as_str());
        let record = SubscriptionRecord {
            id: SubscriptionId::new(),
            url: url.as_str().to_owned(),
            title: title.and_then(|t| {
                let trimmed = t.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }),
            preset,
            last_checked_ms: None,
            created_at_ms: now_ms(),
        };
        self.store.insert_subscription(&record)?;
        notify_desktop(&self.paths);
        Ok(record)
    }

    /// Lists all configured subscriptions ordered newest first.
    pub(crate) fn subs_list(&self) -> Result<Vec<SubscriptionRecord>, OpsError> {
        Ok(self.store.list_subscriptions()?)
    }

    /// Removes a subscription by ID.
    pub(crate) fn subs_rm(&self, id: SubscriptionId) -> Result<bool, OpsError> {
        self.audit("subs.rm", &id.to_string());
        let removed = self.store.delete_subscription(id)?;
        if removed {
            notify_desktop(&self.paths);
        }
        Ok(removed)
    }

    /// Polls every subscription for unseen entries and optionally grabs them.
    pub(crate) fn subs_poll(
        &self,
        limit: usize,
        route: Option<&str>,
        grab: bool,
    ) -> Result<SubPollReport, OpsError> {
        let proxy = resolve_proxy(route)?;
        let subs = self.store.list_subscriptions()?;
        self.audit("subs.poll", &format!("count={}", subs.len()));
        if subs.is_empty() {
            return Ok(SubPollReport {
                polled: 0,
                items: Vec::new(),
            });
        }

        let yt_dlp = self.require_tool(ToolKind::YtDlp)?;
        let mut items = Vec::with_capacity(subs.len());

        for sub in subs {
            let poll_res = (|| -> Result<(Vec<PlaylistEntry>, usize, Vec<String>), OpsError> {
                let sub_url = validate_media_url(&sub.url)?;
                let entries = spool_engine::list_playlist_entries(
                    &yt_dlp,
                    &sub_url,
                    limit,
                    proxy.as_deref(),
                    None,
                )?;

                let mut new_entries = Vec::new();
                let mut skipped_existing = 0usize;
                for entry in entries {
                    if self.store.has_media_url(&entry.url)? {
                        skipped_existing += 1;
                    } else {
                        new_entries.push(entry);
                    }
                }

                let mut grabbed = Vec::new();
                if grab {
                    for entry in &new_entries {
                        let outcome = self.grab(GrabRequest {
                            url: &entry.url,
                            preset: sub.preset,
                            quality: None,
                            output_format: None,
                            clip: None,
                            output_dir: None,
                            route,
                            cookies: BrowserCookies::None,
                        })?;
                        grabbed.push(outcome.file_path.unwrap_or_else(|| entry.url.clone()));
                    }
                }

                self.store.mark_subscription_checked(sub.id, now_ms())?;
                Ok((new_entries, skipped_existing, grabbed))
            })();

            match poll_res {
                Ok((new_entries, skipped_existing, grabbed)) => {
                    items.push(SubPollItem {
                        subscription_id: sub.id,
                        url: sub.url,
                        title: sub.title,
                        new_entries,
                        skipped_existing,
                        grabbed,
                        error: None,
                    });
                }
                Err(err) => {
                    items.push(SubPollItem {
                        subscription_id: sub.id,
                        url: sub.url,
                        title: sub.title,
                        new_entries: Vec::new(),
                        skipped_existing: 0,
                        grabbed: Vec::new(),
                        error: Some(err.to_string()),
                    });
                }
            }
        }

        notify_desktop(&self.paths);

        Ok(SubPollReport {
            polled: items.len(),
            items,
        })
    }

    /// Runs tool health checks (and optional `yt-dlp` update/install) and persists results.
    pub(crate) fn doctor(&self, update: bool) -> Result<DoctorOutcome, OpsError> {
        self.audit("doctor", if update { "update" } else { "check" });
        let update_outcome = if update {
            Some(match self.doctor.update_yt_dlp() {
                Ok(msg) => DoctorUpdateOutcome {
                    ok: true,
                    output: Some(msg),
                    error: None,
                },
                Err(err) => DoctorUpdateOutcome {
                    ok: false,
                    output: None,
                    error: Some(err.to_string()),
                },
            })
        } else {
            None
        };

        let report = self.doctor.probe_all();
        let checked_at = now_ms();
        for status in &report.tools {
            self.store.record_tool_status(status, checked_at)?;
        }

        let update_failed = matches!(&update_outcome, Some(u) if !u.ok);
        Ok(DoctorOutcome {
            ok: report.all_available() && !update_failed,
            tools: report.tools,
            update: update_outcome,
        })
    }

    fn resolve_media_target(
        &self,
        target: &str,
    ) -> Result<(Option<MediaId>, PathBuf, Option<u64>), OpsError> {
        let trimmed = target.trim();
        if let Ok(uuid) = Uuid::parse_str(trimmed) {
            let id = MediaId(uuid);
            let media = self
                .store
                .get_media(id)?
                .ok_or_else(|| OpsError::NotFound(format!("media item not found: {id}")))?;
            let path = PathBuf::from(&media.file_path);
            if !path.is_file() {
                return Err(OpsError::NotFound(format!(
                    "media file missing on disk: {}",
                    path.display()
                )));
            }
            return Ok((Some(id), path, media.duration_seconds));
        }

        let path = PathBuf::from(trimmed);
        if !path.is_file() {
            return Err(OpsError::NotFound(format!(
                "file not found: {}",
                path.display()
            )));
        }
        Ok((None, path, None))
    }
}

/// Parses a `START-END` range specification (e.g. `01:00-02:30`).
pub(crate) fn parse_range(raw: &str) -> Result<(&str, &str), OpsError> {
    let trimmed = raw.trim();
    let (start, end) = trimmed.split_once('-').ok_or_else(|| {
        OpsError::InvalidArgument(format!("invalid range '{raw}' (expected START-END)"))
    })?;
    let start = start.trim();
    let end = end.trim();
    if start.is_empty() || end.is_empty() {
        return Err(OpsError::InvalidArgument(format!(
            "invalid range '{raw}' (expected START-END)"
        )));
    }
    Ok((start, end))
}

fn default_clip_output_path(input: &Path, start_sec: u64, end_sec: u64) -> PathBuf {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("media");
    let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    let filename = format!("{stem}-clip-{start_sec}-{end_sec}.{ext}");
    match input.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(filename),
        _ => PathBuf::from(filename),
    }
}

fn format_timestamp_ms(ms: u64) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours:02}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

fn truncate_chars(input: &str, max_chars: Option<usize>) -> (String, bool, usize) {
    let total = input.chars().count();
    let Some(limit) = max_chars else {
        return (input.to_owned(), false, total);
    };
    if total <= limit {
        return (input.to_owned(), false, total);
    }
    let truncated: String = input.chars().take(limit).collect();
    (truncated, true, total)
}
