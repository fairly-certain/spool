//! Shared application operations backing both the `spool` CLI and stdio MCP server.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spool_core::{
    CoreError, clean_subtitles, cookie_domain_for_url, parse_cookie_auth_domains,
    parse_timestamp_seconds, parse_transcript_text, sanitize_filename, validate_clip_range,
    validate_cookie_profile, validate_media_url,
};
use spool_engine::{
    AudioExtractFormat, DEFAULT_HOOK_TIMEOUT, EngineError, FrameExtractOptions, HookContext,
    InlineMediaMeta, ToolDoctor,
};
use spool_protocol::{
    BrowserCookies, Chapter, ClipId, ClipRecord, CookieHealthReport, CookiePolicy, CookieSource,
    EventKind, FrameEntry, HookId, HookRecord, JobId, JobRecord, JobState, MediaId, MediaProbe,
    MediaProbeSummary, MediaRecord, OutputFormat, PlaylistEntry, Preset, SpoolEvent,
    StructuredError, SubscribeRequest, SubscriptionId, SubscriptionRecord, ToolKind, ToolStatus,
    TranscriptRecord, TranscriptSegment, VideoQuality, WaitOutcome,
};
use spool_store::{EventFilter, EventPruneOutcome, SpoolStore, StoreError};
use uuid::Uuid;

use crate::events_ipc::{self, notify_desktop};
use crate::paths::SpoolPaths;

const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const GRAB_TIMEOUT: Duration = Duration::from_secs(3_600);
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_POLL_WORKERS: usize = 4;
const MAX_TRANSCRIPT_MISSING_REASON_CHARS: usize = 512;

pub(crate) const SETTING_UI_COOKIES: &str = "ui.cookies";
pub(crate) const SETTING_UI_COOKIE_PROFILE: &str = "ui.cookie_profile";
pub(crate) const SETTING_UI_COOKIE_FILE: &str = "ui.cookie_file";
pub(crate) const SETTING_UI_COOKIE_POLICY: &str = "ui.cookie_policy";
pub(crate) const SETTING_UI_COOKIE_AUTH_DOMAINS: &str = "ui.cookie_auth_domains";

/// Saved cookie configuration loaded from the shared SQLite `settings` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CookieConfig {
    pub source: CookieSource,
    pub policy: CookiePolicy,
    pub auth_domains: Vec<String>,
}

/// Returns the managed destination path for imported Netscape `cookies.txt` files.
pub(crate) fn managed_cookie_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join("cookies.txt")
}

/// Returns `true` when `ui.cookies` has an explicit row in the SQLite `settings` table
/// (including `"none"` after `spool cookies clear`), or when the setting cannot be read.
pub(crate) fn has_explicit_cookie_setting(store: &SpoolStore) -> bool {
    match store.get_setting(SETTING_UI_COOKIES) {
        Ok(val) => val.is_some(),
        Err(err) => {
            eprintln!("spool: failed to read setting '{SETTING_UI_COOKIES}': {err}");
            true
        }
    }
}

/// Loads saved cookie settings shared between `spool` CLI, MCP, `spool serve`, and `spool-desktop`.
pub(crate) fn load_cookie_config(store: &SpoolStore, data_dir: &Path) -> CookieConfig {
    let read = |key: &str| -> Option<String> {
        match store.get_setting(key) {
            Ok(val) => val,
            Err(err) => {
                eprintln!("spool: failed to read setting '{key}': {err}");
                None
            }
        }
    };

    let raw_source = read(SETTING_UI_COOKIES).unwrap_or_default();
    let raw_profile = read(SETTING_UI_COOKIE_PROFILE);
    let raw_file = read(SETTING_UI_COOKIE_FILE);
    let raw_policy = read(SETTING_UI_COOKIE_POLICY).unwrap_or_default();
    let raw_domains = read(SETTING_UI_COOKIE_AUTH_DOMAINS).unwrap_or_default();

    let source = if raw_source.trim().eq_ignore_ascii_case("file") {
        let path = raw_file
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || managed_cookie_file_path(data_dir).display().to_string(),
                str::to_owned,
            );
        CookieSource::File { path }
    } else {
        let browser = BrowserCookies::parse(&raw_source).unwrap_or(BrowserCookies::None);
        CookieSource::from_browser(browser, raw_profile)
    };

    let policy = CookiePolicy::parse(&raw_policy).unwrap_or(CookiePolicy::Auto);
    let auth_domains = parse_cookie_auth_domains(&raw_domains);

    CookieConfig {
        source,
        policy,
        auth_domains,
    }
}

/// Returns `true` when configured cookies should be attached on the very first request for `raw_url`.
pub(crate) fn should_try_cookies_first(
    source: &CookieSource,
    policy: CookiePolicy,
    raw_url: &str,
    auth_domains: &[String],
) -> bool {
    if !source.is_configured() {
        return false;
    }
    if policy == CookiePolicy::Always {
        return true;
    }
    let Some(domain) = validate_media_url(raw_url)
        .ok()
        .and_then(|parsed| cookie_domain_for_url(&parsed))
    else {
        return false;
    };
    auth_domains
        .iter()
        .any(|remembered| remembered.eq_ignore_ascii_case(&domain))
}

/// Persists the normalised domain for `raw_url` in `ui.cookie_auth_domains` (best-effort).
pub(crate) fn remember_auth_domain(store: &SpoolStore, raw_url: &str) {
    let Ok(parsed) = validate_media_url(raw_url) else {
        return;
    };
    let Some(domain) = cookie_domain_for_url(&parsed) else {
        return;
    };
    if let Err(err) = store.add_setting_csv_item(SETTING_UI_COOKIE_AUTH_DOMAINS, &domain, now_ms())
    {
        eprintln!("spool: failed to update setting '{SETTING_UI_COOKIE_AUTH_DOMAINS}': {err}");
    }
}

/// Executes `run` applying `Auto` cookie fallback retry once on [`EngineError::AuthRequired`].
pub(crate) fn run_with_cookie_retry<T, F>(
    store: &SpoolStore,
    raw_url: &str,
    source: &CookieSource,
    policy: CookiePolicy,
    auth_domains: &[String],
    mut run: F,
) -> Result<T, EngineError>
where
    F: FnMut(&CookieSource) -> Result<T, EngineError>,
{
    let try_first = should_try_cookies_first(source, policy, raw_url, auth_domains);
    let initial = if try_first {
        source
    } else {
        &CookieSource::None
    };
    match run(initial) {
        Ok(value) => Ok(value),
        Err(EngineError::AuthRequired { .. }) if !try_first && source.is_configured() => {
            let value = run(source)?;
            remember_auth_domain(store, raw_url);
            Ok(value)
        }
        Err(err) => Err(err),
    }
}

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

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T signature"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}

impl OpsError {
    /// Converts an operational error into a machine-readable [`StructuredError`] with actionable hints.
    pub(crate) fn to_structured(&self) -> StructuredError {
        let message = self.to_string();
        match self {
            Self::Engine(EngineError::ToolUnavailable {
                tool: ToolKind::YtDlp,
                ..
            }) => StructuredError {
                ok: false,
                code: "tool_unavailable".to_owned(),
                error: message,
                hint: Some(
                    "Run `spool doctor --update` (or call `spool_doctor` with `update: true`) to install managed yt-dlp."
                        .to_owned(),
                ),
                retryable: Some(true),
            },
            Self::Engine(EngineError::ToolUnavailable { tool, .. }) => StructuredError {
                ok: false,
                code: "tool_unavailable".to_owned(),
                error: message,
                hint: Some(format!(
                    "Install `{}` and run `spool doctor` to verify tool health.",
                    tool.binary_name()
                )),
                retryable: Some(false),
            },
            Self::Engine(EngineError::AuthRequired { .. }) => StructuredError {
                ok: false,
                code: "auth_required".to_owned(),
                error: message,
                hint: Some(
                    "Configure browser cookies or import cookies.txt (`spool cookies set` / `spool cookies import`) and retry."
                        .to_owned(),
                ),
                retryable: Some(true),
            },
            Self::Engine(EngineError::CookieAccessDenied { .. }) => StructuredError {
                ok: false,
                code: "cookie_access_denied".to_owned(),
                error: message,
                hint: Some(
                    "Check cookie status with `spool cookies status` (or `spool_doctor`) or import a cookies.txt file."
                        .to_owned(),
                ),
                retryable: Some(false),
            },
            Self::Engine(EngineError::TimedOut { .. }) => StructuredError {
                ok: false,
                code: "timed_out".to_owned(),
                error: message,
                hint: None,
                retryable: Some(true),
            },
            Self::Engine(EngineError::Cancelled { .. }) => StructuredError {
                ok: false,
                code: "cancelled".to_owned(),
                error: message,
                hint: None,
                retryable: Some(false),
            },
            Self::Core(_)
            | Self::InvalidArgument(_)
            | Self::Engine(EngineError::InvalidUrl(_) | EngineError::InvalidArgument(_)) => {
                StructuredError {
                    ok: false,
                    code: "invalid_argument".to_owned(),
                    error: message,
                    hint: None,
                    retryable: Some(false),
                }
            }
            Self::NotFound(_) => StructuredError {
                ok: false,
                code: "not_found".to_owned(),
                error: message,
                hint: None,
                retryable: Some(false),
            },
            Self::Store(_) => StructuredError {
                ok: false,
                code: "store_error".to_owned(),
                error: message,
                hint: None,
                retryable: Some(false),
            },
            Self::Io(_) => StructuredError {
                ok: false,
                code: "io_error".to_owned(),
                error: message,
                hint: None,
                retryable: Some(false),
            },
            Self::Engine(_) => StructuredError {
                ok: false,
                code: "engine_error".to_owned(),
                error: message,
                hint: None,
                retryable: Some(false),
            },
        }
    }
}

/// Output format for transcript queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TranscriptFormat {
    Text,
    Timestamped,
    Paragraphs,
    Chapters,
    Json,
}

impl TranscriptFormat {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "text" | "plain" => Some(Self::Text),
            "timestamped" | "ts" => Some(Self::Timestamped),
            "paragraphs" | "compact" => Some(Self::Paragraphs),
            "chapters" => Some(Self::Chapters),
            "json" => Some(Self::Json),
            _ => None,
        }
    }
}

/// Parameters for [`SpoolOps::grab`].
#[derive(Debug, Clone)]
pub(crate) struct GrabRequest<'a> {
    pub url: &'a str,
    pub preset: Preset,
    pub quality: Option<VideoQuality>,
    pub output_format: Option<OutputFormat>,
    pub clip: Option<(&'a str, &'a str)>,
    pub output_dir: Option<&'a Path>,
    pub route: Option<&'a str>,
    pub cookie_override: Option<CookieSource>,
    /// When `true`, ask `yt-dlp` to emit `.info.json` and include the full [`MediaProbe`]
    /// (formats, chapters, subtitle languages). Defaults to `false` for compact agent payloads.
    pub include_full_probe: bool,
    /// When `true`, fetch and cache subtitles alongside the downloaded media item.
    pub with_transcript: bool,
    /// Preferred subtitle language when `with_transcript` is `true` (default: `"en"`).
    pub transcript_language: &'a str,
    /// Bypass URL deduplication and force a fresh download even when already in the library.
    pub force: bool,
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
            cookie_override: None,
            include_full_probe: false,
            with_transcript: false,
            transcript_language: "en",
            force: false,
        }
    }
}

/// Lightweight transcript summary attached to [`GrabOutcome`] when `with_transcript` is enabled.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct GrabTranscriptSummary {
    pub language: String,
    pub segment_count: usize,
    pub total_chars: usize,
}

/// Result returned by [`SpoolOps::grab`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct GrabOutcome {
    pub job: JobRecord,
    pub media: Option<MediaRecord>,
    pub file_path: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub reused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<MediaProbe>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_summary: Option<MediaProbeSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<GrabTranscriptSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_error: Option<String>,
}

/// Per-URL outcome entry returned by [`SpoolOps::grab_batch`].
pub(crate) type GrabBatchItem = (String, Result<GrabOutcome, OpsError>);

/// Parameters for [`SpoolOps::transcript`].
#[derive(Debug, Clone)]
pub(crate) struct TranscriptRequest<'a> {
    pub target: &'a str,
    pub language: &'a str,
    pub format: TranscriptFormat,
    pub max_chars: Option<usize>,
    pub offset_chars: Option<usize>,
    pub after_ms: Option<u64>,
    pub range: Option<(&'a str, &'a str)>,
    pub chapter: Option<&'a str>,
    pub cookie_override: Option<CookieSource>,
    pub refresh: bool,
    pub from_audio: bool,
    pub transcriber: Option<&'a str>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_from_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapter: Option<Chapter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
}

/// Result returned by [`SpoolOps::extract_audio`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct AudioOutcome {
    pub media_id: Option<MediaId>,
    pub source_path: String,
    pub output_path: String,
    pub format: String,
    pub mono_16k: bool,
    pub size_bytes: u64,
}

/// Result returned by [`SpoolOps::trigger`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct TriggerOutcome {
    pub seq: i64,
    pub boot_epoch: u64,
    pub event_id: String,
    pub source: Option<String>,
    pub job_id: Option<JobId>,
    pub media_id: Option<MediaId>,
    pub detail: Option<String>,
    pub at_ms: i64,
    pub listener_notified: bool,
}

/// Result returned by [`SpoolOps::hooks_test`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct HookTestOutcome {
    pub hook_id: HookId,
    pub ok: bool,
    pub output: Option<String>,
    pub error: Option<String>,
}

/// Result returned by [`SpoolOps::frames`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct FramesOutcome {
    pub source: String,
    pub output_dir: String,
    pub frames: Vec<FrameEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact_sheet_path: Option<String>,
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
    pub cookies: CookieHealthReport,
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

fn resolve_absolute_cookie_path(raw: &str) -> Result<PathBuf, OpsError> {
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        let home = env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                OpsError::InvalidArgument(
                    "cannot expand '~/' cookie file path because HOME is not set".to_owned(),
                )
            })?;
        PathBuf::from(home).join(rest)
    } else if raw == "~" {
        let home = env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                OpsError::InvalidArgument(
                    "cannot expand '~' cookie file path because HOME is not set".to_owned(),
                )
            })?;
        PathBuf::from(home)
    } else {
        PathBuf::from(raw)
    };

    if let Ok(canonical) = fs::canonicalize(&expanded) {
        return Ok(canonical);
    }
    if expanded.is_absolute() {
        Ok(expanded)
    } else {
        Ok(env::current_dir()?.join(expanded))
    }
}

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
            let detail = if tool == ToolKind::YtDlp {
                "yt-dlp not found in search paths; run `spool doctor --update`".to_owned()
            } else {
                format!(
                    "{} not found in search paths; run `spool doctor`",
                    tool.binary_name()
                )
            };
            OpsError::Engine(EngineError::ToolUnavailable { tool, detail })
        })
    }

    /// Resolves a flexible media target (full UUID, unique UUID prefix, external platform ID,
    /// or exact URL) to a [`MediaId`] stored in SQLite.
    pub(crate) fn resolve_media_id(&self, raw: &str) -> Result<MediaId, OpsError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(OpsError::InvalidArgument(
                "media target must not be empty".to_owned(),
            ));
        }
        if let Ok(uuid) = Uuid::parse_str(trimmed) {
            return Ok(MediaId(uuid));
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let url = validate_media_url(trimmed)?;
            if let Some(media) = self.store.find_media_by_url(url.as_str())? {
                return Ok(media.id);
            }
            return Err(OpsError::NotFound(format!(
                "no saved media item found for URL: {}",
                url.as_str()
            )));
        }
        if let Some(media) = self.store.find_media_by_external_id(trimmed)? {
            return Ok(media.id);
        }
        if trimmed.len() >= 4 && trimmed.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            let matches = self.store.find_media_by_id_prefix(trimmed, 2)?;
            match matches.as_slice() {
                [only] => return Ok(only.id),
                [_, _, ..] => {
                    return Err(OpsError::InvalidArgument(format!(
                        "ambiguous media_id prefix '{trimmed}'; provide more characters"
                    )));
                }
                [] => {}
            }
        }
        Err(OpsError::NotFound(format!(
            "media item not found: {trimmed}"
        )))
    }

    /// Loads saved cookie configuration from the shared SQLite `settings` table.
    pub(crate) fn load_cookie_config(&self) -> CookieConfig {
        load_cookie_config(&self.store, &self.paths.data_dir)
    }

    /// Resolves effective `(source, policy, auth_domains)` for an operation.
    ///
    /// Explicit overrides bypass saved settings (`Always` when configured, `None`/`Auto` when disabled).
    pub(crate) fn resolve_effective_cookies(
        &self,
        explicit: Option<&CookieSource>,
    ) -> (CookieSource, CookiePolicy, Vec<String>) {
        if let Some(src) = explicit {
            return if src.is_configured() {
                (src.clone(), CookiePolicy::Always, Vec::new())
            } else {
                (CookieSource::None, CookiePolicy::Auto, Vec::new())
            };
        }
        let cfg = self.load_cookie_config();
        (cfg.source, cfg.policy, cfg.auth_domains)
    }

    /// Persists the normalised domain for `raw_url` in `ui.cookie_auth_domains` (best-effort).
    pub(crate) fn remember_auth_domain(&self, raw_url: &str) {
        remember_auth_domain(&self.store, raw_url);
    }

    /// Inspects current cookie configuration and OS accessibility.
    pub(crate) fn cookies_status(&self) -> CookieHealthReport {
        let cfg = self.load_cookie_config();
        spool_engine::check_cookie_access(&cfg.source, cfg.policy)
    }

    /// Validates and persists a cookie source and optional retry policy.
    pub(crate) fn cookies_set(
        &self,
        source: &CookieSource,
        policy: Option<CookiePolicy>,
    ) -> Result<CookieHealthReport, OpsError> {
        let effective_policy = policy.unwrap_or_else(|| self.load_cookie_config().policy);
        let normalized_source = match source {
            CookieSource::None => CookieSource::None,
            CookieSource::Browser { browser, profile } => {
                if *browser == BrowserCookies::None {
                    if profile.as_deref().is_some_and(|p| !p.trim().is_empty()) {
                        return Err(OpsError::InvalidArgument(
                            "browser profile cannot be set when browser is 'none'".to_owned(),
                        ));
                    }
                    CookieSource::None
                } else {
                    let clean_profile = match profile.as_deref() {
                        Some(raw) if !raw.trim().is_empty() => {
                            Some(validate_cookie_profile(raw)?.to_owned())
                        }
                        _ => None,
                    };
                    CookieSource::from_browser(*browser, clean_profile)
                }
            }
            CookieSource::File { path } => {
                let trimmed = path.trim();
                if trimmed.is_empty() {
                    return Err(OpsError::InvalidArgument(
                        "cookie file path must not be empty".to_owned(),
                    ));
                }
                let abs_path = resolve_absolute_cookie_path(trimmed)?;
                let candidate = CookieSource::File {
                    path: abs_path.display().to_string(),
                };
                let check = spool_engine::check_cookie_access(&candidate, effective_policy);
                match check.status {
                    spool_protocol::CookieAccessState::FileMissing { path } => {
                        return Err(OpsError::InvalidArgument(format!(
                            "cookie file not found: {path}"
                        )));
                    }
                    spool_protocol::CookieAccessState::FileInvalid { path, detail } => {
                        return Err(OpsError::InvalidArgument(format!(
                            "invalid cookie file '{path}': {detail}"
                        )));
                    }
                    spool_protocol::CookieAccessState::PermissionDenied { path, guidance } => {
                        return Err(OpsError::InvalidArgument(format!(
                            "cannot read cookie file '{path}': {guidance}"
                        )));
                    }
                    spool_protocol::CookieAccessState::FileReady { .. }
                    | spool_protocol::CookieAccessState::Disabled
                    | spool_protocol::CookieAccessState::Ready { .. }
                    | spool_protocol::CookieAccessState::NotInstalled { .. } => candidate,
                }
            }
        };

        let now = now_ms();
        match &normalized_source {
            CookieSource::None => {
                self.store.set_setting(SETTING_UI_COOKIES, "none", now)?;
                self.store.set_setting(SETTING_UI_COOKIE_PROFILE, "", now)?;
                self.store.set_setting(SETTING_UI_COOKIE_FILE, "", now)?;
            }
            CookieSource::Browser { browser, profile } => {
                self.store
                    .set_setting(SETTING_UI_COOKIES, browser.as_str(), now)?;
                self.store.set_setting(
                    SETTING_UI_COOKIE_PROFILE,
                    profile.as_deref().unwrap_or(""),
                    now,
                )?;
                self.store.set_setting(SETTING_UI_COOKIE_FILE, "", now)?;
            }
            CookieSource::File { path } => {
                self.store.set_setting(SETTING_UI_COOKIES, "file", now)?;
                self.store.set_setting(SETTING_UI_COOKIE_PROFILE, "", now)?;
                self.store.set_setting(SETTING_UI_COOKIE_FILE, path, now)?;
            }
        }
        if let Some(p) = policy {
            self.store
                .set_setting(SETTING_UI_COOKIE_POLICY, p.as_str(), now)?;
        }

        self.audit("cookies.set", &normalized_source.to_spec_string());
        notify_desktop(&self.paths);
        Ok(self.cookies_status())
    }

    /// Validates and imports a Netscape `cookies.txt` file into `<data_dir>/cookies.txt` (`0600`).
    pub(crate) fn cookies_import(
        &self,
        src_path: &Path,
        policy: Option<CookiePolicy>,
    ) -> Result<CookieHealthReport, OpsError> {
        let dest = managed_cookie_file_path(&self.paths.data_dir);
        let _state = spool_engine::import_cookie_file(src_path, &dest)?;
        let now = now_ms();
        self.store.set_setting(SETTING_UI_COOKIES, "file", now)?;
        self.store.set_setting(SETTING_UI_COOKIE_PROFILE, "", now)?;
        self.store
            .set_setting(SETTING_UI_COOKIE_FILE, &dest.display().to_string(), now)?;
        if let Some(p) = policy {
            self.store
                .set_setting(SETTING_UI_COOKIE_POLICY, p.as_str(), now)?;
        }
        self.audit("cookies.import", &dest.display().to_string());
        notify_desktop(&self.paths);
        Ok(self.cookies_status())
    }

    /// Disables cookies and removes any managed `<data_dir>/cookies.txt` file.
    pub(crate) fn cookies_clear(&self) -> Result<CookieHealthReport, OpsError> {
        let now = now_ms();
        self.store.set_setting(SETTING_UI_COOKIES, "none", now)?;
        self.store.set_setting(SETTING_UI_COOKIE_PROFILE, "", now)?;
        self.store.set_setting(SETTING_UI_COOKIE_FILE, "", now)?;
        let _: bool =
            spool_engine::clear_cookie_file(&managed_cookie_file_path(&self.paths.data_dir))?;
        self.audit("cookies.clear", "none");
        notify_desktop(&self.paths);
        Ok(self.cookies_status())
    }

    /// Probes metadata for a URL without downloading media.
    pub(crate) fn probe(
        &self,
        raw_url: &str,
        route: Option<&str>,
        cookie_override: Option<&CookieSource>,
    ) -> Result<MediaProbe, OpsError> {
        let url = validate_media_url(raw_url)?;
        let proxy = resolve_proxy(route)?;
        self.audit("probe", url.as_str());
        let yt_dlp = self.require_tool(ToolKind::YtDlp)?;
        let (cookie_source, cookie_policy, auth_domains) =
            self.resolve_effective_cookies(cookie_override);
        let probe = run_with_cookie_retry(
            &self.store,
            url.as_str(),
            &cookie_source,
            cookie_policy,
            &auth_domains,
            |cookies| {
                spool_engine::probe_url_with_cookie_source(
                    &yt_dlp,
                    &url,
                    proxy.as_deref(),
                    cookies,
                    PROBE_TIMEOUT,
                    None,
                )
            },
        )?;
        if (!probe.chapters.is_empty() || probe.id.is_some())
            && let Ok(Some(existing)) = self.store.find_media_by_url(url.as_str())
            && (existing.chapters.is_empty() || existing.external_id.is_none())
            && let Err(err) =
                self.store
                    .update_media_chapters(existing.id, probe.id.as_deref(), &probe.chapters)
        {
            eprintln!(
                "spool: failed to backfill chapters for {}: {err}",
                existing.id
            );
        }
        Ok(probe)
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
    pub(crate) fn grab(&self, req: &GrabRequest<'_>) -> Result<GrabOutcome, OpsError> {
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
        cookie_override: Option<&CookieSource>,
        include_full_probe: bool,
        with_transcript: bool,
        transcript_language: &str,
        force: bool,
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
                cookie_override: cookie_override.cloned(),
                include_full_probe,
                with_transcript,
                transcript_language,
                force,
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
                                    &requests[idx],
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
        req: &GrabRequest<'_>,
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

        let (cookie_source, cookie_policy, auth_domains) =
            self.resolve_effective_cookies(req.cookie_override.as_ref());

        // Idempotent reuse when the URL is already downloaded on disk (unless `--force`, clipped, or subs-only).
        if !req.force
            && clip_range.is_none()
            && req.preset != Preset::SubsOnly
            && let Some(existing) = self.store.find_media_by_url(url.as_str())?
        {
            let existing_path = Path::new(&existing.file_path);
            let dir_ok = req
                .output_dir
                .is_none_or(|dir| existing_path.parent().is_some_and(|parent| parent == dir));
            let format_ok = req.output_format.is_none_or(|fmt| {
                fmt == OutputFormat::Auto
                    || existing_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case(fmt.as_str()))
            });
            if existing_path.is_file() && dir_ok && format_ok {
                let mut transcript_summary = None;
                let mut transcript_error = None;
                if req.with_transcript {
                    let target_id = existing.id.to_string();
                    match self.transcript(&TranscriptRequest {
                        target: &target_id,
                        language: req.transcript_language,
                        format: TranscriptFormat::Text,
                        max_chars: None,
                        offset_chars: None,
                        after_ms: None,
                        range: None,
                        chapter: None,
                        cookie_override: req.cookie_override.clone(),
                        refresh: false,
                        from_audio: false,
                        transcriber: None,
                    }) {
                        Ok(tr) => {
                            transcript_summary = Some(GrabTranscriptSummary {
                                language: tr.language,
                                segment_count: tr.segments.len(),
                                total_chars: tr.total_chars,
                            });
                        }
                        Err(err) => {
                            transcript_error = Some(err.to_string());
                        }
                    }
                }
                let reused_job = JobRecord {
                    id: JobId::new(),
                    url: existing.url.clone(),
                    preset: req.preset,
                    quality: req.quality,
                    output_format: req.output_format,
                    cookies: cookie_source.browser(),
                    state: JobState::Completed,
                    source_agent: self.agent.clone(),
                    media_id: Some(existing.id),
                    output_path: Some(existing.file_path.clone()),
                    error: None,
                    title: Some(existing.title.clone()),
                    uploader: existing.uploader.clone(),
                    duration_seconds: existing.duration_seconds,
                    thumbnail_path: existing.thumbnail_path.clone(),
                    created_at_ms: existing.created_at_ms,
                    updated_at_ms: existing.created_at_ms,
                };
                return Ok(GrabOutcome {
                    job: reused_job,
                    file_path: Some(existing.file_path.clone()),
                    media: Some(existing),
                    reused: true,
                    probe: None,
                    probe_summary: None,
                    transcript: transcript_summary,
                    transcript_error,
                });
            }
        }

        let created_at = now_ms();
        let job_id = JobId::new();
        let initial_job = JobRecord {
            id: job_id,
            url: url.as_str().to_owned(),
            preset: req.preset,
            quality: req.quality,
            output_format: req.output_format,
            cookies: cookie_source.browser(),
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
            let res = run_with_cookie_retry(
                &self.store,
                url.as_str(),
                &cookie_source,
                cookie_policy,
                &auth_domains,
                |cookies| {
                    spool_engine::grab_url_single_pass_with_cookie_source(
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
                        cookies,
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
                                eprintln!(
                                    "spool: failed to update job metadata for {job_id}: {err}"
                                );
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
                    )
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

        let chapters = outcome.chapters;
        let inline_external_id = outcome.meta.as_ref().and_then(|m| m.external_id.clone());
        let probe = outcome.probe.or_else(|| {
            outcome.meta.map(|meta| MediaProbe {
                url: url.as_str().to_owned(),
                id: meta.external_id,
                title: meta.title.unwrap_or_else(|| url.as_str().to_owned()),
                uploader: meta.uploader,
                duration_seconds: meta.duration_seconds,
                thumbnail_url: meta.thumbnail_url,
                chapters: chapters.clone(),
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
        let resolved_external_id = probe
            .as_ref()
            .and_then(|p| p.id.clone())
            .or(inline_external_id);
        let resolved_chapters = if chapters.is_empty() {
            probe.as_ref().map_or_else(Vec::new, |p| p.chapters.clone())
        } else {
            chapters
        };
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
            let codec = ffmpeg_path.and_then(|ffmpeg| {
                spool_engine::probe_media_codec(ffmpeg, Path::new(path_str), None)
            });
            let media_record = MediaRecord {
                id: MediaId::new(),
                url: url.as_str().to_owned(),
                external_id: resolved_external_id,
                title: resolved_title.to_owned(),
                uploader: resolved_uploader.map(str::to_owned),
                duration_seconds: resolved_duration,
                file_path: path_str.clone(),
                codec,
                size_bytes: meta.len(),
                thumbnail_path,
                chapters: resolved_chapters,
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

        let mut transcript_summary = None;
        let mut transcript_error = None;
        if req.with_transcript
            && let Some(ref m) = media
        {
            let target_id = m.id.to_string();
            match self.transcript(&TranscriptRequest {
                target: &target_id,
                language: req.transcript_language,
                format: TranscriptFormat::Text,
                max_chars: None,
                offset_chars: None,
                after_ms: None,
                range: None,
                chapter: None,
                cookie_override: req.cookie_override.clone(),
                refresh: false,
                from_audio: false,
                transcriber: None,
            }) {
                Ok(tr) => {
                    transcript_summary = Some(GrabTranscriptSummary {
                        language: tr.language,
                        segment_count: tr.segments.len(),
                        total_chars: tr.total_chars,
                    });
                }
                Err(err) => {
                    transcript_error = Some(err.to_string());
                }
            }
        }

        let (full_probe, probe_summary) = if req.include_full_probe {
            (probe, None)
        } else {
            (None, probe.map(|p| p.to_summary()))
        };

        Ok(GrabOutcome {
            job,
            media,
            file_path: file_path_str,
            reused: false,
            probe: full_probe,
            probe_summary,
            transcript: transcript_summary,
            transcript_error,
        })
    }

    /// Loads a cached transcript by [`MediaId`] (or flexible ID/URL), fetches missing subtitles
    /// (with optional external transcriber fallback), transcribes directly from audio, or fetches
    /// from an unindexed URL.
    pub(crate) fn transcript(
        &self,
        req: &TranscriptRequest<'_>,
    ) -> Result<TranscriptOutcome, OpsError> {
        let trimmed = req.target.trim();
        if req.range.is_some() && req.chapter.is_some() {
            return Err(OpsError::InvalidArgument(
                "cannot combine --range and --chapter in the same transcript query".to_owned(),
            ));
        }
        let explicit_range_ms = match req.range {
            Some((from_raw, to_raw)) => {
                let start_s = parse_timestamp_seconds(from_raw)?;
                let end_s = parse_timestamp_seconds(to_raw)?;
                validate_clip_range(start_s, end_s, None)?;
                Some((start_s.saturating_mul(1000), end_s.saturating_mul(1000)))
            }
            None => None,
        };

        self.audit("transcript", trimmed);
        let transcriber_spec = resolve_configured_transcriber(req.transcriber);

        let is_http_url = trimmed.starts_with("http://") || trimmed.starts_with("https://");
        let resolved_library_id: Option<MediaId> = if let Ok(uuid) = Uuid::parse_str(trimmed) {
            Some(MediaId(uuid))
        } else if is_http_url {
            let parsed_url = validate_media_url(trimmed)?;
            self.store
                .find_media_by_url(parsed_url.as_str())?
                .map(|m| m.id)
        } else if req.from_audio && Path::new(trimmed).is_file() {
            None
        } else {
            self.resolve_media_id(trimmed).ok()
        };

        let (media_id, resolved_lang, all_segments, media_chapters, media_duration) = if let Some(
            id,
        ) =
            resolved_library_id
        {
            let media = self
                .store
                .get_media(id)?
                .ok_or_else(|| OpsError::NotFound(format!("media item not found: {id}")))?;
            let chapters = media.chapters.clone();
            let duration = media.duration_seconds;

            if !req.refresh && !req.from_audio {
                let cached = match self.store.get_transcript(id, Some(req.language))? {
                    Some(found) => Some(found),
                    None => self.store.get_transcript(id, None)?,
                };
                if let Some(record) = cached {
                    let (range_ms, matched_chapter) = resolve_transcript_window(
                        explicit_range_ms,
                        req.chapter,
                        &chapters,
                        duration,
                    )?;
                    return Ok(build_transcript_outcome(
                        trimmed,
                        Some(id),
                        record.language,
                        req.format,
                        record.segments,
                        &chapters,
                        range_ms,
                        req.after_ms,
                        req.offset_chars,
                        req.max_chars,
                        matched_chapter,
                    ));
                }
            }

            if req.from_audio {
                let spec = transcriber_spec.as_deref().ok_or_else(|| {
                        OpsError::InvalidArgument(
                            "no transcriber configured; pass --transcriber <SPEC> or set SPOOL_TRANSCRIBER_CMD"
                                .to_owned(),
                        )
                    })?;
                let record = self.transcribe_media_audio(&media, req.language, spec)?;
                (
                    Some(id),
                    record.language,
                    record.segments,
                    chapters,
                    duration,
                )
            } else {
                let url = validate_media_url(&media.url)?;
                let yt_dlp = self.require_tool(ToolKind::YtDlp)?;
                let js_runtime = self.resolve_js_runtime();
                let temp_dir = tempfile::tempdir()?;
                let (cookie_source, cookie_policy, auth_domains) =
                    self.resolve_effective_cookies(req.cookie_override.as_ref());
                match run_with_cookie_retry(
                    &self.store,
                    url.as_str(),
                    &cookie_source,
                    cookie_policy,
                    &auth_domains,
                    |cookies| {
                        spool_engine::fetch_subtitles_with_cookie_source(
                            &yt_dlp,
                            &url,
                            req.language,
                            temp_dir.path(),
                            js_runtime,
                            cookies,
                            None,
                        )
                    },
                ) {
                    Ok(fetched) => {
                        let (segments, plain_text) = clean_subtitles(&fetched.raw);
                        if segments.is_empty() || plain_text.trim().is_empty() {
                            let (mid, lang, segs) = self.handle_missing_transcript(
                                &media,
                                req.language,
                                transcriber_spec.as_deref(),
                                OpsError::NotFound(format!("empty subtitles returned for {id}")),
                            )?;
                            (mid, lang, segs, chapters, duration)
                        } else {
                            let record = TranscriptRecord {
                                media_id: id,
                                language: fetched.language,
                                plain_text,
                                segments,
                                created_at_ms: now_ms(),
                            };
                            self.store.upsert_transcript(&record)?;
                            notify_desktop(&self.paths);
                            (
                                Some(id),
                                record.language,
                                record.segments,
                                chapters,
                                duration,
                            )
                        }
                    }
                    Err(err) => {
                        let ops_err = OpsError::Engine(err);
                        let (mid, lang, segs) = self.handle_missing_transcript(
                            &media,
                            req.language,
                            transcriber_spec.as_deref(),
                            ops_err,
                        )?;
                        (mid, lang, segs, chapters, duration)
                    }
                }
            }
        } else if req.from_audio {
            let input_path = Path::new(trimmed);
            if !input_path.is_file() {
                return Err(OpsError::InvalidArgument(
                    "--from-audio requires a library media_id or existing local file path"
                        .to_owned(),
                ));
            }
            let spec = transcriber_spec.as_deref().ok_or_else(|| {
                OpsError::InvalidArgument(
                    "--from-audio requires --transcriber <spec> or SPOOL_TRANSCRIBER_CMD"
                        .to_owned(),
                )
            })?;
            let (_plain_text, segments) =
                self.transcribe_audio_file(input_path, req.language, spec)?;
            (
                None,
                req.language.trim().to_owned(),
                segments,
                Vec::new(),
                None,
            )
        } else {
            let url = validate_media_url(trimmed)?;
            let yt_dlp = self.require_tool(ToolKind::YtDlp)?;
            let js_runtime = self.resolve_js_runtime();
            let temp_dir = tempfile::tempdir()?;
            let (cookie_source, cookie_policy, auth_domains) =
                self.resolve_effective_cookies(req.cookie_override.as_ref());
            let fetched = run_with_cookie_retry(
                &self.store,
                url.as_str(),
                &cookie_source,
                cookie_policy,
                &auth_domains,
                |cookies| {
                    spool_engine::fetch_subtitles_with_cookie_source(
                        &yt_dlp,
                        &url,
                        req.language,
                        temp_dir.path(),
                        js_runtime,
                        cookies,
                        None,
                    )
                },
            )?;
            let (segments, _plain) = clean_subtitles(&fetched.raw);
            (None, fetched.language, segments, Vec::new(), None)
        };

        let (range_ms, matched_chapter) = resolve_transcript_window(
            explicit_range_ms,
            req.chapter,
            &media_chapters,
            media_duration,
        )?;
        Ok(build_transcript_outcome(
            trimmed,
            media_id,
            resolved_lang,
            req.format,
            all_segments,
            &media_chapters,
            range_ms,
            req.after_ms,
            req.offset_chars,
            req.max_chars,
            matched_chapter,
        ))
    }

    fn handle_missing_transcript(
        &self,
        media: &MediaRecord,
        language: &str,
        transcriber_spec: Option<&str>,
        err: OpsError,
    ) -> Result<(Option<MediaId>, String, Vec<TranscriptSegment>), OpsError> {
        if let Some(spec) = transcriber_spec
            && Path::new(&media.file_path).is_file()
        {
            let record = self.transcribe_media_audio(media, language, spec)?;
            return Ok((Some(media.id), record.language, record.segments));
        }

        let reason_raw = err.to_string();
        let (reason, _, _) = truncate_chars(&reason_raw, Some(MAX_TRANSCRIPT_MISSING_REASON_CHARS));
        let detail = json!({
            "file_path": media.file_path,
            "url": media.url,
            "language": language,
            "reason": reason,
        })
        .to_string();
        if let Err(event_err) = self.store.record_event(
            EventKind::TranscriptMissing,
            None,
            Some(media.id),
            None,
            Some("transcript"),
            self.agent.as_deref(),
            Some(&detail),
            now_ms(),
        ) {
            eprintln!("spool: failed to record transcript_missing event: {event_err}");
        }
        notify_desktop(&self.paths);
        Err(err)
    }

    fn transcribe_audio_file(
        &self,
        input_path: &Path,
        language: &str,
        transcriber_spec: &str,
    ) -> Result<(String, Vec<TranscriptSegment>), OpsError> {
        if !input_path.is_file() {
            return Err(OpsError::NotFound(format!(
                "media file missing on disk: {}",
                input_path.display()
            )));
        }

        let raw = if transcriber_spec.trim() == "hex" {
            spool_engine::run_external_transcriber(
                transcriber_spec,
                input_path,
                Some(language),
                FFMPEG_TIMEOUT,
                None,
            )?
        } else {
            let ffmpeg = self.require_tool(ToolKind::Ffmpeg)?;
            let dir = tempfile::tempdir()?;
            let wav_path = dir.path().join("audio-16k.wav");
            drop(spool_engine::extract_audio(
                &ffmpeg,
                input_path,
                &wav_path,
                AudioExtractFormat::Wav,
                true,
                FFMPEG_TIMEOUT,
                None,
            )?);
            spool_engine::run_external_transcriber(
                transcriber_spec,
                &wav_path,
                Some(language),
                FFMPEG_TIMEOUT,
                None,
            )?
        };
        let (plain_text, segments) = parse_transcript_payload(&raw);
        if plain_text.trim().is_empty() || segments.is_empty() {
            return Err(OpsError::InvalidArgument(
                "external transcriber produced an empty transcript".to_owned(),
            ));
        }
        Ok((plain_text, segments))
    }

    fn transcribe_media_audio(
        &self,
        media: &MediaRecord,
        language: &str,
        transcriber_spec: &str,
    ) -> Result<TranscriptRecord, OpsError> {
        let input_path = Path::new(&media.file_path);
        let (plain_text, segments) =
            self.transcribe_audio_file(input_path, language, transcriber_spec)?;

        let record = TranscriptRecord {
            media_id: media.id,
            language: language.trim().to_owned(),
            plain_text,
            segments,
            created_at_ms: now_ms(),
        };
        self.store.upsert_transcript(&record)?;
        notify_desktop(&self.paths);
        Ok(record)
    }

    /// Ingests an externally produced transcript (JSON, VTT, SRT, or plain text) into SQLite.
    pub(crate) fn transcript_ingest(
        &self,
        media_id: MediaId,
        raw_input: &str,
        language: &str,
        source: Option<&str>,
        format: TranscriptFormat,
        max_chars: Option<usize>,
    ) -> Result<TranscriptOutcome, OpsError> {
        let lang = language.trim();
        if lang.is_empty() {
            return Err(OpsError::InvalidArgument(
                "language must not be empty".to_owned(),
            ));
        }
        if self.store.get_media(media_id)?.is_none() {
            return Err(OpsError::NotFound(format!(
                "media item not found: {media_id}"
            )));
        }

        let (plain_text, segments) = parse_transcript_payload(raw_input);
        if plain_text.trim().is_empty() || segments.is_empty() {
            return Err(OpsError::InvalidArgument(
                "transcript content is empty".to_owned(),
            ));
        }

        let src_clean = source.map(str::trim).filter(|s| !s.is_empty());
        let record = TranscriptRecord {
            media_id,
            language: lang.to_owned(),
            plain_text,
            segments,
            created_at_ms: now_ms(),
        };
        self.store.upsert_transcript(&record)?;

        if let Some(src) = src_clean {
            let actor = self.agent.as_deref().unwrap_or(src);
            if let Err(err) = self.store.record_agent_audit(
                actor,
                "transcript.ingest",
                &format!("{media_id} source={src}"),
                now_ms(),
            ) {
                eprintln!("spool: failed to record ingest audit: {err}");
            }
        } else {
            self.audit("transcript.ingest", &media_id.to_string());
        }

        notify_desktop(&self.paths);

        let label = src_clean.map_or_else(|| media_id.to_string(), str::to_owned);
        Ok(build_transcript_outcome(
            &label,
            Some(media_id),
            record.language,
            format,
            record.segments,
            &[],
            None,
            None,
            None,
            max_chars,
            None,
        ))
    }

    /// Extracts an audio track from a library item or local media file.
    pub(crate) fn extract_audio(
        &self,
        target: &str,
        format: AudioExtractFormat,
        mono_16k: bool,
        output: Option<&Path>,
    ) -> Result<AudioOutcome, OpsError> {
        let (media_id, input_path, _duration, _chapters) = self.resolve_media_target(target)?;
        self.audit("audio", target.trim());

        let ffmpeg = self.require_tool(ToolKind::Ffmpeg)?;
        let output_path = output.map_or_else(
            || default_audio_output_path(&input_path, format, mono_16k),
            Path::to_path_buf,
        );
        drop(spool_engine::extract_audio(
            &ffmpeg,
            &input_path,
            &output_path,
            format,
            mono_16k,
            FFMPEG_TIMEOUT,
            None,
        )?);
        let size_bytes = fs::metadata(&output_path)?.len();

        Ok(AudioOutcome {
            media_id,
            source_path: input_path.display().to_string(),
            output_path: output_path.display().to_string(),
            format: format.as_str().to_owned(),
            mono_16k,
            size_bytes,
        })
    }

    /// Lists durable events either newest-first (`after_seq == None`) or ascending (`after_seq == Some(n)`).
    pub(crate) fn events_list(
        &self,
        after_seq: Option<i64>,
        filter: &EventFilter,
        limit: usize,
    ) -> Result<Vec<SpoolEvent>, OpsError> {
        let events = match after_seq {
            Some(seq) => self.store.events_after(seq, filter, limit)?,
            None => self.store.recent_events(filter, limit)?,
        };
        Ok(events)
    }

    /// Clears all rows in the durable events table and advances `purged_before_seq`.
    pub(crate) fn events_clear(&self) -> Result<usize, OpsError> {
        self.audit("events.clear", "all");
        let cleared = self.store.clear_events()?;
        notify_desktop(&self.paths);
        Ok(cleared)
    }

    /// Prunes expired or excess rows from the durable events table using optional policy overrides.
    pub(crate) fn events_prune(
        &self,
        retention_days: Option<u64>,
        max_rows: Option<usize>,
    ) -> Result<EventPruneOutcome, OpsError> {
        let (default_days, default_max_rows) = self.store.event_retention_policy()?;
        let days = retention_days.unwrap_or(default_days);
        let rows = max_rows.unwrap_or(default_max_rows);
        self.audit(
            "events.prune",
            &format!("retention_days={days} max_rows={rows}"),
        );
        let outcome = self.store.prune_events(now_ms(), days, rows)?;
        notify_desktop(&self.paths);
        Ok(outcome)
    }

    /// Waits for a single durable event matching `req` using durable catch-up, push socket, and polling.
    pub(crate) fn wait_for_event(
        &self,
        req: &SubscribeRequest,
        timeout: Duration,
    ) -> Result<WaitOutcome, OpsError> {
        let sock_path = events_ipc::socket_path(&self.paths);
        Ok(events_ipc::wait_for_event(
            &self.store,
            &sock_path,
            req,
            timeout,
            None,
        )?)
    }

    /// Appends a neutral external `trigger` event and wakes any listening desktop socket.
    pub(crate) fn trigger(
        &self,
        source: &str,
        job_id: Option<JobId>,
        media_id: Option<MediaId>,
        detail: Option<&str>,
    ) -> Result<TriggerOutcome, OpsError> {
        let src = source.trim();
        if src.is_empty() {
            return Err(OpsError::InvalidArgument(
                "source must not be empty".to_owned(),
            ));
        }
        let detail_clean = detail.map(str::trim).filter(|s| !s.is_empty());
        let event = self.store.record_event(
            EventKind::Trigger,
            job_id,
            media_id,
            None,
            Some(src),
            self.agent.as_deref(),
            detail_clean,
            now_ms(),
        )?;
        let boot_epoch = self.store.event_boot_epoch()?;
        let listener_notified = events_ipc::notify_desktop_status(&self.paths);

        Ok(TriggerOutcome {
            seq: event.seq,
            boot_epoch,
            event_id: event.event_id,
            source: event.source,
            job_id: event.job_id,
            media_id: event.media_id,
            detail: event.detail,
            at_ms: event.at_ms,
            listener_notified,
        })
    }

    /// Validates and persists a new reactive event hook.
    pub(crate) fn hooks_add(
        &self,
        event_kind: EventKind,
        command: &str,
        name: Option<&str>,
        enabled: bool,
    ) -> Result<HookRecord, OpsError> {
        let trimmed_cmd = command.trim();
        let (program, _args) = spool_engine::validate_hook_command(trimmed_cmd)?;
        let hook_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| format!("{program} on {event_kind}"), str::to_owned);
        let hook = HookRecord {
            id: HookId::new(),
            name: hook_name,
            event_kind,
            command: trimmed_cmd.to_owned(),
            enabled,
            last_run_at_ms: None,
            last_status: None,
            last_error: None,
            created_at_ms: now_ms(),
        };
        self.store.insert_hook(&hook)?;
        self.audit(
            "hooks.add",
            &format!("{} {} {}", hook.id, event_kind.as_str(), hook.name),
        );
        notify_desktop(&self.paths);
        Ok(hook)
    }

    /// Lists all configured reactive event hooks.
    pub(crate) fn hooks_list(&self) -> Result<Vec<HookRecord>, OpsError> {
        Ok(self.store.list_hooks()?)
    }

    /// Enables or disables a reactive event hook by ID.
    pub(crate) fn hooks_set_enabled(
        &self,
        id: HookId,
        enabled: bool,
    ) -> Result<HookRecord, OpsError> {
        if !self.store.set_hook_enabled(id, enabled)? {
            return Err(OpsError::NotFound(format!("hook not found: {id}")));
        }
        self.audit(
            if enabled {
                "hooks.enable"
            } else {
                "hooks.disable"
            },
            &id.to_string(),
        );
        notify_desktop(&self.paths);
        self.store
            .list_hooks()?
            .into_iter()
            .find(|h| h.id == id)
            .ok_or_else(|| OpsError::NotFound(format!("hook not found: {id}")))
    }

    /// Deletes a reactive event hook by ID.
    pub(crate) fn hooks_rm(&self, id: HookId) -> Result<(), OpsError> {
        if !self.store.delete_hook(id)? {
            return Err(OpsError::NotFound(format!("hook not found: {id}")));
        }
        self.audit("hooks.rm", &id.to_string());
        notify_desktop(&self.paths);
        Ok(())
    }

    /// Executes a hook against the latest matching event (or a synthetic test event)
    /// and persists the run status in SQLite.
    pub(crate) fn hooks_test(&self, id: HookId) -> Result<HookTestOutcome, OpsError> {
        let hook = self
            .store
            .list_hooks()?
            .into_iter()
            .find(|h| h.id == id)
            .ok_or_else(|| OpsError::NotFound(format!("hook not found: {id}")))?;

        let filter = EventFilter {
            kind: Some(hook.event_kind),
            ..EventFilter::default()
        };
        let event = self
            .store
            .recent_events(&filter, 1)?
            .into_iter()
            .next()
            .unwrap_or_else(|| SpoolEvent {
                seq: 0,
                event_id: "hook-test".to_owned(),
                at_ms: now_ms(),
                kind: hook.event_kind,
                job_id: None,
                media_id: None,
                clip_id: None,
                source: Some("hook-test".to_owned()),
                actor_name: self.agent.clone(),
                detail: Some("test".to_owned()),
            });

        let (file_path, url) = match event.media_id {
            Some(media_id) => self
                .store
                .get_media(media_id)?
                .map_or_else(|| (String::new(), String::new()), |m| (m.file_path, m.url)),
            None => (String::new(), String::new()),
        };

        let event_json = serde_json::to_string(&event).map_err(|err| {
            OpsError::InvalidArgument(format!("failed to serialize event: {err}"))
        })?;

        let ctx = HookContext {
            seq: event.seq,
            kind: event.kind.as_str().to_owned(),
            job_id: event.job_id.map_or_else(String::new, |j| j.to_string()),
            media_id: event.media_id.map_or_else(String::new, |m| m.to_string()),
            file_path,
            url,
            source: event.source.unwrap_or_default(),
            detail: event.detail.unwrap_or_default(),
            event_json,
        };

        let outcome =
            match spool_engine::run_hook_command(&hook.command, &ctx, DEFAULT_HOOK_TIMEOUT, None) {
                Ok(output) => {
                    self.store.record_hook_run(hook.id, now_ms(), "ok", None)?;
                    HookTestOutcome {
                        hook_id: hook.id,
                        ok: true,
                        output: Some(output),
                        error: None,
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    self.store
                        .record_hook_run(hook.id, now_ms(), "error", Some(&msg))?;
                    HookTestOutcome {
                        hook_id: hook.id,
                        ok: false,
                        output: None,
                        error: Some(msg),
                    }
                }
            };

        self.audit(
            "hooks.test",
            &format!("{} {}", hook.id, if outcome.ok { "ok" } else { "error" }),
        );
        notify_desktop(&self.paths);
        Ok(outcome)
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
        let (media_id, input_path, duration, _chapters) = self.resolve_media_target(target)?;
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
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors frames CLI and MCP parameter set including chapters and contact sheet modes"
    )]
    pub(crate) fn frames(
        &self,
        target: &str,
        every_seconds: Option<u64>,
        timestamps: &[String],
        chapters_mode: bool,
        contact_sheet: bool,
        max_frames: usize,
        width: u32,
        output_dir: Option<&Path>,
    ) -> Result<FramesOutcome, OpsError> {
        let (media_id, input_path, duration, chapters) = self.resolve_media_target(target)?;
        self.audit("frames", target.trim());

        let mut timestamps_seconds = Vec::with_capacity(timestamps.len());
        for raw in timestamps {
            timestamps_seconds.push(parse_timestamp_seconds(raw)?);
        }

        if chapters_mode {
            if !timestamps_seconds.is_empty() || every_seconds.is_some() {
                return Err(OpsError::InvalidArgument(
                    "--chapters cannot be combined with --every or --at".to_owned(),
                ));
            }
            if chapters.is_empty() {
                return Err(OpsError::InvalidArgument(
                    "no chapters stored for this media item; pass --every or --at instead"
                        .to_owned(),
                ));
            }
            timestamps_seconds = pick_chapter_frame_timestamps(&chapters, duration, max_frames);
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
            every_seconds: if chapters_mode { None } else { every_seconds },
            timestamps_seconds,
            max_frames,
            width,
        };
        let extracted = spool_engine::extract_frames_detailed(
            &ffmpeg,
            &input_path,
            &pattern,
            &opts,
            duration,
            FFMPEG_TIMEOUT,
            None,
        )?;

        let contact_sheet_path = if contact_sheet && !extracted.is_empty() {
            let paths: Vec<PathBuf> = extracted.iter().map(|f| f.path.clone()).collect();
            let sheet_dest = out_dir.join("contact-sheet.jpg");
            let tile_width = width.clamp(160, 360);
            let saved = spool_engine::create_contact_sheet(
                &ffmpeg,
                &paths,
                &sheet_dest,
                tile_width,
                FFMPEG_TIMEOUT,
                None,
            )?;
            Some(saved.display().to_string())
        } else {
            None
        };

        let frames: Vec<FrameEntry> = extracted
            .into_iter()
            .map(|f| {
                let chapter = f
                    .timestamp_seconds
                    .and_then(|ts| chapter_title_for_timestamp(&chapters, ts));
                FrameEntry {
                    path: f.path.display().to_string(),
                    timestamp_seconds: f.timestamp_seconds,
                    chapter,
                }
            })
            .collect();

        Ok(FramesOutcome {
            source: input_path.display().to_string(),
            output_dir: out_dir.display().to_string(),
            frames,
            contact_sheet_path,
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

    /// Runs a safe FTS5 full-text search across cached transcripts, titles, uploaders, and IDs.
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
        Ok(self.store.search_library(query, limit)?)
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
        let cookie_cfg = self.load_cookie_config();
        let worker_count = subs.len().min(MAX_POLL_WORKERS);
        let next_idx = AtomicUsize::new(0);
        let batches = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..worker_count)
                .map(|_| {
                    let yt_dlp = &yt_dlp;
                    let proxy = proxy.as_deref();
                    let cookie_cfg = &cookie_cfg;
                    let subs = &subs;
                    let next_idx = &next_idx;
                    scope.spawn(
                        move || -> Vec<(usize, Result<Vec<PlaylistEntry>, String>, bool)> {
                            let mut local = Vec::new();
                            loop {
                                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                                if idx >= subs.len() {
                                    break;
                                }
                                let sub = &subs[idx];
                                let (res, used_fallback) = match validate_media_url(&sub.url) {
                                    Err(err) => (Err(err.to_string()), false),
                                    Ok(sub_url) => {
                                        let try_first = should_try_cookies_first(
                                            &cookie_cfg.source,
                                            cookie_cfg.policy,
                                            sub_url.as_str(),
                                            &cookie_cfg.auth_domains,
                                        );
                                        let initial = if try_first {
                                            &cookie_cfg.source
                                        } else {
                                            &CookieSource::None
                                        };
                                        match spool_engine::list_playlist_entries_with_cookie_source(
                                            yt_dlp, &sub_url, limit, proxy, initial, None,
                                        ) {
                                            Ok(entries) => (Ok(entries), false),
                                            Err(EngineError::AuthRequired { .. })
                                                if !try_first
                                                    && cookie_cfg.source.is_configured() =>
                                            {
                                                match spool_engine::list_playlist_entries_with_cookie_source(
                                                    yt_dlp,
                                                    &sub_url,
                                                    limit,
                                                    proxy,
                                                    &cookie_cfg.source,
                                                    None,
                                                ) {
                                                    Ok(entries) => (Ok(entries), true),
                                                    Err(err) => (Err(err.to_string()), false),
                                                }
                                            }
                                            Err(err) => (Err(err.to_string()), false),
                                        }
                                    }
                                };
                                local.push((idx, res, used_fallback));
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

        let mut fetched: Vec<Option<SubPollFetchOutcome>> = vec![None; subs.len()];
        for local in batches {
            for (idx, res, used_fallback) in local {
                if let Some(slot) = fetched.get_mut(idx) {
                    *slot = Some((res, used_fallback));
                }
            }
        }

        let mut pending: Vec<PendingSubPoll> = Vec::with_capacity(subs.len());
        for (sub, fetch_slot) in subs.into_iter().zip(fetched) {
            let poll_res = (|| -> Result<(Vec<PlaylistEntry>, usize), OpsError> {
                let (entries_res, used_fallback) = fetch_slot.unwrap_or_else(|| {
                    (
                        Err("subscription poll worker did not return a result".to_owned()),
                        false,
                    )
                });
                let entries = entries_res.map_err(OpsError::InvalidArgument)?;
                if used_fallback {
                    self.remember_auth_domain(&sub.url);
                }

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
                        Ok(()) => {
                            if !new_entries.is_empty() {
                                let detail = json!({
                                    "subscription_id": sub.id,
                                    "url": sub.url,
                                    "count": new_entries.len(),
                                    "entries": new_entries.iter().map(|e| e.url.as_str()).collect::<Vec<_>>(),
                                })
                                .to_string();
                                if let Err(err) = self.store.record_event(
                                    EventKind::SubFound,
                                    None,
                                    None,
                                    None,
                                    Some("subs"),
                                    self.agent.as_deref(),
                                    Some(&detail),
                                    now_ms(),
                                ) {
                                    eprintln!("spool: failed to record sub_found event: {err}");
                                }
                            }
                            SubPollItem {
                                subscription_id: sub.id,
                                url: sub.url,
                                title: sub.title,
                                new_entries,
                                skipped_existing,
                                grabbed,
                                error: None,
                            }
                        }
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
        let cookies = self.cookies_status();

        let update_failed = matches!(&update_outcome, Some(u) if !u.ok);
        Ok(DoctorOutcome {
            ok: report.all_available() && !update_failed,
            tools: report.tools,
            cookies,
            update: update_outcome,
        })
    }

    fn resolve_media_target(&self, target: &str) -> Result<ResolvedMediaTarget, OpsError> {
        let trimmed = target.trim();
        let path = PathBuf::from(trimmed);
        if path.is_file() {
            return Ok((None, path, None, Vec::new()));
        }
        if let Ok(id) = self.resolve_media_id(trimmed) {
            let media = self
                .store
                .get_media(id)?
                .ok_or_else(|| OpsError::NotFound(format!("media item not found: {id}")))?;
            let media_path = PathBuf::from(&media.file_path);
            if !media_path.is_file() {
                return Err(OpsError::NotFound(format!(
                    "media file missing on disk: {}",
                    media_path.display()
                )));
            }
            return Ok((Some(id), media_path, media.duration_seconds, media.chapters));
        }

        Err(OpsError::NotFound(format!(
            "media item or file not found: {trimmed}"
        )))
    }
}

type SubPollFetchOutcome = (Result<Vec<PlaylistEntry>, String>, bool);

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

fn resolve_configured_transcriber(explicit: Option<&str>) -> Option<String> {
    explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            env::var("SPOOL_TRANSCRIBER_CMD")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
}

const PARAGRAPH_WINDOW_MS: u64 = 25_000;

fn chapter_title_for_timestamp(chapters: &[Chapter], timestamp_seconds: u64) -> Option<String> {
    for (idx, ch) in chapters.iter().enumerate() {
        let next_start = chapters.get(idx + 1).map(|c| c.start_seconds);
        let end = ch.end_seconds.or(next_start);
        let after_start = timestamp_seconds >= ch.start_seconds;
        let before_end = end.is_none_or(|e| timestamp_seconds < e);
        if after_start && before_end {
            return Some(ch.title.clone());
        }
    }
    None
}

fn pick_chapter_frame_timestamps(
    chapters: &[Chapter],
    duration: Option<u64>,
    max_frames: usize,
) -> Vec<u64> {
    if chapters.is_empty() || max_frames == 0 {
        return Vec::new();
    }
    let selected: Vec<&Chapter> = if chapters.len() <= max_frames {
        chapters.iter().collect()
    } else {
        (0..max_frames)
            .map(|i| {
                let idx = (i * chapters.len()) / max_frames;
                &chapters[idx.min(chapters.len() - 1)]
            })
            .collect()
    };
    let mut out = Vec::with_capacity(selected.len());
    for (idx, ch) in selected.iter().enumerate() {
        let next_start = chapters
            .iter()
            .find(|c| c.start_seconds > ch.start_seconds)
            .map(|c| c.start_seconds);
        let end = ch.end_seconds.or(next_start).or(duration);
        let offset = match end {
            Some(e) if e.saturating_sub(ch.start_seconds) >= 6 => 2,
            _ if idx == 0 => 0,
            _ => 0,
        };
        let ts = ch.start_seconds.saturating_add(offset);
        if !out.contains(&ts) {
            out.push(ts);
        }
    }
    out
}

type ResolvedMediaTarget = (Option<MediaId>, PathBuf, Option<u64>, Vec<Chapter>);
type TranscriptWindow = (Option<(u64, u64)>, Option<Chapter>);

fn resolve_transcript_window(
    explicit_range_ms: Option<(u64, u64)>,
    chapter_selector: Option<&str>,
    chapters: &[Chapter],
    duration_seconds: Option<u64>,
) -> Result<TranscriptWindow, OpsError> {
    let Some(raw) = chapter_selector.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((explicit_range_ms, None));
    };
    if chapters.is_empty() {
        return Err(OpsError::InvalidArgument(
            "no chapters stored for this media item".to_owned(),
        ));
    }
    let matched_idx = if let Ok(one_based) = raw.parse::<usize>() {
        if one_based == 0 || one_based > chapters.len() {
            return Err(OpsError::InvalidArgument(format!(
                "chapter {one_based} out of range (1..={})",
                chapters.len()
            )));
        }
        one_based - 1
    } else {
        let needle = raw.to_ascii_lowercase();
        chapters
            .iter()
            .position(|c| c.title.to_ascii_lowercase().contains(&needle))
            .ok_or_else(|| {
                OpsError::NotFound(format!("no chapter matching '{raw}' in media chapters"))
            })?
    };

    let ch = chapters[matched_idx].clone();
    let start_s = ch.start_seconds;
    let end_s = ch
        .end_seconds
        .or_else(|| chapters.get(matched_idx + 1).map(|next| next.start_seconds))
        .or(duration_seconds)
        .unwrap_or(u64::MAX / 1_000);
    Ok((
        Some((start_s.saturating_mul(1_000), end_s.saturating_mul(1_000))),
        Some(ch),
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "transcript formatting takes source metadata, format, chapters, windowing, and pagination bounds"
)]
fn build_transcript_outcome(
    source: &str,
    media_id: Option<MediaId>,
    language: String,
    format: TranscriptFormat,
    all_segments: Vec<TranscriptSegment>,
    chapters: &[Chapter],
    range_ms: Option<(u64, u64)>,
    after_ms: Option<u64>,
    offset_chars: Option<usize>,
    max_chars: Option<usize>,
    chapter: Option<Chapter>,
) -> TranscriptOutcome {
    let segments: Vec<TranscriptSegment> = all_segments
        .into_iter()
        .filter(|seg| {
            let in_range = range_ms
                .is_none_or(|(start_ms, end_ms)| seg.end_ms > start_ms && seg.start_ms < end_ms);
            let after_ok = after_ms.is_none_or(|ms| seg.start_ms >= ms);
            in_range && after_ok
        })
        .collect();

    let plain_text = segments
        .iter()
        .map(|seg| seg.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    let (formatted, truncated, total_chars, next_offset_chars, next_from_ms) =
        format_transcript_output(
            format,
            &plain_text,
            &segments,
            chapters,
            offset_chars,
            max_chars,
        );

    TranscriptOutcome {
        source: source.to_owned(),
        media_id,
        language,
        format,
        plain_text,
        formatted,
        segments,
        truncated,
        total_chars,
        next_offset_chars,
        next_from_ms,
        chapter,
        output_path: None,
    }
}

fn default_audio_output_path(input: &Path, format: AudioExtractFormat, mono_16k: bool) -> PathBuf {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("media");
    let suffix = if mono_16k { "-16k" } else { "-audio" };
    let filename = format!("{stem}{suffix}.{}", format.extension());
    match input.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(filename),
        _ => PathBuf::from(filename),
    }
}

fn seconds_value_to_ms(val: &Value) -> Option<u64> {
    if let Some(secs) = val.as_u64() {
        return Some(secs.saturating_mul(1_000));
    }
    let secs = val.as_f64()?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    Some((secs * 1_000.0).round() as u64)
}

fn parse_segment_array(items: &[Value]) -> Vec<TranscriptSegment> {
    let mut segments = Vec::with_capacity(items.len());
    for item in items {
        if let Ok(seg) = serde_json::from_value::<TranscriptSegment>(item.clone()) {
            let trimmed = seg.text.trim();
            if !trimmed.is_empty() {
                segments.push(TranscriptSegment {
                    start_ms: seg.start_ms,
                    end_ms: seg.end_ms.max(seg.start_ms),
                    text: trimmed.to_owned(),
                });
            }
            continue;
        }
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(text) = obj
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let start_ms = obj
            .get("start_ms")
            .and_then(Value::as_u64)
            .or_else(|| obj.get("start").and_then(seconds_value_to_ms))
            .unwrap_or(0);
        let end_ms = obj
            .get("end_ms")
            .and_then(Value::as_u64)
            .or_else(|| obj.get("end").and_then(seconds_value_to_ms))
            .unwrap_or(start_ms)
            .max(start_ms);
        segments.push(TranscriptSegment {
            start_ms,
            end_ms,
            text: text.to_owned(),
        });
    }
    segments
}

fn join_segments_text(segments: &[TranscriptSegment]) -> String {
    segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Parses an external transcript payload in JSON (`{"text": ...}`, `{"segments": [...]}`, or
/// `[TranscriptSegment]`), `WebVTT`, SRT, or plain text format.
pub(crate) fn parse_transcript_payload(raw: &str) -> (String, Vec<TranscriptSegment>) {
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return (String::new(), Vec::new());
    }

    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(value) = serde_json::from_str::<Value>(trimmed)
    {
        return match value {
            Value::Array(items) => {
                let segments = parse_segment_array(&items);
                (join_segments_text(&segments), segments)
            }
            Value::Object(map) => {
                if let Some(items) = map.get("segments").and_then(Value::as_array) {
                    let segments = parse_segment_array(items);
                    if !segments.is_empty() {
                        return (join_segments_text(&segments), segments);
                    }
                }
                if let Some(text) = map.get("text").and_then(Value::as_str) {
                    return parse_transcript_text(text);
                }
                (String::new(), Vec::new())
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
                (String::new(), Vec::new())
            }
        };
    }

    parse_transcript_text(raw)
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

fn render_paragraph_blocks(segments: &[TranscriptSegment]) -> Vec<(u64, String)> {
    let mut blocks: Vec<(u64, String)> = Vec::new();
    let mut cur_start: Option<u64> = None;
    let mut cur_text = String::new();
    for seg in segments {
        let trimmed = seg.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        match cur_start {
            None => {
                cur_start = Some(seg.start_ms);
                cur_text.push_str(trimmed);
            }
            Some(start)
                if seg.start_ms.saturating_sub(start) >= PARAGRAPH_WINDOW_MS
                    && cur_text.len() >= 120 =>
            {
                blocks.push((
                    start,
                    format!("[{}] {cur_text}", format_timestamp_ms(start)),
                ));
                cur_start = Some(seg.start_ms);
                cur_text.clear();
                cur_text.push_str(trimmed);
            }
            Some(_) => {
                cur_text.push(' ');
                cur_text.push_str(trimmed);
            }
        }
    }
    if let Some(start) = cur_start
        && !cur_text.is_empty()
    {
        blocks.push((
            start,
            format!("[{}] {cur_text}", format_timestamp_ms(start)),
        ));
    }
    blocks
}

fn render_chapter_blocks(
    segments: &[TranscriptSegment],
    chapters: &[Chapter],
) -> Vec<(u64, String)> {
    if chapters.is_empty() {
        return render_paragraph_blocks(segments);
    }
    let mut out: Vec<(u64, String)> = Vec::new();
    for (idx, ch) in chapters.iter().enumerate() {
        let start_ms = ch.start_seconds.saturating_mul(1_000);
        let end_ms = ch
            .end_seconds
            .or_else(|| chapters.get(idx + 1).map(|next| next.start_seconds))
            .map(|s| s.saturating_mul(1_000));
        let ch_segs: Vec<TranscriptSegment> = segments
            .iter()
            .filter(|seg| seg.start_ms >= start_ms && end_ms.is_none_or(|end| seg.start_ms < end))
            .cloned()
            .collect();
        if ch_segs.is_empty() {
            continue;
        }
        out.push((
            start_ms,
            format!("## [{}] {}", format_timestamp_ms(start_ms), ch.title),
        ));
        out.extend(render_paragraph_blocks(&ch_segs));
    }
    if out.is_empty() {
        return render_paragraph_blocks(segments);
    }
    out
}

fn paginate_blocks(
    blocks: &[(u64, String)],
    separator: &str,
    offset_chars: Option<usize>,
    max_chars: Option<usize>,
) -> (String, bool, usize, Option<usize>, Option<u64>) {
    let sep_len = separator.chars().count();
    let mut full = String::new();
    let mut starts: Vec<(usize, u64)> = Vec::with_capacity(blocks.len());
    let mut cursor = 0usize;
    for (idx, (ms, text)) in blocks.iter().enumerate() {
        if idx > 0 {
            full.push_str(separator);
            cursor += sep_len;
        }
        starts.push((cursor, *ms));
        full.push_str(text);
        cursor += text.chars().count();
    }

    let total = cursor;
    let skip = offset_chars.unwrap_or(0).min(total);
    let remaining = total.saturating_sub(skip);
    let (slice, truncated, next_offset) = match max_chars {
        Some(limit) if remaining > limit => {
            let text: String = full.chars().skip(skip).take(limit).collect();
            (text, true, Some(skip + limit))
        }
        _ => {
            let text: String = full.chars().skip(skip).collect();
            (text, false, None)
        }
    };
    let next_from_ms = next_offset.and_then(|end_pos| {
        starts
            .iter()
            .find(|(char_pos, _)| *char_pos >= end_pos)
            .map(|(_, ms)| *ms)
    });
    (slice, truncated, total, next_offset, next_from_ms)
}

fn format_transcript_output(
    format: TranscriptFormat,
    _plain_text: &str,
    segments: &[TranscriptSegment],
    chapters: &[Chapter],
    offset_chars: Option<usize>,
    max_chars: Option<usize>,
) -> (String, bool, usize, Option<usize>, Option<u64>) {
    match format {
        TranscriptFormat::Text => {
            let blocks: Vec<(u64, String)> = segments
                .iter()
                .map(|seg| (seg.start_ms, seg.text.clone()))
                .collect();
            paginate_blocks(&blocks, "\n", offset_chars, max_chars)
        }
        TranscriptFormat::Timestamped => {
            let blocks: Vec<(u64, String)> = segments
                .iter()
                .map(|seg| {
                    (
                        seg.start_ms,
                        format!("[{}] {}", format_timestamp_ms(seg.start_ms), seg.text),
                    )
                })
                .collect();
            paginate_blocks(&blocks, "\n", offset_chars, max_chars)
        }
        TranscriptFormat::Paragraphs => {
            let blocks = render_paragraph_blocks(segments);
            paginate_blocks(&blocks, "\n\n", offset_chars, max_chars)
        }
        TranscriptFormat::Chapters => {
            let blocks = render_chapter_blocks(segments, chapters);
            paginate_blocks(&blocks, "\n\n", offset_chars, max_chars)
        }
        TranscriptFormat::Json => {
            let (text, truncated, total, emitted) =
                truncate_json_segments_count(segments, max_chars);
            let next_from_ms = if truncated {
                segments.get(emitted).map(|seg| seg.start_ms)
            } else {
                None
            };
            (text, truncated, total, None, next_from_ms)
        }
    }
}

fn truncate_json_segments_count(
    segments: &[TranscriptSegment],
    max_chars: Option<usize>,
) -> (String, bool, usize, usize) {
    let full = serde_json::to_string_pretty(segments).unwrap_or_else(|_| "[]".to_owned());
    let total = full.chars().count();
    let Some(limit) = max_chars else {
        return (full, false, total, segments.len());
    };
    if total <= limit {
        return (full, false, total, segments.len());
    }

    let mut lo = 0usize;
    let mut hi = segments.len();
    let mut best = "[]".to_owned();
    let mut best_count = 0usize;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let candidate =
            serde_json::to_string_pretty(&segments[..mid]).unwrap_or_else(|_| "[]".to_owned());
        if candidate.chars().count() <= limit {
            best = candidate;
            best_count = mid;
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    (best, true, total, best_count)
}

#[cfg(test)]
fn truncate_json_segments(
    segments: &[TranscriptSegment],
    max_chars: Option<usize>,
) -> (String, bool, usize) {
    let (text, truncated, total, _) = truncate_json_segments_count(segments, max_chars);
    (text, truncated, total)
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
        assert!(!default_req.include_full_probe);
        assert!(!default_req.with_transcript);
        assert!(!default_req.force);
        assert_eq!(default_req.preset, Preset::Best);
        assert_eq!(default_req.quality, None);
        assert_eq!(default_req.output_format, None);
        assert_eq!(default_req.clip, None);
        assert_eq!(default_req.output_dir, None);
        assert_eq!(default_req.route, None);
        assert_eq!(default_req.cookie_override, None);

        let full_req = GrabRequest {
            url: "https://example.com/video",
            include_full_probe: true,
            ..GrabRequest::default()
        };
        assert_eq!(full_req.url, "https://example.com/video");
        assert!(full_req.include_full_probe);
        assert_eq!(full_req.preset, Preset::Best);
        assert_eq!(full_req.quality, None);
        assert_eq!(full_req.output_format, None);
        assert_eq!(full_req.clip, None);
        assert_eq!(full_req.output_dir, None);
        assert_eq!(full_req.route, None);
        assert_eq!(full_req.cookie_override, None);
    }

    #[test]
    fn cookie_config_set_import_clear_and_policy_helpers() {
        let dir = tempfile::tempdir().unwrap();
        let ops = make_file_ops(dir.path());

        let initial = ops.load_cookie_config();
        assert_eq!(initial.source, CookieSource::None);
        assert_eq!(initial.policy, CookiePolicy::Auto);
        assert!(initial.auth_domains.is_empty());

        let browser_src =
            CookieSource::from_browser(BrowserCookies::Brave, Some("Profile 1".to_owned()));
        let report = ops
            .cookies_set(&browser_src, Some(CookiePolicy::Always))
            .unwrap();
        assert_eq!(report.source, browser_src);
        assert_eq!(report.policy, CookiePolicy::Always);
        let reloaded = ops.load_cookie_config();
        assert_eq!(reloaded.source, browser_src);
        assert_eq!(reloaded.policy, CookiePolicy::Always);

        // Explicit overrides bypass saved config.
        let (eff_none, eff_none_pol, _) = ops.resolve_effective_cookies(Some(&CookieSource::None));
        assert_eq!(eff_none, CookieSource::None);
        assert_eq!(eff_none_pol, CookiePolicy::Auto);

        let explicit_ff = CookieSource::from_browser(BrowserCookies::Firefox, None);
        let (eff_ff, eff_ff_pol, eff_ff_domains) =
            ops.resolve_effective_cookies(Some(&explicit_ff));
        assert_eq!(eff_ff, explicit_ff);
        assert_eq!(eff_ff_pol, CookiePolicy::Always);
        assert!(eff_ff_domains.is_empty());

        // Import valid Netscape cookies.txt into managed 0600 file.
        let sample_src = dir.path().join("export-cookies.txt");
        let future_expiry = 4_102_444_800_i64;
        spool_store::durable::write_atomic(
            &sample_src,
            format!(
                "# Netscape HTTP Cookie File\n.reddit.com\tTRUE\t/\tTRUE\t{future_expiry}\treddit_session\tabc123\n"
            )
            .as_bytes(),
        )
        .unwrap();
        let imported = ops
            .cookies_import(&sample_src, Some(CookiePolicy::Auto))
            .unwrap();
        let managed = managed_cookie_file_path(&ops.paths.data_dir);
        assert_eq!(
            imported.source,
            CookieSource::File {
                path: managed.display().to_string()
            }
        );
        assert_eq!(imported.policy, CookiePolicy::Auto);
        assert!(matches!(
            imported.status,
            spool_protocol::CookieAccessState::FileReady {
                cookie_count: 1,
                ..
            }
        ));
        assert!(managed.is_file());

        // Clear resets settings and deletes managed cookies.txt.
        let cleared = ops.cookies_clear().unwrap();
        assert_eq!(cleared.source, CookieSource::None);
        assert_eq!(cleared.status, spool_protocol::CookieAccessState::Disabled);
        assert!(!managed.exists());
    }

    #[test]
    fn should_try_cookies_first_and_remember_auth_domain() {
        let dir = tempfile::tempdir().unwrap();
        let ops = make_file_ops(dir.path());
        let src = CookieSource::from_browser(BrowserCookies::Firefox, None);

        assert!(!should_try_cookies_first(
            &CookieSource::None,
            CookiePolicy::Always,
            "https://www.reddit.com/r/rust/",
            &["reddit.com".to_owned()],
        ));
        assert!(should_try_cookies_first(
            &src,
            CookiePolicy::Always,
            "https://example.com/video",
            &[],
        ));
        assert!(!should_try_cookies_first(
            &src,
            CookiePolicy::Auto,
            "https://www.reddit.com/r/rust/",
            &[],
        ));
        assert!(should_try_cookies_first(
            &src,
            CookiePolicy::Auto,
            "https://www.reddit.com/r/rust/",
            &["reddit.com".to_owned()],
        ));
        assert!(should_try_cookies_first(
            &src,
            CookiePolicy::Auto,
            "https://old.reddit.com/r/rust/",
            &["reddit.com".to_owned()],
        ));

        ops.remember_auth_domain("https://www.reddit.com/r/rust/comments/abc");
        ops.remember_auth_domain("https://old.reddit.com/r/programming");
        let cfg = ops.load_cookie_config();
        assert_eq!(cfg.auth_domains, vec!["reddit.com".to_owned()]);

        // Atomic merge across independent SQLite connections preserves all domains.
        let store_a = SpoolStore::open(&ops.paths.db_path).unwrap();
        let store_b = SpoolStore::open(&ops.paths.db_path).unwrap();
        remember_auth_domain(&store_a, "https://www.youtube.com/watch?v=1");
        remember_auth_domain(&store_b, "https://vimeo.com/12345");
        let merged = ops.load_cookie_config();
        assert_eq!(
            merged.auth_domains,
            vec![
                "reddit.com".to_owned(),
                "vimeo.com".to_owned(),
                "youtube.com".to_owned(),
            ]
        );
    }

    #[test]
    fn cookies_set_persists_absolute_path_for_relative_file() {
        let dir = tempfile::tempdir().unwrap();
        let ops = make_file_ops(dir.path());

        let abs_file = dir.path().join("relative-cookies.txt");
        let future_expiry = 4_102_444_800_i64;
        spool_store::durable::write_atomic(
            &abs_file,
            format!(
                "# Netscape HTTP Cookie File\n.example.com\tTRUE\t/\tTRUE\t{future_expiry}\tsid\tabc123\n"
            )
            .as_bytes(),
        )
        .unwrap();

        // Build a relative path from cwd to abs_file without mutating process-global cwd.
        let cwd = env::current_dir().unwrap();
        let mut rel = PathBuf::new();
        for component in cwd.components() {
            if matches!(component, std::path::Component::Normal(_)) {
                rel.push("..");
            }
        }
        for component in abs_file.components() {
            if matches!(component, std::path::Component::Normal(_)) {
                rel.push(component);
            }
        }
        assert!(!rel.is_absolute());

        let report = ops
            .cookies_set(
                &CookieSource::File {
                    path: rel.display().to_string(),
                },
                Some(CookiePolicy::Auto),
            )
            .unwrap();
        let expected = fs::canonicalize(&abs_file).unwrap();
        let expected_str = expected.display().to_string();

        assert_eq!(
            report.source,
            CookieSource::File {
                path: expected_str.clone()
            }
        );
        let stored = ops.store.get_setting(SETTING_UI_COOKIE_FILE).unwrap();
        assert_eq!(stored.as_deref(), Some(expected_str.as_str()));
        assert!(Path::new(&expected_str).is_absolute());
        assert_eq!(
            ops.load_cookie_config().source,
            CookieSource::File { path: expected_str }
        );
    }

    #[test]
    fn doctor_outcome_includes_cookies_report() {
        let dir = tempfile::tempdir().unwrap();
        let ops = make_file_ops(dir.path());
        let outcome = ops.doctor(false).unwrap();
        assert_eq!(outcome.cookies.source, CookieSource::None);
        assert_eq!(outcome.cookies.policy, CookiePolicy::Auto);
        assert_eq!(
            outcome.cookies.status,
            spool_protocol::CookieAccessState::Disabled
        );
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

    fn make_file_ops(dir: &Path) -> SpoolOps {
        let paths = SpoolPaths::resolve(Some(&dir.join("data")), Some(&dir.join("lib")));
        fs::create_dir_all(&paths.data_dir).unwrap();
        let store = SpoolStore::open(&paths.db_path).unwrap();
        let doctor =
            ToolDoctor::with_search_dirs(vec![ToolKind::YtDlp, ToolKind::Ffmpeg], Vec::new());
        SpoolOps::new(store, doctor, paths, Some("wave2a-test".to_owned()))
    }

    fn insert_sample_media(ops: &SpoolOps, title: &str) -> MediaId {
        let media_id = MediaId::new();
        ops.store
            .insert_media(&MediaRecord {
                id: media_id,
                url: format!("https://example.com/watch?v={media_id}"),
                external_id: None,
                title: title.to_owned(),
                uploader: None,
                duration_seconds: Some(120),
                file_path: "/tmp/sample.mp4".to_owned(),
                codec: Some("h264".to_owned()),
                size_bytes: 2048,
                thumbnail_path: None,
                chapters: Vec::new(),
                created_at_ms: 1_700_000_000_000,
            })
            .unwrap();
        media_id
    }

    #[test]
    fn parse_transcript_payload_supports_all_formats_and_rejects_empty() {
        // Hex JSON {"text": "..."}
        let (hex_plain, hex_segs) =
            parse_transcript_payload(r#"{"text":"Hello from Hex transcriber."}"#);
        assert_eq!(hex_plain, "Hello from Hex transcriber.");
        assert_eq!(hex_segs.len(), 1);
        assert_eq!(hex_segs[0].start_ms, 0);

        // Whisper JSON {"segments": [{start, end, text}]}
        let (whisper_plain, whisper_segs) = parse_transcript_payload(
            r#"{"text":"ignored","segments":[{"start":1.25,"end":3.5,"text":"First line"},{"start":3.5,"end":6,"text":"Second line"}]}"#,
        );
        assert_eq!(whisper_plain, "First line\nSecond line");
        assert_eq!(whisper_segs.len(), 2);
        assert_eq!(whisper_segs[0].start_ms, 1_250);
        assert_eq!(whisper_segs[0].end_ms, 3_500);
        assert_eq!(whisper_segs[1].start_ms, 3_500);
        assert_eq!(whisper_segs[1].end_ms, 6_000);

        // Vec<TranscriptSegment>
        let (arr_plain, arr_segs) = parse_transcript_payload(
            r#"[{"start_ms":100,"end_ms":900,"text":"Segment one"},{"start_ms":1000,"end_ms":2000,"text":"Segment two"}]"#,
        );
        assert_eq!(arr_plain, "Segment one\nSegment two");
        assert_eq!(arr_segs.len(), 2);
        assert_eq!(arr_segs[0].start_ms, 100);

        // WebVTT
        let (vtt_plain, vtt_segs) =
            parse_transcript_payload("WEBVTT\n\n00:00:00.000 --> 00:00:02.000\nVTT caption line\n");
        assert_eq!(vtt_plain, "VTT caption line");
        assert_eq!(vtt_segs.len(), 1);

        // SRT
        let (srt_plain, srt_segs) =
            parse_transcript_payload("1\n00:00:01,000 --> 00:00:03,000\nSRT caption line\n");
        assert_eq!(srt_plain, "SRT caption line");
        assert_eq!(srt_segs.len(), 1);

        // Plain text
        let (txt_plain, txt_segs) = parse_transcript_payload("Line one\n\nLine two\n");
        assert_eq!(txt_plain, "Line one\nLine two");
        assert_eq!(txt_segs.len(), 1);

        // Empty payloads rejected
        for empty in [
            "",
            "   \n\t ",
            "{}",
            "[]",
            r#"{"text":"   "}"#,
            r#"{"segments":[]}"#,
        ] {
            let (plain, segs) = parse_transcript_payload(empty);
            assert!(plain.is_empty(), "expected empty plain for {empty:?}");
            assert!(segs.is_empty(), "expected empty segs for {empty:?}");
        }
    }

    #[test]
    fn transcript_ingest_persists_fts_and_emits_event() {
        let dir = tempfile::tempdir().unwrap();
        let ops = make_file_ops(dir.path());
        let media_id = insert_sample_media(&ops, "Ingest Test Video");

        let err = ops
            .transcript_ingest(
                media_id,
                "   ",
                "en",
                Some("hex"),
                TranscriptFormat::Text,
                None,
            )
            .unwrap_err();
        assert!(matches!(err, OpsError::InvalidArgument(_)));

        let missing_err = ops
            .transcript_ingest(
                MediaId::new(),
                "hello",
                "en",
                Some("hex"),
                TranscriptFormat::Text,
                None,
            )
            .unwrap_err();
        assert!(matches!(missing_err, OpsError::NotFound(_)));

        let outcome = ops
            .transcript_ingest(
                media_id,
                r#"{"text":"Spool ingests whisper transcripts cleanly."}"#,
                "en",
                Some("hex"),
                TranscriptFormat::Text,
                None,
            )
            .unwrap();
        assert_eq!(outcome.media_id, Some(media_id));
        assert_eq!(outcome.source, "hex");
        assert_eq!(
            outcome.plain_text,
            "Spool ingests whisper transcripts cleanly."
        );

        let hits = ops.library_search("whisper", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].media_id, media_id);

        let events = ops
            .events_list(
                None,
                &EventFilter {
                    kind: Some(EventKind::TranscriptSaved),
                    media_id: Some(media_id),
                    ..EventFilter::default()
                },
                10,
            )
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::TranscriptSaved);
    }

    #[test]
    fn trigger_events_list_clear_and_wait_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let ops = make_file_ops(dir.path());
        let initial_epoch = ops.store.event_boot_epoch().unwrap();

        let trig1 = ops
            .trigger("hook-a", None, None, Some("first payload"))
            .unwrap();
        assert!(!trig1.listener_notified);
        assert_eq!(trig1.boot_epoch, initial_epoch);

        let trig2 = ops
            .trigger("hook-b", None, None, Some("second payload"))
            .unwrap();
        assert!(trig2.seq > trig1.seq);

        // Recent order is newest-first
        let recent = ops.events_list(None, &EventFilter::default(), 10).unwrap();
        assert_eq!(recent[0].seq, trig2.seq);
        assert_eq!(recent[1].seq, trig1.seq);

        // after_seq order is ascending
        let after = ops
            .events_list(Some(trig1.seq), &EventFilter::default(), 10)
            .unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].seq, trig2.seq);

        // Wait durable catch-up
        let caught = ops
            .wait_for_event(
                &SubscribeRequest {
                    after_seq: Some(trig1.seq),
                    kind: Some(EventKind::Trigger),
                    ..SubscribeRequest::default()
                },
                Duration::from_secs(2),
            )
            .unwrap();
        assert!(!caught.timed_out);
        assert!(!caught.lagged);
        assert_eq!(caught.transport, spool_protocol::WaitTransport::Durable);
        assert_eq!(caught.event.unwrap().seq, trig2.seq);

        // Wait timeout returns timed_out: true without error
        let timed_out = ops
            .wait_for_event(
                &SubscribeRequest {
                    after_seq: Some(trig2.seq),
                    kind: Some(EventKind::Trigger),
                    ..SubscribeRequest::default()
                },
                Duration::from_millis(120),
            )
            .unwrap();
        assert!(timed_out.timed_out);
        assert!(!timed_out.lagged);
        assert!(timed_out.event.is_none());

        // Wait boot_epoch mismatch returns lagged: true
        let bad_epoch = ops
            .wait_for_event(
                &SubscribeRequest {
                    after_seq: Some(trig2.seq),
                    boot_epoch: Some(initial_epoch.saturating_add(99)),
                    ..SubscribeRequest::default()
                },
                Duration::from_secs(2),
            )
            .unwrap();
        assert!(bad_epoch.lagged);
        assert!(!bad_epoch.timed_out);

        // Clear events advances purged_before_seq -> older cursor reports lagged
        let cleared = ops.events_clear().unwrap();
        assert!(cleared >= 2);
        let lagged = ops
            .wait_for_event(
                &SubscribeRequest {
                    after_seq: Some(trig1.seq),
                    ..SubscribeRequest::default()
                },
                Duration::from_secs(2),
            )
            .unwrap();
        assert!(lagged.lagged);
        assert!(lagged.earliest_seq.is_some());
    }

    #[test]
    fn events_prune_and_wait_lag_after_prune() {
        let dir = tempfile::tempdir().unwrap();
        let ops = make_file_ops(dir.path());
        ops.store
            .set_setting(spool_store::EVENTS_MAX_ROWS_KEY, "2", now_ms())
            .unwrap();

        let mut seqs = Vec::new();
        for idx in 0..5_u32 {
            let trig = ops
                .trigger("prune-test", None, None, Some(&format!("msg-{idx}")))
                .unwrap();
            seqs.push(trig.seq);
        }

        // Uses configured policy (max_rows=2) when overrides are None.
        let outcome = ops.events_prune(None, None).unwrap();
        assert_eq!(outcome.deleted, 3);
        assert_eq!(outcome.max_rows, 2);
        assert_eq!(outcome.purged_before_seq, seqs[2]);

        // Consumer positioned before purged_before_seq observes lagged: true.
        let lagged = ops
            .wait_for_event(
                &SubscribeRequest {
                    after_seq: Some(seqs[0]),
                    ..SubscribeRequest::default()
                },
                Duration::from_secs(2),
            )
            .unwrap();
        assert!(lagged.lagged);
        assert!(!lagged.timed_out);
        assert_eq!(lagged.earliest_seq, Some(seqs[3]));

        // Consumer at purged_before_seq still receives the next retained event.
        let caught = ops
            .wait_for_event(
                &SubscribeRequest {
                    after_seq: Some(seqs[2]),
                    ..SubscribeRequest::default()
                },
                Duration::from_secs(2),
            )
            .unwrap();
        assert!(!caught.lagged);
        assert_eq!(caught.event.unwrap().seq, seqs[3]);

        // Explicit override trims further to 1 row.
        let tighter = ops.events_prune(Some(0), Some(1)).unwrap();
        assert_eq!(tighter.deleted, 1);
        assert_eq!(tighter.retention_days, 0);
        assert_eq!(tighter.max_rows, 1);
        assert_eq!(tighter.purged_before_seq, seqs[3]);
    }

    #[cfg(unix)]
    #[test]
    fn wait_receives_push_frame_from_spool_sock() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let ops = make_file_ops(dir.path());
        let sock_path = events_ipc::socket_path(&ops.paths);
        let listener = UnixListener::bind(&sock_path).unwrap();
        let boot_epoch = ops.store.event_boot_epoch().unwrap();
        let start_seq = ops.store.latest_event_seq().unwrap();

        let pushed_event = SpoolEvent {
            seq: start_seq + 1,
            event_id: "evt-push-1".to_owned(),
            at_ms: now_ms(),
            kind: EventKind::Trigger,
            job_id: None,
            media_id: None,
            clip_id: None,
            source: Some("push-test".to_owned()),
            actor_name: None,
            detail: Some("hello".to_owned()),
        };
        let pushed_clone = pushed_event.clone();

        let outcome = std::thread::scope(|scope| {
            let server = scope.spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let parsed: Value = serde_json::from_str(&line).unwrap();
                assert!(parsed.get("subscribe").is_some());

                let ready = serde_json::to_string(&spool_protocol::PushFrame::Ready {
                    current_seq: start_seq,
                    boot_epoch,
                })
                .unwrap();
                writeln!(stream, ">{ready}").unwrap();

                let item = serde_json::to_string(&spool_protocol::PushFrame::Item {
                    event: pushed_clone,
                })
                .unwrap();
                writeln!(stream, ">{item}").unwrap();
                stream.flush().unwrap();
            });

            let res = ops
                .wait_for_event(
                    &SubscribeRequest {
                        after_seq: Some(start_seq),
                        kind: Some(EventKind::Trigger),
                        source: Some("push-test".to_owned()),
                        ..SubscribeRequest::default()
                    },
                    Duration::from_secs(2),
                )
                .unwrap();
            server.join().unwrap();
            res
        });

        assert!(!outcome.timed_out);
        assert!(!outcome.lagged);
        assert_eq!(outcome.transport, spool_protocol::WaitTransport::Push);
        assert_eq!(outcome.event, Some(pushed_event));
    }

    #[test]
    fn hooks_crud_validates_command_and_missing_ids() {
        let dir = tempfile::tempdir().unwrap();
        let ops = make_file_ops(dir.path());

        for bad in [
            "",
            "echo hi; id",
            "echo hi && id",
            "echo $(id)",
            "cmd | cat",
        ] {
            let err = ops
                .hooks_add(EventKind::Trigger, bad, None, true)
                .unwrap_err();
            assert!(
                matches!(err, OpsError::Engine(EngineError::InvalidArgument(_))),
                "expected invalid argument for {bad:?}, got {err:?}"
            );
        }

        let created = ops
            .hooks_add(
                EventKind::MediaAdded,
                "/usr/bin/true {media_id}",
                None,
                true,
            )
            .unwrap();
        assert!(created.enabled);
        assert_eq!(created.name, "/usr/bin/true on media_added");
        assert_eq!(created.event_kind, EventKind::MediaAdded);

        let disabled = ops
            .hooks_add(
                EventKind::Trigger,
                "/usr/bin/true {detail}",
                Some("Trigger logger"),
                false,
            )
            .unwrap();
        assert!(!disabled.enabled);
        assert_eq!(disabled.name, "Trigger logger");

        let listed = ops.hooks_list().unwrap();
        assert_eq!(listed.len(), 2);

        let toggled_off = ops.hooks_set_enabled(created.id, false).unwrap();
        assert!(!toggled_off.enabled);
        let toggled_on = ops.hooks_set_enabled(created.id, true).unwrap();
        assert!(toggled_on.enabled);

        let missing = HookId::new();
        assert!(matches!(
            ops.hooks_set_enabled(missing, false),
            Err(OpsError::NotFound(_))
        ));
        assert!(matches!(ops.hooks_rm(missing), Err(OpsError::NotFound(_))));
        assert!(matches!(
            ops.hooks_test(missing),
            Err(OpsError::NotFound(_))
        ));

        ops.hooks_rm(created.id).unwrap();
        ops.hooks_rm(disabled.id).unwrap();
        assert!(ops.hooks_list().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates executable mock hook scripts inside a TempDir"
    )]
    fn hooks_test_executes_script_and_records_status() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let ops = make_file_ops(dir.path());

        let ok_script = dir.path().join("ok.sh");
        std::fs::write(
            &ok_script,
            "#!/bin/sh\nprintf '%s|%s|%s|%s' \"$1\" \"$2\" \"$3\" \"$4\"\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&ok_script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&ok_script, perms).unwrap();

        let fail_script = dir.path().join("fail.sh");
        std::fs::write(&fail_script, "#!/bin/sh\necho 'boom' >&2\nexit 3\n").unwrap();
        let mut perms = std::fs::metadata(&fail_script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fail_script, perms).unwrap();

        // Synthetic fallback when no matching event exists yet.
        let trigger_hook = ops
            .hooks_add(
                EventKind::Trigger,
                &format!(
                    "'{}' {{seq}} {{kind}} {{source}} {{detail}}",
                    ok_script.display()
                ),
                Some("synthetic"),
                true,
            )
            .unwrap();
        let synth_outcome = ops.hooks_test(trigger_hook.id).unwrap();
        assert!(synth_outcome.ok);
        assert_eq!(
            synth_outcome.output.as_deref(),
            Some("0|trigger|hook-test|test")
        );
        assert!(synth_outcome.error.is_none());

        let persisted = ops
            .hooks_list()
            .unwrap()
            .into_iter()
            .find(|h| h.id == trigger_hook.id)
            .unwrap();
        assert_eq!(persisted.last_status.as_deref(), Some("ok"));
        assert!(persisted.last_run_at_ms.is_some());
        assert!(persisted.last_error.is_none());

        // Real matching event enriches file_path and url from media_items.
        let media_id = insert_sample_media(&ops, "Hook Media");
        let media_hook = ops
            .hooks_add(
                EventKind::MediaAdded,
                &format!(
                    "'{}' {{media_id}} {{file_path}} {{url}} {{kind}}",
                    ok_script.display()
                ),
                Some("media-ok"),
                true,
            )
            .unwrap();
        let media_outcome = ops.hooks_test(media_hook.id).unwrap();
        assert!(media_outcome.ok);
        assert_eq!(
            media_outcome.output.as_deref(),
            Some(
                format!(
                    "{media_id}|/tmp/sample.mp4|https://example.com/watch?v={media_id}|media_added"
                )
                .as_str()
            )
        );

        // Failing script records error status and error message.
        let fail_hook = ops
            .hooks_add(
                EventKind::Trigger,
                &format!("'{}' {{seq}}", fail_script.display()),
                Some("fail"),
                true,
            )
            .unwrap();
        let fail_outcome = ops.hooks_test(fail_hook.id).unwrap();
        assert!(!fail_outcome.ok);
        assert!(fail_outcome.output.is_none());
        assert!(
            fail_outcome
                .error
                .as_deref()
                .is_some_and(|e| e.contains("boom"))
        );

        let persisted_fail = ops
            .hooks_list()
            .unwrap()
            .into_iter()
            .find(|h| h.id == fail_hook.id)
            .unwrap();
        assert_eq!(persisted_fail.last_status.as_deref(), Some("error"));
        assert!(persisted_fail.last_run_at_ms.is_some());
        assert!(
            persisted_fail
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("boom"))
        );
    }

    #[test]
    fn transcript_pagination_paragraphs_chapters_and_flexible_targets() {
        let dir = tempfile::tempdir().unwrap();
        let ops = make_file_ops(dir.path());
        let media_id = MediaId::new();
        let media_file = dir.path().join("demo.mp4");
        spool_store::durable::write_atomic(&media_file, b"fake-media").unwrap();
        ops.store
            .insert_media(&MediaRecord {
                id: media_id,
                url: "https://example.com/watch?v=chdemo".to_owned(),
                external_id: Some("chdemo".to_owned()),
                title: "Chaptered Talk".to_owned(),
                uploader: Some("Media Lab".to_owned()),
                duration_seconds: Some(120),
                file_path: media_file.display().to_string(),
                codec: Some("av1".to_owned()),
                size_bytes: 10,
                thumbnail_path: None,
                chapters: vec![
                    Chapter {
                        title: "Intro".to_owned(),
                        start_seconds: 0,
                        end_seconds: Some(40),
                    },
                    Chapter {
                        title: "Splat Engine".to_owned(),
                        start_seconds: 40,
                        end_seconds: Some(120),
                    },
                ],
                created_at_ms: 1_700_000_000_000,
            })
            .unwrap();
        ops.store
            .upsert_transcript(&TranscriptRecord {
                media_id,
                language: "en".to_owned(),
                plain_text: "Opening words\nMore intro\nNow the splat engine\nClosing notes"
                    .to_owned(),
                segments: vec![
                    TranscriptSegment {
                        start_ms: 1_000,
                        end_ms: 10_000,
                        text: "Opening words".to_owned(),
                    },
                    TranscriptSegment {
                        start_ms: 15_000,
                        end_ms: 30_000,
                        text: "More intro".to_owned(),
                    },
                    TranscriptSegment {
                        start_ms: 45_000,
                        end_ms: 60_000,
                        text: "Now the splat engine".to_owned(),
                    },
                    TranscriptSegment {
                        start_ms: 90_000,
                        end_ms: 110_000,
                        text: "Closing notes".to_owned(),
                    },
                ],
                created_at_ms: 1_700_000_001_000,
            })
            .unwrap();

        // Flexible target resolution: external ID, UUID prefix, and URL all resolve.
        assert_eq!(ops.resolve_media_id("chdemo").unwrap(), media_id);
        let prefix = &media_id.to_string()[..8];
        assert_eq!(ops.resolve_media_id(prefix).unwrap(), media_id);
        assert_eq!(
            ops.resolve_media_id("https://example.com/watch?v=chdemo")
                .unwrap(),
            media_id
        );

        // Chapter-grouped format renders headings.
        let ch_out = ops
            .transcript(&TranscriptRequest {
                target: "chdemo",
                language: "en",
                format: TranscriptFormat::Chapters,
                max_chars: None,
                offset_chars: None,
                after_ms: None,
                range: None,
                chapter: None,
                cookie_override: None,
                refresh: false,
                from_audio: false,
                transcriber: None,
            })
            .unwrap();
        assert!(ch_out.formatted.contains("## [00:00] Intro"));
        assert!(ch_out.formatted.contains("## [00:40] Splat Engine"));

        // Chapter slicing by title substring and 1-based index.
        let sliced = ops
            .transcript(&TranscriptRequest {
                target: "https://example.com/watch?v=chdemo",
                language: "en",
                format: TranscriptFormat::Paragraphs,
                max_chars: None,
                offset_chars: None,
                after_ms: None,
                range: None,
                chapter: Some("splat"),
                cookie_override: None,
                refresh: false,
                from_audio: false,
                transcriber: None,
            })
            .unwrap();
        assert_eq!(
            sliced.chapter.as_ref().map(|c| c.title.as_str()),
            Some("Splat Engine")
        );
        assert!(sliced.formatted.contains("splat engine"));
        assert!(!sliced.formatted.contains("Opening words"));

        // Pagination returns continuation cursors and page 2 completes the text.
        let page1 = ops
            .transcript(&TranscriptRequest {
                target: prefix,
                language: "en",
                format: TranscriptFormat::Timestamped,
                max_chars: Some(30),
                offset_chars: None,
                after_ms: None,
                range: None,
                chapter: None,
                cookie_override: None,
                refresh: false,
                from_audio: false,
                transcriber: None,
            })
            .unwrap();
        assert!(page1.truncated);
        let next_off = page1.next_offset_chars.expect("next_offset_chars");
        assert!(page1.next_from_ms.is_some());
        let page2 = ops
            .transcript(&TranscriptRequest {
                target: prefix,
                language: "en",
                format: TranscriptFormat::Timestamped,
                max_chars: Some(500),
                offset_chars: Some(next_off),
                after_ms: None,
                range: None,
                chapter: None,
                cookie_override: None,
                refresh: false,
                from_audio: false,
                transcriber: None,
            })
            .unwrap();
        assert!(!page2.truncated);
        assert_eq!(page2.next_offset_chars, None);
        assert!(page2.formatted.contains("Closing notes"));

        // Idempotent grab reuses the existing on-disk download without invoking yt-dlp.
        let reused = ops
            .grab(&GrabRequest {
                url: "https://example.com/watch?v=chdemo",
                with_transcript: true,
                ..GrabRequest::default()
            })
            .unwrap();
        assert!(reused.reused);
        assert_eq!(reused.media.as_ref().map(|m| m.id), Some(media_id));
        assert_eq!(
            reused.transcript.as_ref().map(|t| t.language.as_str()),
            Some("en")
        );

        // Structured missing-yt-dlp error suggests `spool doctor --update`.
        let err = ops.require_tool(ToolKind::YtDlp).unwrap_err();
        let structured = err.to_structured();
        assert_eq!(structured.code, "tool_unavailable");
        assert!(
            structured
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("spool doctor --update"))
        );
    }
}
