//! Persistent sandbox endpoint configuration and shared-URL extraction.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use spool_core::validate_media_url;
use url::Url;

/// Default endpoint for an on-device sandbox (Android Linux Terminal VM, Termux, or ADB reverse).
pub(crate) const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:7780";

/// Android emulator loopback alias reaching the host machine's `spool serve`.
pub(crate) const EMULATOR_ENDPOINT: &str = "http://10.0.2.2:7780";

/// Internal action URI intercepted by `SpoolActivity` to start `spool serve` in Termux.
pub(crate) const TERMUX_START_ACTION_URL: &str = "https://spool-local.invalid/termux/start";

/// Internal action URI intercepted by `SpoolActivity` to launch Termux (or its releases page).
pub(crate) const TERMUX_OPEN_ACTION_URL: &str = "https://spool-local.invalid/termux/open";

/// Internal action URI intercepted by `SpoolActivity` to open Termux GitHub / F-Droid install page.
pub(crate) const TERMUX_INSTALL_ACTION_URL: &str = "https://spool-local.invalid/termux/install";

/// Internal action URI intercepted by `SpoolActivity` to open Termux battery settings.
pub(crate) const TERMUX_BATTERY_ACTION_URL: &str = "https://spool-local.invalid/termux/battery";

/// Internal action URI intercepted by `SpoolActivity` to request `com.termux.permission.RUN_COMMAND`.
pub(crate) const TERMUX_PERMISSION_ACTION_URL: &str =
    "https://spool-local.invalid/termux/permission";

/// Internal action URI intercepted by `SpoolActivity` to open Spool's Android app settings.
pub(crate) const TERMUX_SETTINGS_ACTION_URL: &str = "https://spool-local.invalid/termux/settings";

/// Internal action URI intercepted by `SpoolActivity` to refresh host facts without probing `RUN_COMMAND`.
pub(crate) const TERMUX_REFRESH_ACTION_URL: &str = "https://spool-local.invalid/termux/refresh";

/// Internal action URI intercepted by `SpoolActivity` to re-probe Termux and local tools.
pub(crate) const TERMUX_PROBE_ACTION_URL: &str = "https://spool-local.invalid/termux/probe";

/// Internal action URI intercepted by `SpoolActivity` to run resumable local sandbox bootstrap.
pub(crate) const TERMUX_BOOTSTRAP_ACTION_URL: &str = "https://spool-local.invalid/termux/bootstrap";

/// Internal action URI intercepted by `SpoolActivity` to request `POST_NOTIFICATIONS` permission.
pub(crate) const NOTIFY_REQUEST_ACTION_URL: &str = "https://spool-local.invalid/notify/request";

/// Builds the internal URI to post or update a job progress notification.
#[must_use]
pub(crate) fn notify_progress_action_url(
    profile_id: &str,
    job_id: &str,
    title: &str,
    percent: Option<u8>,
    stage: &str,
) -> String {
    let pct_part = percent.map_or_else(String::new, |p| format!("&percent={p}"));
    format!(
        "https://spool-local.invalid/notify/progress?profile_id={}&job_id={}&title={}{pct_part}&stage={}",
        percent_encode_query_value(profile_id),
        percent_encode_query_value(job_id),
        percent_encode_query_value(title),
        percent_encode_query_value(stage),
    )
}

/// Builds the internal URI to post a job completion notification with Play/Clip/Share actions.
#[must_use]
pub(crate) fn notify_complete_action_url(
    profile_id: &str,
    job_id: &str,
    media_id: Option<&str>,
    title: &str,
) -> String {
    let media_part = media_id
        .filter(|id| !id.trim().is_empty())
        .map_or_else(String::new, |id| {
            format!("&media_id={}", percent_encode_query_value(id))
        });
    format!(
        "https://spool-local.invalid/notify/complete?profile_id={}&job_id={}{media_part}&title={}",
        percent_encode_query_value(profile_id),
        percent_encode_query_value(job_id),
        percent_encode_query_value(title),
    )
}

/// Builds the internal URI to dismiss an active job notification.
#[must_use]
pub(crate) fn notify_clear_action_url(profile_id: &str, job_id: &str) -> String {
    format!(
        "https://spool-local.invalid/notify/clear?profile_id={}&job_id={}",
        percent_encode_query_value(profile_id),
        percent_encode_query_value(job_id),
    )
}

/// Builds the internal URI to dismiss all notifications belonging to `profile_id`.
#[must_use]
pub(crate) fn notify_clear_profile_action_url(profile_id: &str) -> String {
    format!(
        "https://spool-local.invalid/notify/clear_profile?profile_id={}",
        percent_encode_query_value(profile_id),
    )
}

/// Builds the internal URI to reconcile stranded progress notifications for `profile_id`.
#[must_use]
pub(crate) fn notify_reconcile_action_url(profile_id: &str, active_job_ids: &[&str]) -> String {
    let active = active_job_ids
        .iter()
        .map(|id| percent_encode_query_value(id))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "https://spool-local.invalid/notify/reconcile?profile_id={}&active_jobs={active}",
        percent_encode_query_value(profile_id),
    )
}

/// Builds the internal URI acknowledging that notification action `seq` has been dispatched.
#[must_use]
pub(crate) fn notify_ack_action_url(seq: u64) -> String {
    format!("https://spool-local.invalid/notify/ack?seq={seq}")
}

/// Default profile identifier for the built-in local Termux / loopback sandbox.
pub(crate) const LOCAL_PROFILE_ID: &str = "local";

/// Default display name for the built-in local sandbox profile.
pub(crate) const LOCAL_PROFILE_NAME: &str = "This Phone";

/// Default profile identifier used when migrating a legacy custom endpoint.
pub(crate) const MIGRATED_REMOTE_PROFILE_ID: &str = "remote";

/// Builds the internal action URI intercepted by `SpoolActivity` to save an exported file into
/// the device gallery or music collection via `MediaStore`.
#[must_use]
pub(crate) fn media_save_action_url(file_name: &str, mime: &str, title: &str) -> String {
    format!(
        "https://spool-local.invalid/media/save?file={}&mime={}&title={}",
        percent_encode_query_value(file_name),
        percent_encode_query_value(mime),
        percent_encode_query_value(title),
    )
}

/// Builds the internal action URI intercepted by `SpoolActivity` to open an exported file in an
/// external Android player or viewer.
#[must_use]
pub(crate) fn media_open_action_url(file_name: &str, mime: &str) -> String {
    format!(
        "https://spool-local.invalid/media/open?file={}&mime={}",
        percent_encode_query_value(file_name),
        percent_encode_query_value(mime),
    )
}

/// Builds the direct HTTP stream URL for a library media item on the active sandbox.
#[must_use]
pub(crate) fn media_stream_url(endpoint: &str, id: spool_protocol::MediaId) -> String {
    format!("{}/v1/media/{id}/file", endpoint.trim_end_matches('/'))
}

/// Builds the direct HTTP stream URL for a saved clip on the active sandbox.
#[must_use]
pub(crate) fn clip_stream_url(endpoint: &str, id: spool_protocol::ClipId) -> String {
    format!("{}/v1/clips/{id}/file", endpoint.trim_end_matches('/'))
}

/// Percent-encodes a query-string parameter value per RFC 3986 unreserved characters.
#[must_use]
pub(crate) fn percent_encode_query_value(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            let hi = usize::from(byte >> 4);
            let lo = usize::from(byte & 0x0f);
            out.push(char::from(HEX[hi]));
            out.push(char::from(HEX[lo]));
        }
    }
    out
}

/// Returns `true` when the file extension identifies an audio-only media file.
#[must_use]
pub(crate) fn is_audio_path(file_path: &str) -> bool {
    let Some(ext) = Path::new(file_path).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.trim().to_ascii_lowercase().as_str(),
        "mp3" | "m4a" | "wav" | "flac" | "ogg" | "opus" | "aac" | "weba"
    )
}

/// Returns a best-effort MIME type for a media file path.
#[must_use]
pub(crate) fn mime_for_path(file_path: &str) -> &'static str {
    let Some(ext) = Path::new(file_path).extension().and_then(|e| e.to_str()) else {
        return "application/octet-stream";
    };
    match ext.trim().to_ascii_lowercase().as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "ogg" | "opus" => "audio/ogg",
        "aac" => "audio/aac",
        "weba" => "audio/webm",
        _ => "application/octet-stream",
    }
}

/// Returns `true` when `raw_url` looks like a playlist URL (`list=` query param or `/playlist`).
#[must_use]
pub(crate) fn is_playlist_url(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return false;
    };
    let path_lower = parsed.path().to_ascii_lowercase();
    if path_lower.contains("/playlist") {
        return true;
    }
    parsed
        .query_pairs()
        .any(|(k, v)| k.eq_ignore_ascii_case("list") && !v.trim().is_empty())
}

/// Minimal one-second Termux command enabling external-app triggers and returning to Spool.
pub(crate) const TERMUX_UNLOCK_COMMAND: &str = "mkdir -p ~/.termux && (grep -qxF 'allow-external-apps=true' ~/.termux/termux.properties 2>/dev/null || echo 'allow-external-apps=true' >> ~/.termux/termux.properties) && termux-reload-settings && am start -n dev.fairlycertain.spool/.SpoolActivity";

/// One-time Termux bootstrap command enabling external-app triggers, upgrading existing Termux
/// libraries (`libc++` must match newly installed packages like `ffmpeg`) non-interactively with
/// a bounded dpkg lock timeout, installing media tools, installing a downloaded `spool` binary if
/// present, verifying `spool` is on PATH, and running `spool serve` in the foreground of the
/// Termux session (no `nohup`, so closing Termux stops `spool serve` cleanly and Android keeps
/// Termux's foreground service and outbound networking active while Spool is running).
pub(crate) const TERMUX_SETUP_COMMAND: &str = concat!(
    "mkdir -p ~/.termux && ",
    "(grep -qxF 'allow-external-apps=true' ~/.termux/termux.properties 2>/dev/null || ",
    "echo 'allow-external-apps=true' >> ~/.termux/termux.properties) && ",
    "export DEBIAN_FRONTEND=noninteractive && ",
    "pkg update -y && ",
    "pkg upgrade -y -o DPkg::Lock::Timeout=15 -o Dpkg::Options::=\"--force-confdef\" -o Dpkg::Options::=\"--force-confold\" && ",
    "pkg install -y -o DPkg::Lock::Timeout=15 -o Dpkg::Options::=\"--force-confdef\" -o Dpkg::Options::=\"--force-confold\" python ffmpeg deno && ",
    "pip install -U yt-dlp yt-dlp-ejs && ",
    "(test -f /sdcard/Download/spool && cp /sdcard/Download/spool \"$PREFIX/bin/spool\" && chmod +x \"$PREFIX/bin/spool\" || true) && ",
    "(command -v spool >/dev/null 2>&1 || { echo 'spool binary not found in $PREFIX/bin; run termux-setup-storage if it is in /sdcard/Download/spool' >&2; exit 1; }) && ",
    "termux-reload-settings && ",
    "exec spool serve --bind 127.0.0.1:7780"
);

/// JSON file stored under `rune::android::files_dir()` when running on Android.
pub(crate) const CONFIG_FILE_NAME: &str = "spool_android_config.json";

/// Maximum number of recently exported media/clip files retained on device.
pub(crate) const MAX_EXPORTED_FILES: usize = 5;

/// User-selected app colour scheme.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AppearanceMode {
    #[default]
    System,
    Dark,
    Light,
}

impl AppearanceMode {
    /// Resolves whether the frame should render in dark mode given the OS preference.
    #[must_use]
    pub(crate) const fn resolve_dark(self, system_dark: bool) -> bool {
        match self {
            Self::System => system_dark,
            Self::Dark => true,
            Self::Light => false,
        }
    }
}

/// Named connection profile for a `spool serve` sandbox.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SandboxProfile {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) endpoint_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bearer_token: Option<String>,
}

impl fmt::Debug for SandboxProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SandboxProfile")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("endpoint_url", &self.endpoint_url)
            .field("has_bearer_token", &self.bearer_token.is_some())
            .finish()
    }
}

impl SandboxProfile {
    /// Returns the built-in local loopback profile (`This Phone`).
    #[must_use]
    pub(crate) fn local_default() -> Self {
        Self {
            id: LOCAL_PROFILE_ID.to_owned(),
            name: LOCAL_PROFILE_NAME.to_owned(),
            endpoint_url: DEFAULT_ENDPOINT.to_owned(),
            bearer_token: None,
        }
    }
}

/// Persisted connection and UI settings for talking to a `spool serve` sandbox.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SandboxConfig {
    pub(crate) endpoint_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bearer_token: Option<String>,
    #[serde(default)]
    pub(crate) appearance: AppearanceMode,
    #[serde(default)]
    pub(crate) local_setup_completed: bool,
    #[serde(default)]
    pub(crate) manual_termux_mode: bool,
    #[serde(default)]
    pub(crate) auto_grab_on_share: bool,
    #[serde(default)]
    pub(crate) auto_transcribe_on_grab: bool,
    #[serde(default)]
    pub(crate) notification_permission_requested: bool,
    #[serde(default)]
    pub(crate) last_handled_action_seq: u64,
    #[serde(default)]
    pub(crate) profiles: Vec<SandboxProfile>,
    #[serde(default)]
    pub(crate) active_profile_id: String,
}

impl fmt::Debug for SandboxConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SandboxConfig")
            .field("endpoint_url", &self.endpoint_url)
            .field("has_bearer_token", &self.bearer_token.is_some())
            .field("appearance", &self.appearance)
            .field("local_setup_completed", &self.local_setup_completed)
            .field("manual_termux_mode", &self.manual_termux_mode)
            .field("auto_grab_on_share", &self.auto_grab_on_share)
            .field("auto_transcribe_on_grab", &self.auto_transcribe_on_grab)
            .field(
                "notification_permission_requested",
                &self.notification_permission_requested,
            )
            .field("last_handled_action_seq", &self.last_handled_action_seq)
            .field("profiles", &self.profiles)
            .field("active_profile_id", &self.active_profile_id)
            .finish()
    }
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            endpoint_url: DEFAULT_ENDPOINT.to_owned(),
            bearer_token: None,
            appearance: AppearanceMode::System,
            local_setup_completed: false,
            manual_termux_mode: false,
            auto_grab_on_share: false,
            auto_transcribe_on_grab: false,
            notification_permission_requested: false,
            last_handled_action_seq: 0,
            profiles: vec![SandboxProfile::local_default()],
            active_profile_id: LOCAL_PROFILE_ID.to_owned(),
        }
    }
}

impl SandboxConfig {
    /// Ensures the built-in local profile always exists, migrates legacy custom endpoints,
    /// and keeps `active_profile_id` valid.
    pub(crate) fn ensure_profiles(&mut self) {
        let had_profiles = !self.profiles.is_empty();
        // Normalise and deduplicate saved profiles by id.
        let mut seen = std::collections::HashSet::new();
        let mut cleaned = Vec::with_capacity(self.profiles.len().max(1));
        for mut profile in std::mem::take(&mut self.profiles) {
            let id = profile.id.trim().to_owned();
            if id.is_empty() || !seen.insert(id.clone()) {
                continue;
            }
            profile.id = id;
            let trimmed_name = profile.name.trim();
            profile.name = if profile.id == LOCAL_PROFILE_ID {
                LOCAL_PROFILE_NAME.to_owned()
            } else if trimmed_name.is_empty() {
                "Sandbox".to_owned()
            } else {
                trimmed_name.to_owned()
            };
            profile.endpoint_url = normalize_endpoint(&profile.endpoint_url)
                .unwrap_or_else(|_| DEFAULT_ENDPOINT.to_owned());
            profile.bearer_token = profile
                .bearer_token
                .as_deref()
                .and_then(|t| normalize_token(t).ok().flatten());
            cleaned.push(profile);
        }
        self.profiles = cleaned;

        if !self.profiles.iter().any(|p| p.id == LOCAL_PROFILE_ID) {
            let mut local = SandboxProfile::local_default();
            if !had_profiles && self.endpoint_url == DEFAULT_ENDPOINT {
                local.bearer_token = self
                    .bearer_token
                    .as_deref()
                    .and_then(|t| normalize_token(t).ok().flatten());
            }
            self.profiles.insert(0, local);
        }

        if !had_profiles && self.endpoint_url != DEFAULT_ENDPOINT {
            let remote_id = MIGRATED_REMOTE_PROFILE_ID.to_owned();
            if !self.profiles.iter().any(|p| p.id == remote_id) {
                self.profiles.push(SandboxProfile {
                    id: remote_id.clone(),
                    name: "Remote Host".to_owned(),
                    endpoint_url: self.endpoint_url.clone(),
                    bearer_token: self.bearer_token.clone(),
                });
            }
            self.active_profile_id = remote_id;
            return;
        }

        if self.active_profile_id.trim().is_empty()
            || !self.profiles.iter().any(|p| p.id == self.active_profile_id)
        {
            if let Some(matched) = self
                .profiles
                .iter()
                .find(|p| p.endpoint_url == self.endpoint_url)
            {
                self.active_profile_id = matched.id.clone();
            } else {
                self.active_profile_id = LOCAL_PROFILE_ID.to_owned();
            }
        }
    }

    /// Returns the currently active sandbox profile.
    #[must_use]
    pub(crate) fn active_profile(&self) -> Option<&SandboxProfile> {
        self.profiles
            .iter()
            .find(|p| p.id == self.active_profile_id)
            .or_else(|| self.profiles.first())
    }

    /// Display name for the active sandbox profile.
    #[must_use]
    pub(crate) fn active_profile_name(&self) -> &str {
        self.active_profile()
            .map_or(LOCAL_PROFILE_NAME, |p| p.name.as_str())
    }
}

/// Returns the default config file path on Android, or `None` on non-Android hosts.
#[cfg(target_os = "android")]
#[must_use]
pub(crate) fn default_config_path() -> Option<PathBuf> {
    rune::android::files_dir().map(|dir| dir.join(CONFIG_FILE_NAME))
}

#[cfg(not(target_os = "android"))]
#[must_use]
pub(crate) const fn default_config_path() -> Option<PathBuf> {
    None
}

/// Returns the default media/clip export directory on Android, or `None` on non-Android hosts.
#[cfg(target_os = "android")]
#[must_use]
pub(crate) fn default_export_dir() -> Option<PathBuf> {
    rune::android::files_dir().map(|dir| dir.join("exports"))
}

#[cfg(not(target_os = "android"))]
#[must_use]
pub(crate) const fn default_export_dir() -> Option<PathBuf> {
    None
}

use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_EXPORT_SEQ: AtomicU64 = AtomicU64::new(1);
const MAX_EXPORT_STEM_BYTES: usize = 160;

fn truncate_utf8_bytes(raw: &str, max_bytes: usize) -> &str {
    if raw.len() <= max_bytes {
        return raw;
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    &raw[..end]
}

/// Sanitises a media title into an export filename stem safe for Android's `SpoolMediaProvider`.
///
/// Delegates to [`spool_core::sanitize_filename`] and collapses consecutive `.` runs so stems like
/// `"Wait... What"` never contain `..`.
#[must_use]
pub(crate) fn sanitize_filename(title: &str) -> String {
    let raw = spool_core::sanitize_filename(title);
    let mut out = String::with_capacity(raw.len());
    let mut prev_dot = false;
    for ch in raw.chars() {
        if ch == '.' {
            if !prev_dot {
                out.push('.');
            }
            prev_dot = true;
        } else {
            out.push(ch);
            prev_dot = false;
        }
    }
    let trimmed = out.trim_end_matches([' ', '.']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "media".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Builds a unique, immutable export path inside `export_dir` bounded safely under `NAME_MAX`.
#[must_use]
pub(crate) fn build_export_path(export_dir: &Path, title: &str, file_path: &str) -> PathBuf {
    let raw_stem = sanitize_filename(title);
    let stem = truncate_utf8_bytes(&raw_stem, MAX_EXPORT_STEM_BYTES).trim_end_matches([' ', '.']);
    let safe_stem = if stem.is_empty() || stem == "." || stem == ".." {
        "media"
    } else {
        stem
    };
    let ext = Path::new(file_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::trim)
        .filter(|e| !e.is_empty() && e.len() <= 12 && e.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map_or_else(|| "mp4".to_owned(), str::to_ascii_lowercase);
    let seq = NEXT_EXPORT_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    export_dir.join(format!("{safe_stem}-{pid}-{seq}.{ext}"))
}

/// Removes abandoned hidden temporary download files left behind by a prior crashed process.
pub(crate) fn cleanup_stale_export_temps(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.') && n.ends_with(".tmp"))
        {
            drop(std::fs::remove_file(&path));
        }
    }
}

/// Removes old exported files in `dir`, keeping the `keep` most recently modified files
/// (and always preserving `protected_path` if provided).
pub(crate) fn prune_export_dir(dir: &Path, keep: usize, protected_path: Option<&Path>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        files.push((path, modified));
    }
    files.sort_by_key(|a| std::cmp::Reverse(a.1));

    let has_protected = protected_path.is_some_and(|p| files.iter().any(|(f, _)| f == p));
    let other_keep = if has_protected {
        keep.saturating_sub(1)
    } else {
        keep
    };
    let mut kept_others = 0usize;
    for (path, _) in files {
        if protected_path.is_some_and(|p| p == path) {
            continue;
        }
        if kept_others < other_keep {
            kept_others = kept_others.saturating_add(1);
        } else {
            drop(std::fs::remove_file(&path));
        }
    }
}

/// Normalises and validates a `spool serve` base URL.
///
/// Only plain `http://` URLs are currently supported by the bundled `rune-http` client
/// (for loopback, ADB reverse, Android Linux Terminal, Termux, or Tailscale hosts).
pub(crate) fn normalize_endpoint(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a sandbox endpoint URL (for example http://127.0.0.1:7780).".to_owned());
    }
    let parsed = Url::parse(trimmed).map_err(|err| format!("Invalid sandbox URL: {err}"))?;
    match parsed.scheme() {
        "http" => {}
        "https" => {
            return Err(
                "HTTPS is not supported yet without a TLS connector. Use http:// over loopback, ADB reverse, or Tailscale."
                    .to_owned(),
            );
        }
        other => {
            return Err(format!(
                "Unsupported endpoint scheme '{other}'. Use http:// (for example http://127.0.0.1:7780)."
            ));
        }
    }
    if parsed.host_str().is_none() {
        return Err("Sandbox URL must include a host (for example 127.0.0.1:7780).".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(
            "Do not embed credentials in the endpoint URL. Use the Bearer token field instead."
                .to_owned(),
        );
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("Sandbox URL must not include a query string or fragment.".to_owned());
    }
    Ok(trimmed.trim_end_matches('/').to_owned())
}

/// Trims an optional bearer token, rejecting control characters and turning blanks into `None`.
pub(crate) fn normalize_token(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().any(char::is_control) {
        return Err("Bearer token must not contain control characters.".to_owned());
    }
    Ok(Some(trimmed.to_owned()))
}

/// Loads persisted sandbox settings from `path`, falling back to defaults if absent or invalid.
#[must_use]
pub(crate) fn load_config(path: &Path) -> SandboxConfig {
    let Ok(bytes) = std::fs::read(path) else {
        return SandboxConfig::default();
    };
    let Ok(decoded) = serde_json::from_slice::<SandboxConfig>(&bytes) else {
        return SandboxConfig::default();
    };
    let endpoint_url =
        normalize_endpoint(&decoded.endpoint_url).unwrap_or_else(|_| DEFAULT_ENDPOINT.to_owned());
    let bearer_token = decoded
        .bearer_token
        .as_deref()
        .and_then(|t| normalize_token(t).ok().flatten());
    let mut cfg = SandboxConfig {
        endpoint_url,
        bearer_token,
        appearance: decoded.appearance,
        local_setup_completed: decoded.local_setup_completed,
        manual_termux_mode: decoded.manual_termux_mode,
        auto_grab_on_share: decoded.auto_grab_on_share,
        auto_transcribe_on_grab: decoded.auto_transcribe_on_grab,
        notification_permission_requested: decoded.notification_permission_requested,
        last_handled_action_seq: decoded.last_handled_action_seq,
        profiles: decoded.profiles,
        active_profile_id: decoded.active_profile_id,
    };
    cfg.ensure_profiles();
    cfg
}

/// Atomically writes `config` to `path` via a sibling temporary file and rename.
pub(crate) fn save_config(path: &Path, config: &SandboxConfig) -> Result<(), String> {
    let payload = serde_json::to_vec_pretty(config)
        .map_err(|err| format!("Failed to encode config: {err}"))?;
    atomic_write_file(path, &payload)
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(android-config): atomic config file write via sibling temp file and rename"
)]
fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err("Config path has no parent directory.".to_owned());
    };
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("Failed to create config directory: {err}"))?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(CONFIG_FILE_NAME);
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp_path, bytes)
        .map_err(|err| format!("Failed to write temporary config: {err}"))?;
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        drop(std::fs::remove_file(&tmp_path));
        return Err(format!("Failed to replace config file: {err}"));
    }
    Ok(())
}

/// Extracts the first valid `http://` or `https://` URL from shared Android text.
///
/// Handles bare URLs and share strings like `"Video Title https://youtu.be/abc123)."`.
#[must_use]
pub(crate) fn extract_shared_url(text: &str) -> Option<String> {
    let mut offset = 0usize;
    while offset < text.len() {
        let rest = text.get(offset..)?;
        let http_pos = rest.find("http://");
        let https_pos = rest.find("https://");
        let rel = match (http_pos, https_pos) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => return None,
        };
        let start = offset + rel;
        let from_url = text.get(start..)?;
        let end_rel = from_url
            .find(|ch: char| ch.is_whitespace() || ch.is_control())
            .unwrap_or(from_url.len());
        let raw_token = from_url.get(..end_rel).unwrap_or("");
        let cleaned = raw_token.trim_end_matches(|ch: char| {
            matches!(
                ch,
                '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '>' | '"' | '\''
            )
        });
        if let Ok(parsed) = validate_media_url(cleaned) {
            return Some(parsed.into());
        }
        offset = start.saturating_add(end_rel.max(1));
    }
    None
}
