//! Queue list pane showing jobs, progress bars, speed/ETA, provenance pills, and context menus.

use rune::{El, HasPopup, PopupItem, PopupMenu, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant};
use spool_protocol::{JobRecord, JobState, ProgressEvent};

use crate::state::{AppState, Section, is_active_job};
use crate::theme::{METRICS, Paint};
use crate::ui::{format_speed, pill, scroll_pane, status_pill};

const REVEAL_LABEL: &str = if cfg!(target_os = "macos") {
    "Reveal in Finder"
} else {
    "Show in Files"
};

pub(crate) fn view(state: &AppState, p: Paint) -> El {
    let jobs = state.filtered_jobs();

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
            text(format!("{} items", jobs.len()))
                .font(p.k.ty.small)
                .color(p.muted()),
        );

    if !jobs.is_empty() {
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
            _ => {}
        }
    }

    let mut rows = col().w_full().px(METRICS.pad_outer).gap(METRICS.gap_sm);

    if jobs.is_empty() {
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
            _ => (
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
        for job in jobs {
            let selected = state.selected_job_id == Some(job.id);
            let progress = state.progress.get(&job.id);
            rows = rows.child(job_row(job, progress, selected, p));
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

fn job_row(job: &JobRecord, progress: Option<&ProgressEvent>, selected: bool, p: Paint) -> El {
    let job_id = job.id;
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
    let provenance = match &job.source_agent {
        Some(agent) => format!("agent:{agent}"),
        None => "you".to_owned(),
    };

    let url_for_menu = job.url.clone();
    let output_for_menu = job.output_path.clone();
    let output_for_dbl = job.output_path.clone();
    let job_state = job.state;

    let mut card = col()
        .key(format!("job-row-{job_id}"))
        .w_full()
        .min_h(METRICS.row_h)
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_xs)
        .radius(p.k.radius.md)
        .fill(bg)
        .hover_fill(p.bg_elevated())
        .border(METRICS.border_w, border)
        .has_popup(HasPopup::Menu)
        .on_press(move |s: &mut AppState, _tx: &mut Tx| {
            s.selected_job_id = Some(job_id);
        })
        .on_double_press(move |s: &mut AppState| {
            s.selected_job_id = Some(job_id);
            if let Some(path) = &output_for_dbl {
                s.open_path(path.clone());
            }
        })
        .on_secondary_press(move |s: &mut AppState, at, tx: &mut Tx| {
            s.selected_job_id = Some(job_id);
            let mut menu = PopupMenu::new();
            if output_for_menu.is_some() {
                menu = menu
                    .item(PopupItem::new("open", "Open"))
                    .item(PopupItem::new("reveal", REVEAL_LABEL));
            }
            menu = menu.item(PopupItem::new("copy-url", "Copy URL"));
            if output_for_menu.is_some() {
                menu = menu.item(PopupItem::new("copy-path", "Copy Path"));
            }
            if is_active_job(job_state) {
                menu = menu.separator().item(PopupItem::new("cancel", "Cancel"));
            } else if job_state.is_terminal() {
                menu = menu.separator();
                if matches!(job_state, JobState::Failed | JobState::Cancelled) {
                    menu = menu.item(PopupItem::new("retry", "Retry"));
                }
                menu = menu.item(PopupItem::new("remove", "Remove from Queue"));
            }

            let url_pick = url_for_menu.clone();
            let path_pick = output_for_menu.clone();
            tx.popup_menu(
                menu,
                at,
                move |st: &mut AppState, picked, tx: &mut Tx| match picked {
                    Some("open") => {
                        if let Some(path) = &path_pick {
                            st.open_path(path.clone());
                        }
                    }
                    Some("reveal") => {
                        if let Some(path) = &path_pick {
                            st.reveal_path(path.clone());
                        }
                    }
                    Some("copy-url") => {
                        tx.copy(&url_pick);
                        st.notice = Some("URL copied to clipboard.".to_owned());
                    }
                    Some("copy-path") => {
                        if let Some(path) = &path_pick {
                            tx.copy(path);
                            st.notice = Some("Path copied to clipboard.".to_owned());
                        }
                    }
                    Some("cancel") => st.cancel_job(job_id),
                    Some("retry") => st.retry_job(job_id),
                    Some("remove") => st.delete_job(job_id),
                    _ => {}
                },
            );
        })
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(
                    text(&job.url)
                        .font(p.card_title())
                        .color(p.text())
                        .max_lines(1)
                        .elide_middle()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(pill(job.preset.as_str(), p.bg_base(), p.muted(), p))
                .child(pill(&provenance, p.bg_base(), p.text(), p))
                .child(status_pill(job.state.as_str(), state_colors, p)),
        );

    if let Some(ev) = progress {
        let ratio = Paint::progress_ratio(ev.percent);
        let pct_label = ev
            .percent
            .map_or_else(|| "—".to_owned(), |pct| format!("{pct}%"));
        let speed_label = ev
            .speed_bytes_per_sec
            .map_or_else(String::new, format_speed);
        let eta_label = ev
            .eta_seconds
            .map_or_else(String::new, |eta| format!("ETA {eta}s"));

        let mut meta = row()
            .w_full()
            .items_center()
            .gap(METRICS.gap_md)
            .child(text(pct_label).font(p.k.ty.small_medium).color(p.text()));
        if !speed_label.is_empty() {
            meta = meta.child(text(speed_label).font(p.k.ty.small).color(p.muted()));
        }
        if !eta_label.is_empty() {
            meta = meta.child(text(eta_label).font(p.k.ty.small).color(p.muted()));
        }
        if let Some(msg) = &ev.message {
            meta = meta.child(
                text(msg)
                    .font(p.k.ty.small)
                    .color(p.muted())
                    .max_lines(1)
                    .truncate_fade()
                    .grow(1.0)
                    .min_w(0.0),
            );
        }

        let bar = row()
            .w_full()
            .h(METRICS.progress_h)
            .radius(METRICS.radius_pill)
            .fill(p.bg_base())
            .child(
                el().grow(ratio)
                    .h(METRICS.progress_h)
                    .radius(METRICS.radius_pill)
                    .fill(p.accent()),
            )
            .child(el().grow(1.0 - ratio).h(METRICS.progress_h));

        card = card.child(bar).child(meta);
    } else if let Some(err) = &job.error {
        card = card.child(
            text(err)
                .font(p.k.ty.small)
                .color(p.danger_colors().fg)
                .wrap()
                .w_full(),
        );
    }

    card
}
