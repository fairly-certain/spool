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

/// JSON file stored under `rune::android::files_dir()` when running on Android.
pub(crate) const CONFIG_FILE_NAME: &str = "spool_android_config.json";

/// Persisted connection settings for talking to a `spool serve` sandbox.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SandboxConfig {
    pub(crate) endpoint_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bearer_token: Option<String>,
}

impl fmt::Debug for SandboxConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SandboxConfig")
            .field("endpoint_url", &self.endpoint_url)
            .field("has_bearer_token", &self.bearer_token.is_some())
            .finish()
    }
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            endpoint_url: DEFAULT_ENDPOINT.to_owned(),
            bearer_token: None,
        }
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
    SandboxConfig {
        endpoint_url,
        bearer_token,
    }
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
