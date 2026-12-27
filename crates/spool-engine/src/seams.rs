//! Opt-in CLI-contract seams for routing, Shelf clipboard handoff, and Somewhere offload.
//!
//! All external commands run through [`crate::process::run_command`] with zero external crate
//! coupling.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use spool_protocol::Preset;
use url::Url;

use crate::EngineError;
use crate::process::{
    CommandSpec, DEFAULT_MAX_STDERR_BYTES, DEFAULT_MAX_STDOUT_BYTES, run_command,
};

const SHELF_TIMEOUT: Duration = Duration::from_secs(15);
const OFFLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const ALLOWED_PROXY_SCHEMES: &[&str] = &["http://", "https://", "socks5://", "socks5h://"];

/// Resolves a `--route` value to a validated proxy URL.
///
/// Accepts a direct proxy URL (`http://`, `https://`, `socks5://`, or `socks5h://`) or a named
/// route mapped through `SPOOL_ROUTE_<UPPER_ALNUM>` (for example, `SPOOL_ROUTE_IE` for `ie`).
pub fn resolve_route_proxy(route: &str) -> Result<String, EngineError> {
    let trimmed = route.trim();
    if trimmed.is_empty() {
        return Err(EngineError::InvalidArgument(
            "route must not be empty".to_owned(),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(EngineError::InvalidArgument(
            "route must not contain control characters".to_owned(),
        ));
    }

    if is_proxy_url(trimmed) {
        return validate_proxy_url(trimmed);
    }

    let env_suffix: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    let env_key = format!("SPOOL_ROUTE_{env_suffix}");

    match std::env::var(&env_key) {
        Ok(val) => {
            let val_trimmed = val.trim();
            if val_trimmed.is_empty() {
                return Err(EngineError::InvalidArgument(format!(
                    "environment variable {env_key} is set but empty; provide an http(s)/socks5(h) proxy URL for route '{trimmed}'"
                )));
            }
            validate_proxy_url(val_trimmed)
        }
        Err(_) => Err(EngineError::InvalidArgument(format!(
            "unknown route '{trimmed}'; pass a proxy URL (http://, https://, socks5://, socks5h://) or set {env_key} (for example, to your somewhere-net proxy endpoint)"
        ))),
    }
}

/// Reads the most recent `http`/`https` URL from `shelf find --limit 5 --json`.
pub fn read_url_from_shelf(shelf_bin: &Path) -> Result<String, EngineError> {
    let spec = CommandSpec {
        program: shelf_bin.to_path_buf(),
        args: vec![
            "find".to_owned(),
            "--limit".to_owned(),
            "5".to_owned(),
            "--json".to_owned(),
        ],
        cwd: None,
        timeout: SHELF_TIMEOUT,
        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
    };
    let output = run_command(&spec, None)?;
    parse_first_url_from_shelf_json(&output.stdout)
}

/// Sends text to Shelf via `shelf put --title=<label> --text=<text>`.
pub fn send_text_to_shelf(shelf_bin: &Path, text: &str, label: &str) -> Result<(), EngineError> {
    let spec = CommandSpec {
        program: shelf_bin.to_path_buf(),
        args: vec![
            "put".to_owned(),
            format!("--title={label}"),
            format!("--text={text}"),
        ],
        cwd: None,
        timeout: SHELF_TIMEOUT,
        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
    };
    run_command(&spec, None)?;
    Ok(())
}

/// Offloads a Spool grab via `sw dev run --provider <provider> -- spool --json grab --preset <preset> <url>`.
pub fn run_offload_grab(
    sw_bin: &Path,
    provider: &str,
    url: &Url,
    preset: Preset,
) -> Result<String, EngineError> {
    let provider_trimmed = provider.trim();
    if provider_trimmed.is_empty()
        || provider_trimmed.starts_with('-')
        || provider_trimmed.chars().any(char::is_control)
    {
        return Err(EngineError::InvalidArgument(
            "offload provider must be non-empty, must not start with '-', and must be free of control characters".to_owned(),
        ));
    }

    let spec = CommandSpec {
        program: sw_bin.to_path_buf(),
        args: vec![
            "dev".to_owned(),
            "run".to_owned(),
            "--provider".to_owned(),
            provider_trimmed.to_owned(),
            "--".to_owned(),
            "spool".to_owned(),
            "--json".to_owned(),
            "grab".to_owned(),
            "--preset".to_owned(),
            preset.as_str().to_owned(),
            url.as_str().to_owned(),
        ],
        cwd: None,
        timeout: OFFLOAD_TIMEOUT,
        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
    };
    let output = run_command(&spec, None)?;
    Ok(output.stdout)
}

fn is_proxy_url(candidate: &str) -> bool {
    let lower = candidate.to_ascii_lowercase();
    ALLOWED_PROXY_SCHEMES
        .iter()
        .any(|scheme| lower.starts_with(scheme))
}

fn validate_proxy_url(candidate: &str) -> Result<String, EngineError> {
    if candidate.chars().any(char::is_control) {
        return Err(EngineError::InvalidArgument(
            "proxy URL must not contain control characters".to_owned(),
        ));
    }
    if !is_proxy_url(candidate) {
        return Err(EngineError::InvalidArgument(format!(
            "unsupported proxy scheme in '{candidate}'; expected http://, https://, socks5://, or socks5h://"
        )));
    }
    let parsed = Url::parse(candidate).map_err(|err| {
        EngineError::InvalidArgument(format!("invalid proxy URL '{candidate}': {err}"))
    })?;
    if parsed.host_str().is_none() {
        return Err(EngineError::InvalidArgument(format!(
            "proxy URL '{candidate}' must include a host"
        )));
    }
    Ok(candidate.to_owned())
}

fn parse_first_url_from_shelf_json(raw: &str) -> Result<String, EngineError> {
    let value: Value = serde_json::from_str(raw).map_err(|err| EngineError::ParseError {
        context: "shelf find --json output".to_owned(),
        detail: err.to_string(),
    })?;

    let items = value
        .get("items")
        .and_then(Value::as_array)
        .or_else(|| value.as_array())
        .ok_or_else(|| EngineError::ParseError {
            context: "shelf find --json output".to_owned(),
            detail: "expected an 'items' array or top-level JSON array".to_owned(),
        })?;

    for item in items {
        for key in ["url", "preview_text", "text"] {
            if let Some(candidate) = item.get(key).and_then(Value::as_str)
                && let Some(found) = extract_http_url(candidate)
            {
                return Ok(found);
            }
        }
    }

    Err(EngineError::ParseError {
        context: "shelf find --json output".to_owned(),
        detail: "no http or https URL found in recent Shelf items".to_owned(),
    })
}

fn extract_http_url(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let trimmed = token
            .trim_matches(|c: char| matches!(c, '<' | '>' | '(' | ')' | '[' | ']' | ',' | ';'));
        let lower = trimmed.to_ascii_lowercase();
        if (lower.starts_with("http://") || lower.starts_with("https://"))
            && let Ok(parsed) = Url::parse(trimmed)
            && matches!(parsed.scheme(), "http" | "https")
        {
            return Some(parsed.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_route_proxy_accepts_direct_urls_and_rejects_bad_inputs() {
        assert_eq!(
            resolve_route_proxy("socks5h://127.0.0.1:1080").unwrap(),
            "socks5h://127.0.0.1:1080"
        );
        assert_eq!(
            resolve_route_proxy("http://proxy.internal:8080").unwrap(),
            "http://proxy.internal:8080"
        );
        assert!(resolve_route_proxy("   ").is_err());
        assert!(resolve_route_proxy("http://127.0.0.1\n:8080").is_err());
        let err = resolve_route_proxy("nonexistent_test_route_99").unwrap_err();
        assert!(
            err.to_string()
                .contains("SPOOL_ROUTE_NONEXISTENT_TEST_ROUTE_99")
        );
        assert!(err.to_string().contains("somewhere-net"));
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates a fake shelf script inside a TempDir"
    )]
    fn read_url_from_shelf_extracts_first_http_url() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let script_path = dir.path().join("fake-shelf.sh");
        let body = r#"#!/bin/sh
cat <<'EOF'
{"count":2,"has_more":false,"items":[{"id":"1","kind":"text","preview_text":"just a note"},{"id":"2","kind":"link","preview_text":"watch https://example.com/watch?v=42 now"}],"next_cursor":null}
EOF
"#;
        std::fs::write(&script_path, body).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        let url = read_url_from_shelf(&script_path).expect("should find URL from fake shelf");
        assert_eq!(url, "https://example.com/watch?v=42");
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates a fake shelf script inside a TempDir"
    )]
    fn read_url_from_shelf_errors_when_no_url_present() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let script_path = dir.path().join("fake-shelf-empty.sh");
        let body = "#!/bin/sh\necho '{\"count\":1,\"has_more\":false,\"items\":[{\"preview_text\":\"no link here\"}]}'\n";
        std::fs::write(&script_path, body).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        let err = read_url_from_shelf(&script_path).unwrap_err();
        assert!(matches!(err, EngineError::ParseError { .. }));
    }

    #[test]
    fn run_offload_grab_rejects_leading_dash_provider() {
        let url = Url::parse("https://example.com/watch?v=1").unwrap();
        let err = run_offload_grab(Path::new("sw"), "--exec=id", &url, Preset::Best).unwrap_err();
        assert!(matches!(err, EngineError::InvalidArgument(_)));
    }
}
