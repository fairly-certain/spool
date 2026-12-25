//! Pure domain logic for Spool: URL validation and subtitle cleaning.

use thiserror::Error;
use url::Url;

/// Domain validation errors returned by `spool-core`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CoreError {
    #[error("URL must not be empty")]
    EmptyUrl,
    #[error("URL must not start with '-'")]
    LeadingDash,
    #[error("URL must not contain control characters")]
    ControlCharacter,
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("unsupported URL scheme '{0}' (only http and https are allowed)")]
    UnsupportedScheme(String),
}

/// Validates and parses an untrusted media URL.
///
/// Only `http` and `https` schemes are accepted. Empty inputs, leading dashes
/// (flag-injection guard), and ASCII control characters are rejected.
pub fn validate_media_url(raw: &str) -> Result<Url, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::EmptyUrl);
    }
    if trimmed.starts_with('-') {
        return Err(CoreError::LeadingDash);
    }
    if trimmed.chars().any(char::is_control) {
        return Err(CoreError::ControlCharacter);
    }

    let parsed = Url::parse(trimmed).map_err(|err| CoreError::InvalidUrl(err.to_string()))?;
    match parsed.scheme() {
        "http" | "https" => Ok(parsed),
        other => Err(CoreError::UnsupportedScheme(other.to_owned())),
    }
}

/// Strips WebVTT headers, cue timestamps, inline tags, and collapses adjacent duplicate lines.
#[must_use]
pub fn clean_vtt_transcript(vtt: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut in_metadata_block = false;

    for raw_line in vtt.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            in_metadata_block = false;
            continue;
        }
        if in_metadata_block {
            continue;
        }
        if line.starts_with("WEBVTT") || line.starts_with("Kind:") || line.starts_with("Language:")
        {
            continue;
        }
        if line.starts_with("NOTE") || line.starts_with("STYLE") || line.starts_with("REGION") {
            in_metadata_block = true;
            continue;
        }
        if line.contains("-->") {
            continue;
        }
        if line.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }

        let stripped = strip_angle_tags(line);
        let cleaned = stripped.trim();
        if cleaned.is_empty() {
            continue;
        }
        if out.last().map(String::as_str) != Some(cleaned) {
            out.push(cleaned.to_owned());
        }
    }

    out
}

fn strip_angle_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut inside_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => inside_tag = true,
            '>' => inside_tag = false,
            _ if !inside_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_http_and_https_urls() {
        assert!(validate_media_url("https://example.com/watch?v=123").is_ok());
        assert!(validate_media_url("  http://example.org/video.mp4  ").is_ok());
    }

    #[test]
    fn rejects_unsafe_or_malformed_urls() {
        assert_eq!(validate_media_url(""), Err(CoreError::EmptyUrl));
        assert_eq!(validate_media_url("   "), Err(CoreError::EmptyUrl));
        assert_eq!(validate_media_url("--exec=id"), Err(CoreError::LeadingDash));
        assert_eq!(
            validate_media_url("https://example.com/\nwatch"),
            Err(CoreError::ControlCharacter)
        );
        assert_eq!(
            validate_media_url("file:///etc/passwd"),
            Err(CoreError::UnsupportedScheme("file".to_owned()))
        );
        assert!(matches!(
            validate_media_url("not a url"),
            Err(CoreError::InvalidUrl(_))
        ));
    }

    #[test]
    fn cleans_vtt_headers_timestamps_tags_and_duplicates() {
        let sample = "\
WEBVTT
Kind: captions
Language: en

NOTE rolling captions test

1
00:00:00.000 --> 00:00:02.000 align:start position:0%
<c>Hello</c> <00:00:00.500>world

2
00:00:02.000 --> 00:00:04.000
Hello world

00:00:04.000 --> 00:00:06.000
<b>Second</b> line
";
        let lines = clean_vtt_transcript(sample);
        assert_eq!(lines, vec!["Hello world", "Second line"]);
    }
}
