//! Pure domain logic for Spool: URL validation, subtitle cleaning, timestamps, and paths.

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

/// Parses a WebVTT document into clean, deduplicated timestamped [`TranscriptSegment`]s.
///
/// Handles `HH:MM:SS.mmm --> HH:MM:SS.mmm` and `MM:SS.mmm --> MM:SS.mmm` cues (with optional
/// trailing cue settings), strips inline angle tags and common HTML entities, and collapses
/// YouTube rolling-caption overlap.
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

/// Auto-detects WebVTT vs SRT input and returns `(segments, plain_text)`.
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
    let plain_text = segments
        .iter()
        .map(|segment| segment.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    (segments, plain_text)
}

/// Parses a media timestamp in `SS`, `MM:SS`, or `HH:MM:SS` form into whole seconds.
pub fn parse_timestamp_seconds(input: &str) -> Result<u64, CoreError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidTimestamp(input.to_owned()));
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.is_empty() || parts.len() > 3 {
        return Err(CoreError::InvalidTimestamp(input.to_owned()));
    }

    let parse_part = |s: &str, max_exclusive: Option<u64>| -> Result<u64, CoreError> {
        if s.is_empty() || !s.chars().all(|c| c.is_ascii_digit()) {
            return Err(CoreError::InvalidTimestamp(input.to_owned()));
        }
        let value = s
            .parse::<u64>()
            .map_err(|_| CoreError::InvalidTimestamp(input.to_owned()))?;
        if let Some(limit) = max_exclusive
            && value >= limit
        {
            return Err(CoreError::InvalidTimestamp(input.to_owned()));
        }
        Ok(value)
    };

    match parts.as_slice() {
        [secs] => parse_part(secs, None),
        [mins, secs] => {
            let m = parse_part(mins, None)?;
            let s = parse_part(secs, Some(60))?;
            m.checked_mul(60)
                .and_then(|v| v.checked_add(s))
                .ok_or_else(|| CoreError::InvalidTimestamp(input.to_owned()))
        }
        [hours, mins, secs] => {
            let h = parse_part(hours, None)?;
            let m = parse_part(mins, Some(60))?;
            let s = parse_part(secs, Some(60))?;
            h.checked_mul(3600)
                .and_then(|v| m.checked_mul(60).and_then(|mv| v.checked_add(mv)))
                .and_then(|v| v.checked_add(s))
                .ok_or_else(|| CoreError::InvalidTimestamp(input.to_owned()))
        }
        _ => Err(CoreError::InvalidTimestamp(input.to_owned())),
    }
}

/// Validates a clip range against ordering and optional media duration.
pub fn validate_clip_range(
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
    *last_cue_lines = current_lines.clone();

    if new_lines.is_empty() {
        if let Some(prev) = segments.last_mut() {
            prev.end_ms = prev.end_ms.max(end_ms);
        }
        return;
    }

    let text = new_lines.join(" ");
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

fn parse_cue_timestamp_ms(token: &str) -> Option<u64> {
    let (time_part, ms_part) = token.split_once('.').or_else(|| token.split_once(','))?;
    if ms_part.is_empty() || !ms_part.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let ms = match ms_part.len() {
        1 => ms_part.parse::<u64>().ok()?.checked_mul(100)?,
        2 => ms_part.parse::<u64>().ok()?.checked_mul(10)?,
        3 => ms_part.parse::<u64>().ok()?,
        _ => ms_part[..3].parse::<u64>().ok()?,
    };

    let parts: Vec<&str> = time_part.split(':').collect();
    let total_secs = match parts.as_slice() {
        [mins, secs] => {
            let m = mins.parse::<u64>().ok()?;
            let s = secs.parse::<u64>().ok()?;
            m.checked_mul(60)?.checked_add(s)?
        }
        [hours, mins, secs] => {
            let h = hours.parse::<u64>().ok()?;
            let m = mins.parse::<u64>().ok()?;
            let s = secs.parse::<u64>().ok()?;
            h.checked_mul(3600)?
                .checked_add(m.checked_mul(60)?)?
                .checked_add(s)?
        }
        _ => return None,
    };

    total_secs.checked_mul(1000)?.checked_add(ms)
}

fn normalize_caption_line(input: &str) -> String {
    let stripped = strip_angle_tags(input);
    let decoded = decode_html_entities(&stripped);
    let mut out = String::with_capacity(decoded.len());
    for word in decoded.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn strip_angle_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open_idx) = rest.find('<') {
        out.push_str(&rest[..open_idx]);
        let after_open = &rest[open_idx + 1..];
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
        if let Some(end) = close_idx {
            let inner = &after_open[..end];
            if is_vtt_or_html_tag(inner) {
                rest = &after_open[end + 1..];
                continue;
            }
        }
        out.push('<');
        rest = after_open;
    }
    out.push_str(rest);
    out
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

fn decode_html_entities(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&#39;", "'")
        .replace("&quot;", "\"")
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
}
