//! Shared application operations backing both the `spool` CLI and stdio MCP server.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use spool_core::{
    CoreError, clean_subtitles, parse_timestamp_seconds, sanitize_filename, validate_clip_range,
    validate_media_url,
};
use spool_engine::{EngineError, FrameExtractOptions, InlineMediaMeta, ToolDoctor};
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
const MAX_POLL_WORKERS: usize = 4;

static NEXT_INFO_DIR: AtomicU64 = AtomicU64::new(0);

struct TempInfoDir {
    path: PathBuf,
}

impl TempInfoDir {
    fn create() -> std::io::Result<Self> {
        let seq = NEXT_INFO_DIR.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("spool-info-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempInfoDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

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
    /// When `true`, ask `yt-dlp` to emit `.info.json` and parse the full [`MediaProbe`]
    /// (formats, chapters, subtitle languages). CLI human-text mode sets this to `false`
    /// to skip writing and parsing large `.info.json` files.
    pub include_full_probe: bool,
}

impl Default for GrabRequest<'_> {
    fn default() -> Self {
        Self {
            url: "",
            preset: Preset::Best,
            quality: None,
            output_format: None,
            clip: None,
            output_dir: None,
            route: None,
            cookies: BrowserCookies::None,
            include_full_probe: true,
        }
    }
}

/// Result returned by [`SpoolOps::grab`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct GrabOutcome {
    pub job: JobRecord,
    pub media: Option<MediaRecord>,
    pub file_path: Option<String>,
    pub probe: Option<MediaProbe>,
}

/// Per-URL outcome entry returned by [`SpoolOps::grab_batch`].
pub(crate) type GrabBatchItem = (String, Result<GrabOutcome, OpsError>);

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
    // Best-effort wake: the desktop app may not be running or may close the socket
    // before reading, so non-blocking mode and write errors are intentionally ignored.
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
    resolved_js_runtime: OnceLock<Option<(ToolKind, PathBuf)>>,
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
            resolved_js_runtime: OnceLock::new(),
        }
    }

    fn resolve_js_runtime(&self) -> Option<(ToolKind, &Path)> {
        self.resolved_js_runtime
            .get_or_init(|| self.doctor.resolve_js_runtime())
            .as_ref()
            .map(|(tool, path)| (*tool, path.as_path()))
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
    pub(crate) fn read_url_from_shelf() -> Result<String, OpsError> {
        let shelf_bin = find_suite_bin("shelf")?;
        Ok(spool_engine::read_url_from_shelf(&shelf_bin)?)
    }

    /// Sends text or a downloaded filepath to Shelf.
    pub(crate) fn send_text_to_shelf(text: &str, label: &str) -> Result<(), OpsError> {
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

    /// Queues, downloads, and records a media item in SQLite using a single `yt-dlp` pass.
    pub(crate) fn grab(&self, req: GrabRequest<'_>) -> Result<GrabOutcome, OpsError> {
        let yt_dlp = self.require_tool(ToolKind::YtDlp);
        let js_runtime = self.resolve_js_runtime();
        let ffmpeg_path = self.doctor.resolve_binary(ToolKind::Ffmpeg);
        self.grab_with_tools(req, yt_dlp, js_runtime, ffmpeg_path.as_deref())
    }

    /// Runs multiple grabs concurrently with bounded parallelism, sharing resolved tool paths.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors GrabRequest fields across a URL slice and concurrency bound"
    )]
    pub(crate) fn grab_batch(
        &self,
        urls: &[String],
        preset: Preset,
        quality: Option<VideoQuality>,
        output_format: Option<OutputFormat>,
        clip: Option<(&str, &str)>,
        output_dir: Option<&Path>,
        route: Option<&str>,
        cookies: BrowserCookies,
        include_full_probe: bool,
        concurrency: usize,
    ) -> Result<Vec<GrabBatchItem>, OpsError> {
        let requests: Vec<GrabRequest<'_>> = urls
            .iter()
            .map(|url| GrabRequest {
                url,
                preset,
                quality,
                output_format,
                clip,
                output_dir,
                route,
                cookies,
                include_full_probe,
            })
            .collect();
        self.grab_requests(&requests, concurrency)
    }

    fn grab_requests(
        &self,
        requests: &[GrabRequest<'_>],
        concurrency: usize,
    ) -> Result<Vec<GrabBatchItem>, OpsError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let worker_count = concurrency.max(1).min(requests.len());
        let yt_dlp = self.require_tool(ToolKind::YtDlp)?;
        let js_runtime_owned = self
            .resolve_js_runtime()
            .map(|(tool, path)| (tool, path.to_path_buf()));
        let ffmpeg_path = self.doctor.resolve_binary(ToolKind::Ffmpeg);
        let next_idx = AtomicUsize::new(0);

        let batches = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..worker_count)
                .map(|_| {
                    let yt_dlp = &yt_dlp;
                    let js_runtime_owned = &js_runtime_owned;
                    let ffmpeg_path = &ffmpeg_path;
                    let paths = &self.paths;
                    let agent = &self.agent;
                    let next_idx = &next_idx;
                    scope.spawn(move || -> Vec<(usize, Result<GrabOutcome, OpsError>)> {
                        let mut local = Vec::new();
                        let worker_ops = SpoolStore::open(&paths.db_path).map(|store| {
                            let doctor = ToolDoctor::standard();
                            Self::new(store, doctor, paths.clone(), agent.clone())
                        });
                        let js_runtime = js_runtime_owned
                            .as_ref()
                            .map(|(tool, path)| (*tool, path.as_path()));
                        loop {
                            let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                            if idx >= requests.len() {
                                break;
                            }
                            let res = match &worker_ops {
                                Ok(ops) => ops.grab_with_tools(
                                    requests[idx],
                                    Ok(yt_dlp.clone()),
                                    js_runtime,
                                    ffmpeg_path.as_deref(),
                                ),
                                Err(err) => Err(OpsError::InvalidArgument(format!(
                                    "failed to open store for worker: {err}"
                                ))),
                            };
                            local.push((idx, res));
                        }
                        local
                    })
                })
                .collect();

            let mut all = Vec::with_capacity(handles.len());
            for handle in handles {
                if let Ok(local) = handle.join() {
                    all.push(local);
                }
            }
            all
        });

        let mut ordered: Vec<Option<Result<GrabOutcome, OpsError>>> =
            (0..requests.len()).map(|_| None).collect();
        for local in batches {
            for (idx, res) in local {
                if let Some(slot) = ordered.get_mut(idx) {
                    *slot = Some(res);
                }
            }
        }

        let mut out = Vec::with_capacity(requests.len());
        for (req, slot) in requests.iter().zip(ordered) {
            let res = slot.unwrap_or_else(|| {
                Err(OpsError::InvalidArgument(
                    "grab worker did not return a result".to_owned(),
                ))
            });
            out.push((req.url.to_owned(), res));
        }
        Ok(out)
    }

    fn grab_with_tools(
        &self,
        req: GrabRequest<'_>,
        yt_dlp_res: Result<PathBuf, OpsError>,
        js_runtime: Option<(ToolKind, &Path)>,
        ffmpeg_path: Option<&Path>,
    ) -> Result<GrabOutcome, OpsError> {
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

        let yt_dlp = match yt_dlp_res {
            Ok(path) => path,
            Err(err) => {
                fail_job(&err.to_string());
                return Err(err);
            }
        };

        let target_dir = req.output_dir.unwrap_or(&self.paths.library_dir);
        if let Err(err) = fs::create_dir_all(target_dir) {
            let msg = format!(
                "failed to create output directory '{}': {err}",
                target_dir.display()
            );
            fail_job(&msg);
            return Err(OpsError::Io(err));
        }

        let info_dir = if req.include_full_probe {
            match TempInfoDir::create() {
                Ok(dir) => Some(dir),
                Err(err) => {
                    let msg = format!("failed to create temp info directory: {err}");
                    fail_job(&msg);
                    return Err(OpsError::Io(err));
                }
            }
        } else {
            None
        };

        drop(
            self.store
                .transition_job(job_id, JobState::Probing, None, None, None, now_ms())?,
        );

        let thumbs_dir = self.paths.data_dir.join("thumbs");
        let mut entered_downloading = false;
        let mut spawned_thumb = false;

        let (grab_res, scoped_thumb_path) = std::thread::scope(|scope| {
            let mut thumb_handle: Option<std::thread::ScopedJoinHandle<'_, Option<String>>> = None;
            let res = spool_engine::grab_url_single_pass(
                &yt_dlp,
                job_id,
                &url,
                req.preset,
                req.quality,
                req.output_format,
                target_dir,
                clip_range,
                js_runtime,
                ffmpeg_path,
                proxy.as_deref(),
                req.cookies,
                info_dir.as_ref().map(TempInfoDir::path),
                GRAB_TIMEOUT,
                None,
                |_event| {},
                |meta: InlineMediaMeta| {
                    if thumb_handle.is_none()
                        && let Some(thumb_url) = meta.thumbnail_url.clone()
                    {
                        let dest = thumbs_dir.join(format!("{job_id}.img"));
                        spawned_thumb = true;
                        thumb_handle = Some(scope.spawn(move || {
                            spool_engine::fetch_thumbnail(&thumb_url, &dest)
                                .ok()
                                .map(|p| p.display().to_string())
                        }));
                    }
                    if let Err(err) = self.store.update_job_metadata(
                        job_id,
                        meta.title.as_deref(),
                        meta.uploader.as_deref(),
                        meta.duration_seconds,
                        None,
                        now_ms(),
                    ) {
                        eprintln!("spool: failed to update job metadata for {job_id}: {err}");
                    }
                    if !entered_downloading {
                        if let Err(err) = self.store.transition_job(
                            job_id,
                            JobState::Downloading,
                            None,
                            None,
                            None,
                            now_ms(),
                        ) {
                            eprintln!(
                                "spool: failed to transition job {job_id} to downloading: {err}"
                            );
                        } else {
                            entered_downloading = true;
                        }
                    }
                },
            );
            let joined_thumb = thumb_handle.take().and_then(|h| h.join().ok().flatten());
            (res, joined_thumb)
        });

        let outcome = match grab_res {
            Ok(res) => res,
            Err(err) => {
                let msg = err.to_string();
                fail_job(&msg);
                return Err(OpsError::Engine(err));
            }
        };

        let probe = outcome.probe.or_else(|| {
            outcome.meta.map(|meta| MediaProbe {
                url: url.as_str().to_owned(),
                id: None,
                title: meta.title.unwrap_or_else(|| url.as_str().to_owned()),
                uploader: meta.uploader,
                duration_seconds: meta.duration_seconds,
                thumbnail_url: meta.thumbnail_url,
                chapters: Vec::new(),
                formats: Vec::new(),
                subtitle_languages: Vec::new(),
            })
        });

        let thumbnail_path = if spawned_thumb {
            scoped_thumb_path
        } else {
            probe
                .as_ref()
                .and_then(|p| p.thumbnail_url.as_deref())
                .and_then(|thumb_url| {
                    let dest = thumbs_dir.join(format!("{job_id}.img"));
                    spool_engine::fetch_thumbnail(thumb_url, &dest)
                        .ok()
                        .map(|p| p.display().to_string())
                })
        };

        let resolved_title = probe
            .as_ref()
            .map_or_else(|| url.as_str(), |p| p.title.as_str());
        let resolved_uploader = probe.as_ref().and_then(|p| p.uploader.as_deref());
        let resolved_duration = probe.as_ref().and_then(|p| p.duration_seconds);
        if let Err(err) = self.store.update_job_metadata(
            job_id,
            Some(resolved_title),
            resolved_uploader,
            resolved_duration,
            thumbnail_path.as_deref(),
            now_ms(),
        ) {
            eprintln!("spool: failed to update job metadata for {job_id}: {err}");
        }

        let file_path_str = outcome.grab.file_path.map(|p| p.display().to_string());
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
                title: resolved_title.to_owned(),
                uploader: resolved_uploader.map(str::to_owned),
                duration_seconds: resolved_duration,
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
            probe,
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
            let js_runtime = self.resolve_js_runtime();
            let temp_dir = tempfile::tempdir()?;
            let fetched = spool_engine::fetch_subtitles_with_cookies(
                &yt_dlp,
                &url,
                language,
                temp_dir.path(),
                js_runtime,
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

        let (formatted, truncated, total_chars) =
            format_transcript_output(format, &plain_text, &segments, max_chars);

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
        let output_path = output.map_or_else(
            || default_clip_output_path(&input_path, start_sec, end_sec),
            Path::to_path_buf,
        );
        if let Some(parent) = output_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        drop(spool_engine::clip_media(
            &ffmpeg,
            &input_path,
            &output_path,
            start_sec,
            end_sec,
            FFMPEG_TIMEOUT,
            None,
        )?);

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
        let (media_id, input_path, duration) = self.resolve_media_target(target)?;
        self.audit("frames", target.trim());

        let mut timestamps_seconds = Vec::with_capacity(timestamps.len());
        for raw in timestamps {
            timestamps_seconds.push(parse_timestamp_seconds(raw)?);
        }

        let ffmpeg = self.require_tool(ToolKind::Ffmpeg)?;
        let out_dir = output_dir.map_or_else(
            || {
                let stem = input_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map_or_else(|| "media".to_owned(), sanitize_filename);
                let suffix = media_id.map_or_else(|| now_ms().to_string(), |id| id.to_string());
                self.paths
                    .library_dir
                    .join("frames")
                    .join(format!("{stem}-{suffix}"))
            },
            Path::to_path_buf,
        );
        fs::create_dir_all(&out_dir)?;

        let pattern = out_dir.join("frame-%03d.jpg");
        let opts = FrameExtractOptions {
            every_seconds,
            timestamps_seconds,
            max_frames,
            width,
        };
        drop(spool_engine::extract_frames_with_duration(
            &ffmpeg,
            &input_path,
            &pattern,
            &opts,
            duration,
            FFMPEG_TIMEOUT,
            None,
        )?);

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
        let transcript_language = self.store.get_transcript_language(media_id)?;
        Ok(LibraryShowOutcome {
            media,
            clips,
            has_transcript: transcript_language.is_some(),
            transcript_language,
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
        let worker_count = subs.len().min(MAX_POLL_WORKERS);
        let next_idx = AtomicUsize::new(0);
        let batches = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..worker_count)
                .map(|_| {
                    let yt_dlp = &yt_dlp;
                    let proxy = proxy.as_deref();
                    let subs = &subs;
                    let next_idx = &next_idx;
                    scope.spawn(
                        move || -> Vec<(usize, Result<Vec<PlaylistEntry>, String>)> {
                            let mut local = Vec::new();
                            loop {
                                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                                if idx >= subs.len() {
                                    break;
                                }
                                let sub = &subs[idx];
                                let res = validate_media_url(&sub.url)
                                    .map_err(|err| err.to_string())
                                    .and_then(|sub_url| {
                                        spool_engine::list_playlist_entries(
                                            yt_dlp, &sub_url, limit, proxy, None,
                                        )
                                        .map_err(|err| err.to_string())
                                    });
                                local.push((idx, res));
                            }
                            local
                        },
                    )
                })
                .collect();

            let mut all = Vec::with_capacity(handles.len());
            for handle in handles {
                if let Ok(local) = handle.join() {
                    all.push(local);
                }
            }
            all
        });

        let mut fetched: Vec<Option<Result<Vec<PlaylistEntry>, String>>> = vec![None; subs.len()];
        for local in batches {
            for (idx, res) in local {
                if let Some(slot) = fetched.get_mut(idx) {
                    *slot = Some(res);
                }
            }
        }

        let mut pending: Vec<PendingSubPoll> = Vec::with_capacity(subs.len());
        for (sub, fetch_slot) in subs.into_iter().zip(fetched) {
            let poll_res = (|| -> Result<(Vec<PlaylistEntry>, usize), OpsError> {
                let entries = fetch_slot
                    .unwrap_or_else(|| {
                        Err("subscription poll worker did not return a result".to_owned())
                    })
                    .map_err(OpsError::InvalidArgument)?;

                let mut new_entries = Vec::new();
                let mut skipped_existing = 0usize;
                for entry in entries.into_iter().take(limit) {
                    if self.store.has_media_url(&entry.url)? {
                        skipped_existing += 1;
                    } else {
                        new_entries.push(entry);
                    }
                }
                Ok((new_entries, skipped_existing))
            })();

            match poll_res {
                Ok((new_entries, skipped_existing)) => pending.push(PendingSubPoll::Ready {
                    sub,
                    new_entries,
                    skipped_existing,
                }),
                Err(err) => pending.push(PendingSubPoll::Failed(SubPollItem {
                    subscription_id: sub.id,
                    url: sub.url,
                    title: sub.title,
                    new_entries: Vec::new(),
                    skipped_existing: 0,
                    grabbed: Vec::new(),
                    error: Some(err.to_string()),
                })),
            }
        }

        let grab_results: HashMap<String, Result<String, String>> = if grab {
            let unique_grabs = collect_unique_poll_grabs(&pending);
            if unique_grabs.is_empty() {
                HashMap::new()
            } else {
                let requests: Vec<GrabRequest<'_>> = unique_grabs
                    .iter()
                    .map(|(url, preset)| GrabRequest {
                        url,
                        preset: *preset,
                        route,
                        include_full_probe: false,
                        ..GrabRequest::default()
                    })
                    .collect();
                self.grab_requests(&requests, MAX_POLL_WORKERS)?
                    .into_iter()
                    .map(|(url, res)| {
                        let mapped = res
                            .map(|outcome| outcome.file_path.unwrap_or_else(|| url.clone()))
                            .map_err(|err| err.to_string());
                        (url, mapped)
                    })
                    .collect()
            }
        } else {
            HashMap::new()
        };

        let mut items = Vec::with_capacity(pending.len());
        for slot in pending {
            let item = match slot {
                PendingSubPoll::Failed(failed_item) => failed_item,
                PendingSubPoll::Ready {
                    sub,
                    new_entries,
                    skipped_existing,
                } => match resolve_sub_poll_grabs(&new_entries, grab, &grab_results) {
                    Ok(grabbed) => match self.store.mark_subscription_checked(sub.id, now_ms()) {
                        Ok(()) => SubPollItem {
                            subscription_id: sub.id,
                            url: sub.url,
                            title: sub.title,
                            new_entries,
                            skipped_existing,
                            grabbed,
                            error: None,
                        },
                        Err(err) => SubPollItem {
                            subscription_id: sub.id,
                            url: sub.url,
                            title: sub.title,
                            new_entries: Vec::new(),
                            skipped_existing: 0,
                            grabbed: Vec::new(),
                            error: Some(err.to_string()),
                        },
                    },
                    Err(err_msg) => SubPollItem {
                        subscription_id: sub.id,
                        url: sub.url,
                        title: sub.title,
                        new_entries: Vec::new(),
                        skipped_existing: 0,
                        grabbed: Vec::new(),
                        error: Some(err_msg),
                    },
                },
            };
            items.push(item);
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
        self.store.record_tool_statuses(&report.tools)?;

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

enum PendingSubPoll {
    Ready {
        sub: SubscriptionRecord,
        new_entries: Vec<PlaylistEntry>,
        skipped_existing: usize,
    },
    Failed(SubPollItem),
}

fn collect_unique_poll_grabs(pending: &[PendingSubPoll]) -> Vec<(String, Preset)> {
    let mut unique_grabs = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for slot in pending {
        let PendingSubPoll::Ready {
            sub, new_entries, ..
        } = slot
        else {
            continue;
        };
        for entry in new_entries {
            seen.entry(entry.url.clone()).or_insert_with(|| {
                let idx = unique_grabs.len();
                unique_grabs.push((entry.url.clone(), sub.preset));
                idx
            });
        }
    }
    unique_grabs
}

fn resolve_sub_poll_grabs(
    new_entries: &[PlaylistEntry],
    grab: bool,
    grab_results: &HashMap<String, Result<String, String>>,
) -> Result<Vec<String>, String> {
    if !grab {
        return Ok(Vec::new());
    }
    let mut grabbed = Vec::with_capacity(new_entries.len());
    let mut errors = Vec::new();
    for entry in new_entries {
        match grab_results.get(&entry.url) {
            Some(Ok(path)) => grabbed.push(path.clone()),
            Some(Err(err)) => errors.push(err.clone()),
            None => errors.push(format!(
                "grab worker did not return a result for {}",
                entry.url
            )),
        }
    }
    if errors.is_empty() {
        Ok(grabbed)
    } else {
        Err(errors.join("; "))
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

fn format_transcript_output(
    format: TranscriptFormat,
    plain_text: &str,
    segments: &[TranscriptSegment],
    max_chars: Option<usize>,
) -> (String, bool, usize) {
    match format {
        TranscriptFormat::Text => truncate_chars(plain_text, max_chars),
        TranscriptFormat::Timestamped => {
            let rendered = segments
                .iter()
                .map(|seg| format!("[{}] {}", format_timestamp_ms(seg.start_ms), seg.text))
                .collect::<Vec<_>>()
                .join("\n");
            truncate_chars(&rendered, max_chars)
        }
        TranscriptFormat::Json => truncate_json_segments(segments, max_chars),
    }
}

fn truncate_json_segments(
    segments: &[TranscriptSegment],
    max_chars: Option<usize>,
) -> (String, bool, usize) {
    let full = serde_json::to_string_pretty(segments).unwrap_or_else(|_| "[]".to_owned());
    let total = full.chars().count();
    let Some(limit) = max_chars else {
        return (full, false, total);
    };
    if total <= limit {
        return (full, false, total);
    }

    let mut lo = 0usize;
    let mut hi = segments.len();
    let mut best = "[]".to_owned();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let candidate =
            serde_json::to_string_pretty(&segments[..mid]).unwrap_or_else(|_| "[]".to_owned());
        if candidate.chars().count() <= limit {
            best = candidate;
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    (best, true, total)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_transcript_truncation_stays_valid_json() {
        let segments: Vec<TranscriptSegment> = (0..10)
            .map(|i| TranscriptSegment {
                start_ms: i * 1_000,
                end_ms: (i + 1) * 1_000,
                text: format!("segment number {i} with sample transcript text"),
            })
            .collect();

        let (full, truncated, total) = truncate_json_segments(&segments, None);
        assert!(!truncated);
        assert_eq!(total, full.chars().count());
        let parsed_full: Vec<TranscriptSegment> = serde_json::from_str(&full).unwrap();
        assert_eq!(parsed_full.len(), 10);

        let (bounded, truncated, bounded_total) = truncate_json_segments(&segments, Some(220));
        assert!(truncated);
        assert_eq!(bounded_total, total);
        assert!(bounded.chars().count() <= 220);
        let parsed_bounded: Vec<TranscriptSegment> = serde_json::from_str(&bounded).unwrap();
        assert!(!parsed_bounded.is_empty());
        assert!(parsed_bounded.len() < 10);
        assert_eq!(parsed_bounded[0], segments[0]);

        let (tiny, tiny_truncated, _) = truncate_json_segments(&segments, Some(10));
        assert!(tiny_truncated);
        let parsed_tiny: Vec<TranscriptSegment> = serde_json::from_str(&tiny).unwrap();
        assert!(parsed_tiny.is_empty());
    }

    #[test]
    fn truncate_chars_handles_multibyte_utf8() {
        let sample = "Micheál 日本語 🎬 café";
        let total = sample.chars().count();

        let (full, truncated, reported_total) = truncate_chars(sample, None);
        assert!(!truncated);
        assert_eq!(reported_total, total);
        assert_eq!(full, sample);

        let (exact, truncated, _) = truncate_chars(sample, Some(total));
        assert!(!truncated);
        assert_eq!(exact, sample);

        for limit in 0..total {
            let (out, truncated, reported_total) = truncate_chars(sample, Some(limit));
            assert!(truncated);
            assert_eq!(reported_total, total);
            assert_eq!(out.chars().count(), limit);
            assert!(sample.starts_with(&out));
        }
    }

    #[test]
    fn truncate_json_segments_handles_multibyte_utf8() {
        let segments = vec![
            TranscriptSegment {
                start_ms: 0,
                end_ms: 1_500,
                text: "Micheál na Gaeilge — naïve résumé".to_owned(),
            },
            TranscriptSegment {
                start_ms: 1_500,
                end_ms: 3_000,
                text: "日本語テストの字幕データ".to_owned(),
            },
            TranscriptSegment {
                start_ms: 3_000,
                end_ms: 4_500,
                text: "Cinema clips 🎬🍿🚀 ready".to_owned(),
            },
        ];

        let (full, truncated, total) = truncate_json_segments(&segments, None);
        assert!(!truncated);
        assert_eq!(total, full.chars().count());
        let parsed_full: Vec<TranscriptSegment> = serde_json::from_str(&full).unwrap();
        assert_eq!(parsed_full, segments);

        for limit in [0, 2, 10, 80, 140, 200, total.saturating_sub(1)] {
            let (out, is_truncated, reported_total) =
                truncate_json_segments(&segments, Some(limit));
            assert!(is_truncated);
            assert_eq!(reported_total, total);
            let parsed: Vec<TranscriptSegment> = serde_json::from_str(&out).unwrap();
            assert!(parsed.len() <= segments.len());
            if limit >= 2 {
                assert!(out.chars().count() <= limit);
            }
        }
    }

    #[test]
    fn grab_request_defaults_and_include_full_probe_false() {
        let default_req = GrabRequest::default();
        assert!(default_req.include_full_probe);
        assert_eq!(default_req.preset, Preset::Best);
        assert_eq!(default_req.quality, None);
        assert_eq!(default_req.output_format, None);
        assert_eq!(default_req.clip, None);
        assert_eq!(default_req.output_dir, None);
        assert_eq!(default_req.route, None);
        assert_eq!(default_req.cookies, BrowserCookies::None);

        let fast_req = GrabRequest {
            url: "https://example.com/video",
            include_full_probe: false,
            ..GrabRequest::default()
        };
        assert_eq!(fast_req.url, "https://example.com/video");
        assert!(!fast_req.include_full_probe);
        assert_eq!(fast_req.preset, Preset::Best);
        assert_eq!(fast_req.quality, None);
        assert_eq!(fast_req.output_format, None);
        assert_eq!(fast_req.clip, None);
        assert_eq!(fast_req.output_dir, None);
        assert_eq!(fast_req.route, None);
        assert_eq!(fast_req.cookies, BrowserCookies::None);
    }

    #[test]
    fn poll_grab_dedup_and_result_mapping_preserve_order() {
        let entry = |url: &str| PlaylistEntry {
            id: url.to_owned(),
            url: url.to_owned(),
            title: url.to_owned(),
        };
        let sub = |url: &str, preset: Preset| SubscriptionRecord {
            id: SubscriptionId::new(),
            url: url.to_owned(),
            title: None,
            preset,
            last_checked_ms: None,
            created_at_ms: 0,
        };
        let e1 = entry("https://example.com/1");
        let e_shared = entry("https://example.com/shared");
        let e2 = entry("https://example.com/2");
        let pending = vec![
            PendingSubPoll::Ready {
                sub: sub("https://example.com/sub-a", Preset::Audio),
                new_entries: vec![e1.clone(), e_shared.clone()],
                skipped_existing: 0,
            },
            PendingSubPoll::Ready {
                sub: sub("https://example.com/sub-b", Preset::Video1080p),
                new_entries: vec![e_shared.clone(), e2.clone()],
                skipped_existing: 1,
            },
        ];

        let unique = collect_unique_poll_grabs(&pending);
        assert_eq!(
            unique,
            vec![
                ("https://example.com/1".to_owned(), Preset::Audio),
                ("https://example.com/shared".to_owned(), Preset::Audio),
                ("https://example.com/2".to_owned(), Preset::Video1080p),
            ]
        );

        let mut results = HashMap::new();
        results.insert(
            "https://example.com/1".to_owned(),
            Ok("/lib/1.m4a".to_owned()),
        );
        results.insert(
            "https://example.com/shared".to_owned(),
            Ok("/lib/shared.m4a".to_owned()),
        );
        results.insert(
            "https://example.com/2".to_owned(),
            Err("network timeout".to_owned()),
        );

        let sub_a_grabbed = resolve_sub_poll_grabs(&[e1, e_shared.clone()], true, &results);
        assert_eq!(
            sub_a_grabbed,
            Ok(vec!["/lib/1.m4a".to_owned(), "/lib/shared.m4a".to_owned()])
        );
        let sub_b_grabbed = resolve_sub_poll_grabs(&[e_shared, e2], true, &results);
        assert_eq!(sub_b_grabbed, Err("network timeout".to_owned()));
    }
}
