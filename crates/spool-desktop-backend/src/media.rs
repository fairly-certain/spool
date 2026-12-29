//! Transcript fetching, local audio transcription, clip creation, and subscription polling.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

use spool_core::{
    clean_subtitles, cookie_domain_for_url, parse_timestamp_seconds, parse_transcript_text,
    validate_clip_range, validate_media_url,
};
use spool_engine::{
    AudioExtractFormat, EngineError, ToolDoctor, clip_media, extract_audio,
    fetch_subtitles_with_cookie_source, list_playlist_entries_with_cookie_source,
    run_external_transcriber,
};
use spool_protocol::{
    ClipId, ClipRecord, CookiePolicy, CookieSource, EventKind, JobId, JobRecord, JobState, MediaId,
    MediaRecord, ToolKind, TranscriptRecord, TranscriptSegment,
};
use spool_store::SpoolStore;

use crate::cookies::{
    load_cookie_auth_domains, remember_cookie_auth_domain, should_send_cookies_first,
};
use crate::coordinator::emit_subscriptions;
use crate::downloads::{
    CancelMap, DownloadWork, SharedFfmpegPath, SharedJsRuntime, SharedYtDlpPath, StopModeMap,
    WorkerWork, cleanup_cancel_state, get_or_resolve_js_runtime, get_or_resolve_yt_dlp,
    register_cancel_state,
};
use crate::hooks::{HookQueueTx, broadcast_and_dispatch};
use crate::ipc::{EventPushHub, JsonCursor, encode_transcript_missing_detail};
use crate::{
    BackendCommand, BackendEvent, LocalTranscriber, SharedLog, SharedTranscriber, SharedWaker,
    SpoolPaths, emit, log_line, now_ms, report_store_err, send_coord,
};

const DEFAULT_CLIP_TIMEOUT: Duration = Duration::from_mins(10);
const DEFAULT_TRANSCRIBE_TIMEOUT: Duration = Duration::from_mins(10);
const DEFAULT_SUBSCRIPTION_POLL_LIMIT: usize = 25;
const MAX_SUBSCRIPTION_POLL_WORKERS: usize = 4;

fn parse_transcriber_output(raw: &str) -> (String, Vec<TranscriptSegment>) {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        let mut cursor = JsonCursor::new(trimmed);
        if let Some(text) = cursor.parse_text_field() {
            return parse_transcript_text(&text);
        }
    }
    parse_transcript_text(raw)
}

#[expect(
    clippy::too_many_arguments,
    reason = "local transcription passes media, language, engine, paths, doctor, ffmpeg cache, logger, and shutdown flag"
)]
fn transcribe_local_audio(
    media: &MediaRecord,
    language: &str,
    transcriber: LocalTranscriber,
    paths: &SpoolPaths,
    doctor: &ToolDoctor,
    ffmpeg_cache: &SharedFfmpegPath,
    log: &SharedLog,
    shutdown: &AtomicBool,
) -> Result<(String, Vec<TranscriptSegment>), String> {
    let Some(spec) = transcriber.spec() else {
        return Err("No local transcriber is enabled.".to_owned());
    };
    let input_path = Path::new(&media.file_path);
    if !input_path.is_file() {
        return Err("Media file is missing on disk.".to_owned());
    }

    let raw = if spec == "hex" {
        run_external_transcriber(
            spec,
            input_path,
            Some(language),
            DEFAULT_TRANSCRIBE_TIMEOUT,
            Some(shutdown),
        )
        .map_err(|err| err.to_string())?
    } else {
        let Some(ffmpeg) = ffmpeg_cache
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .or_else(|| doctor.resolve_binary(ToolKind::Ffmpeg))
        else {
            return Err("ffmpeg is required for WhisperKit audio extraction.".to_owned());
        };
        let work_dir = paths
            .data_dir
            .join("tmp-audio")
            .join(format!("{}-{}", media.id, now_ms()));
        let wav_path = work_dir.join("audio-16k.wav");
        let extracted = extract_audio(
            &ffmpeg,
            input_path,
            &wav_path,
            AudioExtractFormat::Wav,
            true,
            DEFAULT_TRANSCRIBE_TIMEOUT,
            Some(shutdown),
        )
        .map_err(|err| err.to_string());
        let res = extracted.and_then(|path| {
            run_external_transcriber(
                spec,
                &path,
                Some(language),
                DEFAULT_TRANSCRIBE_TIMEOUT,
                Some(shutdown),
            )
            .map_err(|err| err.to_string())
        });
        if let Err(err) = std::fs::remove_dir_all(&work_dir)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            log_line(
                log,
                format_args!(
                    "spool-desktop: failed to clean audio temp dir '{}': {err}",
                    work_dir.display()
                ),
            );
        }
        res?
    };

    let (plain_text, segments) = parse_transcriber_output(&raw);
    if plain_text.trim().is_empty() || segments.is_empty() {
        return Err("Local transcriber produced an empty transcript.".to_owned());
    }
    Ok((plain_text, segments))
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker transcript handler passes shared store, tool doctor, paths, coordinator sender, hook queue, channels, push hub, logger, cached tool paths, transcriber, and shutdown flag"
)]
pub(crate) fn handle_fetch_transcript<Img>(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    paths: &SpoolPaths,
    media_id: MediaId,
    language: &str,
    cookie_source: &CookieSource,
    cookie_policy: CookiePolicy,
    from_audio: bool,
    coord_tx: &Sender<BackendCommand>,
    hook_tx: &HookQueueTx,
    evt_tx: &Sender<BackendEvent<Img>>,
    push_hub: &EventPushHub,
    waker: &SharedWaker,
    log: &SharedLog,
    yt_dlp_cache: &SharedYtDlpPath,
    ffmpeg_cache: &SharedFfmpegPath,
    js_runtime_cache: &SharedJsRuntime,
    transcriber_cache: &SharedTranscriber,
    shutdown: &AtomicBool,
) {
    let media = match store.get_media(media_id) {
        Ok(Some(item)) => item,
        Ok(None) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error("Media item was not found.".to_owned()),
            );
            return;
        }
        Err(err) => {
            report_store_err(evt_tx, waker, log, "Could not load media item", &err);
            return;
        }
    };

    let transcriber = transcriber_cache
        .read()
        .ok()
        .map_or(LocalTranscriber::Off, |g| *g);

    if from_audio {
        if transcriber == LocalTranscriber::Off {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error("Enable a local transcriber in Tools first.".to_owned()),
            );
            return;
        }
        let (plain_text, segments) = match transcribe_local_audio(
            &media,
            language,
            transcriber,
            paths,
            doctor,
            ffmpeg_cache,
            log,
            shutdown,
        ) {
            Ok(res) => res,
            Err(err) => {
                if shutdown.load(Ordering::Acquire) {
                    return;
                }
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::Error(format!("Local transcription failed: {err}")),
                );
                return;
            }
        };
        let record = TranscriptRecord {
            media_id,
            language: language.to_owned(),
            plain_text,
            segments,
            created_at_ms: now_ms(),
        };
        if let Err(err) = store.upsert_transcript(&record) {
            report_store_err(evt_tx, waker, log, "Failed to save transcript", &err);
            return;
        }
        broadcast_and_dispatch(push_hub, hook_tx, store, log);
        send_coord(
            coord_tx,
            shutdown,
            BackendCommand::MediaUpdated(media_id),
            log,
        );
        emit(
            evt_tx,
            waker,
            BackendEvent::Notice("Transcript created from local audio.".to_owned()),
        );
        return;
    }

    let url = match validate_media_url(&media.url) {
        Ok(url) => url,
        Err(err) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Invalid media URL: {err}")),
            );
            return;
        }
    };

    let Some(yt_dlp) = get_or_resolve_yt_dlp(yt_dlp_cache, doctor) else {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(
                "yt-dlp is not installed. Open Tools to update or install it.".to_owned(),
            ),
        );
        return;
    };
    let js_runtime = get_or_resolve_js_runtime(js_runtime_cache, doctor);

    let work_dir = paths
        .data_dir
        .join("tmp-subs")
        .join(format!("{media_id}-{}", now_ms()));
    if let Err(err) = std::fs::create_dir_all(&work_dir) {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(format!("Failed to create subtitle work directory: {err}")),
        );
        return;
    }

    let try_with_cookies =
        should_send_cookies_first(store, cookie_source, cookie_policy, url.as_str(), log);
    let initial_source = if try_with_cookies {
        cookie_source
    } else {
        &CookieSource::None
    };
    let mut result = fetch_subtitles_with_cookie_source(
        &yt_dlp,
        &url,
        language,
        &work_dir,
        js_runtime
            .as_ref()
            .map(|(tool, path)| (*tool, path.as_path())),
        initial_source,
        Some(shutdown),
    );
    if !try_with_cookies
        && cookie_source.is_configured()
        && !shutdown.load(Ordering::Acquire)
        && matches!(result, Err(EngineError::AuthRequired { .. }))
    {
        emit(
            evt_tx,
            waker,
            BackendEvent::Notice("Authentication required; retrying with cookies...".to_owned()),
        );
        result = fetch_subtitles_with_cookie_source(
            &yt_dlp,
            &url,
            language,
            &work_dir,
            js_runtime
                .as_ref()
                .map(|(tool, path)| (*tool, path.as_path())),
            cookie_source,
            Some(shutdown),
        );
        if result.is_ok() {
            remember_cookie_auth_domain(store, url.as_str(), log);
        }
    }
    if let Err(err) = std::fs::remove_dir_all(&work_dir) {
        log_line(
            log,
            format_args!(
                "spool-desktop: failed to clean subtitle temp dir '{}': {err}",
                work_dir.display()
            ),
        );
    }

    let mut caption_missing_reason: Option<String> = None;
    let mut fetched_lang = language.to_owned();
    let mut segments = Vec::new();
    let mut plain_text = String::new();

    match result {
        Ok(fetched) => {
            let (segs, text) = clean_subtitles(&fetched.raw);
            if segs.is_empty() && text.trim().is_empty() {
                caption_missing_reason = Some("no subtitles available".to_owned());
            } else {
                fetched_lang = fetched.language;
                segments = segs;
                plain_text = text;
            }
        }
        Err(EngineError::Cancelled { .. }) if shutdown.load(Ordering::Acquire) => return,
        Err(err) => {
            caption_missing_reason = Some(err.to_string());
        }
    }

    let used_local_fallback = if let Some(reason) = caption_missing_reason {
        let detail =
            encode_transcript_missing_detail(&media.file_path, url.as_str(), language, &reason);
        if let Err(event_err) = store.record_event(
            EventKind::TranscriptMissing,
            None,
            Some(media_id),
            None,
            Some("desktop"),
            None,
            Some(&detail),
            now_ms(),
        ) {
            log_line(
                log,
                format_args!(
                    "spool-desktop: failed to record transcript_missing event: {event_err}"
                ),
            );
        } else {
            broadcast_and_dispatch(push_hub, hook_tx, store, log);
        }

        if transcriber != LocalTranscriber::Off && Path::new(&media.file_path).is_file() {
            match transcribe_local_audio(
                &media,
                language,
                transcriber,
                paths,
                doctor,
                ffmpeg_cache,
                log,
                shutdown,
            ) {
                Ok((local_text, local_segs)) => {
                    plain_text = local_text;
                    segments = local_segs;
                    true
                }
                Err(tr_err) => {
                    if shutdown.load(Ordering::Acquire) {
                        return;
                    }
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error(format!(
                            "Transcript fetch failed ({reason}); local transcription failed: {tr_err}"
                        )),
                    );
                    return;
                }
            }
        } else {
            let msg = if reason == "no subtitles available" {
                "No subtitles available for this item.".to_owned()
            } else {
                format!("Transcript fetch failed: {reason}")
            };
            emit(evt_tx, waker, BackendEvent::Error(msg));
            return;
        }
    } else {
        false
    };

    let record = TranscriptRecord {
        media_id,
        language: fetched_lang,
        plain_text,
        segments,
        created_at_ms: now_ms(),
    };
    if let Err(err) = store.upsert_transcript(&record) {
        report_store_err(evt_tx, waker, log, "Failed to save transcript", &err);
        return;
    }

    broadcast_and_dispatch(push_hub, hook_tx, store, log);
    send_coord(
        coord_tx,
        shutdown,
        BackendCommand::MediaUpdated(media_id),
        log,
    );
    let notice = if used_local_fallback {
        "Captions unavailable — transcribed locally."
    } else {
        "Transcript fetched and indexed."
    };
    emit(evt_tx, waker, BackendEvent::Notice(notice.to_owned()));
}

pub(crate) fn build_clip_output_path(
    library_dir: &Path,
    input_path: &Path,
    start_sec: u64,
    end_sec: u64,
) -> PathBuf {
    let stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("clip");
    let ext = input_path
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("mp4");
    library_dir.join(format!("{stem}-clip-{start_sec}-{end_sec}.{ext}"))
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker clip handler passes shared store, tool doctor, paths, coordinator sender, channels, push hub, logger, cached ffmpeg path, and shutdown flag"
)]
pub(crate) fn handle_create_clip<Img>(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    paths: &SpoolPaths,
    media_id: MediaId,
    from: &str,
    to: &str,
    coord_tx: &Sender<BackendCommand>,
    hook_tx: &HookQueueTx,
    evt_tx: &Sender<BackendEvent<Img>>,
    push_hub: &EventPushHub,
    waker: &SharedWaker,
    log: &SharedLog,
    ffmpeg_cache: &SharedFfmpegPath,
    shutdown: &AtomicBool,
) {
    let media = match store.get_media(media_id) {
        Ok(Some(item)) => item,
        Ok(None) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error("Media item was not found.".to_owned()),
            );
            return;
        }
        Err(err) => {
            report_store_err(evt_tx, waker, log, "Could not load media item", &err);
            return;
        }
    };

    let start_sec = match parse_timestamp_seconds(from) {
        Ok(s) => s,
        Err(err) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Invalid start timestamp: {err}")),
            );
            return;
        }
    };
    let end_sec = match parse_timestamp_seconds(to) {
        Ok(s) => s,
        Err(err) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Invalid end timestamp: {err}")),
            );
            return;
        }
    };
    if let Err(err) = validate_clip_range(start_sec, end_sec, media.duration_seconds) {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(format!("Invalid clip range: {err}")),
        );
        return;
    }

    let Some(ffmpeg) = ffmpeg_cache
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .or_else(|| doctor.resolve_binary(ToolKind::Ffmpeg))
    else {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(
                "ffmpeg is not installed. Open Tools to check its status.".to_owned(),
            ),
        );
        return;
    };

    let input_path = Path::new(&media.file_path);
    let output_path = build_clip_output_path(&paths.library_dir, input_path, start_sec, end_sec);
    if let Err(err) = clip_media(
        &ffmpeg,
        input_path,
        &output_path,
        start_sec,
        end_sec,
        DEFAULT_CLIP_TIMEOUT,
        Some(shutdown),
    ) {
        if matches!(err, EngineError::Cancelled { .. }) && shutdown.load(Ordering::Acquire) {
            return;
        }
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(format!("Failed to create clip: {err}")),
        );
        return;
    }

    let clip = ClipRecord {
        id: ClipId::new(),
        media_id,
        start_seconds: start_sec,
        end_seconds: end_sec,
        file_path: output_path.display().to_string(),
        created_at_ms: now_ms(),
    };
    if let Err(err) = store.insert_clip(&clip) {
        report_store_err(
            evt_tx,
            waker,
            log,
            "Clip saved, but failed to index in library",
            &err,
        );
        return;
    }

    broadcast_and_dispatch(push_hub, hook_tx, store, log);
    send_coord(
        coord_tx,
        shutdown,
        BackendCommand::MediaUpdated(media_id),
        log,
    );
    emit(
        evt_tx,
        waker,
        BackendEvent::Notice("Clip saved.".to_owned()),
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker subscription poll handler passes shared store, doctor, queues, hook queue, cancel maps, push hub, cached yt-dlp path, channels, logger, and shutdown flag"
)]
pub(crate) fn handle_poll_subscriptions<Img>(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    dl_tx: &Sender<WorkerWork>,
    coord_tx: &Sender<BackendCommand>,
    hook_tx: &HookQueueTx,
    grab: bool,
    cookie_source: &CookieSource,
    cookie_policy: CookiePolicy,
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    push_hub: &EventPushHub,
    yt_dlp_cache: &SharedYtDlpPath,
    evt_tx: &Sender<BackendEvent<Img>>,
    waker: &SharedWaker,
    log: &SharedLog,
    shutdown: &AtomicBool,
) {
    let subs = match store.list_subscriptions() {
        Ok(subs) => subs,
        Err(err) => {
            report_store_err(evt_tx, waker, log, "Failed to load subscriptions", &err);
            return;
        }
    };
    if subs.is_empty() {
        emit(
            evt_tx,
            waker,
            BackendEvent::Notice("No subscriptions to poll.".to_owned()),
        );
        return;
    }
    let Some(yt_dlp) = get_or_resolve_yt_dlp(yt_dlp_cache, doctor) else {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(
                "yt-dlp is not installed. Open Tools to update or install it.".to_owned(),
            ),
        );
        return;
    };

    let mut valid_subs = Vec::with_capacity(subs.len());
    let mut failed_subs = 0usize;
    let mut last_error: Option<String> = None;

    for sub in subs {
        match validate_media_url(&sub.url) {
            Ok(url) => valid_subs.push((sub, url)),
            Err(err) => {
                failed_subs += 1;
                last_error = Some(format!("Invalid subscription URL '{}': {err}", sub.url));
            }
        }
    }

    let worker_count = valid_subs.len().min(MAX_SUBSCRIPTION_POLL_WORKERS);
    let next_idx = AtomicUsize::new(0);
    let fetched_results = std::sync::Mutex::new(Vec::with_capacity(valid_subs.len()));
    let cookies = cookie_source.browser();
    let saved_auth_domains = load_cookie_auth_domains(store, log);
    let remembered_domains = std::sync::Mutex::new(Vec::new());

    if worker_count > 0 {
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    while !shutdown.load(Ordering::Acquire) {
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        let Some((sub, url)) = valid_subs.get(idx) else {
                            break;
                        };
                        let domain_needs_auth = cookie_domain_for_url(url)
                            .is_some_and(|d| saved_auth_domains.iter().any(|saved| saved == &d));
                        let try_with_cookies = cookie_source.is_configured()
                            && (cookie_policy == CookiePolicy::Always || domain_needs_auth);
                        let initial_source = if try_with_cookies {
                            cookie_source
                        } else {
                            &CookieSource::None
                        };
                        let mut res = list_playlist_entries_with_cookie_source(
                            &yt_dlp,
                            url,
                            DEFAULT_SUBSCRIPTION_POLL_LIMIT,
                            None,
                            initial_source,
                            Some(shutdown),
                        );
                        if !try_with_cookies
                            && cookie_source.is_configured()
                            && !shutdown.load(Ordering::Acquire)
                            && matches!(res, Err(EngineError::AuthRequired { .. }))
                        {
                            res = list_playlist_entries_with_cookie_source(
                                &yt_dlp,
                                url,
                                DEFAULT_SUBSCRIPTION_POLL_LIMIT,
                                None,
                                cookie_source,
                                Some(shutdown),
                            );
                            if res.is_ok()
                                && let Ok(mut guard) = remembered_domains.lock()
                            {
                                guard.push(url.clone());
                            }
                        }
                        if let Ok(mut guard) = fetched_results.lock() {
                            guard.push((sub, res));
                        }
                    }
                });
            }
        });
    }

    for url in remembered_domains
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        remember_cookie_auth_domain(store, url.as_str(), log);
    }

    if shutdown.load(Ordering::Acquire) {
        return;
    }

    let mut new_count = 0usize;
    let mut queued_count = 0usize;

    let results = fetched_results
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    for (sub, res) in results {
        let entries = match res {
            Ok(entries) => entries,
            Err(EngineError::Cancelled { .. }) if shutdown.load(Ordering::Acquire) => return,
            Err(err) => {
                failed_subs += 1;
                last_error = Some(format!("Failed to poll '{}': {err}", sub.url));
                continue;
            }
        };
        for entry in entries {
            match store.has_media_url(&entry.url) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    log_line(
                        log,
                        format_args!(
                            "spool-desktop: failed to check media URL '{}': {err}",
                            entry.url
                        ),
                    );
                    continue;
                }
            }
            new_count += 1;
            if let Err(event_err) = store.record_event(
                EventKind::SubFound,
                None,
                None,
                None,
                Some("desktop"),
                None,
                Some(entry.url.as_str()),
                now_ms(),
            ) {
                log_line(
                    log,
                    format_args!("spool-desktop: failed to record sub_found event: {event_err}"),
                );
            }
            if !grab {
                continue;
            }
            if shutdown.load(Ordering::Acquire) {
                return;
            }
            let Ok(entry_url) = validate_media_url(&entry.url) else {
                continue;
            };
            let now = now_ms();
            let job_id = JobId::new();
            let title = (!entry.title.trim().is_empty()).then(|| entry.title.trim().to_owned());
            let job = JobRecord {
                id: job_id,
                url: entry_url.as_str().to_owned(),
                preset: sub.preset,
                quality: None,
                output_format: None,
                cookies,
                state: JobState::Queued,
                source_agent: None,
                media_id: None,
                output_path: None,
                error: None,
                title,
                uploader: None,
                duration_seconds: None,
                thumbnail_path: None,
                created_at_ms: now,
                updated_at_ms: now,
            };
            match store.insert_job(&job) {
                Ok(()) => {
                    register_cancel_state(cancel_flags, stop_modes, job_id);
                    if let Err(err) = dl_tx.send(WorkerWork::Download(DownloadWork {
                        job_id,
                        url: entry_url.as_str().to_owned(),
                        preset: sub.preset,
                        quality: None,
                        output_format: None,
                        cookies,
                        cookie_source: cookie_source.clone(),
                        cookie_policy,
                    })) {
                        cleanup_cancel_state(cancel_flags, stop_modes, job_id);
                        log_line(
                            log,
                            format_args!(
                                "spool-desktop: failed to dispatch subscription job: {err}"
                            ),
                        );
                    } else {
                        queued_count += 1;
                    }
                }
                Err(err) => {
                    log_line(
                        log,
                        format_args!("spool-desktop: failed to insert subscription job: {err}"),
                    );
                }
            }
        }
        if let Err(err) = store.mark_subscription_checked(sub.id, now_ms()) {
            log_line(
                log,
                format_args!(
                    "spool-desktop: failed to mark subscription {} checked: {err}",
                    sub.id
                ),
            );
        }
    }

    if new_count > 0 || queued_count > 0 {
        broadcast_and_dispatch(push_hub, hook_tx, store, log);
    }
    if queued_count > 0 {
        send_coord(coord_tx, shutdown, BackendCommand::ReloadInternal, log);
    } else {
        emit_subscriptions(store, evt_tx, waker, log);
    }

    if failed_subs > 0 && new_count == 0 {
        let msg = last_error.unwrap_or_else(|| "Failed to poll subscriptions.".to_owned());
        emit(evt_tx, waker, BackendEvent::Error(msg));
    } else if grab {
        let noun = if queued_count == 1 { "item" } else { "items" };
        emit(
            evt_tx,
            waker,
            BackendEvent::Notice(format!(
                "Poll complete: {new_count} new, queued {queued_count} {noun}."
            )),
        );
    } else {
        let noun = if new_count == 1 { "item" } else { "items" };
        emit(
            evt_tx,
            waker,
            BackendEvent::Notice(format!("Poll complete: {new_count} new {noun}.")),
        );
    }
}
