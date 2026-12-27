//! Events & Automations view: reactive hooks, manual trigger emitter, and recent durable events.

use rune::{El, Tx, col, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Placement, Select,
    SelectAppearance, TextInput,
};
use spool_protocol::{EventKind, HookRecord, SpoolEvent};

use crate::state::AppState;
use crate::theme::{METRICS, Paint};
use crate::ui::{format_relative_time, icons, pill, scroll_pane, status_pill};

const HOOK_EVENT_LABELS: &[&str] = &[
    "media_added",
    "transcript_missing",
    "transcript_saved",
    "clip_created",
    "sub_found",
    "trigger",
];

const CLI_WAIT_CMD: &str = "spool wait --kind media_added,transcript_missing --json";
const CLI_FOLLOW_CMD: &str = "spool events --follow --kind media_added";

pub(super) fn view(state: &AppState, p: Paint, layer: &mut Vec<El>) -> El {
    let header = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .px(METRICS.pad_outer)
        .pt(METRICS.pad_outer)
        .pb(METRICS.gap_sm)
        .child(
            text(state.section.heading())
                .font(p.page_title())
                .color(p.text())
                .grow(1.0),
        );

    let body = col()
        .w_full()
        .px(METRICS.pad_outer)
        .gap(METRICS.gap_md)
        .child(hooks_card(state, p, layer))
        .child(trigger_card(state, p))
        .child(recent_events_section(state, p));

    col()
        .key("events-pane")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(header)
        .child(scroll_pane("events-scroll-area", "events-scroll", body, p))
}

fn hooks_card(state: &AppState, p: Paint, layer: &mut Vec<El>) -> El {
    let event_select = Select::new("hooks-event-select", HOOK_EVENT_LABELS)
        .appearance(SelectAppearance::Field)
        .placement(Placement::BottomStart)
        .width(METRICS.hook_event_select_w)
        .label("Hook event kind")
        .current(Some(state.hook_event_label()))
        .open(state.hook_event_select_open)
        .on_toggle(|s: &mut AppState| {
            let next = !s.hook_event_select_open;
            s.close_selects();
            s.hook_event_select_open = next;
        })
        .on_close(|s: &mut AppState| s.hook_event_select_open = false)
        .on_choose(|s: &mut AppState, picked: &str, _tx: &mut Tx| {
            s.set_hook_event_by_label(picked);
        })
        .build(p.k, layer);

    let add_form = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .child(event_select)
        .child(
            TextInput::new(&state.hook_command_input)
                .label("Hook command")
                .placeholder("e.g. spool transcript {media_id} --from-audio --transcriber hex")
                .on_edit(|s: &mut AppState| &mut s.hook_command_input)
                .on_submit(|s: &mut AppState, _tx: &mut Tx| s.submit_add_hook())
                .build(p.k)
                .key("hooks-command-input")
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            Button::new("Add Hook")
                .variant(ButtonVariant::Contrast)
                .on_press(AppState::submit_add_hook)
                .build(p.k)
                .key("hooks-add-button"),
        );

    let helper_row = row()
        .w_full()
        .items_center()
        .flex_wrap()
        .gap(METRICS.gap_sm)
        .child(
            text("Tokens: {media_id} {file_path} {url} {detail} {event_json}")
                .font(p.k.ty.mono)
                .color(p.muted())
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            Button::new("Copy wait CLI")
                .variant(ButtonVariant::Ghost)
                .icon(&icons::COPY)
                .on_press(|s: &mut AppState, tx: &mut Tx| {
                    tx.copy(CLI_WAIT_CMD);
                    s.notice = Some("Copied spool wait CLI command.".to_owned());
                })
                .build(p.k)
                .key("hooks-copy-wait-cli"),
        )
        .child(
            Button::new("Copy follow CLI")
                .variant(ButtonVariant::Ghost)
                .icon(&icons::COPY)
                .on_press(|s: &mut AppState, tx: &mut Tx| {
                    tx.copy(CLI_FOLLOW_CMD);
                    s.notice = Some("Copied spool events --follow CLI command.".to_owned());
                })
                .build(p.k)
                .key("hooks-copy-follow-cli"),
        );

    let mut card = col()
        .key("events-hooks-card")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(p.k.radius.md)
        .fill(p.bg_subtle())
        .border(METRICS.border_w, p.border())
        .child(text("Event Hooks").font(p.card_title()).color(p.text()))
        .child(add_form)
        .child(helper_row);

    if state.hooks.is_empty() {
        card = card.child(
            text("No hooks configured yet. Commands run directly without a shell.")
                .font(p.k.ty.small)
                .color(p.muted()),
        );
    } else {
        for hook in &state.hooks {
            card = card.child(hook_row(hook, state.snapshot_now_ms, p));
        }
    }

    card
}

fn hook_row(hook: &HookRecord, now_ms: Option<i64>, p: Paint) -> El {
    let hook_id = hook.id;
    let toggle_label = if hook.enabled { "On" } else { "Off" };
    let toggle_variant = if hook.enabled {
        ButtonVariant::Neutral
    } else {
        ButtonVariant::Ghost
    };

    let mut meta = row().w_full().items_center().gap(METRICS.gap_sm);
    if let Some(status) = hook.last_status.as_deref() {
        let colors = if status == "ok" {
            p.success_colors()
        } else {
            p.danger_colors()
        };
        let label = match (hook.last_run_at_ms, now_ms) {
            (Some(ms), Some(now)) => format!("{status} · {}", format_relative_time(ms, now)),
            _ => status.to_owned(),
        };
        meta = meta.child(status_pill(&label, colors, p));
    }
    if let Some(err) = hook.last_error.as_deref() {
        meta = meta.child(
            text(err)
                .font(p.k.ty.mono)
                .color(p.danger_colors().fg)
                .max_lines(1)
                .truncate_fade()
                .grow(1.0)
                .min_w(0.0),
        );
    }

    let mut content = col().grow(1.0).min_w(0.0).gap(METRICS.gap_xs).child(
        text(&hook.command)
            .font(p.k.ty.mono)
            .color(if hook.enabled { p.text() } else { p.muted() })
            .max_lines(1)
            .truncate_fade()
            .w_full(),
    );
    if hook.last_status.is_some() || hook.last_error.is_some() {
        content = content.child(meta);
    }

    row()
        .key(format!("hook-row-{hook_id}"))
        .w_full()
        .padding(METRICS.pad_sm)
        .gap(METRICS.gap_sm)
        .items_center()
        .radius(p.k.radius.sm)
        .fill(p.bg_base())
        .border(METRICS.border_w, p.border())
        .child(
            Button::new(toggle_label)
                .variant(toggle_variant)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut AppState| s.toggle_hook(hook_id))
                .build(p.k)
                .key(format!("hook-toggle-{hook_id}")),
        )
        .child(pill(hook.event_kind.as_str(), p.bg_elevated(), p.text(), p))
        .child(content)
        .child(
            Button::new("Test")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut AppState| s.test_hook(hook_id))
                .build(p.k)
                .key(format!("hook-test-{hook_id}")),
        )
        .child(
            IconButton::new(&icons::TRASH)
                .variant(IconButtonVariant::GhostDanger)
                .control_size(ControlSize::Small)
                .help("Delete Hook")
                .on_press(move |s: &mut AppState| s.delete_hook(hook_id))
                .build(p.k)
                .key(format!("hook-delete-{hook_id}")),
        )
}

fn trigger_card(state: &AppState, p: Paint) -> El {
    col()
        .key("events-trigger-card")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(p.k.radius.md)
        .fill(p.bg_subtle())
        .border(METRICS.border_w, p.border())
        .child(text("Emit Trigger").font(p.card_title()).color(p.text()))
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(
                    TextInput::new(&state.trigger_source_input)
                        .label("Trigger source")
                        .placeholder("ui")
                        .width(Some(METRICS.trigger_source_w))
                        .on_edit(|s: &mut AppState| &mut s.trigger_source_input)
                        .on_submit(|s: &mut AppState, _tx: &mut Tx| s.submit_emit_trigger())
                        .build(p.k)
                        .key("trigger-source-input"),
                )
                .child(
                    TextInput::new(&state.trigger_detail_input)
                        .label("Trigger detail")
                        .placeholder("Optional detail or JSON payload...")
                        .on_edit(|s: &mut AppState| &mut s.trigger_detail_input)
                        .on_submit(|s: &mut AppState, _tx: &mut Tx| s.submit_emit_trigger())
                        .build(p.k)
                        .key("trigger-detail-input")
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(
                    Button::new("Emit")
                        .variant(ButtonVariant::Neutral)
                        .on_press(AppState::submit_emit_trigger)
                        .build(p.k)
                        .key("trigger-emit-button"),
                ),
        )
}

fn recent_events_section(state: &AppState, p: Paint) -> El {
    let header = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .child(text("Recent Events").font(p.card_title()).color(p.text()))
        .child(
            text(format!("{}", state.recent_events.len()))
                .font(p.k.ty.small)
                .color(p.muted())
                .grow(1.0),
        )
        .child(
            Button::new("Prune")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(AppState::prune_events)
                .build(p.k)
                .key("events-prune-button"),
        )
        .child(
            Button::new("Clear")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .disabled(state.recent_events.is_empty())
                .on_press(AppState::clear_events)
                .build(p.k)
                .key("events-clear-button"),
        );

    let mut section = col()
        .key("events-recent-section")
        .w_full()
        .gap(METRICS.gap_xs)
        .child(header);

    if state.recent_events.is_empty() {
        section = section.child(
            col()
                .w_full()
                .padding(METRICS.pad_card)
                .radius(p.k.radius.md)
                .fill(p.bg_subtle())
                .border(METRICS.border_w, p.border())
                .child(
                    text("No events recorded yet. Queue a grab or emit a trigger above.")
                        .font(p.k.ty.small)
                        .color(p.muted()),
                ),
        );
    } else {
        for event in &state.recent_events {
            section = section.child(event_row(event, state.snapshot_now_ms, p));
        }
    }

    section
}

fn event_row(event: &SpoolEvent, now_ms: Option<i64>, p: Paint) -> El {
    let badge = match event.kind {
        EventKind::TranscriptMissing => status_pill(event.kind.as_str(), p.warning_colors(), p),
        EventKind::MediaAdded | EventKind::TranscriptSaved | EventKind::ClipCreated => {
            status_pill(event.kind.as_str(), p.success_colors(), p)
        }
        EventKind::Trigger | EventKind::SubFound => {
            status_pill(event.kind.as_str(), p.info_colors(), p)
        }
        EventKind::JobQueued | EventKind::JobStateChanged | EventKind::MediaDeleted => {
            pill(event.kind.as_str(), p.bg_base(), p.muted(), p)
        }
    };

    let mut summary = String::new();
    if let Some(src) = event.source.as_deref().filter(|s| !s.is_empty()) {
        summary.push_str(src);
    }
    if let Some(detail) = event.detail.as_deref().filter(|d| !d.is_empty()) {
        if !summary.is_empty() {
            summary.push_str(" · ");
        }
        summary.push_str(detail);
    }
    if summary.is_empty()
        && let Some(media_id) = event.media_id
    {
        summary = media_id.to_string();
    } else if summary.is_empty()
        && let Some(job_id) = event.job_id
    {
        summary = job_id.to_string();
    }

    let time_label = now_ms.map_or_else(
        || "—".to_owned(),
        |now| format_relative_time(event.at_ms, now),
    );

    row()
        .key(format!("event-row-{}", event.seq))
        .w_full()
        .padding(METRICS.pad_sm)
        .gap(METRICS.gap_sm)
        .items_center()
        .radius(p.k.radius.sm)
        .fill(p.bg_subtle())
        .border(METRICS.border_w, p.border())
        .child(
            text(format!("#{}", event.seq))
                .font(p.k.ty.mono)
                .color(p.muted())
                .w(METRICS.event_seq_w),
        )
        .child(badge)
        .child(
            text(summary)
                .font(p.k.ty.mono)
                .color(p.text())
                .max_lines(1)
                .truncate_fade()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            text(time_label)
                .font(p.k.ty.small)
                .color(p.muted())
                .w(METRICS.event_time_w),
        )
}
