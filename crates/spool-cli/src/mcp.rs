//! Stdio JSON-RPC 2.0 Model Context Protocol (MCP) server for Spool.

use std::io::{self, BufRead, Read, Write};
use std::path::Path;
use std::sync::OnceLock;

use serde_json::{Value, json};
use spool_protocol::{
    BrowserCookies, JobId, JobState, MediaId, OutputFormat, Preset, SubscriptionId, VideoQuality,
};
use uuid::Uuid;

use crate::ops::{GrabRequest, SpoolOps, TranscriptFormat};

const MAX_LINE_BYTES: u64 = 16 * 1024 * 1024;
const DEFAULT_MCP_TRANSCRIPT_MAX_CHARS: usize = 24_000;
const MAX_MCP_LIMIT: usize = 100;
const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2024-11-05"];
const DEFAULT_PROTOCOL_VERSION: &str = "2025-11-25";

const ERR_PARSE: i32 = -32700;
const ERR_INVALID_REQUEST: i32 = -32600;
const ERR_METHOD_NOT_FOUND: i32 = -32601;
const ERR_INVALID_PARAMS: i32 = -32602;

enum CallError {
    InvalidParams(String),
    Tool(String),
}

impl From<String> for CallError {
    fn from(message: String) -> Self {
        Self::Tool(message)
    }
}

/// Runs the newline-delimited JSON-RPC 2.0 MCP loop until EOF.
pub(crate) fn serve_stdio<R: BufRead, W: Write>(
    ops: &SpoolOps,
    mut reader: R,
    mut writer: W,
) -> io::Result<()> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let bytes_read = reader
            .by_ref()
            .take(MAX_LINE_BYTES + 1)
            .read_until(b'\n', &mut buf)?;
        if bytes_read == 0 {
            break;
        }
        if u64::try_from(bytes_read).unwrap_or(u64::MAX) > MAX_LINE_BYTES {
            // Drain the remainder of the oversized line so subsequent messages stay aligned.
            if !buf.ends_with(b"\n") {
                drain_until_newline(&mut reader)?;
            }
            write_json(
                &mut writer,
                &jsonrpc_error(
                    &Value::Null,
                    ERR_INVALID_REQUEST,
                    "message exceeds 16 MiB limit",
                ),
            )?;
            continue;
        }

        let line = match std::str::from_utf8(&buf) {
            Ok(s) => s.trim(),
            Err(err) => {
                write_json(
                    &mut writer,
                    &jsonrpc_error(&Value::Null, ERR_PARSE, &format!("invalid UTF-8: {err}")),
                )?;
                continue;
            }
        };
        if line.is_empty() {
            continue;
        }

        let request: Value = match serde_json::from_str(line) {
            Ok(val) => val,
            Err(err) => {
                write_json(
                    &mut writer,
                    &jsonrpc_error(&Value::Null, ERR_PARSE, &format!("invalid JSON: {err}")),
                )?;
                continue;
            }
        };

        if let Some(response) = handle_request(ops, &request) {
            write_json(&mut writer, &response)?;
        }
    }

    Ok(())
}

fn drain_until_newline<R: BufRead>(reader: &mut R) -> io::Result<()> {
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(());
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            reader.consume(pos + 1);
            return Ok(());
        }
        let len = available.len();
        reader.consume(len);
    }
}

fn write_json<W: Write>(writer: &mut W, value: &Value) -> io::Result<()> {
    let encoded = serde_json::to_string(value)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    writer.write_all(encoded.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn handle_request(ops: &SpoolOps, request: &Value) -> Option<Value> {
    let Some(obj) = request.as_object() else {
        return Some(jsonrpc_error(
            &Value::Null,
            ERR_INVALID_REQUEST,
            "request must be a JSON object",
        ));
    };

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        let id = obj.get("id").unwrap_or(&Value::Null);
        return Some(jsonrpc_error(
            id,
            ERR_INVALID_REQUEST,
            "jsonrpc field must be \"2.0\"",
        ));
    }

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        let id = obj.get("id").unwrap_or(&Value::Null);
        return Some(jsonrpc_error(
            id,
            ERR_INVALID_REQUEST,
            "missing method field",
        ));
    };

    // Notifications omit `id` and expect no reply.
    let id = obj.get("id")?;
    let params = obj.get("params").unwrap_or(&Value::Null);

    let response = match method {
        "initialize" => handle_initialize(id, params),
        "notifications/initialized" => return None,
        "ping" => jsonrpc_ok(id, &json!({})),
        "tools/list" => jsonrpc_ok(id, &json!({ "tools": tool_definitions() })),
        "tools/call" => handle_tools_call(ops, id, params),
        other => jsonrpc_error(
            id,
            ERR_METHOD_NOT_FOUND,
            &format!("method not found: {other}"),
        ),
    };
    Some(response)
}

fn handle_initialize(id: &Value, params: &Value) -> Value {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_PROTOCOL_VERSION);
    let negotiated = if SUPPORTED_VERSIONS.contains(&requested) {
        requested
    } else {
        DEFAULT_PROTOCOL_VERSION
    };

    jsonrpc_ok(
        id,
        &json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": "spool",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": "Local-first media grabber, transcript store, and clip engine. Use spool_probe to inspect URLs before grabbing, spool_transcript for cleaned subtitles, spool_clip/spool_frames for ffmpeg extraction, spool_queue to inspect jobs, spool_library to search cached transcripts, and spool_doctor to verify tools."
        }),
    )
}

fn handle_tools_call(ops: &SpoolOps, id: &Value, params: &Value) -> Value {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(id, ERR_INVALID_PARAMS, "tools/call requires a tool name");
    };
    let args = match params.get("arguments") {
        None | Some(Value::Null) => &Value::Null,
        Some(val) if val.is_object() => val,
        Some(_) => {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                "tools/call arguments must be a JSON object",
            );
        }
    };

    let result = match name {
        "spool_probe" => call_probe(ops, args),
        "spool_grab" => call_grab(ops, args),
        "spool_transcript" => call_transcript(ops, args),
        "spool_clip" => call_clip(ops, args),
        "spool_frames" => call_frames(ops, args),
        "spool_queue" => call_queue(ops, args),
        "spool_library" => call_library(ops, args),
        "spool_subs" => call_subs(ops, args),
        "spool_doctor" => call_doctor(ops, args),
        other => {
            return jsonrpc_error(id, ERR_INVALID_PARAMS, &format!("unknown tool: {other}"));
        }
    };

    match result {
        Ok(payload) => tool_ok(id, &payload),
        Err(CallError::InvalidParams(message)) => jsonrpc_error(id, ERR_INVALID_PARAMS, &message),
        Err(CallError::Tool(message)) => tool_err(id, &message),
    }
}

fn parse_cookies_arg(args: &Value) -> Result<BrowserCookies, String> {
    opt_str(args, "cookies_from_browser")?.map_or(Ok(BrowserCookies::None), |raw| {
        BrowserCookies::parse(raw).ok_or_else(|| {
            format!(
                "invalid cookies_from_browser '{raw}' (expected none, brave, chrome, firefox, safari, or edge)"
            )
        })
    })
}

fn call_probe(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let url = req_str(args, "url")?;
    let route = opt_str(args, "route")?;
    let cookies = parse_cookies_arg(args)?;
    let probe = ops.probe(url, route, cookies).map_err(|e| e.to_string())?;
    Ok(serde_json::to_value(probe).map_err(|e| e.to_string())?)
}

fn call_grab(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let url = req_str(args, "url")?;
    let preset = match opt_str(args, "preset")? {
        Some(raw) => Preset::parse(raw).ok_or_else(|| format!("invalid preset '{raw}'"))?,
        None => Preset::Best,
    };
    let quality = match opt_str(args, "quality")? {
        Some(raw) => {
            Some(VideoQuality::parse(raw).ok_or_else(|| format!("invalid quality '{raw}'"))?)
        }
        None => None,
    };
    let output_format = match opt_str(args, "format")? {
        Some(raw) => {
            Some(OutputFormat::parse(raw).ok_or_else(|| format!("invalid format '{raw}'"))?)
        }
        None => None,
    };
    let clip = match (opt_str(args, "clip_from")?, opt_str(args, "clip_to")?) {
        (Some(from), Some(to)) => Some((from, to)),
        (None, None) => None,
        _ => {
            return Err("both clip_from and clip_to must be provided together"
                .to_owned()
                .into());
        }
    };
    let output_dir = opt_str(args, "output_dir")?.map(Path::new);
    let route = opt_str(args, "route")?;
    let cookies = parse_cookies_arg(args)?;
    let outcome = ops
        .grab(GrabRequest {
            url,
            preset,
            quality,
            output_format,
            clip,
            output_dir,
            route,
            cookies,
            include_full_probe: true,
        })
        .map_err(|e| e.to_string())?;
    Ok(serde_json::to_value(outcome).map_err(|e| e.to_string())?)
}

fn call_transcript(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let target = req_str(args, "target")?;
    let language = opt_str(args, "language")?.unwrap_or("en");
    let format = match opt_str(args, "format")? {
        Some(raw) => {
            TranscriptFormat::parse(raw).ok_or_else(|| format!("invalid format '{raw}'"))?
        }
        None => TranscriptFormat::Text,
    };
    let max_chars = opt_usize(args, "max_chars")?.or(Some(DEFAULT_MCP_TRANSCRIPT_MAX_CHARS));
    let range = match (opt_str(args, "range_from")?, opt_str(args, "range_to")?) {
        (Some(from), Some(to)) => Some((from, to)),
        (None, None) => None,
        _ => {
            return Err("both range_from and range_to must be provided together"
                .to_owned()
                .into());
        }
    };
    let cookies = parse_cookies_arg(args)?;
    let outcome = ops
        .transcript(target, language, format, max_chars, range, cookies)
        .map_err(|e| e.to_string())?;
    let returned_chars = outcome.formatted.chars().count();
    Ok(json!({
        "media_id": outcome.media_id,
        "language": outcome.language,
        "format": outcome.format,
        "total_chars": outcome.total_chars,
        "returned_chars": returned_chars,
        "truncated": outcome.truncated,
        "segment_count": outcome.segments.len(),
        "text": outcome.formatted,
    }))
}

fn call_clip(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let target = req_str(args, "target")?;
    let from = req_str(args, "from")?;
    let to = req_str(args, "to")?;
    let output = opt_str(args, "output_path")?.map(Path::new);
    let clip = ops
        .clip(target, from, to, output)
        .map_err(|e| e.to_string())?;
    Ok(serde_json::to_value(clip).map_err(|e| e.to_string())?)
}

fn call_frames(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let target = req_str(args, "target")?;
    let every_seconds = opt_u64(args, "every_seconds")?;
    let timestamps = match args.get("timestamps") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "timestamps entries must be strings".to_owned())
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err("timestamps must be an array of strings".to_owned().into()),
    };
    let max_frames = opt_usize(args, "max_frames")?.unwrap_or(12);
    let width_u64 = opt_u64(args, "width")?.unwrap_or(1280);
    let width = u32::try_from(width_u64).map_err(|_| "width exceeds u32 range".to_owned())?;
    let output_dir = opt_str(args, "output_dir")?.map(Path::new);

    let outcome = ops
        .frames(
            target,
            every_seconds,
            &timestamps,
            max_frames,
            width,
            output_dir,
        )
        .map_err(|e| e.to_string())?;
    Ok(serde_json::to_value(outcome).map_err(|e| e.to_string())?)
}

fn call_queue(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let action = req_str(args, "action")?;
    match action {
        "list" => {
            let state = match opt_str(args, "state")? {
                Some(raw) => {
                    Some(JobState::parse(raw).ok_or_else(|| format!("invalid job state '{raw}'"))?)
                }
                None => None,
            };
            let limit = opt_usize(args, "limit")?.unwrap_or(20).min(MAX_MCP_LIMIT);
            let jobs = ops.queue_list(state, limit).map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(jobs).map_err(|e| e.to_string())?)
        }
        "cancel" => {
            let job_id = parse_job_id_arg(args)?;
            let job = ops.queue_cancel(job_id).map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(job).map_err(|e| e.to_string())?)
        }
        "retry" => {
            let job_id = parse_job_id_arg(args)?;
            let job = ops.queue_retry(job_id).map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(job).map_err(|e| e.to_string())?)
        }
        "rm" => {
            let job_id = parse_job_id_arg(args)?;
            let removed = ops.queue_rm(job_id).map_err(|e| e.to_string())?;
            Ok(json!({ "job_id": job_id, "removed": removed }))
        }
        "clear" => {
            let state = match opt_str(args, "state")? {
                Some(raw) => {
                    Some(JobState::parse(raw).ok_or_else(|| format!("invalid job state '{raw}'"))?)
                }
                None => None,
            };
            let cleared = ops.queue_clear(state).map_err(|e| e.to_string())?;
            Ok(json!({ "cleared": cleared, "state": state.map(JobState::as_str) }))
        }
        other => Err(format!(
            "invalid queue action '{other}' (expected list, cancel, retry, rm, or clear)"
        )
        .into()),
    }
}

fn call_library(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let action = req_str(args, "action")?;
    match action {
        "list" => {
            let limit = opt_usize(args, "limit")?.unwrap_or(20).min(MAX_MCP_LIMIT);
            let items = ops.library_list(limit).map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(items).map_err(|e| e.to_string())?)
        }
        "search" => {
            let query = req_str(args, "query")?;
            let limit = opt_usize(args, "limit")?.unwrap_or(20).min(MAX_MCP_LIMIT);
            let hits = ops
                .library_search(query, limit)
                .map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(hits).map_err(|e| e.to_string())?)
        }
        "show" => {
            let media_id = parse_media_id_arg(args)?;
            let outcome = ops.library_show(media_id).map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(outcome).map_err(|e| e.to_string())?)
        }
        "rm" => {
            let media_id = parse_media_id_arg(args)?;
            let removed = ops.library_rm(media_id).map_err(|e| e.to_string())?;
            Ok(json!({ "media_id": media_id, "removed": removed }))
        }
        other => Err(format!(
            "invalid library action '{other}' (expected list, search, show, or rm)"
        )
        .into()),
    }
}

fn call_subs(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let action = req_str(args, "action")?;
    match action {
        "add" => {
            let url = req_str(args, "url")?;
            let preset = match opt_str(args, "preset")? {
                Some(raw) => Preset::parse(raw).ok_or_else(|| format!("invalid preset '{raw}'"))?,
                None => Preset::Best,
            };
            let title = opt_str(args, "title")?;
            let sub = ops
                .subs_add(url, preset, title)
                .map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(sub).map_err(|e| e.to_string())?)
        }
        "list" => {
            let subs = ops.subs_list().map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(subs).map_err(|e| e.to_string())?)
        }
        "rm" => {
            let sub_id = parse_subscription_id_arg(args)?;
            let removed = ops.subs_rm(sub_id).map_err(|e| e.to_string())?;
            Ok(json!({ "subscription_id": sub_id, "removed": removed }))
        }
        "poll" => {
            let limit = opt_usize(args, "limit")?.unwrap_or(10);
            let route = opt_str(args, "route")?;
            let grab = opt_bool(args, "grab")?.unwrap_or(false);
            let report = ops
                .subs_poll(limit, route, grab)
                .map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(report).map_err(|e| e.to_string())?)
        }
        other => {
            Err(format!("invalid subs action '{other}' (expected add, list, rm, or poll)").into())
        }
    }
}

fn call_doctor(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let update = opt_bool(args, "update")?.unwrap_or(false);
    let outcome = ops.doctor(update).map_err(|e| e.to_string())?;
    Ok(serde_json::to_value(outcome).map_err(|e| e.to_string())?)
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing required string parameter '{key}'"))
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            Ok((!trimmed.is_empty()).then_some(trimmed))
        }
        Some(_) => Err(format!("parameter '{key}' must be a string")),
    }
}

fn opt_bool(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("parameter '{key}' must be a boolean")),
    }
}

fn opt_u64(args: &Value, key: &str) -> Result<Option<u64>, CallError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(val) => {
            let n = val.as_u64().ok_or_else(|| {
                CallError::InvalidParams(format!(
                    "parameter '{key}' must be a non-negative integer"
                ))
            })?;
            if n < 1 {
                return Err(CallError::InvalidParams(format!(
                    "parameter '{key}' must be at least 1"
                )));
            }
            Ok(Some(n))
        }
    }
}

fn opt_usize(args: &Value, key: &str) -> Result<Option<usize>, CallError> {
    let Some(val) = opt_u64(args, key)? else {
        return Ok(None);
    };
    usize::try_from(val)
        .map(Some)
        .map_err(|_| CallError::InvalidParams(format!("parameter '{key}' exceeds usize range")))
}

fn parse_job_id_arg(args: &Value) -> Result<JobId, String> {
    let raw = req_str(args, "job_id")?;
    let uuid = Uuid::parse_str(raw).map_err(|_| format!("invalid job_id UUID '{raw}'"))?;
    Ok(JobId(uuid))
}

fn parse_media_id_arg(args: &Value) -> Result<MediaId, String> {
    let raw = req_str(args, "media_id")?;
    let uuid = Uuid::parse_str(raw).map_err(|_| format!("invalid media_id UUID '{raw}'"))?;
    Ok(MediaId(uuid))
}

fn parse_subscription_id_arg(args: &Value) -> Result<SubscriptionId, String> {
    let raw = req_str(args, "subscription_id")?;
    let uuid = Uuid::parse_str(raw).map_err(|_| format!("invalid subscription_id UUID '{raw}'"))?;
    Ok(SubscriptionId(uuid))
}

fn jsonrpc_ok(id: &Value, result: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn tool_ok(id: &Value, payload: &Value) -> Value {
    let text = serde_json::to_string(payload).unwrap_or_else(|_| payload.to_string());
    jsonrpc_ok(
        id,
        &json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false,
        }),
    )
}

fn tool_err(id: &Value, message: &str) -> Value {
    jsonrpc_ok(
        id,
        &json!({
            "content": [{ "type": "text", "text": message }],
            "isError": true,
        }),
    )
}

fn tool_definitions() -> &'static Value {
    static DEFS: OnceLock<Value> = OnceLock::new();
    DEFS.get_or_init(|| {
        json!([
        {
            "name": "spool_probe",
            "description": "Fetch metadata, chapters, formats, and available subtitle languages for a media URL without downloading it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "HTTP(S) media URL to probe." },
                    "route": { "type": "string", "description": "Optional proxy URL or named route (via SPOOL_ROUTE_<NAME>)." },
                    "cookies_from_browser": {
                        "type": "string",
                        "enum": ["none", "brave", "chrome", "firefox", "safari", "edge"],
                        "description": "Optional browser to read cookies from for authenticated media."
                    }
                },
                "required": ["url"],
                "additionalProperties": false
            }
        },
        {
            "name": "spool_grab",
            "description": "Queue, probe, download, and persist a media item to the local Spool library.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "HTTP(S) media URL to download." },
                    "preset": {
                        "type": "string",
                        "enum": ["best", "video1080p", "audio", "subs-only", "clip"],
                        "description": "Download preset (default: best)."
                    },
                    "quality": {
                        "type": "string",
                        "enum": ["best", "4k", "1080p", "720p", "480p", "audio"],
                        "description": "Optional quality ceiling."
                    },
                    "format": {
                        "type": "string",
                        "enum": ["auto", "mp4", "mkv", "webm", "mp3", "m4a", "wav", "flac"],
                        "description": "Optional output container or audio format."
                    },
                    "clip_from": { "type": "string", "description": "Optional start timestamp (SS, MM:SS, or HH:MM:SS)." },
                    "clip_to": { "type": "string", "description": "Optional end timestamp (SS, MM:SS, or HH:MM:SS)." },
                    "output_dir": { "type": "string", "description": "Optional output directory override." },
                    "route": { "type": "string", "description": "Optional proxy URL or named route (via SPOOL_ROUTE_<NAME>)." },
                    "cookies_from_browser": {
                        "type": "string",
                        "enum": ["none", "brave", "chrome", "firefox", "safari", "edge"],
                        "description": "Optional browser to read cookies from for authenticated media."
                    }
                },
                "required": ["url"],
                "additionalProperties": false
            }
        },
        {
            "name": "spool_transcript",
            "description": "Load a cleaned transcript from the local store by media_id UUID or fetch subtitles from an HTTP(S) URL.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "MediaId UUID or HTTP(S) URL." },
                    "language": { "type": "string", "description": "Preferred subtitle language code (default: en)." },
                    "format": {
                        "type": "string",
                        "enum": ["text", "timestamped", "json"],
                        "description": "Output format (default: text)."
                    },
                    "max_chars": { "type": "integer", "minimum": 1, "description": "Optional maximum character budget." },
                    "range_from": { "type": "string", "description": "Optional range start timestamp." },
                    "range_to": { "type": "string", "description": "Optional range end timestamp." },
                    "cookies_from_browser": {
                        "type": "string",
                        "enum": ["none", "brave", "chrome", "firefox", "safari", "edge"],
                        "description": "Optional browser to read cookies from for authenticated media."
                    }
                },
                "required": ["target"],
                "additionalProperties": false
            }
        },
        {
            "name": "spool_clip",
            "description": "Cut a validated timestamp range from a saved media item (UUID) or local file path using ffmpeg.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "MediaId UUID or local media file path." },
                    "from": { "type": "string", "description": "Start timestamp (SS, MM:SS, or HH:MM:SS)." },
                    "to": { "type": "string", "description": "End timestamp (SS, MM:SS, or HH:MM:SS)." },
                    "output_path": { "type": "string", "description": "Optional output file path." }
                },
                "required": ["target", "from", "to"],
                "additionalProperties": false
            }
        },
        {
            "name": "spool_frames",
            "description": "Extract bounded JPEG keyframes from a saved media item (UUID) or local file path using ffmpeg.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "MediaId UUID or local media file path." },
                    "every_seconds": { "type": "integer", "minimum": 1, "description": "Extract one frame every N seconds." },
                    "timestamps": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Explicit timestamps (SS, MM:SS, or HH:MM:SS)."
                    },
                    "max_frames": { "type": "integer", "minimum": 1, "description": "Maximum number of frames (default: 12)." },
                    "width": { "type": "integer", "minimum": 1, "description": "Maximum frame width in pixels (default: 1280)." },
                    "output_dir": { "type": "string", "description": "Optional output directory for extracted JPEGs." }
                },
                "required": ["target"],
                "additionalProperties": false
            }
        },
        {
            "name": "spool_queue",
            "description": "Inspect and manage the persistent Spool download queue.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "cancel", "retry", "rm", "clear"],
                        "description": "Queue operation to perform."
                    },
                    "job_id": { "type": "string", "description": "Job UUID (required for cancel, retry, and rm)." },
                    "state": {
                        "type": "string",
                        "enum": ["queued", "probing", "downloading", "post_processing", "paused", "completed", "failed", "cancelled"],
                        "description": "Optional state filter for list or clear."
                    },
                    "limit": { "type": "integer", "minimum": 1, "description": "Maximum items to return (default: 20)." }
                },
                "required": ["action"],
                "additionalProperties": false
            }
        },
        {
            "name": "spool_library",
            "description": "List, FTS5-search, inspect, or remove saved media items and cached transcripts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "search", "show", "rm"],
                        "description": "Library operation to perform."
                    },
                    "query": { "type": "string", "description": "Search query (required for search)." },
                    "media_id": { "type": "string", "description": "Media UUID (required for show and rm)." },
                    "limit": { "type": "integer", "minimum": 1, "description": "Maximum items to return (default: 20)." }
                },
                "required": ["action"],
                "additionalProperties": false
            }
        },
        {
            "name": "spool_subs",
            "description": "Manage channel and playlist subscriptions and poll for unseen entries.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["add", "list", "rm", "poll"],
                        "description": "Subscription operation to perform."
                    },
                    "url": { "type": "string", "description": "Channel or playlist URL (required for add)." },
                    "preset": {
                        "type": "string",
                        "enum": ["best", "video1080p", "audio", "subs-only", "clip"],
                        "description": "Download preset for the subscription (default: best)."
                    },
                    "title": { "type": "string", "description": "Optional display title for add." },
                    "subscription_id": { "type": "string", "description": "Subscription UUID (required for rm)." },
                    "limit": { "type": "integer", "minimum": 1, "description": "Maximum playlist entries per subscription when polling (default: 10)." },
                    "grab": { "type": "boolean", "description": "Download newly discovered entries during poll." },
                    "route": { "type": "string", "description": "Optional proxy URL or named route for polling/grabbing." }
                },
                "required": ["action"],
                "additionalProperties": false
            }
        },
        {
            "name": "spool_doctor",
            "description": "Check yt-dlp, deno, node, ffmpeg, and ffprobe health and optionally update yt-dlp nightly.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "update": { "type": "boolean", "description": "Update or install yt-dlp nightly before probing." }
                },
                "additionalProperties": false
            }
        }
    ])
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use spool_engine::ToolDoctor;
    use spool_protocol::{
        JobId, JobRecord, JobState, MediaId, MediaRecord, Preset, ToolKind, TranscriptRecord,
        TranscriptSegment,
    };
    use spool_store::SpoolStore;

    use super::*;
    use crate::paths::SpoolPaths;

    fn make_test_ops() -> SpoolOps {
        let store = SpoolStore::open_in_memory().unwrap();
        let doctor =
            ToolDoctor::with_search_dirs(vec![ToolKind::YtDlp, ToolKind::Ffmpeg], Vec::new());
        let paths = SpoolPaths::resolve(
            Some(Path::new("/tmp/spool-test-data")),
            Some(Path::new("/tmp/spool-test-lib")),
        );
        SpoolOps::new(store, doctor, paths, Some("test-agent".to_owned()))
    }

    fn run_rpc(ops: &SpoolOps, lines: &[Value]) -> Vec<Value> {
        use std::fmt::Write as _;

        let input = lines.iter().fold(String::new(), |mut acc, v| {
            writeln!(acc, "{v}").unwrap();
            acc
        });
        let mut out = Vec::new();
        serve_stdio(ops, Cursor::new(input.as_bytes()), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        text.lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect()
    }

    #[test]
    fn mcp_initialize_ping_and_tools_list() {
        let ops = make_test_ops();
        let responses = run_rpc(
            &ops,
            &[
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": { "protocolVersion": "2025-06-18" }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/initialized"
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "ping"
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/list"
                }),
            ],
        );

        assert_eq!(responses.len(), 3);
        assert_eq!(responses[0]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(responses[0]["result"]["serverInfo"]["name"], "spool");
        assert_eq!(responses[1]["id"], 2);
        assert_eq!(responses[1]["result"], json!({}));

        let tools = responses[2]["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            vec![
                "spool_probe",
                "spool_grab",
                "spool_transcript",
                "spool_clip",
                "spool_frames",
                "spool_queue",
                "spool_library",
                "spool_subs",
                "spool_doctor",
            ]
        );
    }

    #[test]
    fn mcp_subs_add_list_and_rm() {
        let ops = make_test_ops();
        let added = run_rpc(
            &ops,
            &[json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "spool_subs",
                    "arguments": {
                        "action": "add",
                        "url": "https://example.com/@channel",
                        "preset": "audio",
                        "title": "Example Channel"
                    }
                }
            })],
        );
        assert_eq!(added.len(), 1);
        assert_eq!(added[0]["result"]["isError"], false);
        let sub_val: Value =
            serde_json::from_str(added[0]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let sub_id = sub_val["id"].as_str().unwrap().to_owned();
        assert_eq!(sub_val["preset"], "audio");
        assert_eq!(sub_val["title"], "Example Channel");

        let listed_and_removed = run_rpc(
            &ops,
            &[
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_subs",
                        "arguments": { "action": "list" }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_subs",
                        "arguments": { "action": "rm", "subscription_id": sub_id }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_subs",
                        "arguments": { "action": "list" }
                    }
                }),
            ],
        );
        assert_eq!(listed_and_removed.len(), 3);
        let list_before: Value = serde_json::from_str(
            listed_and_removed[0]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list_before.as_array().unwrap().len(), 1);

        let rm_res: Value = serde_json::from_str(
            listed_and_removed[1]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(rm_res["removed"], true);

        let list_after: Value = serde_json::from_str(
            listed_and_removed[2]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list_after.as_array().unwrap().len(), 0);
    }

    #[test]
    fn mcp_library_search_uses_fts5() {
        let ops = make_test_ops();
        let media_id = MediaId::new();
        ops.store
            .insert_media(&MediaRecord {
                id: media_id,
                url: "https://example.com/watch?v=42".to_owned(),
                title: "Rust Async Deep Dive".to_owned(),
                uploader: Some("Spool Channel".to_owned()),
                duration_seconds: Some(600),
                file_path: "/tmp/rust.mp4".to_owned(),
                codec: Some("h264".to_owned()),
                size_bytes: 1024,
                thumbnail_path: None,
                created_at_ms: 1_700_000_000_000,
            })
            .unwrap();
        ops.store
            .upsert_transcript(&TranscriptRecord {
                media_id,
                language: "en".to_owned(),
                plain_text: "Structured concurrency makes yt-dlp pipelines reliable.".to_owned(),
                segments: vec![TranscriptSegment {
                    start_ms: 0,
                    end_ms: 4_000,
                    text: "Structured concurrency makes yt-dlp pipelines reliable.".to_owned(),
                }],
                created_at_ms: 1_700_000_000_000,
            })
            .unwrap();

        let responses = run_rpc(
            &ops,
            &[json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "spool_library",
                    "arguments": {
                        "action": "search",
                        "query": "yt-dlp"
                    }
                }
            })],
        );

        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["result"]["isError"], false);
        let text = responses[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        let hits: Value = serde_json::from_str(text).unwrap();
        assert_eq!(hits.as_array().unwrap().len(), 1);
        assert_eq!(hits[0]["title"], "Rust Async Deep Dive");
    }

    #[test]
    fn mcp_queue_list_cancel_and_retry() {
        let ops = make_test_ops();
        let job_id = JobId::new();
        ops.store
            .insert_job(&JobRecord {
                id: job_id,
                url: "https://example.com/watch?v=9".to_owned(),
                preset: Preset::Best,
                quality: None,
                output_format: None,
                cookies: BrowserCookies::None,
                state: JobState::Queued,
                source_agent: Some("claude".to_owned()),
                media_id: None,
                output_path: None,
                error: None,
                title: None,
                uploader: None,
                duration_seconds: None,
                thumbnail_path: None,
                created_at_ms: 1_700_000_000_000,
                updated_at_ms: 1_700_000_000_000,
            })
            .unwrap();

        let responses = run_rpc(
            &ops,
            &[
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_queue",
                        "arguments": { "action": "list" }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_queue",
                        "arguments": { "action": "cancel", "job_id": job_id.to_string() }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_queue",
                        "arguments": { "action": "retry", "job_id": job_id.to_string() }
                    }
                }),
            ],
        );

        assert_eq!(responses.len(), 3);
        let list: Value = serde_json::from_str(
            responses[0]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);

        let cancelled: Value = serde_json::from_str(
            responses[1]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cancelled["state"], "cancelled");

        let retried: Value = serde_json::from_str(
            responses[2]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(retried["state"], "queued");

        let done_id = JobId::new();
        ops.store
            .insert_job(&JobRecord {
                id: done_id,
                url: "https://example.com/watch?v=10".to_owned(),
                preset: Preset::Best,
                quality: None,
                output_format: None,
                cookies: BrowserCookies::None,
                state: JobState::Completed,
                source_agent: None,
                media_id: None,
                output_path: None,
                error: None,
                title: None,
                uploader: None,
                duration_seconds: None,
                thumbnail_path: None,
                created_at_ms: 1_700_000_000_001,
                updated_at_ms: 1_700_000_000_001,
            })
            .unwrap();

        let rm_and_clear = run_rpc(
            &ops,
            &[
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_queue",
                        "arguments": { "action": "clear", "state": "completed" }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_queue",
                        "arguments": { "action": "rm", "job_id": job_id.to_string() }
                    }
                }),
            ],
        );
        let cleared: Value = serde_json::from_str(
            rm_and_clear[0]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cleared["cleared"], 1);
        let removed: Value = serde_json::from_str(
            rm_and_clear[1]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(removed["removed"], true);
    }

    #[test]
    fn mcp_doctor_records_tool_statuses() {
        let ops = make_test_ops();
        let responses = run_rpc(
            &ops,
            &[json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "spool_doctor",
                    "arguments": { "update": false }
                }
            })],
        );

        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["result"]["isError"], false);
        let body: Value = serde_json::from_str(
            responses[0]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["ok"], false);
        assert_eq!(body["tools"].as_array().unwrap().len(), 2);

        let stored = ops.store.list_tool_statuses().unwrap();
        assert_eq!(stored.len(), 2);
    }

    #[test]
    fn mcp_reports_parse_and_method_errors() {
        let ops = make_test_ops();
        let mut out = Vec::new();
        let input = b"{not json\n{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"nope\"}\n";
        serve_stdio(&ops, Cursor::new(&input[..]), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["error"]["code"], ERR_PARSE);
        assert_eq!(lines[1]["error"]["code"], ERR_METHOD_NOT_FOUND);
    }

    #[test]
    fn mcp_schemas_and_strict_argument_types() {
        let ops = make_test_ops();
        let responses = run_rpc(
            &ops,
            &[
                json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": { "name": "spool_doctor", "arguments": "not-an-object" }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": { "name": "spool_doctor", "arguments": { "update": "yes" } }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_probe",
                        "arguments": { "url": "https://example.com/v", "route": 123 }
                    }
                }),
            ],
        );

        let tools = responses[0]["result"]["tools"].as_array().unwrap();
        let probe = tools.iter().find(|t| t["name"] == "spool_probe").unwrap();
        let grab = tools.iter().find(|t| t["name"] == "spool_grab").unwrap();
        let subs = tools.iter().find(|t| t["name"] == "spool_subs").unwrap();
        assert!(probe["inputSchema"]["properties"].get("route").is_some());
        assert!(grab["inputSchema"]["properties"].get("route").is_some());
        assert!(
            subs["inputSchema"]["properties"]["preset"]["enum"]
                .as_array()
                .unwrap()
                .contains(&json!("clip"))
        );

        assert_eq!(responses[1]["error"]["code"], ERR_INVALID_PARAMS);
        assert_eq!(responses[2]["result"]["isError"], true);
        assert_eq!(responses[3]["result"]["isError"], true);
    }

    #[test]
    fn mcp_transcript_bounds_payload_size() {
        let ops = make_test_ops();
        let media_id = MediaId::new();
        let segments: Vec<TranscriptSegment> = (0..1_000)
            .map(|i| TranscriptSegment {
                start_ms: i * 1_000,
                end_ms: (i + 1) * 1_000,
                text: format!("Line {i:04}: this is a repeated transcript sentence for bounding."),
            })
            .collect();
        let plain_text = segments
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        ops.store
            .insert_media(&MediaRecord {
                id: media_id,
                url: "https://example.com/watch?v=long".to_owned(),
                title: "Long Video".to_owned(),
                uploader: None,
                duration_seconds: Some(1_000),
                file_path: "/tmp/long.mp4".to_owned(),
                codec: None,
                size_bytes: 100,
                thumbnail_path: None,
                created_at_ms: 1_700_000_000_000,
            })
            .unwrap();
        ops.store
            .upsert_transcript(&TranscriptRecord {
                media_id,
                language: "en".to_owned(),
                plain_text,
                segments,
                created_at_ms: 1_700_000_000_000,
            })
            .unwrap();

        let responses = run_rpc(
            &ops,
            &[
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_transcript",
                        "arguments": {
                            "target": media_id.to_string(),
                            "max_chars": 120
                        }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_transcript",
                        "arguments": {
                            "target": media_id.to_string()
                        }
                    }
                }),
            ],
        );

        let explicit: Value = serde_json::from_str(
            responses[0]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert!(explicit.get("plain_text").is_none());
        assert!(explicit.get("segments").is_none());
        assert_eq!(explicit["truncated"], true);
        assert_eq!(explicit["returned_chars"], 120);
        assert_eq!(explicit["segment_count"], 1_000);
        assert_eq!(explicit["text"].as_str().unwrap().chars().count(), 120);

        let defaulted: Value = serde_json::from_str(
            responses[1]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert!(defaulted.get("plain_text").is_none());
        assert!(defaulted.get("segments").is_none());
        assert_eq!(defaulted["truncated"], true);
        assert_eq!(
            defaulted["returned_chars"].as_u64().unwrap(),
            DEFAULT_MCP_TRANSCRIPT_MAX_CHARS as u64
        );
    }

    #[test]
    fn mcp_rejects_zero_for_minimum_one_fields() {
        let ops = make_test_ops();
        let responses = run_rpc(
            &ops,
            &[
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_queue",
                        "arguments": { "action": "list", "limit": 0 }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_library",
                        "arguments": { "action": "list", "limit": 0 }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_transcript",
                        "arguments": { "target": "https://example.com/v", "max_chars": 0 }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_frames",
                        "arguments": { "target": "/tmp/a.mp4", "every_seconds": 0 }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_frames",
                        "arguments": { "target": "/tmp/a.mp4", "max_frames": 0 }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 6,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_frames",
                        "arguments": { "target": "/tmp/a.mp4", "width": 0 }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 7,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_subs",
                        "arguments": { "action": "poll", "limit": 0 }
                    }
                }),
            ],
        );

        for (i, resp) in responses.iter().enumerate() {
            assert_eq!(
                resp["error"]["code"],
                ERR_INVALID_PARAMS,
                "case {} expected -32602, got {resp}",
                i + 1
            );
        }
    }
}
