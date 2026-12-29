//! Stdio JSON-RPC 2.0 Model Context Protocol (MCP) server for Spool.

use std::io::{self, BufRead, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use spool_engine::AudioExtractFormat;
use spool_protocol::{
    CookieSource, HookId, JobId, JobState, MediaId, OutputFormat, Preset, StructuredError,
    SubscribeRequest, SubscriptionId, VideoQuality,
};
use spool_store::{EventFilter, SpoolStore};
use uuid::Uuid;

use crate::events_ipc::{self, DEFAULT_WAIT_SECS, MAX_WAIT_SECS};
use crate::ops::{GrabRequest, OpsError, SpoolOps, TranscriptFormat, TranscriptRequest};

const MAX_LINE_BYTES: u64 = 16 * 1024 * 1024;
const DEFAULT_MCP_TRANSCRIPT_MAX_CHARS: usize = 24_000;
const MAX_MCP_LIMIT: usize = 100;
const MAX_ACTIVE_WAITS: usize = 8;
const MAX_INLINE_IMAGES: usize = 4;
const MAX_INLINE_IMAGE_BYTES: usize = 512 * 1024;
const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2024-11-05"];
const DEFAULT_PROTOCOL_VERSION: &str = "2025-11-25";

const ERR_PARSE: i32 = -32700;
const ERR_INVALID_REQUEST: i32 = -32600;
const ERR_METHOD_NOT_FOUND: i32 = -32601;
const ERR_INVALID_PARAMS: i32 = -32602;

enum CallError {
    InvalidParams(String),
    Tool(String),
    Structured(StructuredError),
}

impl From<String> for CallError {
    fn from(message: String) -> Self {
        Self::Tool(message)
    }
}

impl From<OpsError> for CallError {
    fn from(err: OpsError) -> Self {
        Self::Structured(err.to_structured())
    }
}

enum ToolSuccess {
    Json(Value),
    WithBlocks {
        payload: Value,
        extra_blocks: Vec<Value>,
    },
}

impl From<Value> for ToolSuccess {
    fn from(value: Value) -> Self {
        Self::Json(value)
    }
}

struct ActiveWaitGuard<'a> {
    counter: &'a AtomicUsize,
}

impl Drop for ActiveWaitGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_wait_slot(counter: &AtomicUsize) -> Option<ActiveWaitGuard<'_>> {
    let mut current = counter.load(Ordering::Acquire);
    loop {
        if current >= MAX_ACTIVE_WAITS {
            return None;
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Some(ActiveWaitGuard { counter }),
            Err(observed) => current = observed,
        }
    }
}

fn write_json_locked<W: Write>(
    writer: &Mutex<W>,
    broken_pipe: &AtomicBool,
    value: &Value,
) -> io::Result<()> {
    let mut guard = writer
        .lock()
        .map_err(|_| io::Error::other("MCP writer mutex poisoned"))?;
    let res = write_json(&mut *guard, value);
    if let Err(err) = &res
        && err.kind() == io::ErrorKind::BrokenPipe
    {
        broken_pipe.store(true, Ordering::Relaxed);
    }
    res
}

/// Runs the newline-delimited JSON-RPC 2.0 MCP loop until EOF.
///
/// `spool_wait` calls run on bounded scoped worker threads with independent WAL SQLite
/// connections so `ping`, `tools/list`, and read/write tools stay responsive while waits block.
pub(crate) fn serve_stdio<R: BufRead, W: Write + Send>(
    ops: &SpoolOps,
    mut reader: R,
    writer: W,
) -> io::Result<()> {
    let writer = Mutex::new(writer);
    let active_waits = AtomicUsize::new(0);
    let broken_pipe = AtomicBool::new(false);
    let mut buf = Vec::new();

    std::thread::scope(|scope| {
        loop {
            if broken_pipe.load(Ordering::Relaxed) {
                break;
            }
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
                write_json_locked(
                    &writer,
                    &broken_pipe,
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
                    write_json_locked(
                        &writer,
                        &broken_pipe,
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
                    write_json_locked(
                        &writer,
                        &broken_pipe,
                        &jsonrpc_error(&Value::Null, ERR_PARSE, &format!("invalid JSON: {err}")),
                    )?;
                    continue;
                }
            };

            match handle_request_dispatch(ops, &request) {
                RequestDispatch::None => {}
                RequestDispatch::Immediate(response) => {
                    write_json_locked(&writer, &broken_pipe, &response)?;
                }
                RequestDispatch::Wait {
                    id,
                    sub_req,
                    timeout,
                } => {
                    if ops.paths.db_path.is_file() {
                        let Some(guard) = try_acquire_wait_slot(&active_waits) else {
                            write_json_locked(
                                &writer,
                                &broken_pipe,
                                &tool_err(
                                    &id,
                                    &format!(
                                        "too many concurrent spool_wait calls (max {MAX_ACTIVE_WAITS})"
                                    ),
                                ),
                            )?;
                            continue;
                        };
                        let db_path = &ops.paths.db_path;
                        let sock_path = events_ipc::socket_path(&ops.paths);
                        let writer_ref = &writer;
                        let broken_ref = &broken_pipe;
                        scope.spawn(move || {
                            let _guard = guard;
                            let response = match SpoolStore::open(db_path) {
                                Ok(store) => match events_ipc::wait_for_event(
                                    &store,
                                    &sock_path,
                                    &sub_req,
                                    timeout,
                                    Some(broken_ref),
                                ) {
                                    Ok(outcome) => match serde_json::to_value(outcome) {
                                        Ok(payload) => tool_ok(&id, &payload),
                                        Err(err) => tool_err(&id, &err.to_string()),
                                    },
                                    Err(err) => tool_err(&id, &err.to_string()),
                                },
                                Err(err) => tool_err(&id, &err.to_string()),
                            };
                            drop(write_json_locked(writer_ref, broken_ref, &response));
                        });
                    } else {
                        let response = match ops.wait_for_event(&sub_req, timeout) {
                            Ok(outcome) => match serde_json::to_value(outcome) {
                                Ok(payload) => tool_ok(&id, &payload),
                                Err(err) => tool_err(&id, &err.to_string()),
                            },
                            Err(err) => tool_err(&id, &err.to_string()),
                        };
                        write_json_locked(&writer, &broken_pipe, &response)?;
                    }
                }
            }
        }

        Ok(())
    })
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

enum RequestDispatch {
    None,
    Immediate(Value),
    Wait {
        id: Value,
        sub_req: SubscribeRequest,
        timeout: Duration,
    },
}

fn handle_request_dispatch(ops: &SpoolOps, request: &Value) -> RequestDispatch {
    let Some(obj) = request.as_object() else {
        return RequestDispatch::Immediate(jsonrpc_error(
            &Value::Null,
            ERR_INVALID_REQUEST,
            "request must be a JSON object",
        ));
    };

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        let id = obj.get("id").unwrap_or(&Value::Null);
        return RequestDispatch::Immediate(jsonrpc_error(
            id,
            ERR_INVALID_REQUEST,
            "jsonrpc field must be \"2.0\"",
        ));
    }

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        let id = obj.get("id").unwrap_or(&Value::Null);
        return RequestDispatch::Immediate(jsonrpc_error(
            id,
            ERR_INVALID_REQUEST,
            "missing method field",
        ));
    };

    // Notifications omit `id` and expect no reply.
    let Some(id) = obj.get("id") else {
        return RequestDispatch::None;
    };
    let params = obj.get("params").unwrap_or(&Value::Null);

    match method {
        "initialize" => RequestDispatch::Immediate(handle_initialize(id, params)),
        "notifications/initialized" => RequestDispatch::None,
        "ping" => RequestDispatch::Immediate(jsonrpc_ok(id, &json!({}))),
        "tools/list" => {
            RequestDispatch::Immediate(jsonrpc_ok(id, &json!({ "tools": tool_definitions() })))
        }
        "tools/call" => handle_tools_call(ops, id, params),
        other => RequestDispatch::Immediate(jsonrpc_error(
            id,
            ERR_METHOD_NOT_FOUND,
            &format!("method not found: {other}"),
        )),
    }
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
            "instructions": "Local-first media grabber, transcript store, and clip engine. Use spool_probe for compact metadata/chapters (pass include_formats: true for raw yt-dlp formats), spool_grab (supports single url, batch urls, and include_transcript: true) to download and persist media, spool_transcript (supports paragraphs/chapters formats, chapter slicing, and offset_chars/after_ms pagination) for cleaned subtitles or STT fallback, spool_transcript_ingest to save external transcripts, spool_audio for audio extraction, spool_clip/spool_frames (supports chapters: true, contact_sheet: true, inline_images: true) for ffmpeg extraction, spool_queue to inspect jobs, spool_library to search titles, uploaders, and transcripts, spool_events/spool_wait/spool_trigger/spool_hooks for reactive event coordination, and spool_doctor (update: true installs managed yt-dlp and reports cookie health) to verify tools."
        }),
    )
}

fn handle_tools_call(ops: &SpoolOps, id: &Value, params: &Value) -> RequestDispatch {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return RequestDispatch::Immediate(jsonrpc_error(
            id,
            ERR_INVALID_PARAMS,
            "tools/call requires a tool name",
        ));
    };
    let args = match params.get("arguments") {
        None | Some(Value::Null) => &Value::Null,
        Some(val) if val.is_object() => val,
        Some(_) => {
            return RequestDispatch::Immediate(jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                "tools/call arguments must be a JSON object",
            ));
        }
    };

    if name == "spool_wait" {
        return match parse_wait_args(args) {
            Ok((sub_req, timeout)) => RequestDispatch::Wait {
                id: id.clone(),
                sub_req,
                timeout,
            },
            Err(CallError::InvalidParams(message)) => {
                RequestDispatch::Immediate(jsonrpc_error(id, ERR_INVALID_PARAMS, &message))
            }
            Err(CallError::Tool(message)) => RequestDispatch::Immediate(tool_err(id, &message)),
            Err(CallError::Structured(err)) => {
                RequestDispatch::Immediate(tool_err_structured(id, &err))
            }
        };
    }

    let result: Result<ToolSuccess, CallError> = match name {
        "spool_probe" => call_probe(ops, args).map(ToolSuccess::from),
        "spool_grab" => call_grab(ops, args).map(ToolSuccess::from),
        "spool_transcript" => call_transcript(ops, args).map(ToolSuccess::from),
        "spool_transcript_ingest" => call_transcript_ingest(ops, args).map(ToolSuccess::from),
        "spool_audio" => call_audio(ops, args).map(ToolSuccess::from),
        "spool_clip" => call_clip(ops, args).map(ToolSuccess::from),
        "spool_frames" => call_frames(ops, args),
        "spool_queue" => call_queue(ops, args).map(ToolSuccess::from),
        "spool_library" => call_library(ops, args).map(ToolSuccess::from),
        "spool_subs" => call_subs(ops, args).map(ToolSuccess::from),
        "spool_events" => call_events(ops, args).map(ToolSuccess::from),
        "spool_trigger" => call_trigger(ops, args).map(ToolSuccess::from),
        "spool_hooks" => call_hooks(ops, args).map(ToolSuccess::from),
        "spool_doctor" => call_doctor(ops, args).map(ToolSuccess::from),
        other => {
            return RequestDispatch::Immediate(jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                &format!("unknown tool: {other}"),
            ));
        }
    };

    RequestDispatch::Immediate(match result {
        Ok(ToolSuccess::Json(payload)) => tool_ok(id, &payload),
        Ok(ToolSuccess::WithBlocks {
            payload,
            extra_blocks,
        }) => tool_ok_with_blocks(id, &payload, extra_blocks),
        Err(CallError::InvalidParams(message)) => jsonrpc_error(id, ERR_INVALID_PARAMS, &message),
        Err(CallError::Tool(message)) => tool_err(id, &message),
        Err(CallError::Structured(err)) => tool_err_structured(id, &err),
    })
}

fn parse_cookie_override(args: &Value) -> Result<Option<CookieSource>, String> {
    let browser_raw = opt_str(args, "cookies_from_browser")?;
    let profile_raw = opt_str(args, "cookie_profile")?;
    let file_raw = opt_str(args, "cookies_file")?;

    if browser_raw.is_none() && profile_raw.is_none() && file_raw.is_none() {
        return Ok(None);
    }

    if let Some(file_path) = file_raw {
        if browser_raw.is_some() || profile_raw.is_some() {
            return Err(
                "cookies_file cannot be combined with cookies_from_browser or cookie_profile"
                    .to_owned(),
            );
        }
        return Ok(Some(CookieSource::File {
            path: file_path.to_owned(),
        }));
    }

    let Some(raw) = browser_raw else {
        return Err("cookie_profile requires cookies_from_browser".to_owned());
    };

    let parsed = CookieSource::parse_spec(raw).ok_or_else(|| {
        format!(
            "invalid cookies_from_browser '{raw}' (expected none, brave, chrome, firefox, safari, edge, <browser>:<profile>, or file:<path>)"
        )
    })?;

    match parsed {
        CookieSource::None => {
            if profile_raw.is_some() {
                return Err(
                    "cookie_profile cannot be used when cookies_from_browser is 'none'".to_owned(),
                );
            }
            Ok(Some(CookieSource::None))
        }
        CookieSource::File { path } => {
            if profile_raw.is_some() {
                return Err(
                    "cookie_profile cannot be used with a file:<path> cookie source".to_owned(),
                );
            }
            Ok(Some(CookieSource::File { path }))
        }
        CookieSource::Browser {
            browser,
            profile: spec_profile,
        } => {
            if spec_profile.is_some() && profile_raw.is_some() {
                return Err(
                    "specify profile either in cookies_from_browser (<browser>:<profile>) or cookie_profile, not both"
                        .to_owned(),
                );
            }
            let chosen = spec_profile.or_else(|| profile_raw.map(str::to_owned));
            let validated = match chosen {
                Some(ref raw_prof) => Some(
                    spool_core::validate_cookie_profile(raw_prof)
                        .map_err(|e| e.to_string())?
                        .to_owned(),
                ),
                None => None,
            };
            Ok(Some(CookieSource::from_browser(browser, validated)))
        }
    }
}

fn call_probe(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let url = req_str(args, "url")?;
    let route = opt_str(args, "route")?;
    let include_formats = opt_bool(args, "include_formats")?.unwrap_or(false);
    let cookie_override = parse_cookie_override(args)?;
    let probe = ops.probe(url, route, cookie_override.as_ref())?;
    if include_formats {
        Ok(serde_json::to_value(probe).map_err(|e| e.to_string())?)
    } else {
        Ok(serde_json::to_value(probe.to_summary()).map_err(|e| e.to_string())?)
    }
}

fn call_grab(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let single_url = opt_str(args, "url")?;
    let batch_urls: Option<Vec<String>> = match args.get("urls") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let s = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "urls entries must be non-empty strings".to_owned())?;
                out.push(s.to_owned());
            }
            if out.is_empty() {
                return Err("urls array must not be empty".to_owned().into());
            }
            Some(out)
        }
        Some(_) => {
            return Err("parameter 'urls' must be an array of strings"
                .to_owned()
                .into());
        }
    };
    if single_url.is_some() && batch_urls.is_some() {
        return Err("provide either 'url' or 'urls', not both".to_owned().into());
    }
    if single_url.is_none() && batch_urls.is_none() {
        return Err("missing required parameter 'url' or 'urls'"
            .to_owned()
            .into());
    }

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
    let cookie_override = parse_cookie_override(args)?;
    let include_full_probe = opt_bool(args, "include_full_probe")?.unwrap_or(false);
    let with_transcript = opt_bool(args, "include_transcript")?.unwrap_or(false);
    let transcript_language = opt_str(args, "language")?.unwrap_or("en");
    let force = opt_bool(args, "force")?.unwrap_or(false);

    if let Some(urls) = batch_urls {
        let concurrency = opt_usize(args, "concurrency")?.unwrap_or(3).min(8);
        let batch = ops.grab_batch(
            &urls,
            preset,
            quality,
            output_format,
            clip,
            output_dir,
            route,
            cookie_override.as_ref(),
            include_full_probe,
            with_transcript,
            transcript_language,
            force,
            concurrency,
        )?;
        let results: Vec<Value> = batch
            .into_iter()
            .map(|(url, res)| match res {
                Ok(outcome) => json!({
                    "url": url,
                    "ok": true,
                    "reused": outcome.reused,
                    "job": outcome.job,
                    "media": outcome.media,
                    "file_path": outcome.file_path,
                    "probe": outcome.probe,
                    "probe_summary": outcome.probe_summary,
                    "transcript": outcome.transcript,
                    "transcript_error": outcome.transcript_error,
                }),
                Err(err) => {
                    let s = err.to_structured();
                    json!({
                        "url": url,
                        "ok": false,
                        "code": s.code,
                        "error": s.error,
                        "hint": s.hint,
                        "retryable": s.retryable,
                    })
                }
            })
            .collect();
        return Ok(json!({ "results": results }));
    }

    let url = single_url.ok_or_else(|| "missing required parameter 'url'".to_owned())?;
    let outcome = ops.grab(&GrabRequest {
        url,
        preset,
        quality,
        output_format,
        clip,
        output_dir,
        route,
        cookie_override,
        include_full_probe,
        with_transcript,
        transcript_language,
        force,
    })?;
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
    let offset_chars = opt_u64_any(args, "offset_chars")?
        .map(|v| {
            usize::try_from(v).map_err(|_| {
                CallError::InvalidParams("parameter 'offset_chars' exceeds usize range".to_owned())
            })
        })
        .transpose()?;
    let after_ms = opt_u64_any(args, "after_ms")?;
    let range = match (opt_str(args, "range_from")?, opt_str(args, "range_to")?) {
        (Some(from), Some(to)) => Some((from, to)),
        (None, None) => None,
        _ => {
            return Err("both range_from and range_to must be provided together"
                .to_owned()
                .into());
        }
    };
    let chapter = opt_str(args, "chapter")?;
    let cookie_override = parse_cookie_override(args)?;
    let refresh = opt_bool(args, "refresh")?.unwrap_or(false);
    let from_audio = opt_bool(args, "from_audio")?.unwrap_or(false);
    let transcriber = opt_str(args, "transcriber")?;
    let outcome = ops.transcript(&TranscriptRequest {
        target,
        language,
        format,
        max_chars,
        offset_chars,
        after_ms,
        range,
        chapter,
        cookie_override,
        refresh,
        from_audio,
        transcriber,
    })?;
    let returned_chars = outcome.formatted.chars().count();
    Ok(json!({
        "media_id": outcome.media_id,
        "language": outcome.language,
        "format": outcome.format,
        "total_chars": outcome.total_chars,
        "returned_chars": returned_chars,
        "truncated": outcome.truncated,
        "next_offset_chars": outcome.next_offset_chars,
        "next_from_ms": outcome.next_from_ms,
        "chapter": outcome.chapter,
        "segment_count": outcome.segments.len(),
        "text": outcome.formatted,
    }))
}

fn call_transcript_ingest(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let media_id = resolve_media_id_arg(ops, args)?;
    let content = req_str(args, "content")?;
    let language = opt_str(args, "language")?.unwrap_or("en");
    let source = opt_str(args, "source")?;
    let outcome = ops.transcript_ingest(
        media_id,
        content,
        language,
        source,
        TranscriptFormat::Text,
        Some(DEFAULT_MCP_TRANSCRIPT_MAX_CHARS),
    )?;
    Ok(json!({
        "media_id": outcome.media_id,
        "language": outcome.language,
        "source": outcome.source,
        "segment_count": outcome.segments.len(),
        "total_chars": outcome.total_chars,
        "truncated": outcome.truncated,
        "next_offset_chars": outcome.next_offset_chars,
        "next_from_ms": outcome.next_from_ms,
        "text": outcome.formatted,
    }))
}

fn call_audio(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let target = req_str(args, "target")?;
    let format = match opt_str(args, "format")? {
        Some(raw) => raw
            .parse::<AudioExtractFormat>()
            .map_err(|e| e.to_string())?,
        None => AudioExtractFormat::Wav,
    };
    let mono_16k = opt_bool(args, "mono_16k")?.unwrap_or(false);
    let output = opt_str(args, "output")?.map(Path::new);
    let outcome = ops.extract_audio(target, format, mono_16k, output)?;
    Ok(serde_json::to_value(outcome).map_err(|e| e.to_string())?)
}

fn parse_event_filter_args(args: &Value) -> Result<EventFilter, CallError> {
    let kind = match opt_str(args, "kind")? {
        Some(raw) => Some(events_ipc::parse_event_kind(raw)?),
        None => None,
    };
    let source = opt_str(args, "source")?.map(str::to_owned);
    let job_id = if args.get("job_id").is_some_and(|v| !v.is_null()) {
        Some(parse_job_id_arg(args)?)
    } else {
        None
    };
    let media_id = if args.get("media_id").is_some_and(|v| !v.is_null()) {
        Some(parse_media_id_arg(args)?)
    } else {
        None
    };
    Ok(EventFilter {
        kind,
        source,
        job_id,
        media_id,
    })
}

fn call_events(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let after_seq = opt_i64_non_negative(args, "after_seq")?;
    let filter = parse_event_filter_args(args)?;
    let limit = opt_usize(args, "limit")?.unwrap_or(50).min(MAX_MCP_LIMIT);
    let events = ops
        .events_list(after_seq, &filter, limit)
        .map_err(|e| e.to_string())?;
    Ok(serde_json::to_value(events).map_err(|e| e.to_string())?)
}

fn parse_wait_args(args: &Value) -> Result<(SubscribeRequest, Duration), CallError> {
    let after_seq = opt_i64_non_negative(args, "after_seq")?;
    let boot_epoch = opt_u64_any(args, "boot_epoch")?;
    let filter = parse_event_filter_args(args)?;
    let timeout_sec = opt_u64(args, "timeout_sec")?.unwrap_or(DEFAULT_WAIT_SECS);
    if timeout_sec > MAX_WAIT_SECS {
        return Err(CallError::InvalidParams(format!(
            "parameter 'timeout_sec' must be between 1 and {MAX_WAIT_SECS}"
        )));
    }
    let req = SubscribeRequest {
        after_seq,
        boot_epoch,
        kind: filter.kind,
        source: filter.source,
        job_id: filter.job_id,
        media_id: filter.media_id,
        label: Some("mcp".to_owned()),
    };
    Ok((req, Duration::from_secs(timeout_sec)))
}

fn call_trigger(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let source = req_str(args, "source")?;
    let job_id = if args.get("job_id").is_some_and(|v| !v.is_null()) {
        Some(parse_job_id_arg(args)?)
    } else {
        None
    };
    let media_id = if args.get("media_id").is_some_and(|v| !v.is_null()) {
        Some(parse_media_id_arg(args)?)
    } else {
        None
    };
    let detail = opt_str(args, "detail")?;
    let outcome = ops
        .trigger(source, job_id, media_id, detail)
        .map_err(|e| e.to_string())?;
    Ok(serde_json::to_value(outcome).map_err(|e| e.to_string())?)
}

fn call_hooks(ops: &SpoolOps, args: &Value) -> Result<Value, CallError> {
    let action = req_str(args, "action")?;
    match action {
        "list" => {
            let hooks = ops.hooks_list().map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(hooks).map_err(|e| e.to_string())?)
        }
        "add" => {
            let kind_raw = req_str(args, "event_kind")?;
            let event_kind = events_ipc::parse_event_kind(kind_raw)?;
            let command = req_str(args, "command")?;
            let name = opt_str(args, "name")?;
            let enabled = opt_bool(args, "enabled")?.unwrap_or(true);
            let hook = ops
                .hooks_add(event_kind, command, name, enabled)
                .map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(hook).map_err(|e| e.to_string())?)
        }
        "enable" => {
            let hook_id = parse_hook_id_arg(args)?;
            let hook = ops
                .hooks_set_enabled(hook_id, true)
                .map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(hook).map_err(|e| e.to_string())?)
        }
        "disable" => {
            let hook_id = parse_hook_id_arg(args)?;
            let hook = ops
                .hooks_set_enabled(hook_id, false)
                .map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(hook).map_err(|e| e.to_string())?)
        }
        "rm" => {
            let hook_id = parse_hook_id_arg(args)?;
            ops.hooks_rm(hook_id).map_err(|e| e.to_string())?;
            Ok(json!({ "hook_id": hook_id, "removed": true }))
        }
        "test" => {
            let hook_id = parse_hook_id_arg(args)?;
            let outcome = ops.hooks_test(hook_id).map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(outcome).map_err(|e| e.to_string())?)
        }
        other => Err(format!(
            "invalid hooks action '{other}' (expected list, add, enable, disable, rm, or test)"
        )
        .into()),
    }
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

fn call_frames(ops: &SpoolOps, args: &Value) -> Result<ToolSuccess, CallError> {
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
    let chapters = opt_bool(args, "chapters")?.unwrap_or(false);
    let contact_sheet = opt_bool(args, "contact_sheet")?.unwrap_or(false);
    let inline_images = opt_bool(args, "inline_images")?.unwrap_or(false);
    let max_frames = opt_usize(args, "max_frames")?.unwrap_or(12);
    let width_u64 = opt_u64(args, "width")?.unwrap_or(1280);
    let width = u32::try_from(width_u64).map_err(|_| "width exceeds u32 range".to_owned())?;
    let output_dir = opt_str(args, "output_dir")?.map(Path::new);

    let outcome = ops.frames(
        target,
        every_seconds,
        &timestamps,
        chapters,
        contact_sheet,
        max_frames,
        width,
        output_dir,
    )?;

    let mut extra_blocks = Vec::new();
    if inline_images {
        let mut candidate_paths: Vec<&str> = Vec::new();
        if let Some(ref sheet) = outcome.contact_sheet_path {
            candidate_paths.push(sheet.as_str());
        } else {
            for frame in outcome.frames.iter().take(MAX_INLINE_IMAGES) {
                candidate_paths.push(frame.path.as_str());
            }
        }
        for path_str in candidate_paths {
            if let Ok(bytes) = std::fs::read(path_str)
                && bytes.len() <= MAX_INLINE_IMAGE_BYTES
            {
                extra_blocks.push(json!({
                    "type": "image",
                    "data": encode_base64(&bytes),
                    "mimeType": "image/jpeg",
                }));
            }
        }
    }

    let payload = serde_json::to_value(outcome).map_err(|e| e.to_string())?;
    if extra_blocks.is_empty() {
        Ok(ToolSuccess::Json(payload))
    } else {
        Ok(ToolSuccess::WithBlocks {
            payload,
            extra_blocks,
        })
    }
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
            let media_id = resolve_media_id_arg(ops, args)?;
            let outcome = ops.library_show(media_id)?;
            Ok(serde_json::to_value(outcome).map_err(|e| e.to_string())?)
        }
        "rm" => {
            let media_id = resolve_media_id_arg(ops, args)?;
            let removed = ops.library_rm(media_id)?;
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

fn opt_u64_any(args: &Value, key: &str) -> Result<Option<u64>, CallError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(val) => val.as_u64().map(Some).ok_or_else(|| {
            CallError::InvalidParams(format!("parameter '{key}' must be a non-negative integer"))
        }),
    }
}

fn opt_i64_non_negative(args: &Value, key: &str) -> Result<Option<i64>, CallError> {
    let Some(val) = opt_u64_any(args, key)? else {
        return Ok(None);
    };
    i64::try_from(val)
        .map(Some)
        .map_err(|_| CallError::InvalidParams(format!("parameter '{key}' exceeds i64 range")))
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

fn resolve_media_id_arg(ops: &SpoolOps, args: &Value) -> Result<MediaId, CallError> {
    let raw = req_str(args, "media_id")?;
    Ok(ops.resolve_media_id(raw)?)
}

fn parse_subscription_id_arg(args: &Value) -> Result<SubscriptionId, String> {
    let raw = req_str(args, "subscription_id")?;
    let uuid = Uuid::parse_str(raw).map_err(|_| format!("invalid subscription_id UUID '{raw}'"))?;
    Ok(SubscriptionId(uuid))
}

fn parse_hook_id_arg(args: &Value) -> Result<HookId, String> {
    let raw = req_str(args, "hook_id")?;
    let uuid = Uuid::parse_str(raw).map_err(|_| format!("invalid hook_id UUID '{raw}'"))?;
    Ok(HookId(uuid))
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

fn tool_ok_with_blocks(id: &Value, payload: &Value, extra_blocks: Vec<Value>) -> Value {
    let text = serde_json::to_string(payload).unwrap_or_else(|_| payload.to_string());
    let mut content = Vec::with_capacity(1 + extra_blocks.len());
    content.push(json!({ "type": "text", "text": text }));
    content.extend(extra_blocks);
    jsonrpc_ok(
        id,
        &json!({
            "content": content,
            "isError": false,
        }),
    )
}

fn tool_err(id: &Value, message: &str) -> Value {
    let structured = StructuredError {
        ok: false,
        code: "tool_error".to_owned(),
        error: message.to_owned(),
        hint: None,
        retryable: None,
    };
    tool_err_structured(id, &structured)
}

fn tool_err_structured(id: &Value, err: &StructuredError) -> Value {
    let text = serde_json::to_string(err).unwrap_or_else(|_| err.error.clone());
    jsonrpc_ok(
        id,
        &json!({
            "content": [{ "type": "text", "text": text }],
            "isError": true,
        }),
    )
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
        out.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(TABLE[((n >> 6) & 0x3f) as usize]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLE[(n & 0x3f) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}

fn tool_definitions() -> &'static Value {
    static DEFS: OnceLock<Value> = OnceLock::new();
    DEFS.get_or_init(|| {
        json!([
        {
            "name": "spool_probe",
            "description": "Fetch compact metadata, chapters, resolution/codec summary, and primary subtitle languages for a media URL without downloading it. Set include_formats: true for all raw yt-dlp formats and translated subtitle languages.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "HTTP(S) media URL to probe." },
                    "include_formats": { "type": "boolean", "description": "Return all raw yt-dlp format rows and translated subtitle languages instead of a compact summary (default: false)." },
                    "route": { "type": "string", "description": "Optional proxy URL or named route (via SPOOL_ROUTE_<NAME>)." },
                    "cookies_from_browser": {
                        "type": "string",
                        "description": "Optional browser cookie override: none, brave, chrome, firefox, safari, edge, <browser>:<profile>, or file:<path>. Omit to inherit saved settings."
                    },
                    "cookie_profile": {
                        "type": "string",
                        "description": "Optional browser profile ID or directory name used with cookies_from_browser."
                    },
                    "cookies_file": {
                        "type": "string",
                        "description": "Optional path to a Netscape cookies.txt file. Omit to inherit saved settings."
                    }
                },
                "required": ["url"],
                "additionalProperties": false
            }
        },
        {
            "name": "spool_grab",
            "description": "Queue, download, and persist one or more media URLs to the local Spool library (with inline chapters, optional transcript caching, and URL deduplication).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Single HTTP(S) media URL to download." },
                    "urls": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Multiple HTTP(S) media URLs to download concurrently (mutually exclusive with url)."
                    },
                    "concurrency": { "type": "integer", "minimum": 1, "maximum": 8, "description": "Maximum concurrent downloads when urls is set (default: 3)." },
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
                    "include_transcript": { "type": "boolean", "description": "Also fetch and cache subtitles alongside the downloaded media (default: false)." },
                    "language": { "type": "string", "description": "Preferred subtitle language when include_transcript is true (default: en)." },
                    "force": { "type": "boolean", "description": "Force a fresh download even when the URL is already present in the library (default: false)." },
                    "include_full_probe": { "type": "boolean", "description": "Include full raw yt-dlp formats and subtitle languages in the response (default: false)." },
                    "cookies_from_browser": {
                        "type": "string",
                        "description": "Optional browser cookie override: none, brave, chrome, firefox, safari, edge, <browser>:<profile>, or file:<path>. Omit to inherit saved settings."
                    },
                    "cookie_profile": {
                        "type": "string",
                        "description": "Optional browser profile ID or directory name used with cookies_from_browser."
                    },
                    "cookies_file": {
                        "type": "string",
                        "description": "Optional path to a Netscape cookies.txt file. Omit to inherit saved settings."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "spool_transcript",
            "description": "Load a cleaned transcript from the local store (by media_id UUID, prefix, external video ID, or indexed URL) or fetch subtitles from an HTTP(S) URL. Supports paragraph/chapter grouping, chapter slicing, and pagination cursors.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "MediaId UUID, unique UUID prefix, external platform ID, or HTTP(S) URL." },
                    "language": { "type": "string", "description": "Preferred subtitle language code (default: en)." },
                    "format": {
                        "type": "string",
                        "enum": ["text", "timestamped", "paragraphs", "chapters", "json"],
                        "description": "Output format (default: text). 'paragraphs' groups short captions into ~25s blocks; 'chapters' adds stored chapter headings."
                    },
                    "max_chars": { "type": "integer", "minimum": 1, "description": "Optional maximum character budget (default: 24000)." },
                    "offset_chars": { "type": "integer", "minimum": 0, "description": "Character offset for paginating truncated transcripts (pass next_offset_chars from previous response)." },
                    "after_ms": { "type": "integer", "minimum": 0, "description": "Only include segments starting at or after this millisecond timestamp (pass next_from_ms from previous response)." },
                    "range_from": { "type": "string", "description": "Optional range start timestamp." },
                    "range_to": { "type": "string", "description": "Optional range end timestamp." },
                    "chapter": { "type": "string", "description": "Optional 1-based chapter index or title substring filter (mutually exclusive with range_from/range_to)." },
                    "cookies_from_browser": {
                        "type": "string",
                        "description": "Optional browser cookie override: none, brave, chrome, firefox, safari, edge, <browser>:<profile>, or file:<path>. Omit to inherit saved settings."
                    },
                    "cookie_profile": {
                        "type": "string",
                        "description": "Optional browser profile ID or directory name used with cookies_from_browser."
                    },
                    "cookies_file": {
                        "type": "string",
                        "description": "Optional path to a Netscape cookies.txt file. Omit to inherit saved settings."
                    },
                    "refresh": {
                        "type": "boolean",
                        "description": "Bypass cached transcript and re-fetch subtitles or re-transcribe."
                    },
                    "from_audio": {
                        "type": "boolean",
                        "description": "Transcribe local audio directly using an external transcriber."
                    },
                    "transcriber": {
                        "type": "string",
                        "description": "External transcriber spec (hex, whisperkit, or custom command). Falls back to SPOOL_TRANSCRIBER_CMD."
                    }
                },
                "required": ["target"],
                "additionalProperties": false
            }
        },
        {
            "name": "spool_transcript_ingest",
            "description": "Save an externally generated transcript (JSON, WebVTT, SRT, or plain text) for a saved media item.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "media_id": { "type": "string", "description": "Media UUID, prefix, external video ID, or URL to attach the transcript to." },
                    "content": { "type": "string", "description": "Raw transcript content (JSON, WebVTT, SRT, or plain text)." },
                    "language": { "type": "string", "description": "Language code (default: en)." },
                    "source": { "type": "string", "description": "Optional producer label (e.g. hex, whisper)." }
                },
                "required": ["media_id", "content"],
                "additionalProperties": false
            }
        },
        {
            "name": "spool_audio",
            "description": "Extract an audio track from a saved media item (UUID, prefix, external ID, or URL) or local media file path using ffmpeg.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "MediaId UUID, prefix, external ID, URL, or local media file path." },
                    "format": {
                        "type": "string",
                        "enum": ["wav", "m4a", "mp3", "flac"],
                        "description": "Target audio format (default: wav)."
                    },
                    "mono_16k": { "type": "boolean", "description": "Resample to 16 kHz mono for speech-to-text (default: false)." },
                    "output": { "type": "string", "description": "Optional output audio file path." }
                },
                "required": ["target"],
                "additionalProperties": false
            }
        },
        {
            "name": "spool_clip",
            "description": "Cut a validated timestamp range from a saved media item (UUID, prefix, external ID, or URL) or local file path using ffmpeg.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "MediaId UUID, prefix, external ID, URL, or local media file path." },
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
            "description": "Extract bounded JPEG keyframes with timestamps and chapter labels from a saved media item or local file path using ffmpeg. Optionally stitches a contact sheet or returns inline MCP image blocks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "MediaId UUID, prefix, external ID, URL, or local media file path." },
                    "every_seconds": { "type": "integer", "minimum": 1, "description": "Extract one frame every N seconds." },
                    "timestamps": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Explicit timestamps (SS, MM:SS, or HH:MM:SS)."
                    },
                    "chapters": { "type": "boolean", "description": "Extract one representative frame per stored chapter (mutually exclusive with every_seconds/timestamps)." },
                    "contact_sheet": { "type": "boolean", "description": "Also stitch extracted frames into a single tiled contact-sheet.jpg (default: false)." },
                    "inline_images": { "type": "boolean", "description": "Include bounded base64 JPEG MCP image blocks (contact sheet or up to 4 frames <= 512 KiB each; default: false)." },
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
            "description": "List, FTS5-search (titles, uploaders, external IDs, and transcripts), inspect, or remove saved media items.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "search", "show", "rm"],
                        "description": "Library operation to perform."
                    },
                    "query": { "type": "string", "description": "Search query (required for search)." },
                    "media_id": { "type": "string", "description": "Media UUID, prefix, external video ID, or URL (required for show and rm)." },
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
            "name": "spool_events",
            "description": "Query durable Spool events newest-first or ascending after a sequence cursor.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "after_seq": { "type": "integer", "minimum": 0, "description": "Return events strictly after this sequence number (ascending)." },
                    "kind": {
                        "type": "string",
                        "enum": ["job_queued", "job_state_changed", "media_added", "media_deleted", "transcript_saved", "transcript_missing", "clip_created", "sub_found", "trigger"],
                        "description": "Optional event kind filter."
                    },
                    "source": { "type": "string", "description": "Optional event source filter." },
                    "job_id": { "type": "string", "description": "Optional job UUID filter." },
                    "media_id": { "type": "string", "description": "Optional media UUID filter." },
                    "limit": { "type": "integer", "minimum": 1, "description": "Maximum events to return (default: 50, max: 100)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "spool_wait",
            "description": "Block up to timeout_sec waiting for the next matching durable event. Returns isError: false with timed_out: true on timeout.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "after_seq": { "type": "integer", "minimum": 0, "description": "Resume cursor sequence number." },
                    "boot_epoch": { "type": "integer", "minimum": 0, "description": "Expected store boot epoch to detect store resets." },
                    "kind": {
                        "type": "string",
                        "enum": ["job_queued", "job_state_changed", "media_added", "media_deleted", "transcript_saved", "transcript_missing", "clip_created", "sub_found", "trigger"],
                        "description": "Optional event kind filter."
                    },
                    "source": { "type": "string", "description": "Optional event source filter." },
                    "job_id": { "type": "string", "description": "Optional job UUID filter." },
                    "media_id": { "type": "string", "description": "Optional media UUID filter." },
                    "timeout_sec": { "type": "integer", "minimum": 1, "maximum": 55, "description": "Maximum wait duration in seconds (default: 45, max: 55)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "spool_trigger",
            "description": "Emit a neutral external trigger event into the durable log and notify any listening desktop socket.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": { "type": "string", "description": "Source identifier for the trigger." },
                    "job_id": { "type": "string", "description": "Optional related job UUID." },
                    "media_id": { "type": "string", "description": "Optional related media UUID." },
                    "detail": { "type": "string", "description": "Optional detail text or JSON payload." }
                },
                "required": ["source"],
                "additionalProperties": false
            }
        },
        {
            "name": "spool_hooks",
            "description": "Manage and test shell-free reactive hooks that execute when durable Spool events fire.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "add", "enable", "disable", "rm", "test"],
                        "description": "Hook operation to perform."
                    },
                    "event_kind": {
                        "type": "string",
                        "enum": ["job_queued", "job_state_changed", "media_added", "media_deleted", "transcript_saved", "transcript_missing", "clip_created", "sub_found", "trigger"],
                        "description": "Event kind to match (required when action is add)."
                    },
                    "command": {
                        "type": "string",
                        "description": "Shell-free command argv template (required when action is add)."
                    },
                    "name": { "type": "string", "description": "Optional display name for add." },
                    "enabled": { "type": "boolean", "description": "Whether the hook starts enabled on add (default: true)." },
                    "hook_id": { "type": "string", "description": "Hook UUID (required for enable, disable, rm, and test)." }
                },
                "required": ["action"],
                "additionalProperties": false
            }
        },
        {
            "name": "spool_doctor",
            "description": "Check yt-dlp, bun, deno, node, ffmpeg, ffprobe, and browser/file cookie health; pass update: true to install or update managed yt-dlp nightly.",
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
        BrowserCookies, JobId, JobRecord, JobState, MediaId, MediaRecord, Preset, ToolKind,
        TranscriptRecord, TranscriptSegment,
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
        assert_eq!(names.len(), 15);
        assert_eq!(
            names,
            vec![
                "spool_probe",
                "spool_grab",
                "spool_transcript",
                "spool_transcript_ingest",
                "spool_audio",
                "spool_clip",
                "spool_frames",
                "spool_queue",
                "spool_library",
                "spool_subs",
                "spool_events",
                "spool_wait",
                "spool_trigger",
                "spool_hooks",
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
                external_id: Some("vid42".to_owned()),
                title: "Rust Async Deep Dive".to_owned(),
                uploader: Some("Spool Channel".to_owned()),
                duration_seconds: Some(600),
                file_path: "/tmp/rust.mp4".to_owned(),
                codec: Some("h264".to_owned()),
                size_bytes: 1024,
                thumbnail_path: None,
                chapters: Vec::new(),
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
        assert_eq!(body["cookies"]["source"]["kind"], "none");

        let stored = ops.store.list_tool_statuses().unwrap();
        assert_eq!(stored.len(), 2);
    }

    #[test]
    fn mcp_parse_cookie_override_cases() {
        assert_eq!(parse_cookie_override(&json!({})).unwrap(), None);
        assert_eq!(
            parse_cookie_override(&json!({ "cookies_from_browser": "none" })).unwrap(),
            Some(CookieSource::None)
        );
        assert_eq!(
            parse_cookie_override(&json!({ "cookies_from_browser": "brave:Profile 1" })).unwrap(),
            Some(CookieSource::Browser {
                browser: BrowserCookies::Brave,
                profile: Some("Profile 1".to_owned()),
            })
        );
        assert_eq!(
            parse_cookie_override(&json!({
                "cookies_from_browser": "chrome",
                "cookie_profile": "Default"
            }))
            .unwrap(),
            Some(CookieSource::Browser {
                browser: BrowserCookies::Chrome,
                profile: Some("Default".to_owned()),
            })
        );
        assert_eq!(
            parse_cookie_override(&json!({ "cookies_file": "/tmp/cookies.txt" })).unwrap(),
            Some(CookieSource::File {
                path: "/tmp/cookies.txt".to_owned()
            })
        );
        assert!(parse_cookie_override(&json!({ "cookie_profile": "Default" })).is_err());
        assert!(
            parse_cookie_override(&json!({
                "cookies_from_browser": "brave:Default",
                "cookie_profile": "Other"
            }))
            .is_err()
        );
        assert!(
            parse_cookie_override(&json!({
                "cookies_from_browser": "brave",
                "cookies_file": "/tmp/cookies.txt"
            }))
            .is_err()
        );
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
        let hooks = tools.iter().find(|t| t["name"] == "spool_hooks").unwrap();
        assert!(probe["inputSchema"]["properties"].get("route").is_some());
        assert!(grab["inputSchema"]["properties"].get("route").is_some());
        assert!(
            subs["inputSchema"]["properties"]["preset"]["enum"]
                .as_array()
                .unwrap()
                .contains(&json!("clip"))
        );
        assert_eq!(
            hooks["inputSchema"]["properties"]["action"]["enum"],
            json!(["list", "add", "enable", "disable", "rm", "test"])
        );
        assert_eq!(hooks["inputSchema"]["required"], json!(["action"]));
        assert_eq!(hooks["inputSchema"]["additionalProperties"], json!(false));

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
                external_id: None,
                title: "Long Video".to_owned(),
                uploader: None,
                duration_seconds: Some(1_000),
                file_path: "/tmp/long.mp4".to_owned(),
                codec: None,
                size_bytes: 100,
                thumbnail_path: None,
                chapters: Vec::new(),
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

    #[test]
    fn mcp_events_trigger_wait_and_transcript_ingest() {
        let ops = make_test_ops();
        let media_id = MediaId::new();
        ops.store
            .insert_media(&MediaRecord {
                id: media_id,
                url: "https://example.com/watch?v=ingest".to_owned(),
                external_id: None,
                title: "Ingest MCP Video".to_owned(),
                uploader: None,
                duration_seconds: Some(60),
                file_path: "/tmp/ingest.mp4".to_owned(),
                codec: None,
                size_bytes: 512,
                thumbnail_path: None,
                chapters: Vec::new(),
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
                        "name": "spool_transcript_ingest",
                        "arguments": {
                            "media_id": media_id.to_string(),
                            "content": "{\"text\":\"MCP transcript ingest works cleanly.\"}",
                            "language": "en",
                            "source": "hex"
                        }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_trigger",
                        "arguments": {
                            "source": "ext-hook",
                            "media_id": media_id.to_string(),
                            "detail": "ping"
                        }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_events",
                        "arguments": { "after_seq": 0, "limit": 10 }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_wait",
                        "arguments": { "after_seq": 0, "kind": "trigger", "timeout_sec": 1 }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_wait",
                        "arguments": { "after_seq": 999, "timeout_sec": 1 }
                    }
                }),
            ],
        );

        assert_eq!(responses.len(), 5);
        assert_eq!(responses[0]["result"]["isError"], false);
        assert_eq!(responses[1]["result"]["isError"], false);
        assert_eq!(responses[2]["result"]["isError"], false);
        assert_eq!(responses[3]["result"]["isError"], false);
        assert_eq!(responses[4]["result"]["isError"], false);

        let events: Value = serde_json::from_str(
            responses[2]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert!(events.as_array().unwrap().len() >= 3);

        let caught: Value = serde_json::from_str(
            responses[3]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(caught["timed_out"], false);
        assert_eq!(caught["event"]["kind"], "trigger");
        assert_eq!(caught["event"]["source"], "ext-hook");

        let timed_out: Value = serde_json::from_str(
            responses[4]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(timed_out["timed_out"], true);
        assert!(timed_out["event"].is_null());
    }

    #[test]
    fn mcp_ping_responds_while_spool_wait_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SpoolPaths::resolve(
            Some(&dir.path().join("data")),
            Some(&dir.path().join("lib")),
        );
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let store = SpoolStore::open(&paths.db_path).unwrap();
        let doctor =
            ToolDoctor::with_search_dirs(vec![ToolKind::YtDlp, ToolKind::Ffmpeg], Vec::new());
        let ops = SpoolOps::new(store, doctor, paths.clone(), Some("concurrent".to_owned()));

        let input = format!(
            "{}\n{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": 100,
                "method": "tools/call",
                "params": {
                    "name": "spool_wait",
                    "arguments": { "after_seq": 0, "kind": "trigger", "timeout_sec": 3 }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 101,
                "method": "ping"
            })
        );

        let mut out = Vec::new();
        std::thread::scope(|scope| {
            let db_path = paths.db_path.clone();
            let writer = scope.spawn(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "test pauses briefly so spool_wait is active before emitting trigger"
                )]
                std::thread::sleep(Duration::from_millis(120));
                let conn = SpoolStore::open(&db_path).unwrap();
                conn.record_event(
                    spool_protocol::EventKind::Trigger,
                    None,
                    None,
                    None,
                    Some("wake"),
                    None,
                    Some("go"),
                    crate::ops::now_ms(),
                )
                .unwrap();
            });
            serve_stdio(&ops, Cursor::new(input.as_bytes()), &mut out).unwrap();
            writer.join().unwrap();
        });

        let text = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        // ping (id 101) completes BEFORE spool_wait (id 100) wakes up on the trigger event!
        assert_eq!(lines[0]["id"], 101);
        assert_eq!(lines[0]["result"], json!({}));
        assert_eq!(lines[1]["id"], 100);
        let wait_body: Value =
            serde_json::from_str(lines[1]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(wait_body["timed_out"], false);
        assert_eq!(wait_body["event"]["source"], "wake");
    }

    #[test]
    fn mcp_hooks_add_list_toggle_and_rm() {
        let ops = make_test_ops();

        let bad_add = run_rpc(
            &ops,
            &[
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_hooks",
                        "arguments": { "action": "add", "event_kind": "trigger" }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_hooks",
                        "arguments": {
                            "action": "add",
                            "event_kind": "trigger",
                            "command": "echo ok; id"
                        }
                    }
                }),
            ],
        );
        assert_eq!(bad_add[0]["result"]["isError"], true);
        assert_eq!(bad_add[1]["result"]["isError"], true);

        let added = run_rpc(
            &ops,
            &[json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "spool_hooks",
                    "arguments": {
                        "action": "add",
                        "event_kind": "media_added",
                        "command": "/usr/bin/true {media_id}",
                        "name": "MCP Hook"
                    }
                }
            })],
        );
        assert_eq!(added[0]["result"]["isError"], false);
        let hook_val: Value =
            serde_json::from_str(added[0]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let hook_id = hook_val["id"].as_str().unwrap().to_owned();
        assert_eq!(hook_val["name"], "MCP Hook");
        assert_eq!(hook_val["event_kind"], "media_added");
        assert_eq!(hook_val["enabled"], true);

        let cycle = run_rpc(
            &ops,
            &[
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_hooks",
                        "arguments": { "action": "list" }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_hooks",
                        "arguments": { "action": "disable", "hook_id": hook_id }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 6,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_hooks",
                        "arguments": { "action": "enable", "hook_id": hook_id }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 7,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_hooks",
                        "arguments": { "action": "rm", "hook_id": hook_id }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 8,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_hooks",
                        "arguments": { "action": "list" }
                    }
                }),
            ],
        );

        let list_before: Value =
            serde_json::from_str(cycle[0]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(list_before.as_array().unwrap().len(), 1);

        let disabled: Value =
            serde_json::from_str(cycle[1]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(disabled["enabled"], false);

        let enabled: Value =
            serde_json::from_str(cycle[2]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(enabled["enabled"], true);

        let removed: Value =
            serde_json::from_str(cycle[3]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(removed["removed"], true);

        let list_after: Value =
            serde_json::from_str(cycle[4]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(list_after.as_array().unwrap().len(), 0);
    }

    #[test]
    fn mcp_structured_errors_title_search_pagination_and_doctor_schema() {
        let ops = make_test_ops();
        let media_id = MediaId::new();
        ops.store
            .insert_media(&MediaRecord {
                id: media_id,
                url: "https://example.com/watch?v=u9KNtnCZDMI".to_owned(),
                external_id: Some("u9KNtnCZDMI".to_owned()),
                title: "Learning From Failure".to_owned(),
                uploader: Some("Media Molecule".to_owned()),
                duration_seconds: Some(1_846),
                file_path: "/tmp/dreams.webm".to_owned(),
                codec: Some("av1".to_owned()),
                size_bytes: 1_024,
                thumbnail_path: None,
                chapters: Vec::new(),
                created_at_ms: 1_700_000_000_000,
            })
            .unwrap();

        // Title search matches even before any transcript exists, and flexible external_id works in show.
        let responses = run_rpc(
            &ops,
            &[
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_library",
                        "arguments": { "action": "search", "query": "Learning From Failure" }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_library",
                        "arguments": { "action": "show", "media_id": "u9KNtnCZDMI" }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "spool_probe",
                        "arguments": { "url": "https://example.com/watch?v=missing-tool" }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/list"
                }),
            ],
        );

        let hits: Value = serde_json::from_str(
            responses[0]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(hits.as_array().unwrap().len(), 1);
        assert_eq!(hits[0]["media_id"], media_id.to_string());

        let shown: Value = serde_json::from_str(
            responses[1]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(shown["media"]["id"], media_id.to_string());

        // Missing yt-dlp returns structured JSON error with remediation hint.
        assert_eq!(responses[2]["result"]["isError"], true);
        let probe_err: Value = serde_json::from_str(
            responses[2]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(probe_err["ok"], false);
        assert_eq!(probe_err["code"], "tool_unavailable");
        assert!(
            probe_err["hint"]
                .as_str()
                .is_some_and(|h| h.contains("spool doctor --update"))
        );

        // spool_doctor description mentions bun and cookie health.
        let tools = responses[3]["result"]["tools"].as_array().unwrap();
        let doctor_tool = tools.iter().find(|t| t["name"] == "spool_doctor").unwrap();
        let desc = doctor_tool["description"].as_str().unwrap();
        assert!(desc.contains("bun"));
        assert!(desc.contains("cookie"));
    }
}
