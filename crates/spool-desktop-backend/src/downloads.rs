//! Bounded download worker pool, cancellation maps, tool path caches, and `handle_grab`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use spool_core::validate_media_url;
use spool_engine::{
    EngineError, InlineMediaMeta, ToolDoctor, fetch_thumbnail,
    grab_url_single_pass_with_cookie_source, probe_media_codec,
};
use spool_protocol::{
    BrowserCookies, CookiePolicy, CookieSource, JobId, JobRecord, JobState, MediaId, MediaRecord,
    OutputFormat, Preset, ProgressEvent, ToolKind, ToolStatus, VideoQuality,
};
use spool_store::{SpoolStore, StoreError};

use crate::cookies::{remember_cookie_auth_domain, should_send_cookies_first};
use crate::hooks::{HookQueueTx, broadcast_and_dispatch};
use crate::ipc::EventPushHub;
use crate::media::{handle_create_clip, handle_fetch_transcript};
use crate::{
    BackendCommand, BackendEvent, SharedLog, SharedTranscriber, SharedWaker, SpoolPaths, emit,
    log_line, now_instant, now_ms, report_store_err, send_coord, transition_job_logged,
};

pub(crate) const MAX_CONCURRENT_DOWNLOADS: usize = 3;
const DEFAULT_GRAB_TIMEOUT: Duration = Duration::from_mins(30);
const PROGRESS_THROTTLE_INTERVAL: Duration = Duration::from_millis(90);

pub(crate) const STOP_NONE: u8 = 0;
pub(crate) const STOP_PAUSE: u8 = 1;
pub(crate) const STOP_CANCEL: u8 = 2;

pub(crate) type CancelMap = Arc<std::sync::Mutex<HashMap<JobId, Arc<AtomicBool>>>>;
pub(crate) type StopModeMap = Arc<std::sync::Mutex<HashMap<JobId, Arc<AtomicU8>>>>;
pub(crate) type SharedYtDlpPath = Arc<RwLock<Option<PathBuf>>>;
pub(crate) type SharedFfmpegPath = Arc<std::sync::Mutex<Option<PathBuf>>>;
pub(crate) type SharedJsRuntime = Arc<RwLock<Option<(ToolKind, PathBuf)>>>;

/// Work item dispatched from the coordinator to the bounded worker pool.
#[derive(Debug)]
pub(crate) enum WorkerWork {
    Download(DownloadWork),
    FetchTranscript {
        media_id: MediaId,
        language: String,
        cookie_source: CookieSource,
        cookie_policy: CookiePolicy,
        from_audio: bool,
    },
    CreateClip {
        media_id: MediaId,
        from: String,
        to: String,
    },
}

#[derive(Debug)]
pub(crate) struct DownloadWork {
    pub(crate) job_id: JobId,
    pub(crate) url: String,
    pub(crate) preset: Preset,
    pub(crate) quality: Option<VideoQuality>,
    pub(crate) output_format: Option<OutputFormat>,
    pub(crate) cookies: BrowserCookies,
    pub(crate) cookie_source: CookieSource,
    pub(crate) cookie_policy: CookiePolicy,
}

/// RAII guard ensuring active job cancellation entries are always removed on exit.
pub(crate) struct ActiveJobGuard<'a> {
    pub(crate) cancel_flags: &'a CancelMap,
    pub(crate) stop_modes: &'a StopModeMap,
    pub(crate) job_id: Option<JobId>,
}

impl ActiveJobGuard<'_> {
    const fn set(&mut self, job_id: JobId) {
        self.job_id = Some(job_id);
    }
}

impl Drop for ActiveJobGuard<'_> {
    fn drop(&mut self) {
        if let Some(job_id) = self.job_id {
            cleanup_cancel_state(self.cancel_flags, self.stop_modes, job_id);
        }
    }
}

pub(crate) fn register_cancel_state(
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    job_id: JobId,
) {
    if let Ok(mut flags) = cancel_flags.lock() {
        flags.insert(job_id, Arc::new(AtomicBool::new(false)));
    }
    if let Ok(mut modes) = stop_modes.lock() {
        modes.insert(job_id, Arc::new(AtomicU8::new(STOP_NONE)));
    }
}

pub(crate) fn cleanup_cancel_state(
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    job_id: JobId,
) {
    if let Ok(mut flags) = cancel_flags.lock() {
        flags.remove(&job_id);
    }
    if let Ok(mut modes) = stop_modes.lock() {
        modes.remove(&job_id);
    }
}

pub(crate) fn set_stop_state(
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    job_id: JobId,
    mode: u8,
) {
    if let Ok(modes) = stop_modes.lock()
        && let Some(entry) = modes.get(&job_id)
    {
        entry.store(mode, Ordering::Release);
    }
    if let Ok(flags) = cancel_flags.lock()
        && let Some(flag) = flags.get(&job_id)
    {
        flag.store(true, Ordering::Release);
    }
}

pub(crate) fn pause_all_active_downloads(cancel_flags: &CancelMap, stop_modes: &StopModeMap) {
    if let Ok(modes) = stop_modes.lock() {
        for mode in modes.values() {
            mode.store(STOP_PAUSE, Ordering::Release);
        }
    }
    if let Ok(flags) = cancel_flags.lock() {
        for flag in flags.values() {
            flag.store(true, Ordering::Release);
        }
    }
}

pub(crate) fn check_queued_work_stopped(
    store: &SpoolStore,
    job_id: JobId,
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    log: &SharedLog,
) -> Option<u8> {
    let flag_set = cancel_flags
        .lock()
        .ok()
        .and_then(|flags| flags.get(&job_id).map(|f| f.load(Ordering::Acquire)))
        .unwrap_or(false);
    if flag_set {
        let mode = stop_modes
            .lock()
            .ok()
            .and_then(|modes| modes.get(&job_id).map(|m| m.load(Ordering::Acquire)))
            .unwrap_or(STOP_CANCEL);
        return Some(mode);
    }
    match store.get_job(job_id) {
        Ok(Some(job)) if job.state == JobState::Queued => None,
        Ok(Some(_) | None) => Some(STOP_CANCEL),
        Err(err) => {
            log_line(
                log,
                format_args!("spool-desktop: failed to check queued job {job_id}: {err}"),
            );
            None
        }
    }
}

pub(crate) fn update_tool_caches(
    yt_dlp_cache: &SharedYtDlpPath,
    ffmpeg_cache: &SharedFfmpegPath,
    js_runtime_cache: &SharedJsRuntime,
    doctor: &ToolDoctor,
    tools: &[ToolStatus],
) {
    let yt_dlp_path = tools
        .iter()
        .find(|t| t.tool == ToolKind::YtDlp && t.available)
        .and_then(|t| t.path.as_deref())
        .map(PathBuf::from);
    if let Ok(mut guard) = yt_dlp_cache.write() {
        *guard = yt_dlp_path;
    }
    let path = tools
        .iter()
        .find(|t| t.tool == ToolKind::Ffmpeg && t.available)
        .and_then(|t| t.path.as_deref())
        .map(PathBuf::from);
    if let Ok(mut guard) = ffmpeg_cache.lock() {
        *guard = path;
    }
    let js_runtime = [ToolKind::Deno, ToolKind::Bun, ToolKind::Node]
        .into_iter()
        .find_map(|kind| {
            tools
                .iter()
                .find(|t| t.tool == kind && t.available)
                .and_then(|t| t.path.as_deref())
                .map(|p| (kind, PathBuf::from(p)))
        })
        .or_else(|| doctor.resolve_js_runtime());
    if let Ok(mut guard) = js_runtime_cache.write() {
        *guard = js_runtime;
    }
}

pub(crate) fn get_or_resolve_yt_dlp(
    yt_dlp_cache: &SharedYtDlpPath,
    doctor: &ToolDoctor,
) -> Option<PathBuf> {
    if let Ok(guard) = yt_dlp_cache.read()
        && let Some(cached) = guard.as_ref()
    {
        return Some(cached.clone());
    }
    let resolved = doctor.resolve_binary(ToolKind::YtDlp);
    if let Some(ref path) = resolved
        && let Ok(mut guard) = yt_dlp_cache.write()
    {
        *guard = Some(path.clone());
    }
    resolved
}

pub(crate) fn get_or_resolve_js_runtime(
    js_runtime_cache: &SharedJsRuntime,
    doctor: &ToolDoctor,
) -> Option<(ToolKind, PathBuf)> {
    if let Ok(guard) = js_runtime_cache.read()
        && let Some(cached) = guard.as_ref()
    {
        return Some(cached.clone());
    }
    let resolved = doctor.resolve_js_runtime();
    if let Some(ref pair) = resolved
        && let Ok(mut guard) = js_runtime_cache.write()
    {
        *guard = Some(pair.clone());
    }
    resolved
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(desktop-thumb): thumbnail fetch thread handle is always joined in handle_grab before exit"
)]
fn spawn_thumb_thread(
    job_id: JobId,
    url: String,
    dest: PathBuf,
    log: SharedLog,
) -> std::io::Result<JoinHandle<Option<String>>> {
    std::thread::Builder::new()
        .name("spool-thumb".to_owned())
        .spawn(move || match fetch_thumbnail(&url, &dest) {
            Ok(saved) => Some(saved.display().to_string()),
            Err(err) => {
                log_line(
                    &log,
                    format_args!("spool-desktop: thumbnail fetch failed for job {job_id}: {err}"),
                );
                None
            }
        })
}

#[expect(
    clippy::too_many_arguments,
    reason = "download worker receives store paths, shared queue, cancel maps, waker, logger, cached tool paths, and shutdown flag"
)]
pub(crate) fn run_download_worker<Img>(
    paths: &SpoolPaths,
    dl_rx: &Arc<std::sync::Mutex<Receiver<WorkerWork>>>,
    coord_tx: &Sender<BackendCommand>,
    hook_tx: &HookQueueTx,
    evt_tx: &Sender<BackendEvent<Img>>,
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    push_hub: &EventPushHub,
    waker: &SharedWaker,
    log: &SharedLog,
    yt_dlp_cache: &SharedYtDlpPath,
    ffmpeg_cache: &SharedFfmpegPath,
    js_runtime_cache: &SharedJsRuntime,
    transcriber_cache: &SharedTranscriber,
    shutdown: &Arc<AtomicBool>,
) {
    let store = match SpoolStore::open(&paths.db_path) {
        Ok(store) => store,
        Err(err) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Download worker failed to open database: {err}")),
            );
            return;
        }
    };
    let doctor = ToolDoctor::standard();

    loop {
        let work = {
            let Ok(rx) = dl_rx.lock() else {
                break;
            };
            rx.recv()
        };
        let Ok(work) = work else {
            break;
        };
        if shutdown.load(Ordering::Acquire) {
            break;
        }

        let work = match work {
            WorkerWork::Download(dl) => dl,
            WorkerWork::FetchTranscript {
                media_id,
                language,
                cookie_source,
                cookie_policy,
                from_audio,
            } => {
                handle_fetch_transcript(
                    &store,
                    &doctor,
                    paths,
                    media_id,
                    &language,
                    &cookie_source,
                    cookie_policy,
                    from_audio,
                    coord_tx,
                    hook_tx,
                    evt_tx,
                    push_hub,
                    waker,
                    log,
                    yt_dlp_cache,
                    ffmpeg_cache,
                    js_runtime_cache,
                    transcriber_cache,
                    shutdown,
                );
                continue;
            }
            WorkerWork::CreateClip { media_id, from, to } => {
                handle_create_clip(
                    &store,
                    &doctor,
                    paths,
                    media_id,
                    &from,
                    &to,
                    coord_tx,
                    hook_tx,
                    evt_tx,
                    push_hub,
                    waker,
                    log,
                    ffmpeg_cache,
                    shutdown,
                );
                continue;
            }
        };

        if let Some(mode) =
            check_queued_work_stopped(&store, work.job_id, cancel_flags, stop_modes, log)
        {
            cleanup_cancel_state(cancel_flags, stop_modes, work.job_id);
            if mode == STOP_PAUSE {
                match transition_job_logged(
                    &store,
                    work.job_id,
                    JobState::Paused,
                    None,
                    None,
                    None,
                    log,
                ) {
                    Ok(job) => {
                        broadcast_and_dispatch(push_hub, hook_tx, &store, log);
                        emit(evt_tx, waker, BackendEvent::JobUpdated(job));
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Notice(
                                "Download paused. Click Resume to continue.".to_owned(),
                            ),
                        );
                    }
                    Err(err) => {
                        report_store_err(evt_tx, waker, log, "Failed to pause queued job", &err);
                    }
                }
            }
            continue;
        }

        handle_grab(
            &store,
            &doctor,
            paths,
            &GrabRequest {
                existing_job_id: Some(work.job_id),
                raw_url: &work.url,
                preset: work.preset,
                quality: work.quality,
                output_format: work.output_format,
                cookies: work.cookies,
                cookie_source: &work.cookie_source,
                cookie_policy: work.cookie_policy,
            },
            coord_tx,
            hook_tx,
            evt_tx,
            push_hub,
            waker,
            log,
            cancel_flags,
            stop_modes,
            yt_dlp_cache,
            ffmpeg_cache,
            js_runtime_cache,
            shutdown,
        );
    }
}

struct GrabRequest<'a> {
    existing_job_id: Option<JobId>,
    raw_url: &'a str,
    preset: Preset,
    quality: Option<VideoQuality>,
    output_format: Option<OutputFormat>,
    cookies: BrowserCookies,
    cookie_source: &'a CookieSource,
    cookie_policy: CookiePolicy,
}

#[expect(
    clippy::too_many_arguments,
    reason = "helper transitions a failed job, broadcasts the event, triggers reload, and reports the error to the UI"
)]
fn fail_existing_job<Img>(
    store: &SpoolStore,
    job_id: Option<JobId>,
    message: &str,
    coord_tx: &Sender<BackendCommand>,
    push_hub: &EventPushHub,
    hook_tx: &HookQueueTx,
    shutdown: &AtomicBool,
    evt_tx: &Sender<BackendEvent<Img>>,
    waker: &SharedWaker,
    log: &SharedLog,
) {
    if let Some(id) = job_id {
        if let Err(err) =
            transition_job_logged(store, id, JobState::Failed, None, None, Some(message), log)
        {
            log_line(
                log,
                format_args!("spool-desktop: failed to mark job {id} failed: {err}"),
            );
        } else {
            broadcast_and_dispatch(push_hub, hook_tx, store, log);
        }
        send_coord(coord_tx, shutdown, BackendCommand::ReloadInternal, log);
    }
    emit(evt_tx, waker, BackendEvent::Error(message.to_owned()));
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker grab handler passes shared store, tool doctor, paths, channels, cancel maps, push hub, hook queue, cached tool paths, logger, and shutdown flag"
)]
fn handle_grab<Img>(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    paths: &SpoolPaths,
    req: &GrabRequest<'_>,
    coord_tx: &Sender<BackendCommand>,
    hook_tx: &HookQueueTx,
    evt_tx: &Sender<BackendEvent<Img>>,
    push_hub: &EventPushHub,
    waker: &SharedWaker,
    log: &SharedLog,
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    yt_dlp_cache: &SharedYtDlpPath,
    ffmpeg_cache: &SharedFfmpegPath,
    js_runtime_cache: &SharedJsRuntime,
    shutdown: &AtomicBool,
) {
    let GrabRequest {
        existing_job_id,
        raw_url,
        preset,
        quality,
        output_format,
        cookies,
        cookie_source,
        cookie_policy,
    } = *req;

    // Install RAII cleanup immediately when an existing job ID was already registered.
    let mut guard = ActiveJobGuard {
        cancel_flags,
        stop_modes,
        job_id: existing_job_id,
    };

    let url = match validate_media_url(raw_url) {
        Ok(url) => url,
        Err(err) => {
            fail_existing_job(
                store,
                existing_job_id,
                &format!("Invalid URL: {err}"),
                coord_tx,
                push_hub,
                hook_tx,
                shutdown,
                evt_tx,
                waker,
                log,
            );
            return;
        }
    };

    let Some(yt_dlp) = get_or_resolve_yt_dlp(yt_dlp_cache, doctor) else {
        fail_existing_job(
            store,
            existing_job_id,
            "yt-dlp is not installed. Open Tools to update or install it.",
            coord_tx,
            push_hub,
            hook_tx,
            shutdown,
            evt_tx,
            waker,
            log,
        );
        return;
    };
    let js_runtime = get_or_resolve_js_runtime(js_runtime_cache, doctor);
    let ffmpeg_path = ffmpeg_cache
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .or_else(|| doctor.resolve_binary(ToolKind::Ffmpeg));

    let (job_id, existing_job) = if let Some(id) = existing_job_id {
        let existing = match store.get_job(id) {
            Ok(job) => job,
            Err(err) => {
                log_line(
                    log,
                    format_args!("spool-desktop: failed to read job {id}: {err}"),
                );
                None
            }
        };
        (id, existing)
    } else {
        let now = now_ms();
        let id = JobId::new();
        let job = JobRecord {
            id,
            url: url.as_str().to_owned(),
            preset,
            quality,
            output_format,
            cookies,
            state: JobState::Queued,
            source_agent: None,
            media_id: None,
            output_path: None,
            error: None,
            title: None,
            uploader: None,
            duration_seconds: None,
            thumbnail_path: None,
            created_at_ms: now,
            updated_at_ms: now,
        };
        if let Err(err) = store.insert_job(&job) {
            report_store_err(evt_tx, waker, log, "Failed to queue job", &err);
            return;
        }
        broadcast_and_dispatch(push_hub, hook_tx, store, log);
        register_cancel_state(cancel_flags, stop_modes, id);
        guard.set(id);
        (id, Some(job))
    };

    let cancel_flag = cancel_flags.lock().ok().map_or_else(
        || Arc::new(AtomicBool::new(false)),
        |mut flags| {
            Arc::clone(
                flags
                    .entry(job_id)
                    .or_insert_with(|| Arc::new(AtomicBool::new(false))),
            )
        },
    );
    let stop_mode = stop_modes.lock().ok().map_or_else(
        || Arc::new(AtomicU8::new(STOP_NONE)),
        |mut modes| {
            Arc::clone(
                modes
                    .entry(job_id)
                    .or_insert_with(|| Arc::new(AtomicU8::new(STOP_NONE))),
            )
        },
    );

    if cancel_flag.load(Ordering::Acquire) {
        if stop_mode.load(Ordering::Acquire) == STOP_PAUSE {
            match transition_job_logged(store, job_id, JobState::Paused, None, None, None, log) {
                Ok(job) => {
                    broadcast_and_dispatch(push_hub, hook_tx, store, log);
                    emit(evt_tx, waker, BackendEvent::JobUpdated(job));
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice(
                            "Download paused. Click Resume to continue.".to_owned(),
                        ),
                    );
                }
                Err(err) => {
                    report_store_err(evt_tx, waker, log, "Failed to pause job", &err);
                }
            }
        }
        return;
    }

    let probing_job =
        match transition_job_logged(store, job_id, JobState::Probing, None, None, None, log) {
            Ok(job) => {
                broadcast_and_dispatch(push_hub, hook_tx, store, log);
                job
            }
            Err(err) => {
                report_store_err(evt_tx, waker, log, "Failed to start probing job", &err);
                send_coord(coord_tx, shutdown, BackendCommand::ReloadInternal, log);
                return;
            }
        };
    emit(evt_tx, waker, BackendEvent::JobUpdated(probing_job.clone()));
    emit(
        evt_tx,
        waker,
        BackendEvent::Progress(ProgressEvent {
            job_id,
            state: JobState::Probing,
            percent: None,
            bytes_downloaded: 0,
            total_bytes: None,
            speed_bytes_per_sec: None,
            eta_seconds: None,
            message: Some("Fetching metadata...".to_owned()),
        }),
    );

    let initial_thumb_path = existing_job.as_ref().and_then(|j| j.thumbnail_path.clone());
    let current_job = RefCell::new(probing_job);
    let inline_meta: RefCell<Option<InlineMediaMeta>> = RefCell::new(None);
    let thumb_handle: RefCell<Option<JoinHandle<Option<String>>>> = RefCell::new(None);
    let mut last_progress_emit: Option<Instant> = None;
    let mut last_progress_state: Option<JobState> = Some(JobState::Probing);

    let progress_tx = evt_tx.clone();
    let progress_waker = Arc::clone(waker);
    let meta_tx = evt_tx.clone();
    let meta_waker = Arc::clone(waker);
    let thumb_dest = paths.data_dir.join("thumbs").join(format!("{job_id}.img"));

    let try_with_cookies =
        should_send_cookies_first(store, cookie_source, cookie_policy, url.as_str(), log);
    let initial_source = if try_with_cookies {
        cookie_source
    } else {
        &CookieSource::None
    };

    let mut run_grab = |active_cookies: &CookieSource| {
        grab_url_single_pass_with_cookie_source(
            &yt_dlp,
            job_id,
            &url,
            preset,
            quality,
            output_format,
            &paths.library_dir,
            None,
            js_runtime
                .as_ref()
                .map(|(tool, path)| (*tool, path.as_path())),
            ffmpeg_path.as_deref(),
            None,
            active_cookies,
            None,
            DEFAULT_GRAB_TIMEOUT,
            Some(&cancel_flag),
            |event| {
                let state_changed = last_progress_state != Some(event.state);
                if state_changed {
                    let current_state = current_job.borrow().state;
                    let should_transition = matches!(
                        (current_state, event.state),
                        (
                            JobState::Probing | JobState::PostProcessing,
                            JobState::Downloading
                        ) | (JobState::Downloading, JobState::PostProcessing)
                    );
                    if should_transition
                        && let Ok(updated) =
                            transition_job_logged(store, job_id, event.state, None, None, None, log)
                    {
                        broadcast_and_dispatch(push_hub, hook_tx, store, log);
                        *current_job.borrow_mut() = updated.clone();
                        emit(
                            &progress_tx,
                            &progress_waker,
                            BackendEvent::JobUpdated(updated),
                        );
                    }
                }

                let is_complete = event.percent == Some(100);
                let throttle_elapsed = last_progress_emit
                    .is_none_or(|prev| prev.elapsed() >= PROGRESS_THROTTLE_INTERVAL);
                if state_changed || is_complete || throttle_elapsed {
                    last_progress_emit = Some(now_instant());
                    last_progress_state = Some(event.state);
                    emit(&progress_tx, &progress_waker, BackendEvent::Progress(event));
                }
            },
            |meta| {
                let mut job_ref = current_job.borrow_mut();
                let title_owned = meta
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned)
                    .or_else(|| job_ref.title.clone());
                let uploader_owned = meta.uploader.clone().or_else(|| job_ref.uploader.clone());
                let duration_seconds = meta.duration_seconds.or(job_ref.duration_seconds);

                if let Err(err) = store.update_job_metadata(
                    job_id,
                    title_owned.as_deref(),
                    uploader_owned.as_deref(),
                    duration_seconds,
                    job_ref.thumbnail_path.as_deref(),
                    now_ms(),
                ) {
                    log_line(
                        log,
                        format_args!(
                            "spool-desktop: failed to update metadata for job {job_id}: {err}"
                        ),
                    );
                } else {
                    job_ref.title = title_owned;
                    job_ref.uploader = uploader_owned;
                    job_ref.duration_seconds = duration_seconds;
                    emit(
                        &meta_tx,
                        &meta_waker,
                        BackendEvent::JobUpdated(job_ref.clone()),
                    );
                }

                if initial_thumb_path.is_none()
                    && job_ref.thumbnail_path.is_none()
                    && thumb_handle.borrow().is_none()
                    && let Some(ref thumb_url) = meta.thumbnail_url
                {
                    let url_owned = thumb_url.clone();
                    let dest = thumb_dest.clone();
                    match spawn_thumb_thread(job_id, url_owned, dest, Arc::clone(log)) {
                        Ok(handle) => {
                            *thumb_handle.borrow_mut() = Some(handle);
                        }
                        Err(err) => {
                            log_line(
                                log,
                                format_args!(
                                    "spool-desktop: failed to spawn thumbnail fetch for job {job_id}: {err}"
                                ),
                            );
                        }
                    }
                }

                *inline_meta.borrow_mut() = Some(meta);
            },
        )
    };

    let mut result = run_grab(initial_source);
    let mut retried_with_cookies = false;
    if !try_with_cookies
        && cookie_source.is_configured()
        && !cancel_flag.load(Ordering::Acquire)
        && matches!(result, Err(EngineError::AuthRequired { .. }))
    {
        retried_with_cookies = true;
        emit(
            evt_tx,
            waker,
            BackendEvent::Notice("Authentication required; retrying with cookies...".to_owned()),
        );
        emit(
            evt_tx,
            waker,
            BackendEvent::Progress(ProgressEvent {
                job_id,
                state: JobState::Probing,
                percent: None,
                bytes_downloaded: 0,
                total_bytes: None,
                speed_bytes_per_sec: None,
                eta_seconds: None,
                message: Some("Authentication required; retrying with cookies...".to_owned()),
            }),
        );
        result = run_grab(cookie_source);
    }
    if retried_with_cookies && result.is_ok() {
        remember_cookie_auth_domain(store, url.as_str(), log);
    }

    let mut thumbnail_path = initial_thumb_path;
    if let Some(handle) = thumb_handle.into_inner() {
        match handle.join() {
            Ok(Some(saved)) => {
                thumbnail_path = Some(saved);
            }
            Ok(None) => {}
            Err(_) => {
                log_line(
                    log,
                    format_args!("spool-desktop: thumbnail fetch thread panicked for job {job_id}"),
                );
            }
        }
    }

    let final_meta = inline_meta.into_inner();
    let job_snapshot = current_job.into_inner();

    if let Some(ref thumb) = thumbnail_path
        && job_snapshot.thumbnail_path.as_deref() != Some(thumb.as_str())
        && let Err(err) = store.update_job_metadata(
            job_id,
            job_snapshot.title.as_deref(),
            job_snapshot.uploader.as_deref(),
            job_snapshot.duration_seconds,
            Some(thumb.as_str()),
            now_ms(),
        )
    {
        log_line(
            log,
            format_args!("spool-desktop: failed to update thumbnail for job {job_id}: {err}"),
        );
    }

    match result {
        Ok(outcome) => {
            let grab = outcome.grab;
            // Guard PostProcessing -> Completed race against late pause/cancel.
            if cancel_flag.load(Ordering::Acquire) {
                let mode = stop_mode.load(Ordering::Acquire);
                if mode == STOP_PAUSE && job_snapshot.state != JobState::PostProcessing {
                    if let Err(err) = transition_job_logged(
                        store,
                        job_id,
                        JobState::Paused,
                        None,
                        None,
                        None,
                        log,
                    ) {
                        report_store_err(evt_tx, waker, log, "Failed to pause job", &err);
                    } else {
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Notice(
                                "Download paused. Click Resume to continue.".to_owned(),
                            ),
                        );
                    }
                } else {
                    if let Err(err) = transition_job_logged(
                        store,
                        job_id,
                        JobState::Cancelled,
                        None,
                        None,
                        Some("Cancelled before completion"),
                        log,
                    ) {
                        log_line(
                            log,
                            format_args!(
                                "spool-desktop: failed to mark job {job_id} cancelled before completion: {err}"
                            ),
                        );
                    }
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice("Job cancelled.".to_owned()),
                    );
                }
                send_coord(coord_tx, shutdown, BackendCommand::ReloadInternal, log);
                return;
            }

            let output_path = grab.file_path.as_ref().map(|p| p.display().to_string());
            let media_id = if preset == Preset::SubsOnly {
                None
            } else if let Some(ref file_path) = grab.file_path {
                let path_str = file_path.display().to_string();
                let size_bytes = std::fs::metadata(file_path).map_or(0, |m| m.len());
                let title = final_meta
                    .as_ref()
                    .and_then(|m| m.title.as_deref())
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        job_snapshot
                            .title
                            .as_deref()
                            .map(str::trim)
                            .filter(|t| !t.is_empty())
                            .map(str::to_owned)
                    })
                    .or_else(|| {
                        file_path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "Untitled".to_owned());
                let uploader = final_meta
                    .as_ref()
                    .and_then(|m| m.uploader.clone())
                    .or_else(|| job_snapshot.uploader.clone());
                let duration_seconds = final_meta
                    .as_ref()
                    .and_then(|m| m.duration_seconds)
                    .or(job_snapshot.duration_seconds);
                let codec = ffmpeg_path
                    .as_deref()
                    .and_then(|ffmpeg| probe_media_codec(ffmpeg, file_path, Some(&cancel_flag)));
                let external_id = final_meta.as_ref().and_then(|m| m.external_id.clone());
                let chapters = if outcome.chapters.is_empty() {
                    outcome
                        .probe
                        .as_ref()
                        .map_or_else(Vec::new, |p| p.chapters.clone())
                } else {
                    outcome.chapters
                };
                let media_record = MediaRecord {
                    id: MediaId::new(),
                    url: url.as_str().to_owned(),
                    external_id,
                    title,
                    uploader,
                    duration_seconds,
                    file_path: path_str,
                    codec,
                    size_bytes,
                    thumbnail_path,
                    chapters,
                    created_at_ms: now_ms(),
                };
                match store.insert_media(&media_record) {
                    Ok(()) => Some(media_record.id),
                    Err(err) => {
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Notice(format!(
                                "Download saved, but failed to index in library: {err}"
                            )),
                        );
                        None
                    }
                }
            } else {
                None
            };

            match transition_job_logged(
                store,
                job_id,
                JobState::Completed,
                output_path.as_deref(),
                media_id,
                None,
                log,
            ) {
                Ok(_) => {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice("Download completed.".to_owned()),
                    );
                }
                Err(StoreError::InvalidTransition { from, .. }) => {
                    // Concurrent cancel/pause won the race; remove the orphan media record.
                    if let Some(id) = media_id
                        && let Err(err) = store.delete_media(id)
                    {
                        log_line(
                            log,
                            format_args!("spool-desktop: failed to roll back media {id}: {err}"),
                        );
                    }
                    log_line(
                        log,
                        format_args!(
                            "spool-desktop: skipped completing job {job_id} because it is now {from:?}"
                        ),
                    );
                }
                Err(err) => {
                    if let Some(id) = media_id
                        && let Err(del_err) = store.delete_media(id)
                    {
                        log_line(
                            log,
                            format_args!(
                                "spool-desktop: failed to roll back media {id}: {del_err}"
                            ),
                        );
                    }
                    report_store_err(evt_tx, waker, log, "Failed to finalize completed job", &err);
                }
            }
        }
        Err(err) => {
            let cancelled =
                matches!(err, EngineError::Cancelled { .. }) || cancel_flag.load(Ordering::Acquire);
            let mode = stop_mode.load(Ordering::Acquire);
            if cancelled && mode == STOP_PAUSE && job_snapshot.state != JobState::PostProcessing {
                if let Err(store_err) =
                    transition_job_logged(store, job_id, JobState::Paused, None, None, None, log)
                {
                    report_store_err(evt_tx, waker, log, "Failed to pause job", &store_err);
                } else {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice(
                            "Download paused. Click Resume to continue.".to_owned(),
                        ),
                    );
                }
            } else if cancelled {
                let msg = err.to_string();
                if let Err(store_err) = transition_job_logged(
                    store,
                    job_id,
                    JobState::Cancelled,
                    None,
                    None,
                    Some(&msg),
                    log,
                ) {
                    log_line(
                        log,
                        format_args!(
                            "spool-desktop: failed to mark job {job_id} cancelled: {store_err}"
                        ),
                    );
                }
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::Notice("Job cancelled.".to_owned()),
                );
            } else {
                let msg = err.to_string();
                if let Err(store_err) = transition_job_logged(
                    store,
                    job_id,
                    JobState::Failed,
                    None,
                    None,
                    Some(&msg),
                    log,
                ) {
                    log_line(
                        log,
                        format_args!(
                            "spool-desktop: failed to mark job {job_id} failed: {store_err}"
                        ),
                    );
                }
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::Error(format!("Grab failed: {msg}")),
                );
            }
        }
    }

    broadcast_and_dispatch(push_hub, hook_tx, store, log);
    send_coord(coord_tx, shutdown, BackendCommand::ReloadInternal, log);
}
