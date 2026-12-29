//! Reactive hook dispatch and dedicated hook runner worker.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender};

use spool_engine::{DEFAULT_HOOK_TIMEOUT, HookContext, run_hook_command};
use spool_protocol::{HookRecord, SpoolEvent};
use spool_store::SpoolStore;

use crate::coordinator::emit_hooks;
use crate::ipc::{EventPushHub, encode_spool_event};
use crate::{BackendEvent, SharedLog, SharedWaker, SpoolPaths, emit, log_line, now_ms};

pub(crate) type HookQueueItem = (HookRecord, HookContext);
pub(crate) type HookQueueTx = SyncSender<HookQueueItem>;

pub(crate) fn build_hook_context(store: &SpoolStore, event: &SpoolEvent) -> HookContext {
    let mut file_path = String::new();
    let mut url = String::new();
    if let Some(media_id) = event.media_id
        && let Ok(Some(media)) = store.get_media(media_id)
    {
        file_path = media.file_path;
        url = media.url;
    }
    let mut event_json = String::with_capacity(192);
    encode_spool_event(&mut event_json, event);
    HookContext {
        seq: event.seq,
        kind: event.kind.as_str().to_owned(),
        job_id: event.job_id.map_or_default(|id| id.to_string()),
        media_id: event.media_id.map_or_default(|id| id.to_string()),
        file_path,
        url,
        source: event.source.clone().unwrap_or_default(),
        detail: event.detail.clone().unwrap_or_default(),
        event_json,
    }
}

pub(crate) fn dispatch_hooks_for_events(
    store: &SpoolStore,
    hook_tx: &HookQueueTx,
    events: &[SpoolEvent],
    log: &SharedLog,
) {
    for event in events {
        let hooks = match store.list_enabled_hooks_for_kind(event.kind) {
            Ok(hooks) => hooks,
            Err(err) => {
                log_line(
                    log,
                    format_args!(
                        "spool-desktop: failed to query enabled hooks for {}: {err}",
                        event.kind
                    ),
                );
                continue;
            }
        };
        if hooks.is_empty() {
            continue;
        }
        let ctx = build_hook_context(store, event);
        for hook in hooks {
            if let Err(err) = hook_tx.try_send((hook, ctx.clone())) {
                log_line(
                    log,
                    format_args!("spool-desktop: failed to enqueue hook execution: {err}"),
                );
            }
        }
    }
}

pub(crate) fn broadcast_and_dispatch(
    push_hub: &EventPushHub,
    hook_tx: &HookQueueTx,
    store: &SpoolStore,
    log: &SharedLog,
) {
    let new_events = push_hub.broadcast_new_from_store(store, log);
    if !new_events.is_empty() {
        dispatch_hooks_for_events(store, hook_tx, &new_events, log);
    }
}

pub(crate) fn run_hook_worker<Img>(
    paths: &SpoolPaths,
    hook_rx: &Receiver<HookQueueItem>,
    evt_tx: &Sender<BackendEvent<Img>>,
    waker: &SharedWaker,
    log: &SharedLog,
    shutdown: &AtomicBool,
) {
    let store = match SpoolStore::open(&paths.db_path) {
        Ok(store) => store,
        Err(err) => {
            emit(
                evt_tx,
                waker,
                BackendEvent::Error(format!("Hook worker failed to open database: {err}")),
            );
            return;
        }
    };

    while let Ok((hook, ctx)) = hook_rx.recv() {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let (status, err_msg) =
            match run_hook_command(&hook.command, &ctx, DEFAULT_HOOK_TIMEOUT, Some(shutdown)) {
                Ok(_) => ("ok", None),
                Err(err) => ("error", Some(err.to_string())),
            };
        if let Err(err) = store.record_hook_run(hook.id, now_ms(), status, err_msg.as_deref()) {
            log_line(
                log,
                format_args!(
                    "spool-desktop: failed to record hook run for {}: {err}",
                    hook.id
                ),
            );
        }
        emit_hooks(&store, evt_tx, waker, log);
    }
}
