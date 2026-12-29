//! Main coordinator event loop, snapshot loader, and UI event emitters.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::thread::JoinHandle;

use spool_core::validate_media_url;
use spool_engine::{
    OpenPathOutcome, ToolDoctor, check_cookie_access, clear_cookie_file, import_cookie_file,
    is_current_app_ad_hoc_signed, open_full_disk_access_settings, open_or_reveal_path,
    validate_hook_command,
};
use spool_protocol::{
    ClipRecord, CookieHealthReport, CookieSource, EventKind, HookId, HookRecord, JobId, JobRecord,
    JobState, MediaId, MediaRecord, MediaSummaryMeta, SpoolEvent, SubscriptionId,
    SubscriptionRecord, ToolStatus, TranscriptRecord,
};
use spool_store::{EventFilter, SpoolStore, StoreError};

use crate::cookies::{
    emit_cookie_health_for_store, is_cookie_setting_key, load_cookie_config,
    load_persisted_settings, managed_cookie_file_path, prepare_job_requeue,
};
use crate::downloads::{
    CancelMap, DownloadWork, STOP_CANCEL, SharedFfmpegPath, SharedJsRuntime, SharedYtDlpPath,
    StopModeMap, WorkerWork, cleanup_cancel_state, pause_all_active_downloads,
    register_cancel_state, set_stop_state, update_tool_caches,
};
use crate::hooks::{HookQueueTx, broadcast_and_dispatch, build_hook_context};
use crate::ipc::EventPushHub;
use crate::media::handle_poll_subscriptions;
use crate::thumbs::{ThumbCache, ThumbDecoder};
use crate::{
    BackendCommand, BackendEvent, BusyFlagGuard, LocalTranscriber, SETTING_COOKIE_FILE,
    SETTING_COOKIE_PROFILE, SETTING_COOKIES, SETTING_TRANSCRIBER, SharedLog, SharedTranscriber,
    SharedWaker, SpoolPaths, StoreSnapshot, emit, ensure_private_dir, log_line, now_ms,
    reap_finished_threads, report_store_err, spawn_bg_thread, transition_job_logged,
};

const MAX_LIST_ROWS: usize = 200;
const RECENT_EVENTS_LIMIT: usize = 50;
const TRANSCRIPT_SEARCH_LIMIT: usize = 200;

#[expect(
    clippy::too_many_arguments,
    reason = "tool status persistence passes store, doctor, tool list, shared caches, event channel, waker, and logger"
)]
fn record_tool_statuses<Img>(
    store: &SpoolStore,
    doctor: &ToolDoctor,
    tools: &[ToolStatus],
    yt_dlp_cache: &SharedYtDlpPath,
    ffmpeg_cache: &SharedFfmpegPath,
    js_runtime_cache: &SharedJsRuntime,
    evt_tx: &Sender<BackendEvent<Img>>,
    waker: &SharedWaker,
    log: &SharedLog,
) {
    if let Err(err) = store.record_tool_statuses(tools) {
        log_line(
            log,
            format_args!("spool-desktop: failed to persist tool statuses: {err}"),
        );
    }
    update_tool_caches(yt_dlp_cache, ffmpeg_cache, js_runtime_cache, doctor, tools);
    emit(evt_tx, waker, BackendEvent::ToolsUpdated(tools.to_vec()));
}

#[expect(
    clippy::too_many_arguments,
    reason = "snapshot emission passes store, decoder, cache, sequence counter, recheck flag, event channel, waker, and logger"
)]
fn emit_snapshot<D: ThumbDecoder>(
    store: &SpoolStore,
    decoder: &D,
    thumb_cache: &mut ThumbCache<D>,
    next_seq: &mut u64,
    recheck_existing: bool,
    evt_tx: &Sender<BackendEvent<D::Image>>,
    waker: &SharedWaker,
    log: &SharedLog,
) {
    let seq = *next_seq;
    *next_seq = next_seq.saturating_add(1);
    match load_snapshot(store, seq, decoder, thumb_cache, recheck_existing) {
        Ok(snapshot) => emit(evt_tx, waker, BackendEvent::Loaded(snapshot)),
        Err(err) => report_store_err(evt_tx, waker, log, "Failed to load library", &err),
    }
}

fn emit_jobs<Img>(
    store: &SpoolStore,
    evt_tx: &Sender<BackendEvent<Img>>,
    waker: &SharedWaker,
    log: &SharedLog,
) {
    match store.list_jobs(None, MAX_LIST_ROWS) {
        Ok(jobs) => emit(evt_tx, waker, BackendEvent::JobsUpdated(jobs)),
        Err(err) => report_store_err(evt_tx, waker, log, "Failed to load jobs", &err),
    }
}

pub(crate) fn emit_subscriptions<Img>(
    store: &SpoolStore,
    evt_tx: &Sender<BackendEvent<Img>>,
    waker: &SharedWaker,
    log: &SharedLog,
) {
    match store.list_subscriptions() {
        Ok(subs) => emit(evt_tx, waker, BackendEvent::SubscriptionsUpdated(subs)),
        Err(err) => report_store_err(evt_tx, waker, log, "Failed to load subscriptions", &err),
    }
}

pub(crate) fn emit_hooks<Img>(
    store: &SpoolStore,
    evt_tx: &Sender<BackendEvent<Img>>,
    waker: &SharedWaker,
    log: &SharedLog,
) {
    match store.list_hooks() {
        Ok(hooks) => emit(evt_tx, waker, BackendEvent::HooksUpdated(hooks)),
        Err(err) => report_store_err(evt_tx, waker, log, "Failed to load hooks", &err),
    }
}

fn emit_events<Img>(
    store: &SpoolStore,
    evt_tx: &Sender<BackendEvent<Img>>,
    waker: &SharedWaker,
    log: &SharedLog,
) {
    match store.recent_events(&EventFilter::default(), RECENT_EVENTS_LIMIT) {
        Ok(events) => emit(evt_tx, waker, BackendEvent::EventsUpdated(events)),
        Err(err) => report_store_err(evt_tx, waker, log, "Failed to load recent events", &err),
    }
}

fn compute_missing_files(
    media: &[MediaRecord],
    jobs: &[JobRecord],
) -> (HashSet<MediaId>, HashSet<JobId>) {
    let missing_media = media
        .iter()
        .filter(|m| !Path::new(&m.file_path).exists())
        .map(|m| m.id)
        .collect();
    let missing_job_outputs = jobs
        .iter()
        .filter(|j| j.state == JobState::Completed)
        .filter(|j| {
            j.output_path
                .as_deref()
                .is_some_and(|p| !Path::new(p).exists())
        })
        .map(|j| j.id)
        .collect();
    (missing_media, missing_job_outputs)
}

fn emit_file_existence<Img>(
    store: &SpoolStore,
    evt_tx: &Sender<BackendEvent<Img>>,
    waker: &SharedWaker,
    log: &SharedLog,
) {
    let media = match store.list_media(MAX_LIST_ROWS) {
        Ok(m) => m,
        Err(err) => {
            log_line(
                log,
                format_args!("spool-desktop: failed to list media for file check: {err}"),
            );
            return;
        }
    };
    let jobs = match store.list_jobs(None, MAX_LIST_ROWS) {
        Ok(j) => j,
        Err(err) => {
            log_line(
                log,
                format_args!("spool-desktop: failed to list jobs for file check: {err}"),
            );
            return;
        }
    };
    let (missing_media, missing_job_outputs) = compute_missing_files(&media, &jobs);
    emit(
        evt_tx,
        waker,
        BackendEvent::FileExistenceChecked {
            missing_media,
            missing_job_outputs,
        },
    );
}

fn emit_media_details<Img>(
    store: &SpoolStore,
    media_id: MediaId,
    evt_tx: &Sender<BackendEvent<Img>>,
    waker: &SharedWaker,
    log: &SharedLog,
) {
    match load_media_details(store, media_id) {
        Ok((transcript, clips)) => emit(
            evt_tx,
            waker,
            BackendEvent::MediaDetailsLoaded {
                media_id,
                transcript,
                clips,
            },
        ),
        Err(err) => report_store_err(evt_tx, waker, log, "Failed to load media details", &err),
    }
}

fn handle_open_or_reveal<Img>(
    path: &str,
    reveal: bool,
    library_dir: &Path,
    evt_tx: &Sender<BackendEvent<Img>>,
    waker: &SharedWaker,
    log: &SharedLog,
) {
    let verb = if reveal { "reveal" } else { "open" };
    let err_log = Arc::clone(log);
    match open_or_reveal_path(path, reveal, library_dir, move |err| {
        log_line(&err_log, format_args!("spool-desktop: {err}"));
    }) {
        Ok(OpenPathOutcome::MissingFile) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::FileStatusChanged {
                    path: path.to_owned(),
                    exists: false,
                },
            );
            emit(
                evt_tx,
                waker,
                BackendEvent::Notice(
                    "File is missing on disk. Use Re-download or Open Folder.".to_owned(),
                ),
            );
        }
        Ok(OpenPathOutcome::OpenedFallbackFolder) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::FileStatusChanged {
                    path: path.to_owned(),
                    exists: false,
                },
            );
            emit(
                evt_tx,
                waker,
                BackendEvent::Notice(
                    "File was moved or deleted — opened folder instead.".to_owned(),
                ),
            );
        }
        Ok(OpenPathOutcome::Opened) => {}
        Err(err) => {
            if reveal && !Path::new(path).exists() {
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::FileStatusChanged {
                        path: path.to_owned(),
                        exists: false,
                    },
                );
            }
            emit(
                evt_tx,
                waker,
                BackendEvent::Notice(format!("Failed to {verb} '{path}': {err}")),
            );
        }
    }
}

fn load_snapshot<D: ThumbDecoder>(
    store: &SpoolStore,
    seq: u64,
    decoder: &D,
    thumb_cache: &mut ThumbCache<D>,
    recheck_existing: bool,
) -> Result<StoreSnapshot<D::Image>, StoreError> {
    let jobs = store.list_jobs(None, MAX_LIST_ROWS)?;
    let media = store.list_media(MAX_LIST_ROWS)?;
    let media_ids: Vec<MediaId> = media.iter().map(|m| m.id).collect();
    let media_meta: HashMap<MediaId, MediaSummaryMeta> = store
        .list_media_meta_for_ids(&media_ids)?
        .into_iter()
        .map(|meta| (meta.media_id, meta))
        .collect();
    let (total_media_count, total_transcript_count) = store.library_counts()?;
    let subscriptions = store.list_subscriptions()?;
    let hooks = store.list_hooks()?;
    let recent_events = store.recent_events(&EventFilter::default(), RECENT_EVENTS_LIMIT)?;
    let tools = store.list_tool_statuses()?;
    let (missing_media, missing_job_outputs) = compute_missing_files(&media, &jobs);
    let thumbnails = thumb_cache.sync(&jobs, &media, decoder, recheck_existing);

    Ok(StoreSnapshot {
        seq,
        loaded_at_ms: now_ms(),
        jobs,
        media,
        media_meta,
        missing_media,
        missing_job_outputs,
        total_media_count,
        total_transcript_count,
        subscriptions,
        hooks,
        recent_events,
        tools,
        thumbnails,
    })
}

fn load_media_details(
    store: &SpoolStore,
    media_id: MediaId,
) -> Result<(Option<TranscriptRecord>, Vec<ClipRecord>), StoreError> {
    let transcript = store.get_transcript(media_id, None)?;
    let clips = store.list_clips(media_id)?;
    Ok((transcript, clips))
}

fn format_cleared_notice(cleared: usize, states: &[JobState]) -> String {
    if cleared == 0 {
        return "No matching jobs to clear.".to_owned();
    }
    let noun = if cleared == 1 { "job" } else { "jobs" };
    let label = if states == [JobState::Completed] {
        "completed "
    } else if states
        .iter()
        .any(|s| matches!(s, JobState::Failed | JobState::Cancelled))
    {
        "failed "
    } else {
        ""
    };
    format!("Cleared {cleared} {label}{noun}.")
}

#[expect(
    clippy::too_many_arguments,
    reason = "coordinator owns store, decoder, channels, worker handles, cancellation maps, cached tool paths, UI waker, logger, and shutdown flag"
)]
pub(crate) fn run_worker<D: ThumbDecoder>(
    paths: &SpoolPaths,
    decoder: &D,
    cmd_rx: &Receiver<BackendCommand>,
    coord_tx: &Sender<BackendCommand>,
    dl_tx: Sender<WorkerWork>,
    dl_workers: Vec<JoinHandle<()>>,
    hook_tx: &HookQueueTx,
    evt_tx: &Sender<BackendEvent<D::Image>>,
    cancel_flags: &CancelMap,
    stop_modes: &StopModeMap,
    push_hub: &Arc<EventPushHub>,
    waker: &SharedWaker,
    log: &SharedLog,
    yt_dlp_cache: &SharedYtDlpPath,
    ffmpeg_cache: &SharedFfmpegPath,
    js_runtime_cache: &SharedJsRuntime,
    transcriber_cache: &SharedTranscriber,
    shutdown: &Arc<AtomicBool>,
) {
    if let Err(err) = ensure_private_dir(&paths.data_dir) {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(format!("Failed to create data directory: {err}")),
        );
        return;
    }
    if let Err(err) = std::fs::create_dir_all(&paths.library_dir) {
        emit(
            evt_tx,
            waker,
            BackendEvent::Error(format!("Failed to create library directory: {err}")),
        );
    }

    let store = match SpoolStore::open(&paths.db_path) {
        Ok(store) => store,
        Err(err) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Failed to open Spool database: {err}")),
            );
            return;
        }
    };

    // Recover any jobs left active or queued by a crashed/killed session.
    match store.recover_interrupted_jobs(now_ms()) {
        Ok(0) => {}
        Ok(n) => {
            let noun = if n == 1 { "job" } else { "jobs" };
            emit(
                evt_tx,
                waker,
                BackendEvent::Notice(format!("Recovered {n} interrupted {noun}.")),
            );
        }
        Err(err) => {
            report_store_err(
                evt_tx,
                waker,
                log,
                "Failed to recover interrupted jobs",
                &err,
            );
        }
    }

    if let Err(err) = store.prune_events_default(now_ms()) {
        log_line(
            log,
            format_args!("spool-desktop: failed to prune durable events on startup: {err}"),
        );
    }

    if let Ok(latest_seq) = store.latest_event_seq() {
        push_hub.sync_initial_seq(latest_seq);
    }
    let _: Vec<SpoolEvent> = push_hub.broadcast_new_from_store(&store, log);

    // Load persisted UI settings once at startup so later reloads never overwrite active choices.
    let settings = load_persisted_settings(&store, paths, log);
    if let Some(transcriber) = settings.transcriber
        && let Ok(mut guard) = transcriber_cache.write()
    {
        *guard = transcriber;
    }
    emit(evt_tx, waker, BackendEvent::SettingsLoaded(settings));

    let mut thumb_cache = ThumbCache::new();
    let mut next_seq: u64 = 1;
    let mut pending: VecDeque<BackendCommand> = VecDeque::new();
    let mut bg_threads: Vec<JoinHandle<()>> = Vec::new();
    let tools_refreshing = Arc::new(AtomicBool::new(false));
    let yt_dlp_updating = Arc::new(AtomicBool::new(false));
    let subs_polling = Arc::new(AtomicBool::new(false));

    loop {
        let cmd = match pending.pop_front() {
            Some(c) => c,
            None => match cmd_rx.recv() {
                Ok(c) => c,
                Err(_) => break,
            },
        };

        match cmd {
            BackendCommand::ReloadAll | BackendCommand::ReloadInternal => {
                // Coalesce consecutive queued reload requests into one snapshot query,
                // preserving full metadata rechecks if any coalesced command was ReloadAll.
                let mut should_reload = true;
                let mut recheck_existing = matches!(cmd, BackendCommand::ReloadAll);
                while let Ok(next) = cmd_rx.try_recv() {
                    match next {
                        BackendCommand::ReloadAll => {
                            recheck_existing = true;
                        }
                        BackendCommand::ReloadInternal => {}
                        BackendCommand::Shutdown => {
                            pending.push_front(BackendCommand::Shutdown);
                            should_reload = false;
                            break;
                        }
                        BackendCommand::CheckFilesExist
                        | BackendCommand::LoadMediaDetails(_)
                        | BackendCommand::MediaUpdated(_)
                        | BackendCommand::CopyTranscript(_)
                        | BackendCommand::SearchTranscripts { .. }
                        | BackendCommand::SaveSetting { .. }
                        | BackendCommand::CheckCookieAccess { .. }
                        | BackendCommand::OpenFullDiskAccessSettings
                        | BackendCommand::ImportCookieFile { .. }
                        | BackendCommand::ClearCookieFile
                        | BackendCommand::Grab { .. }
                        | BackendCommand::CancelJob(_)
                        | BackendCommand::ResumeJob(_)
                        | BackendCommand::RetryJob(_)
                        | BackendCommand::DeleteJob(_)
                        | BackendCommand::ClearJobs(_)
                        | BackendCommand::DeleteMedia(_)
                        | BackendCommand::FetchTranscript { .. }
                        | BackendCommand::CreateClip { .. }
                        | BackendCommand::AddSubscription { .. }
                        | BackendCommand::DeleteSubscription(_)
                        | BackendCommand::PollSubscriptions { .. }
                        | BackendCommand::AddHook { .. }
                        | BackendCommand::ToggleHook { .. }
                        | BackendCommand::DeleteHook(_)
                        | BackendCommand::TestHook(_)
                        | BackendCommand::EmitTrigger { .. }
                        | BackendCommand::PruneEvents
                        | BackendCommand::ClearEvents
                        | BackendCommand::OpenPath(_)
                        | BackendCommand::RevealPath(_)
                        | BackendCommand::RefreshTools
                        | BackendCommand::UpdateYtDlp => {
                            pending.push_back(next);
                            break;
                        }
                    }
                }
                if should_reload {
                    broadcast_and_dispatch(push_hub, hook_tx, &store, log);
                    emit_cookie_health_for_store(&store, paths, evt_tx, waker, log);
                    emit_snapshot(
                        &store,
                        decoder,
                        &mut thumb_cache,
                        &mut next_seq,
                        recheck_existing,
                        evt_tx,
                        waker,
                        log,
                    );
                }
            }
            BackendCommand::CheckFilesExist => {
                emit_file_existence(&store, evt_tx, waker, log);
            }
            BackendCommand::LoadMediaDetails(media_id) => {
                emit_media_details(&store, media_id, evt_tx, waker, log);
            }
            BackendCommand::MediaUpdated(media_id) => {
                emit_snapshot(
                    &store,
                    decoder,
                    &mut thumb_cache,
                    &mut next_seq,
                    false,
                    evt_tx,
                    waker,
                    log,
                );
                emit_media_details(&store, media_id, evt_tx, waker, log);
            }
            BackendCommand::CopyTranscript(media_id) => {
                match store.get_transcript(media_id, None) {
                    Ok(Some(tr)) => emit(
                        evt_tx,
                        waker,
                        BackendEvent::ClipboardCopy {
                            text: tr.plain_text,
                            notice: "Transcript copied to clipboard.".to_owned(),
                        },
                    ),
                    Ok(None) => emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error("No transcript cached for this item.".to_owned()),
                    ),
                    Err(err) => {
                        report_store_err(evt_tx, waker, log, "Could not load transcript", &err);
                    }
                }
            }
            BackendCommand::SearchTranscripts { seq, query } => {
                // Coalesce consecutive queued search requests so only the latest hits FTS5.
                let mut latest_seq = seq;
                let mut latest_query = query;
                while let Ok(next) = cmd_rx.try_recv() {
                    match next {
                        BackendCommand::SearchTranscripts {
                            seq: nseq,
                            query: nq,
                        } => {
                            if nseq >= latest_seq {
                                latest_seq = nseq;
                                latest_query = nq;
                            }
                        }
                        BackendCommand::Shutdown => {
                            pending.push_front(BackendCommand::Shutdown);
                            break;
                        }
                        BackendCommand::ReloadAll
                        | BackendCommand::ReloadInternal
                        | BackendCommand::CheckFilesExist
                        | BackendCommand::LoadMediaDetails(_)
                        | BackendCommand::MediaUpdated(_)
                        | BackendCommand::CopyTranscript(_)
                        | BackendCommand::SaveSetting { .. }
                        | BackendCommand::CheckCookieAccess { .. }
                        | BackendCommand::OpenFullDiskAccessSettings
                        | BackendCommand::ImportCookieFile { .. }
                        | BackendCommand::ClearCookieFile
                        | BackendCommand::Grab { .. }
                        | BackendCommand::CancelJob(_)
                        | BackendCommand::ResumeJob(_)
                        | BackendCommand::RetryJob(_)
                        | BackendCommand::DeleteJob(_)
                        | BackendCommand::ClearJobs(_)
                        | BackendCommand::DeleteMedia(_)
                        | BackendCommand::FetchTranscript { .. }
                        | BackendCommand::CreateClip { .. }
                        | BackendCommand::AddSubscription { .. }
                        | BackendCommand::DeleteSubscription(_)
                        | BackendCommand::PollSubscriptions { .. }
                        | BackendCommand::AddHook { .. }
                        | BackendCommand::ToggleHook { .. }
                        | BackendCommand::DeleteHook(_)
                        | BackendCommand::TestHook(_)
                        | BackendCommand::EmitTrigger { .. }
                        | BackendCommand::PruneEvents
                        | BackendCommand::ClearEvents
                        | BackendCommand::OpenPath(_)
                        | BackendCommand::RevealPath(_)
                        | BackendCommand::RefreshTools
                        | BackendCommand::UpdateYtDlp => {
                            pending.push_back(next);
                            break;
                        }
                    }
                }
                let trimmed = latest_query.trim();
                let media_ids = if trimmed.is_empty() {
                    HashSet::new()
                } else {
                    match store.search_transcripts(trimmed, TRANSCRIPT_SEARCH_LIMIT) {
                        Ok(hits) => hits.into_iter().map(|h| h.media_id).collect(),
                        Err(err) => {
                            log_line(
                                log,
                                format_args!("spool-desktop: transcript search failed: {err}"),
                            );
                            HashSet::new()
                        }
                    }
                };
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::TranscriptSearchHits {
                        seq: latest_seq,
                        media_ids,
                    },
                );
            }
            BackendCommand::SaveSetting { key, value } => {
                if key == SETTING_TRANSCRIBER
                    && let Ok(mut guard) = transcriber_cache.write()
                {
                    *guard = LocalTranscriber::from_str_lossy(&value);
                }
                if let Err(err) = store.set_setting(&key, &value, now_ms()) {
                    report_store_err(
                        evt_tx,
                        waker,
                        log,
                        &format!("Failed to save setting '{key}'"),
                        &err,
                    );
                }
                if is_cookie_setting_key(&key) {
                    emit_cookie_health_for_store(&store, paths, evt_tx, waker, log);
                }
            }
            BackendCommand::CheckCookieAccess { source, policy } => {
                let report = check_cookie_access(&source, policy);
                emit(evt_tx, waker, BackendEvent::CookieHealth(report));
            }
            BackendCommand::OpenFullDiskAccessSettings => match open_full_disk_access_settings() {
                Ok(()) => emit(
                    evt_tx,
                    waker,
                    BackendEvent::Notice("Opened System Settings -> Full Disk Access.".to_owned()),
                ),
                Err(err) => emit(
                    evt_tx,
                    waker,
                    BackendEvent::Error(format!("Could not open Full Disk Access settings: {err}")),
                ),
            },
            BackendCommand::ImportCookieFile { src_path } => {
                let dest = managed_cookie_file_path(paths);
                match import_cookie_file(&src_path, &dest) {
                    Ok(status) => {
                        let dest_str = dest.display().to_string();
                        let now = now_ms();
                        let mut save_ok = true;
                        for (k, v) in [
                            (SETTING_COOKIE_PROFILE, ""),
                            (SETTING_COOKIE_FILE, dest_str.as_str()),
                            (SETTING_COOKIES, "file"),
                        ] {
                            if let Err(err) = store.set_setting(k, v, now) {
                                save_ok = false;
                                report_store_err(
                                    evt_tx,
                                    waker,
                                    log,
                                    &format!("Failed to save setting '{k}'"),
                                    &err,
                                );
                            }
                        }
                        if save_ok {
                            let (_, persisted_policy) = load_cookie_config(&store, paths, log);
                            let report = CookieHealthReport {
                                source: CookieSource::from_file(dest_str.clone()),
                                policy: persisted_policy,
                                status,
                                ad_hoc_signed: is_current_app_ad_hoc_signed(),
                            };
                            emit(evt_tx, waker, BackendEvent::CookieHealth(report));
                            emit(
                                evt_tx,
                                waker,
                                BackendEvent::Notice(format!("Imported cookies to {dest_str}.")),
                            );
                        } else {
                            emit_cookie_health_for_store(&store, paths, evt_tx, waker, log);
                        }
                    }
                    Err(err) => {
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Error(format!("Failed to import cookie file: {err}")),
                        );
                        emit_cookie_health_for_store(&store, paths, evt_tx, waker, log);
                    }
                }
            }
            BackendCommand::ClearCookieFile => {
                let dest = managed_cookie_file_path(paths);
                match clear_cookie_file(&dest) {
                    Ok(removed) => {
                        let now = now_ms();
                        let mut save_ok = true;
                        for (k, v) in [
                            (SETTING_COOKIES, "none"),
                            (SETTING_COOKIE_PROFILE, ""),
                            (SETTING_COOKIE_FILE, ""),
                        ] {
                            if let Err(err) = store.set_setting(k, v, now) {
                                save_ok = false;
                                report_store_err(
                                    evt_tx,
                                    waker,
                                    log,
                                    &format!("Failed to save setting '{k}'"),
                                    &err,
                                );
                            }
                        }
                        emit_cookie_health_for_store(&store, paths, evt_tx, waker, log);
                        if save_ok {
                            let msg = if removed {
                                "Cleared imported cookie file."
                            } else {
                                "Cookie file setting cleared."
                            };
                            emit(evt_tx, waker, BackendEvent::Notice(msg.to_owned()));
                        }
                    }
                    Err(err) => {
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Error(format!("Failed to clear cookie file: {err}")),
                        );
                        emit_cookie_health_for_store(&store, paths, evt_tx, waker, log);
                    }
                }
            }
            BackendCommand::RefreshTools => {
                reap_finished_threads(&mut bg_threads, log);
                if tools_refreshing
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    continue;
                }
                let bg_paths = paths.clone();
                let flag = Arc::clone(&tools_refreshing);
                let yt_dlp = Arc::clone(yt_dlp_cache);
                let ffmpeg = Arc::clone(ffmpeg_cache);
                let js_rt = Arc::clone(js_runtime_cache);
                let tx = evt_tx.clone();
                let wk = Arc::clone(waker);
                let bg_log = Arc::clone(log);
                match spawn_bg_thread("spool-tools-refresh", move || {
                    let _guard = BusyFlagGuard {
                        flag: &flag,
                        evt_tx: &tx,
                        waker: &wk,
                        finished_event: || BackendEvent::ToolsRefreshFinished,
                    };
                    emit(&tx, &wk, BackendEvent::ToolsRefreshStarted);
                    let doctor = ToolDoctor::standard();
                    let report = doctor.probe_all();
                    match SpoolStore::open(&bg_paths.db_path) {
                        Ok(bg_store) => {
                            record_tool_statuses(
                                &bg_store,
                                &doctor,
                                &report.tools,
                                &yt_dlp,
                                &ffmpeg,
                                &js_rt,
                                &tx,
                                &wk,
                                &bg_log,
                            );
                            emit_cookie_health_for_store(&bg_store, &bg_paths, &tx, &wk, &bg_log);
                        }
                        Err(err) => {
                            update_tool_caches(&yt_dlp, &ffmpeg, &js_rt, &doctor, &report.tools);
                            emit(&tx, &wk, BackendEvent::ToolsUpdated(report.tools));
                            report_store_err(
                                &tx,
                                &wk,
                                &bg_log,
                                "Failed to persist tool statuses",
                                &err,
                            );
                        }
                    }
                }) {
                    Ok(handle) => bg_threads.push(handle),
                    Err(err) => {
                        tools_refreshing.store(false, Ordering::Release);
                        emit(evt_tx, waker, BackendEvent::ToolsRefreshFinished);
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Error(format!("Failed to start tool check: {err}")),
                        );
                    }
                }
            }
            BackendCommand::UpdateYtDlp => {
                reap_finished_threads(&mut bg_threads, log);
                if yt_dlp_updating
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice("yt-dlp update is already running.".to_owned()),
                    );
                    continue;
                }
                let db_path = paths.db_path.clone();
                let flag = Arc::clone(&yt_dlp_updating);
                let refresh_flag = Arc::clone(&tools_refreshing);
                let yt_dlp = Arc::clone(yt_dlp_cache);
                let ffmpeg = Arc::clone(ffmpeg_cache);
                let js_rt = Arc::clone(js_runtime_cache);
                let tx = evt_tx.clone();
                let wk = Arc::clone(waker);
                let bg_log = Arc::clone(log);
                match spawn_bg_thread("spool-ytdlp-update", move || {
                    let _guard = BusyFlagGuard {
                        flag: &flag,
                        evt_tx: &tx,
                        waker: &wk,
                        finished_event: || BackendEvent::YtDlpUpdateFinished,
                    };
                    emit(&tx, &wk, BackendEvent::YtDlpUpdateStarted);
                    let doctor = ToolDoctor::standard();
                    match doctor.update_yt_dlp() {
                        Ok(msg) => {
                            emit(&tx, &wk, BackendEvent::Notice(msg));
                            let acquired_refresh = refresh_flag
                                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                                .is_ok();
                            let _refresh_guard = acquired_refresh.then(|| {
                                emit(&tx, &wk, BackendEvent::ToolsRefreshStarted);
                                BusyFlagGuard {
                                    flag: &refresh_flag,
                                    evt_tx: &tx,
                                    waker: &wk,
                                    finished_event: || BackendEvent::ToolsRefreshFinished,
                                }
                            });
                            let report = doctor.probe_all();
                            match SpoolStore::open(&db_path) {
                                Ok(bg_store) => {
                                    record_tool_statuses(
                                        &bg_store,
                                        &doctor,
                                        &report.tools,
                                        &yt_dlp,
                                        &ffmpeg,
                                        &js_rt,
                                        &tx,
                                        &wk,
                                        &bg_log,
                                    );
                                }
                                Err(err) => {
                                    update_tool_caches(
                                        &yt_dlp,
                                        &ffmpeg,
                                        &js_rt,
                                        &doctor,
                                        &report.tools,
                                    );
                                    emit(&tx, &wk, BackendEvent::ToolsUpdated(report.tools));
                                    report_store_err(
                                        &tx,
                                        &wk,
                                        &bg_log,
                                        "Failed to persist tool statuses",
                                        &err,
                                    );
                                }
                            }
                        }
                        Err(err) => {
                            emit(
                                &tx,
                                &wk,
                                BackendEvent::Error(format!("yt-dlp update failed: {err}")),
                            );
                        }
                    }
                }) {
                    Ok(handle) => bg_threads.push(handle),
                    Err(err) => {
                        yt_dlp_updating.store(false, Ordering::Release);
                        emit(evt_tx, waker, BackendEvent::YtDlpUpdateFinished);
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Error(format!("Failed to start yt-dlp update: {err}")),
                        );
                    }
                }
            }
            BackendCommand::Grab {
                url,
                preset,
                quality,
                output_format,
            } => {
                let validated_url = match validate_media_url(&url) {
                    Ok(url) => url,
                    Err(err) => {
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Error(format!("Invalid URL: {err}")),
                        );
                        continue;
                    }
                };
                let (cookie_source, cookie_policy) = load_cookie_config(&store, paths, log);
                let cookies = cookie_source.browser();
                let now = now_ms();
                let job_id = JobId::new();
                let job = JobRecord {
                    id: job_id,
                    url: validated_url.as_str().to_owned(),
                    preset,
                    quality: Some(quality),
                    output_format: Some(output_format),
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
                    continue;
                }
                broadcast_and_dispatch(push_hub, hook_tx, &store, log);
                register_cancel_state(cancel_flags, stop_modes, job_id);
                emit_snapshot(
                    &store,
                    decoder,
                    &mut thumb_cache,
                    &mut next_seq,
                    false,
                    evt_tx,
                    waker,
                    log,
                );
                if let Err(err) = dl_tx.send(WorkerWork::Download(DownloadWork {
                    job_id,
                    url: validated_url.as_str().to_owned(),
                    preset,
                    quality: Some(quality),
                    output_format: Some(output_format),
                    cookies,
                    cookie_source,
                    cookie_policy,
                })) {
                    cleanup_cancel_state(cancel_flags, stop_modes, job_id);
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error(format!("Download pool unavailable: {err}")),
                    );
                }
            }
            BackendCommand::CancelJob(job_id) => {
                set_stop_state(cancel_flags, stop_modes, job_id, STOP_CANCEL);
                match transition_job_logged(
                    &store,
                    job_id,
                    JobState::Cancelled,
                    None,
                    None,
                    None,
                    log,
                ) {
                    Ok(_) => {
                        broadcast_and_dispatch(push_hub, hook_tx, &store, log);
                        emit_jobs(&store, evt_tx, waker, log);
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Notice("Job cancelled.".to_owned()),
                        );
                    }
                    Err(err) => {
                        report_store_err(evt_tx, waker, log, "Could not cancel job", &err);
                    }
                }
            }
            BackendCommand::ResumeJob(job_id) => match store.get_job(job_id) {
                Ok(Some(job)) if job.state == JobState::Paused => {
                    let (cookie_source, cookie_policy) =
                        match prepare_job_requeue(&store, paths, job_id, log) {
                            Ok(cfg) => cfg,
                            Err(err) => {
                                report_store_err(
                                    evt_tx,
                                    waker,
                                    log,
                                    "Could not update job cookies",
                                    &err,
                                );
                                continue;
                            }
                        };
                    let cookies = cookie_source.browser();
                    match transition_job_logged(
                        &store,
                        job_id,
                        JobState::Queued,
                        None,
                        None,
                        None,
                        log,
                    ) {
                        Ok(_) => {
                            broadcast_and_dispatch(push_hub, hook_tx, &store, log);
                            register_cancel_state(cancel_flags, stop_modes, job_id);
                            emit_snapshot(
                                &store,
                                decoder,
                                &mut thumb_cache,
                                &mut next_seq,
                                false,
                                evt_tx,
                                waker,
                                log,
                            );
                            if let Err(err) = dl_tx.send(WorkerWork::Download(DownloadWork {
                                job_id,
                                url: job.url,
                                preset: job.preset,
                                quality: job.quality,
                                output_format: job.output_format,
                                cookies,
                                cookie_source,
                                cookie_policy,
                            })) {
                                cleanup_cancel_state(cancel_flags, stop_modes, job_id);
                                emit(
                                    evt_tx,
                                    waker,
                                    BackendEvent::Error(format!(
                                        "Download pool unavailable: {err}"
                                    )),
                                );
                            }
                        }
                        Err(err) => {
                            report_store_err(evt_tx, waker, log, "Could not resume job", &err);
                        }
                    }
                }
                Ok(Some(_)) => {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice("Job is not paused.".to_owned()),
                    );
                }
                Ok(None) => {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error("Job not found.".to_owned()),
                    );
                }
                Err(err) => report_store_err(evt_tx, waker, log, "Could not load job", &err),
            },
            BackendCommand::RetryJob(job_id) => match store.get_job(job_id) {
                Ok(Some(job)) => {
                    let (cookie_source, cookie_policy) =
                        match prepare_job_requeue(&store, paths, job_id, log) {
                            Ok(cfg) => cfg,
                            Err(err) => {
                                report_store_err(
                                    evt_tx,
                                    waker,
                                    log,
                                    "Could not update job cookies",
                                    &err,
                                );
                                continue;
                            }
                        };
                    let cookies = cookie_source.browser();
                    match transition_job_logged(
                        &store,
                        job_id,
                        JobState::Queued,
                        None,
                        None,
                        None,
                        log,
                    ) {
                        Ok(_) => {
                            broadcast_and_dispatch(push_hub, hook_tx, &store, log);
                            register_cancel_state(cancel_flags, stop_modes, job_id);
                            emit_snapshot(
                                &store,
                                decoder,
                                &mut thumb_cache,
                                &mut next_seq,
                                false,
                                evt_tx,
                                waker,
                                log,
                            );
                            if let Err(err) = dl_tx.send(WorkerWork::Download(DownloadWork {
                                job_id,
                                url: job.url,
                                preset: job.preset,
                                quality: job.quality,
                                output_format: job.output_format,
                                cookies,
                                cookie_source,
                                cookie_policy,
                            })) {
                                cleanup_cancel_state(cancel_flags, stop_modes, job_id);
                                emit(
                                    evt_tx,
                                    waker,
                                    BackendEvent::Error(format!(
                                        "Download pool unavailable: {err}"
                                    )),
                                );
                            }
                        }
                        Err(err) => {
                            report_store_err(evt_tx, waker, log, "Could not retry job", &err);
                        }
                    }
                }
                Ok(None) => {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error("Job not found.".to_owned()),
                    );
                }
                Err(err) => report_store_err(evt_tx, waker, log, "Could not load job", &err),
            },
            BackendCommand::DeleteJob(job_id) => match store.delete_job(job_id) {
                Ok(deleted) => {
                    broadcast_and_dispatch(push_hub, hook_tx, &store, log);
                    emit_jobs(&store, evt_tx, waker, log);
                    let msg = if deleted {
                        "Removed job from queue."
                    } else {
                        "Job was not found."
                    };
                    emit(evt_tx, waker, BackendEvent::Notice(msg.to_owned()));
                }
                Err(StoreError::JobInFlight(_)) => {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error(
                            "Cannot remove an active job. Cancel or pause it first.".to_owned(),
                        ),
                    );
                }
                Err(err) => report_store_err(evt_tx, waker, log, "Could not remove job", &err),
            },
            BackendCommand::ClearJobs(states) => match store.clear_jobs(&states) {
                Ok(cleared) => {
                    broadcast_and_dispatch(push_hub, hook_tx, &store, log);
                    emit_jobs(&store, evt_tx, waker, log);
                    let msg = format_cleared_notice(cleared, &states);
                    emit(evt_tx, waker, BackendEvent::Notice(msg));
                }
                Err(err) => report_store_err(evt_tx, waker, log, "Could not clear jobs", &err),
            },
            BackendCommand::DeleteMedia(media_id) => match store.delete_media(media_id) {
                Ok(deleted) => {
                    if deleted {
                        broadcast_and_dispatch(push_hub, hook_tx, &store, log);
                    }
                    emit_snapshot(
                        &store,
                        decoder,
                        &mut thumb_cache,
                        &mut next_seq,
                        false,
                        evt_tx,
                        waker,
                        log,
                    );
                    let msg = if deleted {
                        "Removed item from library."
                    } else {
                        "Media item was not found."
                    };
                    emit(evt_tx, waker, BackendEvent::Notice(msg.to_owned()));
                }
                Err(err) => {
                    report_store_err(evt_tx, waker, log, "Could not delete media item", &err);
                }
            },
            BackendCommand::FetchTranscript {
                media_id,
                language,
                from_audio,
            } => {
                let (cookie_source, cookie_policy) = load_cookie_config(&store, paths, log);
                let notice = if from_audio {
                    "Transcribing local audio..."
                } else {
                    "Fetching transcript..."
                };
                emit(evt_tx, waker, BackendEvent::Notice(notice.to_owned()));
                if let Err(err) = dl_tx.send(WorkerWork::FetchTranscript {
                    media_id,
                    language,
                    cookie_source,
                    cookie_policy,
                    from_audio,
                }) {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error(format!("Worker pool unavailable: {err}")),
                    );
                }
            }
            BackendCommand::CreateClip { media_id, from, to } => {
                emit(
                    evt_tx,
                    waker,
                    BackendEvent::Notice("Creating clip...".to_owned()),
                );
                if let Err(err) = dl_tx.send(WorkerWork::CreateClip { media_id, from, to }) {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error(format!("Worker pool unavailable: {err}")),
                    );
                }
            }
            BackendCommand::AddSubscription { url, preset } => {
                let validated_url = match validate_media_url(&url) {
                    Ok(url) => url,
                    Err(err) => {
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Error(format!("Invalid subscription URL: {err}")),
                        );
                        continue;
                    }
                };
                let sub = SubscriptionRecord {
                    id: SubscriptionId::new(),
                    url: validated_url.as_str().to_owned(),
                    title: None,
                    preset,
                    last_checked_ms: None,
                    created_at_ms: now_ms(),
                };
                match store.insert_subscription(&sub) {
                    Ok(()) => {
                        emit_subscriptions(&store, evt_tx, waker, log);
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Notice("Added subscription.".to_owned()),
                        );
                    }
                    Err(err) => {
                        report_store_err(evt_tx, waker, log, "Failed to add subscription", &err);
                    }
                }
            }
            BackendCommand::DeleteSubscription(sub_id) => match store.delete_subscription(sub_id) {
                Ok(deleted) => {
                    emit_subscriptions(&store, evt_tx, waker, log);
                    let msg = if deleted {
                        "Removed subscription."
                    } else {
                        "Subscription was not found."
                    };
                    emit(evt_tx, waker, BackendEvent::Notice(msg.to_owned()));
                }
                Err(err) => {
                    report_store_err(evt_tx, waker, log, "Could not remove subscription", &err);
                }
            },
            BackendCommand::PollSubscriptions { grab } => {
                reap_finished_threads(&mut bg_threads, log);
                if subs_polling
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice("Subscription poll is already running.".to_owned()),
                    );
                    continue;
                }
                let (cookie_source, cookie_policy) = load_cookie_config(&store, paths, log);
                let db_path = paths.db_path.clone();
                let flag = Arc::clone(&subs_polling);
                let poll_dl_tx = dl_tx.clone();
                let poll_coord_tx = coord_tx.clone();
                let poll_cancels = Arc::clone(cancel_flags);
                let poll_stop_modes = Arc::clone(stop_modes);
                let poll_push_hub = Arc::clone(push_hub);
                let poll_hook_tx = hook_tx.clone();
                let poll_yt_dlp = Arc::clone(yt_dlp_cache);
                let tx = evt_tx.clone();
                let wk = Arc::clone(waker);
                let bg_log = Arc::clone(log);
                let poll_shutdown = Arc::clone(shutdown);
                match spawn_bg_thread("spool-subs-poll", move || {
                    let _guard = BusyFlagGuard {
                        flag: &flag,
                        evt_tx: &tx,
                        waker: &wk,
                        finished_event: || BackendEvent::SubsPollFinished,
                    };
                    emit(&tx, &wk, BackendEvent::SubsPollStarted);
                    let msg = if grab {
                        "Polling subscriptions and queueing new items..."
                    } else {
                        "Polling subscriptions..."
                    };
                    emit(&tx, &wk, BackendEvent::Notice(msg.to_owned()));
                    let bg_store = match SpoolStore::open(&db_path) {
                        Ok(s) => s,
                        Err(err) => {
                            report_store_err(
                                &tx,
                                &wk,
                                &bg_log,
                                "Failed to open database for subscription poll",
                                &err,
                            );
                            return;
                        }
                    };
                    let doctor = ToolDoctor::standard();
                    handle_poll_subscriptions(
                        &bg_store,
                        &doctor,
                        &poll_dl_tx,
                        &poll_coord_tx,
                        &poll_hook_tx,
                        grab,
                        &cookie_source,
                        cookie_policy,
                        &poll_cancels,
                        &poll_stop_modes,
                        &poll_push_hub,
                        &poll_yt_dlp,
                        &tx,
                        &wk,
                        &bg_log,
                        &poll_shutdown,
                    );
                }) {
                    Ok(handle) => bg_threads.push(handle),
                    Err(err) => {
                        subs_polling.store(false, Ordering::Release);
                        emit(evt_tx, waker, BackendEvent::SubsPollFinished);
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Error(format!(
                                "Failed to start subscription poll: {err}"
                            )),
                        );
                    }
                }
            }
            BackendCommand::AddHook {
                name,
                event_kind,
                command,
            } => {
                if let Err(err) = validate_hook_command(&command) {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error(format!("Invalid hook command: {err}")),
                    );
                    continue;
                }
                let trimmed_cmd = command.trim().to_owned();
                let trimmed_name = name.trim();
                let hook_name = if trimmed_name.is_empty() {
                    format!("{} hook", event_kind.as_str())
                } else {
                    trimmed_name.to_owned()
                };
                let hook = HookRecord {
                    id: HookId::new(),
                    name: hook_name,
                    event_kind,
                    command: trimmed_cmd,
                    enabled: true,
                    last_run_at_ms: None,
                    last_status: None,
                    last_error: None,
                    created_at_ms: now_ms(),
                };
                match store.insert_hook(&hook) {
                    Ok(()) => {
                        emit_hooks(&store, evt_tx, waker, log);
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Notice("Hook added.".to_owned()),
                        );
                    }
                    Err(err) => report_store_err(evt_tx, waker, log, "Failed to add hook", &err),
                }
            }
            BackendCommand::ToggleHook { hook_id, enabled } => {
                match store.set_hook_enabled(hook_id, enabled) {
                    Ok(_) => emit_hooks(&store, evt_tx, waker, log),
                    Err(err) => report_store_err(evt_tx, waker, log, "Failed to update hook", &err),
                }
            }
            BackendCommand::DeleteHook(hook_id) => match store.delete_hook(hook_id) {
                Ok(deleted) => {
                    emit_hooks(&store, evt_tx, waker, log);
                    let msg = if deleted {
                        "Hook removed."
                    } else {
                        "Hook was not found."
                    };
                    emit(evt_tx, waker, BackendEvent::Notice(msg.to_owned()));
                }
                Err(err) => report_store_err(evt_tx, waker, log, "Failed to delete hook", &err),
            },
            BackendCommand::TestHook(hook_id) => {
                let hooks = match store.list_hooks() {
                    Ok(h) => h,
                    Err(err) => {
                        report_store_err(evt_tx, waker, log, "Failed to load hooks", &err);
                        continue;
                    }
                };
                let Some(hook) = hooks.into_iter().find(|h| h.id == hook_id) else {
                    emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error("Hook was not found.".to_owned()),
                    );
                    continue;
                };
                let sample_filter = EventFilter {
                    kind: Some(hook.event_kind),
                    ..EventFilter::default()
                };
                let sample_event = store
                    .recent_events(&sample_filter, 1)
                    .ok()
                    .and_then(|mut list| list.pop())
                    .unwrap_or_else(|| SpoolEvent {
                        seq: 0,
                        event_id: "test".to_owned(),
                        at_ms: now_ms(),
                        kind: hook.event_kind,
                        job_id: None,
                        media_id: None,
                        clip_id: None,
                        source: Some("test".to_owned()),
                        actor_name: None,
                        detail: Some("manual test".to_owned()),
                    });
                let ctx = build_hook_context(&store, &sample_event);
                match hook_tx.try_send((hook, ctx)) {
                    Ok(()) => emit(
                        evt_tx,
                        waker,
                        BackendEvent::Notice("Running hook test...".to_owned()),
                    ),
                    Err(err) => emit(
                        evt_tx,
                        waker,
                        BackendEvent::Error(format!("Hook queue full or unavailable: {err}")),
                    ),
                }
            }
            BackendCommand::EmitTrigger { source, detail } => {
                let src = source.trim();
                let src = if src.is_empty() { "ui" } else { src };
                let det = detail.trim();
                let det = (!det.is_empty()).then_some(det);
                match store.record_event(
                    EventKind::Trigger,
                    None,
                    None,
                    None,
                    Some(src),
                    None,
                    det,
                    now_ms(),
                ) {
                    Ok(_) => {
                        broadcast_and_dispatch(push_hub, hook_tx, &store, log);
                        emit_events(&store, evt_tx, waker, log);
                        emit(
                            evt_tx,
                            waker,
                            BackendEvent::Notice("Trigger event emitted.".to_owned()),
                        );
                    }
                    Err(err) => {
                        report_store_err(evt_tx, waker, log, "Failed to emit trigger event", &err);
                    }
                }
            }
            BackendCommand::PruneEvents => match store.prune_events_default(now_ms()) {
                Ok(outcome) => {
                    emit_events(&store, evt_tx, waker, log);
                    let deleted = outcome.deleted;
                    let msg = if deleted == 0 {
                        "No old events to prune.".to_owned()
                    } else {
                        let noun = if deleted == 1 { "event" } else { "events" };
                        format!("Pruned {deleted} {noun}.")
                    };
                    emit(evt_tx, waker, BackendEvent::Notice(msg));
                }
                Err(err) => report_store_err(evt_tx, waker, log, "Failed to prune events", &err),
            },
            BackendCommand::ClearEvents => match store.clear_events() {
                Ok(deleted) => {
                    emit_events(&store, evt_tx, waker, log);
                    let msg = if deleted == 0 {
                        "Event log is already empty.".to_owned()
                    } else {
                        let noun = if deleted == 1 { "event" } else { "events" };
                        format!("Cleared {deleted} {noun}.")
                    };
                    emit(evt_tx, waker, BackendEvent::Notice(msg));
                }
                Err(err) => report_store_err(evt_tx, waker, log, "Failed to clear events", &err),
            },
            BackendCommand::OpenPath(path) => {
                handle_open_or_reveal(&path, false, &paths.library_dir, evt_tx, waker, log);
            }
            BackendCommand::RevealPath(path) => {
                handle_open_or_reveal(&path, true, &paths.library_dir, evt_tx, waker, log);
            }
            BackendCommand::Shutdown => break,
        }
    }

    // Signal active downloads and subprocesses to stop cleanly, close the queue, and join workers.
    shutdown.store(true, Ordering::Release);
    push_hub.close_all();
    pause_all_active_downloads(cancel_flags, stop_modes);
    drop(dl_tx);
    for handle in dl_workers {
        if handle.join().is_err() {
            log_line(
                log,
                format_args!("spool-desktop: download worker thread panicked on shutdown"),
            );
        }
    }
    for handle in bg_threads {
        if handle.join().is_err() {
            log_line(
                log,
                format_args!("spool-desktop: background task thread panicked on shutdown"),
            );
        }
    }
}
