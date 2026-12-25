//! Queue list pane showing jobs, progress bars, speed/ETA, and provenance pills.

use rune::{El, col, el, row, text};
use spool_protocol::{JobRecord, JobState, ProgressEvent};

use crate::state::AppState;
use crate::theme::{METRICS, Paint};
use crate::ui::{format_speed, pill, status_pill};

pub(crate) fn view(state: &AppState, p: Paint) -> El {
    let jobs = state.filtered_jobs();

    let mut list = col()
        .key("queue-list")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .padding(METRICS.pad_outer)
        .gap(METRICS.gap_sm)
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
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
                ),
        );

    if jobs.is_empty() {
        list = list.child(
            col()
                .w_full()
                .padding(METRICS.pad_outer)
                .radius(p.k.radius.md)
                .fill(p.bg_subtle())
                .border(METRICS.border_w, p.border())
                .gap(METRICS.gap_xs)
                .child(
                    text("No jobs in this view.")
                        .font(p.card_title())
                        .color(p.text()),
                )
                .child(
                    text("Paste a URL in the top bar and click Grab to start a download.")
                        .font(p.k.ty.small)
                        .color(p.muted()),
                ),
        );
        return list;
    }

    for job in jobs {
        let selected = state.selected_job_id == Some(job.id);
        let progress = state.progress.get(&job.id);
        list = list.child(job_row(job, progress, selected, p));
    }

    list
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

    let mut card = col()
        .key(format!("job-row-{job_id}"))
        .w_full()
        .min_h(METRICS.row_h)
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_xs)
        .radius(p.k.radius.md)
        .fill(bg)
        .border(METRICS.border_w, border)
        .on_press(move |s: &mut AppState, _tx: &mut rune::Tx| {
            s.selected_job_id = Some(job_id);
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
            meta = meta.child(text(msg).font(p.k.ty.small).color(p.muted()).grow(1.0));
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
