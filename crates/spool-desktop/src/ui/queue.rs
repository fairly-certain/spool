//! Queue list pane showing pseudo-row cards with thumbnails, progress, hover actions, and inline details.

use std::fmt::Write;

use rune::{El, HasPopup, Image, PopupItem, PopupMenu, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Divider, IconButton, IconButtonVariant};
use spool_protocol::{JobRecord, JobState, ProgressEvent};

use crate::state::{AppState, Section, is_active_job};
use crate::theme::{METRICS, Paint};
use crate::ui::{
    icons, push_meta_part, push_meta_sep, scroll_pane, status_pill, thumbnail_box, write_bytes,
    write_duration, write_speed,
};

const REVEAL_LABEL: &str = if cfg!(target_os = "macos") {
    "Reveal in Finder"
} else {
    "Show in Files"
};

pub(super) fn view(state: &AppState, p: Paint) -> El {
    let job_indices = state.filtered_job_indices();

    let mut header = row()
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
        )
        .child(
            text(format!("{} items", job_indices.len()))
                .font(p.k.ty.small)
                .color(p.muted()),
        );

    if !job_indices.is_empty() {
        match state.section {
            Section::QueueCompleted => {
                header = header.child(
                    Button::new("Clear Completed")
                        .variant(ButtonVariant::Neutral)
                        .on_press(AppState::clear_current_queue_section)
                        .build(p.k)
                        .key("queue-clear-completed"),
                );
            }
            Section::QueueFailed => {
                header = header.child(
                    Button::new("Clear Failed")
                        .variant(ButtonVariant::Neutral)
                        .on_press(AppState::clear_current_queue_section)
                        .build(p.k)
                        .key("queue-clear-failed"),
                );
            }
            Section::QueueActive
            | Section::LibraryAll
            | Section::LibraryTranscripts
            | Section::Subscriptions
            | Section::Events
            | Section::Tools => {}
        }
    }

    let mut rows = col().w_full().px(METRICS.pad_outer).gap(METRICS.gap_sm);

    if job_indices.is_empty() {
        let (title, hint) = match state.section {
            Section::QueueActive => (
                "No active downloads",
                "Paste a URL in the top bar and click Grab to start a download.",
            ),
            Section::QueueCompleted => (
                "No completed downloads yet",
                "Finished grabs appear here with quick open and reveal actions.",
            ),
            Section::QueueFailed => (
                "No failed downloads",
                "Failed or cancelled jobs appear here so you can retry them.",
            ),
            Section::LibraryAll
            | Section::LibraryTranscripts
            | Section::Subscriptions
            | Section::Events
            | Section::Tools => (
                "No jobs in this view",
                "Paste a URL in the top bar and click Grab to start a download.",
            ),
        };
        rows = rows.child(
            col()
                .w_full()
                .padding(METRICS.pad_outer)
                .radius(p.k.radius.md)
                .fill(p.bg_subtle())
                .border(METRICS.border_w, p.border())
                .gap(METRICS.gap_xs)
                .child(text(title).font(p.card_title()).color(p.text()))
                .child(text(hint).font(p.k.ty.small).color(p.muted()).wrap()),
        );
    } else {
        for &idx in job_indices {
            let Some(job) = state.jobs.get(idx) else {
                continue;
            };
            let selected = state.selected_job_id == Some(job.id);
            let hovered = state.hovered_job_id == Some(job.id);
            let expanded = state.expanded_job_id == Some(job.id);
            let missing_output =
                job.state == JobState::Completed && state.is_job_output_missing(job.id);
            let progress = state.progress.get(&job.id);
            let thumb = state.thumbnail(job.thumbnail_path.as_deref());
            rows = rows.child(job_row(
                job,
                progress,
                thumb,
                selected,
                hovered,
                expanded,
                missing_output,
                p,
            ));
        }
    }

    col()
        .key("queue-list")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(header)
        .child(scroll_pane("queue-scroll-area", "queue-scroll", rows, p))
}

#[expect(
    clippy::too_many_arguments,
    reason = "queue card builder receives job record, progress, thumbnail, interaction flags, missing output flag, and theme"
)]
fn job_row(
    job: &JobRecord,
    progress: Option<&ProgressEvent>,
    thumb: Option<&Image>,
    selected: bool,
    hovered: bool,
    expanded: bool,
    missing_output: bool,
    p: Paint,
) -> El {
    let job_id = job.id;
    let show_actions = hovered || selected || expanded;
    let bg = if selected {
        p.bg_elevated()
    } else {
        p.bg_subtle()
    };
    let border = if selected { p.accent() } else { p.border() };
    let state_colors = match job.state {
        JobState::Completed => p.success_colors(),
        JobState::Downloading | JobState::Probing | JobState::PostProcessing => p.info_colors(),
        JobState::Failed | JobState::Cancelled => p.danger_colors(),
        JobState::Queued | JobState::Paused => p.warning_colors(),
    };
    let provenance = job
        .source_agent
        .as_deref()
        .map_or_else(|| "you".to_owned(), |agent| format!("agent:{agent}"));

    let primary_title = job
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(&job.url);

    let mut meta_line = String::with_capacity(64);
    if let Some(uploader) = job.uploader.as_deref().filter(|u| !u.trim().is_empty()) {
        push_meta_part(&mut meta_line, uploader);
    }
    if let Some(duration) = job.duration_seconds {
        push_meta_sep(&mut meta_line);
        write_duration(&mut meta_line, duration);
    }
    push_meta_part(&mut meta_line, job.preset.as_str());
    push_meta_part(&mut meta_line, &provenance);

    let mut middle = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(METRICS.gap_xs)
        .child(
            text(primary_title)
                .font(p.card_title())
                .color(p.text())
                .max_lines(1)
                .elide_middle()
                .w_full(),
        )
        .child(
            text(meta_line)
                .font(p.k.ty.small)
                .color(p.muted())
                .max_lines(1)
                .truncate_fade()
                .w_full(),
        );

    if let Some(ev) = progress {
        let ratio = Paint::progress_ratio(ev.percent);
        let mut stats_line = String::with_capacity(64);
        if let Some(pct) = ev.percent {
            let res = write!(stats_line, "{pct}%");
            debug_assert!(res.is_ok(), "writing to String is infallible");
        } else {
            let label = match job.state {
                JobState::Probing => "Probing...",
                JobState::PostProcessing => "Finalising...",
                JobState::Paused => "Paused",
                JobState::Downloading | JobState::Queued => "Connecting...",
                JobState::Completed | JobState::Failed | JobState::Cancelled => "—",
            };
            stats_line.push_str(label);
        }
        if ev.bytes_downloaded > 0 {
            push_meta_sep(&mut stats_line);
            write_bytes(&mut stats_line, ev.bytes_downloaded);
            if let Some(total) = ev.total_bytes {
                stats_line.push_str(" / ");
                write_bytes(&mut stats_line, total);
            }
        }
        if job.state != JobState::Paused {
            if let Some(speed) = ev.speed_bytes_per_sec {
                push_meta_sep(&mut stats_line);
                write_speed(&mut stats_line, speed);
            }
            if let Some(eta) = ev.eta_seconds {
                push_meta_sep(&mut stats_line);
                stats_line.push_str("ETA ");
                write_duration(&mut stats_line, eta);
            }
        }
        if let Some(msg) = &ev.message {
            push_meta_part(&mut stats_line, msg);
        }

        let bar_fill = if job.state == JobState::Paused {
            p.warning_colors().fg
        } else {
            p.accent()
        };

        let bar = row()
            .w_full()
            .h(METRICS.progress_h)
            .radius(METRICS.radius_pill)
            .fill(p.bg_base())
            .child(
                el().grow(ratio)
                    .h(METRICS.progress_h)
                    .radius(METRICS.radius_pill)
                    .fill(bar_fill),
            )
            .child(el().grow(1.0 - ratio).h(METRICS.progress_h));

        middle = middle.child(bar).child(
            text(stats_line)
                .font(p.k.ty.small)
                .color(p.muted())
                .max_lines(1)
                .truncate_fade()
                .w_full(),
        );
    } else if !expanded && let Some(err) = &job.error {
        middle = middle.child(
            text(err)
                .font(p.k.ty.small)
                .color(p.danger_colors().fg)
                .max_lines(1)
                .truncate_fade()
                .w_full(),
        );
    }

    let mut right = row().shrink_by(0.0).items_center().gap(METRICS.gap_xs);
    if show_actions {
        right = right.child(job_action_buttons(job, expanded, p));
    }
    if missing_output {
        right = right.child(status_pill("missing", p.warning_colors(), p));
    }
    right = right.child(status_pill(job.state.as_str(), state_colors, p));

    let main_row = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_md)
        .child(thumbnail_box(thumb, p))
        .child(middle)
        .child(right);

    let mut card = col()
        .key(format!("job-row-{job_id}"))
        .w_full()
        .min_h(METRICS.row_h)
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(p.k.radius.md)
        .fill(bg)
        .hover_fill(p.bg_elevated())
        .border(METRICS.border_w, border)
        .has_popup(HasPopup::Menu)
        .on_hover_change(move |s: &mut AppState, inside: bool, _tx: &mut Tx| {
            if inside {
                s.hovered_job_id = Some(job_id);
            } else if s.hovered_job_id == Some(job_id) {
                s.hovered_job_id = None;
            }
        })
        .on_press(move |s: &mut AppState, _tx: &mut Tx| {
            if s.selected_job_id == Some(job_id) {
                s.toggle_job_expanded(job_id);
            } else {
                s.selected_job_id = Some(job_id);
            }
        })
        .on_double_press(move |s: &mut AppState| {
            s.selected_job_id = Some(job_id);
            s.open_job(job_id);
        })
        .on_secondary_press(move |s: &mut AppState, at, tx: &mut Tx| {
            let Some((job_state, has_output)) = s
                .jobs
                .iter()
                .find(|j| j.id == job_id)
                .map(|j| (j.state, j.output_path.is_some()))
            else {
                return;
            };
            s.selected_job_id = Some(job_id);
            let mut menu = PopupMenu::new();
            if has_output {
                menu = menu
                    .item(PopupItem::new("open", "Open"))
                    .item(PopupItem::new("reveal", REVEAL_LABEL));
            }
            menu = menu.item(PopupItem::new("copy-url", "Copy URL"));
            if has_output {
                menu = menu.item(PopupItem::new("copy-path", "Copy Path"));
            }
            menu = menu.item(PopupItem::new("inspect", "Open Inspector"));
            if is_active_job(job_state) {
                menu = menu.separator();
                if matches!(job_state, JobState::Downloading | JobState::Probing) {
                    menu = menu.item(PopupItem::new("pause", "Pause"));
                } else if job_state == JobState::Paused {
                    menu = menu.item(PopupItem::new("resume", "Resume"));
                }
                menu = menu.item(PopupItem::new("cancel", "Cancel"));
            } else if job_state.is_terminal() {
                menu = menu.separator();
                if matches!(job_state, JobState::Failed | JobState::Cancelled) {
                    menu = menu.item(PopupItem::new("retry", "Retry"));
                }
                menu = menu.item(PopupItem::new("remove", "Remove from Queue"));
            }

            tx.popup_menu(
                menu,
                at,
                move |st: &mut AppState, picked, tx: &mut Tx| match picked {
                    Some("open") => st.open_job(job_id),
                    Some("reveal") => st.reveal_job(job_id),
                    Some("copy-url") => st.copy_job_url(job_id, tx),
                    Some("copy-path") => st.copy_job_path(job_id, tx),
                    Some("inspect") => {
                        st.selected_job_id = Some(job_id);
                        st.inspector_open = true;
                    }
                    Some("pause") => st.pause_job(job_id),
                    Some("resume") => st.resume_job(job_id),
                    Some("cancel") => st.cancel_job(job_id),
                    Some("retry") => st.retry_job(job_id),
                    Some("remove") => st.delete_job(job_id),
                    _ => {}
                },
            );
        })
        .child(main_row);

    if expanded {
        card = card
            .child(Divider::horizontal().build(p.k))
            .child(job_details(job, &provenance, p));
    }

    card
}

fn job_action_buttons(job: &JobRecord, expanded: bool, p: Paint) -> El {
    let job_id = job.id;
    let chevron = if expanded {
        &icons::CHEVRON_UP
    } else {
        &icons::CHEVRON_DOWN
    };
    let expand_help = if expanded {
        "Collapse details"
    } else {
        "Expand details"
    };

    let mut bar = row().items_center().gap(METRICS.gap_xs);

    if job.state == JobState::Completed {
        if job.output_path.is_some() {
            bar = bar
                .child(
                    IconButton::new(&icons::PLAY)
                        .variant(IconButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .help("Open")
                        .on_press(move |s: &mut AppState| s.open_job(job_id))
                        .build(p.k)
                        .key(format!("job-open-{job_id}")),
                )
                .child(
                    IconButton::new(&icons::FOLDER)
                        .variant(IconButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .help(REVEAL_LABEL)
                        .on_press(move |s: &mut AppState| s.reveal_job(job_id))
                        .build(p.k)
                        .key(format!("job-reveal-{job_id}")),
                )
                .child(
                    IconButton::new(&icons::COPY)
                        .variant(IconButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .help("Copy Path")
                        .on_press(move |s: &mut AppState, tx: &mut Tx| {
                            s.copy_job_path(job_id, tx);
                        })
                        .build(p.k)
                        .key(format!("job-copy-{job_id}")),
                );
        }
        bar = bar
            .child(
                IconButton::new(chevron)
                    .variant(IconButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .help(expand_help)
                    .on_press(move |s: &mut AppState| s.toggle_job_expanded(job_id))
                    .build(p.k)
                    .key(format!("job-expand-{job_id}")),
            )
            .child(
                IconButton::new(&icons::TRASH)
                    .variant(IconButtonVariant::GhostDanger)
                    .control_size(ControlSize::Small)
                    .help("Remove from Queue")
                    .on_press(move |s: &mut AppState| s.delete_job(job_id))
                    .build(p.k)
                    .key(format!("job-remove-{job_id}")),
            );
    } else if is_active_job(job.state) {
        if job.state == JobState::Paused {
            bar = bar.child(
                IconButton::new(&icons::PLAY)
                    .variant(IconButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .help("Resume")
                    .on_press(move |s: &mut AppState| s.resume_job(job_id))
                    .build(p.k)
                    .key(format!("job-resume-{job_id}")),
            );
        } else if matches!(job.state, JobState::Downloading | JobState::Probing) {
            bar = bar.child(
                IconButton::new(&icons::PAUSE)
                    .variant(IconButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .help("Pause")
                    .on_press(move |s: &mut AppState| s.pause_job(job_id))
                    .build(p.k)
                    .key(format!("job-pause-{job_id}")),
            );
        }
        bar = bar
            .child(
                IconButton::new(chevron)
                    .variant(IconButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .help(expand_help)
                    .on_press(move |s: &mut AppState| s.toggle_job_expanded(job_id))
                    .build(p.k)
                    .key(format!("job-expand-{job_id}")),
            )
            .child(
                IconButton::new(&icons::CLOSE)
                    .variant(IconButtonVariant::GhostDanger)
                    .control_size(ControlSize::Small)
                    .help("Cancel")
                    .on_press(move |s: &mut AppState| s.cancel_job(job_id))
                    .build(p.k)
                    .key(format!("job-cancel-{job_id}")),
            );
    } else {
        bar = bar
            .child(
                IconButton::new(&icons::REFRESH)
                    .variant(IconButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .help("Retry")
                    .on_press(move |s: &mut AppState| s.retry_job(job_id))
                    .build(p.k)
                    .key(format!("job-retry-{job_id}")),
            )
            .child(
                IconButton::new(chevron)
                    .variant(IconButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .help(expand_help)
                    .on_press(move |s: &mut AppState| s.toggle_job_expanded(job_id))
                    .build(p.k)
                    .key(format!("job-expand-{job_id}")),
            )
            .child(
                IconButton::new(&icons::TRASH)
                    .variant(IconButtonVariant::GhostDanger)
                    .control_size(ControlSize::Small)
                    .help("Remove from Queue")
                    .on_press(move |s: &mut AppState| s.delete_job(job_id))
                    .build(p.k)
                    .key(format!("job-remove-{job_id}")),
            );
    }

    bar
}

fn job_details(job: &JobRecord, provenance: &str, p: Paint) -> El {
    let mut details = col()
        .w_full()
        .gap(METRICS.gap_xs)
        .child(detail_kv("URL", &job.url, false, p));

    if let Some(output) = &job.output_path {
        details = details.child(detail_kv("Saved to", output, true, p));
    }

    details = details
        .child(detail_kv("Preset", job.preset.as_str(), false, p))
        .child(detail_kv("Source", provenance, false, p));

    if let Some(err) = &job.error {
        let danger = p.danger_colors();
        let mut err_box = col()
            .w_full()
            .padding(METRICS.pad_sm)
            .gap(METRICS.gap_sm)
            .radius(p.k.radius.sm)
            .fill(danger.bg)
            .border(METRICS.border_w, danger.border)
            .child(text(err).font(p.k.ty.mono).color(danger.fg).wrap().w_full());
        if is_auth_or_cookie_error(err) {
            let job_id = job.id;
            err_box = err_box.child(
                row()
                    .w_full()
                    .items_center()
                    .gap(METRICS.gap_sm)
                    .child(
                        Button::new("Cookie settings")
                            .variant(ButtonVariant::Neutral)
                            .control_size(ControlSize::Small)
                            .on_press(AppState::open_cookie_settings)
                            .build(p.k)
                            .key(format!("job-cookie-settings-{job_id}")),
                    )
                    .child(
                        Button::new("Retry")
                            .variant(ButtonVariant::Ghost)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut AppState| s.retry_job(job_id))
                            .build(p.k)
                            .key(format!("job-err-retry-{job_id}")),
                    ),
            );
        }
        details = details.child(err_box);
    }

    details
}

fn is_auth_or_cookie_error(err: &str) -> bool {
    if !matches!(
        spool_core::classify_ytdlp_error(err),
        spool_core::YtdlpErrorClass::Other
    ) {
        return true;
    }
    let lower = err.to_ascii_lowercase();
    lower.contains("authentication required") || lower.contains("cookie access error")
}

fn detail_kv(label: &str, value: &str, elide_path: bool, p: Paint) -> El {
    let val = if elide_path {
        text(value)
            .font(p.k.ty.mono)
            .color(p.text())
            .max_lines(1)
            .elide_head()
            .grow(1.0)
            .min_w(0.0)
    } else {
        text(value)
            .font(p.k.ty.mono)
            .color(p.text())
            .wrap()
            .grow(1.0)
            .min_w(0.0)
    };
    row()
        .w_full()
        .gap(METRICS.gap_sm)
        .child(
            text(label)
                .font(p.label())
                .color(p.muted())
                .w(METRICS.inspector_label_w),
        )
        .child(val)
}
