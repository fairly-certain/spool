//! Pure domain logic for Spool: URL validation, subtitle cleaning, timestamps, and paths.

use std::borrow::Cow;

use spool_protocol::TranscriptSegment;
use thiserror::Error;
use url::Url;

const MAX_FILENAME_CHARS: usize = 120;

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
    #[error("invalid timestamp '{0}' (expected SS, MM:SS, or HH:MM:SS)")]
    InvalidTimestamp(String),
    #[error("clip range end ({end_sec}s) must be greater than start ({start_sec}s)")]
    InvalidClipRange { start_sec: u64, end_sec: u64 },
    #[error("clip range end ({end_sec}s) exceeds media duration ({duration_sec}s)")]
    ClipExceedsDuration { end_sec: u64, duration_sec: u64 },
    #[error("invalid subtitle language specification '{0}'")]
    InvalidSubLangs(String),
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

/// Validates a `yt-dlp --sub-langs` specification.
///
/// Must be non-empty, must not start with `-`, and must consist of comma-separated
/// non-empty ASCII segments containing only `[A-Za-z0-9_.-]`.
pub fn validate_sub_langs(raw: &str) -> Result<&str, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(CoreError::InvalidSubLangs(raw.to_owned()));
    }
    for segment in trimmed.split(',') {
        if segment.is_empty()
            || !segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        {
            return Err(CoreError::InvalidSubLangs(raw.to_owned()));
        }
    }
    Ok(trimmed)
}

/// Strips `WebVTT` headers, cue timestamps, inline tags, and collapses adjacent duplicate lines.
#[must_use]
pub fn clean_vtt_transcript(vtt: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut in_metadata_block = false;
    let mut in_cue = false;

    for raw_line in vtt.trim_start_matches('\u{feff}').lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            in_metadata_block = false;
            in_cue = false;
            continue;
        }
        if in_metadata_block {
            continue;
        }
        if !in_cue
            && (line.starts_with("WEBVTT")
                || line.starts_with("Kind:")
                || line.starts_with("Language:"))
        {
            continue;
        }
        if !in_cue
            && (line.starts_with("NOTE") || line.starts_with("STYLE") || line.starts_with("REGION"))
        {
            in_metadata_block = true;
            continue;
        }
        if parse_cue_timing(line).is_some() {
            in_cue = true;
            continue;
        }
        if !in_cue && line.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }

        let cleaned = normalize_caption_line(line);
        if cleaned.is_empty() {
            continue;
        }
        if out.last().map(String::as_str) != Some(cleaned.as_str()) {
            out.push(cleaned);
        }
    }

    out
}

/// Parses a `WebVTT` document into clean, deduplicated timestamped [`TranscriptSegment`]s.
///
/// Handles `HH:MM:SS.mmm --> HH:MM:SS.mmm` and `MM:SS.mmm --> MM:SS.mmm` cues (with optional
/// trailing cue settings), strips inline angle tags and common HTML entities, and collapses
/// `YouTube` rolling-caption overlap.
#[must_use]
pub fn parse_vtt_segments(vtt: &str) -> Vec<TranscriptSegment> {
    parse_cue_segments(vtt, true)
}

/// Parses an SRT document into clean, deduplicated timestamped [`TranscriptSegment`]s.
///
/// Handles `HH:MM:SS,mmm --> HH:MM:SS,mmm` (and dot separator fallback), strips inline angle
/// tags and common HTML entities, and collapses duplicate/rolling caption overlap.
#[must_use]
pub fn parse_srt_segments(srt: &str) -> Vec<TranscriptSegment> {
    parse_cue_segments(srt, false)
}

/// Auto-detects `WebVTT` vs SRT input and returns `(segments, plain_text)`.
#[must_use]
pub fn clean_subtitles(raw: &str) -> (Vec<TranscriptSegment>, String) {
    let trimmed = raw.trim_start_matches('\u{feff}').trim_start();
    let is_vtt = trimmed.starts_with("WEBVTT")
        || trimmed
            .lines()
            .take(5)
            .any(|line| line.contains("-->") && line.contains('.'));
    let segments = if is_vtt {
        parse_vtt_segments(raw)
    } else {
        parse_srt_segments(raw)
    };
    let total_len = segments
        .iter()
        .map(|segment| segment.text.len())
        .sum::<usize>()
        + segments.len().saturating_sub(1);
    let mut plain_text = String::with_capacity(total_len);
    for (idx, segment) in segments.iter().enumerate() {
        if idx > 0 {
            plain_text.push('\n');
        }
        plain_text.push_str(&segment.text);
    }
    (segments, plain_text)
}

/// Parses `WebVTT`, SRT, or plain text transcript input and returns `(plain_text, segments)`.
///
/// Cue-based formats delegate to [`clean_subtitles`]. Plain text strips any UTF-8 BOM, trims
/// each line, drops blank lines, joins non-empty lines with `\n`, and emits a single
/// [`TranscriptSegment`] spanning `0..0` when non-empty.
#[must_use]
pub fn parse_transcript_text(raw: &str) -> (String, Vec<TranscriptSegment>) {
    let stripped = raw.trim_start_matches('\u{feff}');
    let trimmed = stripped.trim_start();
    let is_cues = trimmed.starts_with("WEBVTT")
        || trimmed
            .lines()
            .any(|line| parse_cue_timing(line.trim()).is_some());
    if is_cues {
        let (segments, plain_text) = clean_subtitles(raw);
        return (plain_text, segments);
    }

    let mut plain_text = String::new();
    for line in stripped.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !plain_text.is_empty() {
            plain_text.push('\n');
        }
        plain_text.push_str(line);
    }
    if plain_text.is_empty() {
        return (plain_text, Vec::new());
    }
    let segment = TranscriptSegment {
        start_ms: 0,
        end_ms: 0,
        text: plain_text.clone(),
    };
    (plain_text, vec![segment])
}

/// Selects the best matching exact subtitle language tag for a bare request (e.g. `"en"`).
///
/// Priority (case-insensitive):
/// 1. Exact match (`en`)
/// 2. Original track (`en-orig` or `en_orig`)
/// 3. Regional `en-US` / `en_US`, then `en-GB` / `en_GB`
/// 4. Any other `{lang}-*` or `{lang}_*` variant (sorted deterministically; ignores targets like
///    `ab-en` where `requested` is not the prefix).
#[must_use]
pub fn pick_matching_subtitle_lang<'a>(
    requested: &str,
    available: &'a [String],
) -> Option<&'a str> {
    let req = requested.trim().to_ascii_lowercase();
    if req.is_empty() {
        return None;
    }

    let mut best: Option<(u8, String, &'a str)> = None;
    for candidate in available {
        let tag = candidate.as_str();
        let lower = tag.to_ascii_lowercase();
        let rank = if lower == req {
            0_u8
        } else if let Some(rest) = lower.strip_prefix(&req)
            && let Some(suffix) = rest.strip_prefix('-').or_else(|| rest.strip_prefix('_'))
            && !suffix.is_empty()
        {
            match suffix {
                "orig" => 1,
                "us" => 2,
                "gb" => 3,
                _ => 4,
            }
        } else {
            continue;
        };

        let replace = best
            .as_ref()
            .is_none_or(|(best_rank, best_lower, best_tag)| {
                (rank, lower.as_str(), tag) < (*best_rank, best_lower.as_str(), *best_tag)
            });
        if replace {
            best = Some((rank, lower, tag));
        }
    }

    best.map(|(_, _, tag)| tag)
}

/// Parses a media timestamp in `SS`, `MM:SS`, or `HH:MM:SS` form into whole seconds.
pub fn parse_timestamp_seconds(input: &str) -> Result<u64, CoreError> {
    let trimmed = input.trim();
    let err = || CoreError::InvalidTimestamp(input.to_owned());
    let mut parts = trimmed.split(':');
    let p1 = parts.next().ok_or_else(err)?;
    let Some(p2) = parts.next() else {
        return parse_ascii_u64(p1, None).ok_or_else(err);
    };
    let Some(p3) = parts.next() else {
        let m = parse_ascii_u64(p1, None).ok_or_else(err)?;
        let s = parse_ascii_u64(p2, Some(60)).ok_or_else(err)?;
        return m
            .checked_mul(60)
            .and_then(|v| v.checked_add(s))
            .ok_or_else(err);
    };
    if parts.next().is_some() {
        return Err(err());
    }
    let h = parse_ascii_u64(p1, None).ok_or_else(err)?;
    let m = parse_ascii_u64(p2, Some(60)).ok_or_else(err)?;
    let s = parse_ascii_u64(p3, Some(60)).ok_or_else(err)?;
    h.checked_mul(3600)
        .and_then(|v| m.checked_mul(60).and_then(|mv| v.checked_add(mv)))
        .and_then(|v| v.checked_add(s))
        .ok_or_else(err)
}

/// Validates a clip range against ordering and optional media duration.
pub const fn validate_clip_range(
    start_sec: u64,
    end_sec: u64,
    duration_sec: Option<u64>,
) -> Result<(), CoreError> {
    if end_sec <= start_sec {
        return Err(CoreError::InvalidClipRange { start_sec, end_sec });
    }
    if let Some(duration) = duration_sec
        && end_sec > duration
    {
        return Err(CoreError::ClipExceedsDuration {
            end_sec,
            duration_sec: duration,
        });
    }
    Ok(())
}

/// Produces a safe, cross-platform filename bounded to [`MAX_FILENAME_CHARS`] characters.
///
/// Strips path separators, Windows-reserved characters, and control characters; collapses
/// whitespace and repeated dashes; trims leading/trailing dots and spaces; and never returns
/// an empty string, `.`, or `..`.
#[must_use]
pub fn sanitize_filename(name: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;

    for ch in name.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0'
            )
        {
            if !prev_sep && !out.is_empty() {
                out.push('-');
                prev_sep = true;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !prev_sep && !out.is_empty() {
                out.push(' ');
                prev_sep = true;
            }
            continue;
        }
        out.push(ch);
        prev_sep = ch == '-';
    }

    let trimmed = out.trim_matches(|c: char| c == ' ' || c == '.' || c == '-');
    let bounded: String = trimmed.chars().take(MAX_FILENAME_CHARS).collect();
    let final_name = bounded.trim_matches(|c: char| c == ' ' || c == '.' || c == '-');

    if final_name.is_empty() || final_name == "." || final_name == ".." {
        "media".to_owned()
    } else {
        final_name.to_owned()
    }
}

fn parse_cue_segments(input: &str, vtt_mode: bool) -> Vec<TranscriptSegment> {
    let mut segments: Vec<TranscriptSegment> = Vec::new();
    let mut last_cue_lines: Vec<String> = Vec::new();
    let mut in_metadata_block = false;
    let mut active_timing: Option<(u64, u64)> = None;
    let mut active_lines: Vec<String> = Vec::new();

    for raw_line in input.trim_start_matches('\u{feff}').lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            flush_cue(
                &mut active_timing,
                &mut active_lines,
                &mut last_cue_lines,
                &mut segments,
            );
            in_metadata_block = false;
            continue;
        }
        if in_metadata_block {
            continue;
        }
        if vtt_mode
            && active_timing.is_none()
            && (line.starts_with("WEBVTT")
                || line.starts_with("Kind:")
                || line.starts_with("Language:"))
        {
            continue;
        }
        if vtt_mode
            && active_timing.is_none()
            && (line.starts_with("NOTE") || line.starts_with("STYLE") || line.starts_with("REGION"))
        {
            in_metadata_block = true;
            continue;
        }
        if let Some((start_ms, end_ms)) = parse_cue_timing(line) {
            flush_cue(
                &mut active_timing,
                &mut active_lines,
                &mut last_cue_lines,
                &mut segments,
            );
            active_timing = Some((start_ms, end_ms));
            continue;
        }
        if active_timing.is_none() && line.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if active_timing.is_some() {
            let cleaned = normalize_caption_line(line);
            if !cleaned.is_empty()
                && active_lines.last().map(String::as_str) != Some(cleaned.as_str())
            {
                active_lines.push(cleaned);
            }
        }
    }

    flush_cue(
        &mut active_timing,
        &mut active_lines,
        &mut last_cue_lines,
        &mut segments,
    );

    segments
}

fn flush_cue(
    active_timing: &mut Option<(u64, u64)>,
    active_lines: &mut Vec<String>,
    last_cue_lines: &mut Vec<String>,
    segments: &mut Vec<TranscriptSegment>,
) {
    let Some((start_ms, end_ms)) = active_timing.take() else {
        active_lines.clear();
        return;
    };
    if active_lines.is_empty() {
        return;
    }

    let current_lines = std::mem::take(active_lines);

    // Strip rolling-caption overlap where leading lines match the tail of the previous cue.
    let overlap = trailing_prefix_overlap(last_cue_lines, &current_lines);
    let new_lines = &current_lines[overlap..];

    if new_lines.is_empty() {
        *last_cue_lines = current_lines;
        if let Some(prev) = segments.last_mut() {
            prev.end_ms = prev.end_ms.max(end_ms);
        }
        return;
    }

    let text = if new_lines.len() == 1 {
        new_lines[0].clone()
    } else {
        let total_len = new_lines.iter().map(String::len).sum::<usize>() + new_lines.len() - 1;
        let mut joined = String::with_capacity(total_len);
        for (i, line) in new_lines.iter().enumerate() {
            if i > 0 {
                joined.push(' ');
            }
            joined.push_str(line);
        }
        joined
    };
    *last_cue_lines = current_lines;
    if let Some(prev) = segments.last_mut() {
        if prev.text == text {
            prev.end_ms = prev.end_ms.max(end_ms);
            return;
        }
        // Collapse progressive word-by-word reveals (e.g. "Hello" -> "Hello world").
        if overlap == 0
            && let Some(rest) = text.strip_prefix(&prev.text)
            && rest.starts_with(' ')
        {
            prev.text = text;
            prev.end_ms = prev.end_ms.max(end_ms);
            return;
        }
    }

    segments.push(TranscriptSegment {
        start_ms,
        end_ms: end_ms.max(start_ms),
        text,
    });
}

fn trailing_prefix_overlap(prev: &[String], curr: &[String]) -> usize {
    let max_overlap = prev.len().min(curr.len());
    for len in (1..=max_overlap).rev() {
        if prev[prev.len() - len..] == curr[..len] {
            return len;
        }
    }
    0
}

fn parse_cue_timing(line: &str) -> Option<(u64, u64)> {
    let (lhs, rhs) = line.split_once("-->")?;
    let start_ms = parse_cue_timestamp_ms(lhs.trim())?;
    let end_token = rhs.split_whitespace().next()?;
    let end_ms = parse_cue_timestamp_ms(end_token)?;
    Some((start_ms, end_ms))
}

fn parse_ascii_u64(s: &str, max_exclusive: Option<u64>) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value = s.parse::<u64>().ok()?;
    if let Some(limit) = max_exclusive
        && value >= limit
    {
        return None;
    }
    Some(value)
}

fn parse_cue_timestamp_ms(token: &str) -> Option<u64> {
    let (time_part, ms_part) = token.split_once('.').or_else(|| token.split_once(','))?;
    if !ms_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms_raw = parse_ascii_u64(ms_part.get(..3).unwrap_or(ms_part), None)?;
    let ms = match ms_part.len() {
        1 => ms_raw.checked_mul(100)?,
        2 => ms_raw.checked_mul(10)?,
        _ => ms_raw,
    };

    let mut parts = time_part.split(':');
    let p1 = parts.next()?;
    let p2 = parts.next()?;
    let total_secs = match parts.next() {
        None => {
            let m = parse_ascii_u64(p1, None)?;
            let s = parse_ascii_u64(p2, Some(60))?;
            m.checked_mul(60)?.checked_add(s)?
        }
        Some(p3) => {
            if parts.next().is_some() {
                return None;
            }
            let h = parse_ascii_u64(p1, None)?;
            let m = parse_ascii_u64(p2, Some(60))?;
            let s = parse_ascii_u64(p3, Some(60))?;
            h.checked_mul(3600)?
                .checked_add(m.checked_mul(60)?)?
                .checked_add(s)?
        }
    };

    total_secs.checked_mul(1000)?.checked_add(ms)
}

fn needs_whitespace_normalization(s: &str) -> bool {
    if !s.is_ascii() {
        let mut prev_space = true;
        for ch in s.chars() {
            if ch == ' ' {
                if prev_space {
                    return true;
                }
                prev_space = true;
            } else if ch.is_whitespace() {
                return true;
            } else {
                prev_space = false;
            }
        }
        return prev_space;
    }

    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut prev_space = true;
    for &b in bytes {
        if b == b' ' {
            if prev_space {
                return true;
            }
            prev_space = true;
        } else if b.is_ascii_whitespace() {
            return true;
        } else {
            prev_space = false;
        }
    }
    prev_space
}

fn normalize_caption_line(input: &str) -> String {
    let stripped = strip_angle_tags(input);
    let decoded = decode_html_entities(&stripped);
    if !needs_whitespace_normalization(&decoded) {
        return decoded.into_owned();
    }
    let mut out = String::with_capacity(decoded.len());
    for word in decoded.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn strip_angle_tags(input: &str) -> Cow<'_, str> {
    if !input.contains('<') {
        return Cow::Borrowed(input);
    }
    let mut out: Option<String> = None;
    let mut cursor = 0;
    while let Some(rel_open) = input[cursor..].find('<') {
        let open = cursor + rel_open;
        let after_open = &input[open + 1..];
        let mut close_idx = None;
        for (idx, ch) in after_open.char_indices() {
            if ch == '>' {
                close_idx = Some(idx);
                break;
            }
            if ch == '<' || ch == '\n' {
                break;
            }
        }
        if let Some(end) = close_idx
            && is_vtt_or_html_tag(&after_open[..end])
        {
            if let Some(buf) = &mut out {
                buf.push_str(&input[cursor..open]);
            } else {
                let mut buf = String::with_capacity(input.len());
                buf.push_str(&input[..open]);
                out = Some(buf);
            }
            cursor = open + 1 + end + 1;
            continue;
        }
        if let Some(buf) = &mut out {
            buf.push_str(&input[cursor..=open]);
        }
        cursor = open + 1;
    }
    out.map_or(Cow::Borrowed(input), |mut buf| {
        buf.push_str(&input[cursor..]);
        Cow::Owned(buf)
    })
}

fn is_vtt_or_html_tag(inner: &str) -> bool {
    let s = inner.trim();
    if matches!(s, "c" | "/c" | "b" | "/b" | "i" | "/i" | "u" | "/u") {
        return true;
    }
    if s.starts_with("c.")
        || s.starts_with("v ")
        || s.starts_with("v.")
        || s.starts_with("lang ")
        || s.starts_with("lang.")
        || s == "/v"
        || s == "/lang"
    {
        return true;
    }
    parse_cue_timestamp_ms(s).is_some()
}

fn decode_entity_token(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        s => {
            let digits = s.strip_prefix('#')?;
            if let Some(hex) = digits
                .strip_prefix('x')
                .or_else(|| digits.strip_prefix('X'))
            {
                if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                let code = u32::from_str_radix(hex, 16).ok()?;
                char::from_u32(code)
            } else {
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let code = digits.parse::<u32>().ok()?;
                char::from_u32(code)
            }
        }
    }
}

fn decode_html_entities(input: &str) -> Cow<'_, str> {
    if !input.contains('&') {
        return Cow::Borrowed(input);
    }
    let mut out: Option<String> = None;
    let mut cursor = 0;
    while let Some(rel_amp) = input[cursor..].find('&') {
        let amp = cursor + rel_amp;
        let after_amp = &input[amp + 1..];
        let mut decoded = None;
        let mut end_offset = amp + 1;

        for (idx, b) in after_amp.bytes().enumerate() {
            if b == b';' {
                if let Some(ch) = decode_entity_token(&after_amp[..idx]) {
                    decoded = Some(ch);
                    end_offset = amp + 1 + idx + 1;
                }
                break;
            }
            if b == b'&' || b.is_ascii_whitespace() || idx >= 16 {
                break;
            }
        }

        if let Some(ch) = decoded {
            let buf = if let Some(buf) = &mut out {
                buf.push_str(&input[cursor..amp]);
                buf
            } else {
                let mut buf = String::with_capacity(input.len());
                buf.push_str(&input[..amp]);
                out.insert(buf)
            };
            buf.push(ch);
            cursor = end_offset;
        } else {
            if let Some(buf) = &mut out {
                buf.push_str(&input[cursor..=amp]);
            }
            cursor = amp + 1;
        }
    }
    out.map_or(Cow::Borrowed(input), |mut buf| {
        buf.push_str(&input[cursor..]);
        Cow::Owned(buf)
    })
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

    #[test]
    fn parses_vtt_rolling_captions_and_entities() {
        let sample = "\
WEBVTT
Kind: captions
Language: en

00:00:00.000 --> 00:00:02.000 align:start position:0%
<c>Hello</c> <00:00:00.500>&amp; welcome

00:00:02.000 --> 00:00:02.010 align:start position:0%
Hello &amp; welcome

00:00:02.010 --> 00:00:04.500 align:start position:0%
Hello &amp; welcome
It&#39;s a &quot;great&quot;&nbsp;day &lt;today&gt;

00:05.000 --> 00:07.250
Short timestamp
";
        let segments = parse_vtt_segments(sample);
        assert_eq!(
            segments,
            vec![
                TranscriptSegment {
                    start_ms: 0,
                    end_ms: 2_010,
                    text: "Hello & welcome".to_owned(),
                },
                TranscriptSegment {
                    start_ms: 2_010,
                    end_ms: 4_500,
                    text: "It's a \"great\" day <today>".to_owned(),
                },
                TranscriptSegment {
                    start_ms: 5_000,
                    end_ms: 7_250,
                    text: "Short timestamp".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn collapses_progressive_reveal_cues() {
        let sample = "\
WEBVTT

00:00:00.000 --> 00:00:01.000
Hello

00:00:01.000 --> 00:00:02.000
Hello world
";
        let segments = parse_vtt_segments(sample);
        assert_eq!(
            segments,
            vec![TranscriptSegment {
                start_ms: 0,
                end_ms: 2_000,
                text: "Hello world".to_owned(),
            }]
        );
    }

    #[test]
    fn parses_srt_segments_and_auto_detects_format() {
        let srt = "\
1
00:00:01,250 --> 00:00:03,500
<i>First</i> &amp; second

2
00:00:03,500 --> 00:00:06,000
First &amp; second

3
00:00:06,000 --> 00:00:09,000
Next line
";
        let (segments, plain) = clean_subtitles(srt);
        assert_eq!(
            segments,
            vec![
                TranscriptSegment {
                    start_ms: 1_250,
                    end_ms: 6_000,
                    text: "First & second".to_owned(),
                },
                TranscriptSegment {
                    start_ms: 6_000,
                    end_ms: 9_000,
                    text: "Next line".to_owned(),
                },
            ]
        );
        assert_eq!(plain, "First & second\nNext line");

        let vtt = "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHi there\n";
        let (vtt_segments, vtt_plain) = clean_subtitles(vtt);
        assert_eq!(vtt_segments.len(), 1);
        assert_eq!(vtt_plain, "Hi there");
    }

    #[test]
    fn parses_and_validates_timestamps() {
        assert_eq!(parse_timestamp_seconds("45"), Ok(45));
        assert_eq!(parse_timestamp_seconds("01:12"), Ok(72));
        assert_eq!(parse_timestamp_seconds("01:02:03"), Ok(3_723));
        assert_eq!(parse_timestamp_seconds(" 10:00 "), Ok(600));

        assert!(matches!(
            parse_timestamp_seconds(""),
            Err(CoreError::InvalidTimestamp(_))
        ));
        assert!(matches!(
            parse_timestamp_seconds("01:60"),
            Err(CoreError::InvalidTimestamp(_))
        ));
        assert!(matches!(
            parse_timestamp_seconds("1:2:3:4"),
            Err(CoreError::InvalidTimestamp(_))
        ));
        assert!(matches!(
            parse_timestamp_seconds("ab:cd"),
            Err(CoreError::InvalidTimestamp(_))
        ));
    }

    #[test]
    fn validates_clip_ranges() {
        assert_eq!(validate_clip_range(10, 30, Some(60)), Ok(()));
        assert_eq!(validate_clip_range(10, 60, Some(60)), Ok(()));
        assert_eq!(validate_clip_range(10, 30, None), Ok(()));
        assert_eq!(
            validate_clip_range(30, 30, Some(60)),
            Err(CoreError::InvalidClipRange {
                start_sec: 30,
                end_sec: 30
            })
        );
        assert_eq!(
            validate_clip_range(40, 20, Some(60)),
            Err(CoreError::InvalidClipRange {
                start_sec: 40,
                end_sec: 20
            })
        );
        assert_eq!(
            validate_clip_range(10, 61, Some(60)),
            Err(CoreError::ClipExceedsDuration {
                end_sec: 61,
                duration_sec: 60
            })
        );
    }

    #[test]
    fn sanitizes_filenames_safely() {
        assert_eq!(
            sanitize_filename("My Video: Part 1/2?"),
            "My Video-Part 1-2"
        );
        assert_eq!(sanitize_filename("   ...  "), "media");
        assert_eq!(sanitize_filename(".."), "media");
        assert_eq!(sanitize_filename("."), "media");
        assert_eq!(sanitize_filename(""), "media");
        assert_eq!(sanitize_filename("a\tb\nc\0d"), "a-b-c-d");
        let long = "x".repeat(200);
        assert_eq!(sanitize_filename(&long).chars().count(), MAX_FILENAME_CHARS);
    }

    #[test]
    fn strip_angle_tags_preserves_literal_comparisons_and_hearts() {
        assert_eq!(
            strip_angle_tags("x < 5 and <3 stay intact"),
            "x < 5 and <3 stay intact"
        );
        assert_eq!(
            strip_angle_tags("<c>styled</c> <00:00:00.500><c.colorE5E5E5>ok</c>"),
            "styled ok"
        );
        assert_eq!(
            strip_angle_tags("<3 and <b>bold</b> with <v Alice>hi</v>"),
            "<3 and bold with hi"
        );
        assert_eq!(strip_angle_tags("<lang en>hello</lang>"), "hello");
    }

    #[test]
    fn validates_sub_langs_strictly() {
        assert_eq!(validate_sub_langs("en"), Ok("en"));
        assert_eq!(
            validate_sub_langs(" en,en-US,pt_BR.orig "),
            Ok("en,en-US,pt_BR.orig")
        );
        assert!(validate_sub_langs("").is_err());
        assert!(validate_sub_langs("   ").is_err());
        assert!(validate_sub_langs("-en").is_err());
        assert!(validate_sub_langs("--exec=id").is_err());
        assert!(validate_sub_langs("en,").is_err());
        assert!(validate_sub_langs("en, fr").is_err());
        assert!(validate_sub_langs("en;id").is_err());
    }

    #[test]
    fn decode_html_entities_single_pass_and_numeric() {
        assert!(matches!(
            decode_html_entities("plain text"),
            Cow::Borrowed("plain text")
        ));
        assert!(matches!(
            decode_html_entities("Tom & Jerry"),
            Cow::Borrowed("Tom & Jerry")
        ));
        assert_eq!(decode_html_entities("&amp;lt;"), "&lt;");
        assert_eq!(decode_html_entities("&amp;amp;"), "&amp;");
        assert_eq!(decode_html_entities("it&apos;s"), "it's");
        assert_eq!(decode_html_entities("it&#39;s"), "it's");
        assert_eq!(decode_html_entities("it&#x27;s"), "it's");
        assert_eq!(decode_html_entities("it&#X27;s"), "it's");
        assert_eq!(
            decode_html_entities("right&#8217;quote"),
            "right\u{2019}quote"
        );
        assert_eq!(
            decode_html_entities("a&nbsp;b &lt;c&gt; &quot;d&quot;"),
            "a b <c> \"d\""
        );
        // Invalid, surrogate, out-of-range, and malformed entities remain verbatim.
        assert_eq!(
            decode_html_entities("&bogus; &#xD800; &#99999999; &#; &#x; &#+39; &"),
            "&bogus; &#xD800; &#99999999; &#; &#x; &#+39; &"
        );
        assert_eq!(decode_html_entities("&&&lt;"), "&&<");
        assert_eq!(decode_html_entities("&unknown&lt;"), "&unknown<");
    }

    #[test]
    fn clean_vtt_transcript_handles_bom_numeric_lines_and_rolling_captions() {
        let sample = "\u{feff}WEBVTT\n\
Kind: captions\n\
Language: en\n\
\n\
1\n\
00:00:00.000 --> 00:00:02.000\n\
2024\n\
\n\
2\n\
00:00:02.000 --> 00:00:04.000\n\
2024\n\
42\n\
\n\
3\n\
00:00:04.000 --> 00:00:06.000\n\
42\n\
Final line\n";
        let lines = clean_vtt_transcript(sample);
        assert_eq!(lines, vec!["2024", "42", "Final line"]);
    }

    #[test]
    fn parse_cue_timestamp_ms_rejects_sign_and_overflow_fields() {
        assert_eq!(parse_cue_timestamp_ms("01:02.000"), Some(62_000));
        assert_eq!(parse_cue_timestamp_ms("01:02:03,450"), Some(3_723_450));
        assert_eq!(parse_cue_timestamp_ms("+01:02.000"), None);
        assert_eq!(parse_cue_timestamp_ms("00:65.000"), None);
        assert_eq!(parse_cue_timestamp_ms("01:60:00.000"), None);
        assert_eq!(parse_cue_timestamp_ms("00:01.+23"), None);
    }

    #[test]
    fn clean_vtt_transcript_handles_2000_cue_stress_input() {
        use std::fmt::Write as _;

        let mut vtt = String::with_capacity(200_000);
        vtt.push_str("\u{feff}WEBVTT\nKind: captions\nLanguage: en\n\n");
        for i in 0..2_000u64 {
            let start_s = i % 60;
            let start_m = (i / 60) % 60;
            let start_h = i / 3600;
            let end_i = i + 1;
            let end_s = end_i % 60;
            let end_m = (end_i / 60) % 60;
            let end_h = end_i / 3600;
            writeln!(
                vtt,
                "{}\n{start_h:02}:{start_m:02}:{start_s:02}.000 --> {end_h:02}:{end_m:02}:{end_s:02}.000\n<c>Line</c> &amp; cue {i}\n",
                i + 1
            )
            .unwrap();
        }

        let lines = clean_vtt_transcript(&vtt);
        assert_eq!(lines.len(), 2_000);
        assert_eq!(lines[0], "Line & cue 0");
        assert_eq!(lines[1_999], "Line & cue 1999");

        let (segments, plain) = clean_subtitles(&vtt);
        assert_eq!(segments.len(), 2_000);
        assert!(plain.starts_with("Line & cue 0\nLine & cue 1\n"));
        assert!(plain.ends_with("\nLine & cue 1999"));
    }

    #[test]
    fn handles_utf8_cjk_emoji_and_irish_accents_across_text_helpers() {
        // sanitize_filename preserves CJK, emoji, and Irish fadas while stripping reserved chars.
        assert_eq!(
            sanitize_filename("Céad míle fáilte: 東京/動画 🎬?"),
            "Céad míle fáilte-東京-動画 🎬"
        );
        let long_cjk = "漢".repeat(150);
        let sanitized_cjk = sanitize_filename(&long_cjk);
        assert_eq!(sanitized_cjk.chars().count(), MAX_FILENAME_CHARS);
        assert!(sanitized_cjk.chars().all(|c| c == '漢'));

        let long_irish = "é".repeat(150);
        assert_eq!(
            sanitize_filename(&long_irish).chars().count(),
            MAX_FILENAME_CHARS
        );

        // strip_angle_tags with multi-byte chars immediately adjacent to '<' and '>'.
        assert_eq!(
            strip_angle_tags("日本語<c>東京</c>🎬<b>fáilte</b>"),
            "日本語東京🎬fáilte"
        );
        assert_eq!(
            strip_angle_tags("Seán<00:00:01.250><c.colorFFFFFF>ó</c>中文<3🎉"),
            "Seánó中文<3🎉"
        );
        assert_eq!(strip_angle_tags("á<é"), "á<é");
        assert_eq!(
            strip_angle_tags("<v Siobhán>Dia dhuit! ☘️</v>"),
            "Dia dhuit! ☘️"
        );

        // decode_html_entities with multi-byte chars adjacent to named and numeric entities.
        assert_eq!(
            decode_html_entities("日本語&amp;東京&lt;🎬&gt;&#233;ir&#xE9;&#x1F3AC;"),
            "日本語&東京<🎬>éiré🎬"
        );
        assert_eq!(
            decode_html_entities("Fáilte&#32;&quot;Céad&quot;&nbsp;míle&apos;s&#8212;動画"),
            "Fáilte \"Céad\" míle's\u{2014}動画"
        );
        assert_eq!(
            decode_html_entities("動画&unknown;中文&lt;é"),
            "動画&unknown;中文<é"
        );

        // clean_vtt_transcript and parse_cue_segments with CJK, emoji, and Irish accents.
        let vtt = "\u{feff}WEBVTT\n\
Kind: captions\n\
Language: ga\n\
\n\
00:00:00.000 --> 00:00:02.000\n\
<c>Céad</c> <00:00:00.500>míle &amp; fáilte ☘️\n\
\n\
00:00:02.000 --> 00:00:04.000\n\
Céad míle &amp; fáilte ☘️\n\
日本語&lt;字幕&gt;&#x1F3AC;\n\
\n\
00:00:04.000 --> 00:00:06.000\n\
日本語<字幕>🎬\n\
";
        let lines = clean_vtt_transcript(vtt);
        assert_eq!(lines, vec!["Céad míle & fáilte ☘️", "日本語<字幕>🎬"]);

        let vtt_segments = parse_cue_segments(vtt, true);
        assert_eq!(
            vtt_segments,
            vec![
                TranscriptSegment {
                    start_ms: 0,
                    end_ms: 2_000,
                    text: "Céad míle & fáilte ☘️".to_owned(),
                },
                TranscriptSegment {
                    start_ms: 2_000,
                    end_ms: 6_000,
                    text: "日本語<字幕>🎬".to_owned(),
                },
            ]
        );

        let srt = "\
1
00:00:00,500 --> 00:00:02,000
<b>Slán</b>&#32;東京🎉

2
00:00:02,000 --> 00:00:04,500
Slán 東京🎉
Go raibh míle &amp; maith agat
";
        let srt_segments = parse_cue_segments(srt, false);
        assert_eq!(
            srt_segments,
            vec![
                TranscriptSegment {
                    start_ms: 500,
                    end_ms: 2_000,
                    text: "Slán 東京🎉".to_owned(),
                },
                TranscriptSegment {
                    start_ms: 2_000,
                    end_ms: 4_500,
                    text: "Go raibh míle & maith agat".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn parse_transcript_text_handles_vtt_srt_plain_blank_and_utf8() {
        let vtt = "WEBVTT\n\n00:00:00.000 --> 00:00:01.500\nHello VTT\n";
        let (vtt_text, vtt_segs) = parse_transcript_text(vtt);
        assert_eq!(vtt_text, "Hello VTT");
        assert_eq!(
            vtt_segs,
            vec![TranscriptSegment {
                start_ms: 0,
                end_ms: 1_500,
                text: "Hello VTT".to_owned(),
            }]
        );

        let srt = "1\n00:00:02,000 --> 00:00:04,250\n<i>Hello</i> SRT\n";
        let (srt_text, srt_segs) = parse_transcript_text(srt);
        assert_eq!(srt_text, "Hello SRT");
        assert_eq!(
            srt_segs,
            vec![TranscriptSegment {
                start_ms: 2_000,
                end_ms: 4_250,
                text: "Hello SRT".to_owned(),
            }]
        );

        let plain = "\u{feff}  First line ☘️ \n\n\n  Second 東京 line 🎉  \n  \nThird line\n";
        let (plain_text, plain_segs) = parse_transcript_text(plain);
        assert_eq!(plain_text, "First line ☘️\nSecond 東京 line 🎉\nThird line");
        assert_eq!(
            plain_segs,
            vec![TranscriptSegment {
                start_ms: 0,
                end_ms: 0,
                text: "First line ☘️\nSecond 東京 line 🎉\nThird line".to_owned(),
            }]
        );

        let arrow_plain = "Stage a --> b transitions cleanly\nNext line";
        let (arrow_text, arrow_segs) = parse_transcript_text(arrow_plain);
        assert_eq!(arrow_text, "Stage a --> b transitions cleanly\nNext line");
        assert_eq!(arrow_segs.len(), 1);
        assert_eq!(arrow_segs[0].start_ms, 0);

        let (empty_text, empty_segs) = parse_transcript_text("\u{feff}  \n\t\n");
        assert_eq!(empty_text, "");
        assert!(empty_segs.is_empty());
    }

    #[test]
    fn pick_matching_subtitle_lang_follows_deterministic_priority() {
        let langs =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_owned()).collect() };

        assert_eq!(
            pick_matching_subtitle_lang("en", &langs(&["en-US", "en", "en-orig"])),
            Some("en")
        );
        assert_eq!(
            pick_matching_subtitle_lang("en", &langs(&["en-GB", "en-orig", "en-US"])),
            Some("en-orig")
        );
        assert_eq!(
            pick_matching_subtitle_lang("en", &langs(&["en-GB", "en_orig"])),
            Some("en_orig")
        );
        assert_eq!(
            pick_matching_subtitle_lang("en", &langs(&["en-AU", "en-GB", "en-US"])),
            Some("en-US")
        );
        assert_eq!(
            pick_matching_subtitle_lang("en", &langs(&["en-CA", "en-GB"])),
            Some("en-GB")
        );
        assert_eq!(
            pick_matching_subtitle_lang("en", &langs(&["en-IE", "en-AU", "ab-en", "eng"])),
            Some("en-AU")
        );
        assert_eq!(
            pick_matching_subtitle_lang("EN", &langs(&["en-us"])),
            Some("en-us")
        );
        assert_eq!(
            pick_matching_subtitle_lang("en", &langs(&["ab-en", "fr-en", "eng", "de"])),
            None
        );
        assert_eq!(pick_matching_subtitle_lang("  ", &langs(&["en"])), None);
        assert_eq!(pick_matching_subtitle_lang("en", &[]), None);
    }
}
