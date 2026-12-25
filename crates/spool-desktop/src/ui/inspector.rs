//! Right inspector pane for selected job details or selected media transcript and clips.

use rune::{El, col, icon, row, text};
use rune_kit::{Button, ButtonVariant, Divider};
use spool_protocol::{ClipRecord, JobRecord, JobState, MediaRecord, TranscriptRecord};

use crate::state::{AppState, Section, is_active_job};
use crate::theme::{METRICS, Paint};
use crate::ui::{format_bytes, format_duration, format_speed, format_timestamp_ms, icons, pill};

const REVEAL_LABEL: &str = if cfg!(target_os = "macos") {
    "Reveal in Finder"
} else {
    "Show in Files"
};

pub(crate) fn view(state: &AppState, p: Paint) -> El {
    let mut pane = col()
        .key("spool-inspector")
        .w(METRICS.inspector_w)
        .h_full()
        .min_h(0.0)
        .padding(METRICS.pad_outer)
        .gap(METRICS.gap_md)
        .fill(p.bg_base());

    match state.section {
        Section::QueueActive | Section::QueueCompleted | Section::QueueFailed => {
            if let Some(job) = state.selected_job() {
                let progress = state.progress.get(&job.id);
                pane = pane.child(job_inspector(job, progress, p));
            } else {
                pane = pane.child(empty_inspector("Select a job to inspect details.", p));
            }
        }
        Section::LibraryAll | Section::LibraryTranscripts => {
            if let Some(media) = state.selected_media() {
                let transcript = state.transcripts.get(&media.id);
                let clips = state.clips.get(&media.id).map(Vec::as_slice).unwrap_or(&[]);
                pane = pane.child(media_inspector(media, transcript, clips, p));
            } else {
                pane = pane.child(empty_inspector(
                    "Select a media item to view its transcript and clips.",
                    p,
                ));
            }
        }
        Section::Tools => {}
    }

    pane
}

fn empty_inspector(message: &str, p: Paint) -> El {
    text(message)
        .font(p.k.ty.small)
        .color(p.muted())
        .wrap()
        .w_full()
}

fn job_inspector(
    job: &JobRecord,
    progress: Option<&spool_protocol::ProgressEvent>,
    p: Paint,
) -> El {
    let provenance = match &job.source_agent {
        Some(agent) => format!("agent:{agent}"),
        None => "you".to_owned(),
    };

    let mut content = col()
        .w_full()
        .gap(METRICS.gap_sm)
        .child(text("Job Details").font(p.detail_title()).color(p.text()))
        .child(
            text(&job.url)
                .font(p.k.ty.small)
                .color(p.muted())
                .wrap()
                .w_full(),
        )
        .child(Divider::horizontal().build(p.k))
        .child(kv_row("State", job.state.as_str(), p))
        .child(kv_row("Preset", job.preset.as_str(), p))
        .child(kv_row("Source", &provenance, p));

    if let Some(ev) = progress {
        if let Some(pct) = ev.percent {
            content = content.child(kv_row("Progress", &format!("{pct}%"), p));
        }
        if let Some(speed) = ev.speed_bytes_per_sec {
            content = content.child(kv_row("Speed", &format_speed(speed), p));
        }
        if let Some(eta) = ev.eta_seconds {
            content = content.child(kv_row("ETA", &format!("{eta}s"), p));
        }
        if let Some(msg) = &ev.message {
            content = content.child(kv_row("Stream", msg, p));
        }
    }

    if let Some(output) = &job.output_path {
        content = content.child(kv_row("Output", output, p));
    }
    if let Some(err) = &job.error {
        let danger = p.danger_colors();
        content = content.child(
            col()
                .w_full()
                .padding(METRICS.pad_card)
                .radius(p.k.radius.sm)
                .fill(danger.bg)
                .border(METRICS.border_w, danger.border)
                .child(text(err).font(p.k.ty.mono).color(danger.fg).wrap().w_full()),
        );
    }

    let mut actions = row().w_full().flex_wrap().gap(METRICS.gap_sm);
    if let Some(output) = job.output_path.clone() {
        actions = actions
            .child(
                Button::new("Open")
                    .variant(ButtonVariant::Neutral)
                    .on_press(AppState::open_selected_job)
                    .build(p.k)
                    .key("inspector-open-job"),
            )
            .child(
                Button::new(REVEAL_LABEL)
                    .variant(ButtonVariant::Neutral)
                    .on_press(AppState::reveal_selected_job)
                    .build(p.k)
                    .key("inspector-reveal-job"),
            )
            .child(copy_path_button(output, "inspector-copy-job-path", p));
    }
    if is_active_job(job.state) {
        actions = actions.child(
            Button::new("Cancel")
                .variant(ButtonVariant::Danger)
                .on_press(AppState::cancel_selected_job)
                .build(p.k)
                .key("inspector-cancel-job"),
        );
    } else if matches!(job.state, JobState::Failed | JobState::Cancelled) {
        actions = actions.child(
            Button::new("Retry")
                .variant(ButtonVariant::Neutral)
                .on_press(AppState::retry_selected_job)
                .build(p.k)
                .key("inspector-retry-job"),
        );
    }

    content.child(actions)
}

fn media_inspector(
    media: &MediaRecord,
    transcript: Option<&TranscriptRecord>,
    clips: &[ClipRecord],
    p: Paint,
) -> El {
    let mut content = col()
        .w_full()
        .gap(METRICS.gap_sm)
        .child(
            text(&media.title)
                .font(p.detail_title())
                .color(p.text())
                .wrap()
                .w_full(),
        )
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(
                    text(media.uploader.as_deref().unwrap_or("Unknown"))
                        .font(p.k.ty.small)
                        .color(p.muted()),
                )
                .child(
                    text(format_bytes(media.size_bytes))
                        .font(p.k.ty.small)
                        .color(p.muted()),
                ),
        )
        .child(Divider::horizontal().build(p.k))
        .child(kv_row("Saved to", &media.file_path, p))
        .child(
            row()
                .w_full()
                .flex_wrap()
                .gap(METRICS.gap_sm)
                .child(
                    Button::new("Open")
                        .variant(ButtonVariant::Neutral)
                        .on_press(AppState::open_selected_media)
                        .build(p.k)
                        .key("inspector-open-media"),
                )
                .child(
                    Button::new(REVEAL_LABEL)
                        .variant(ButtonVariant::Neutral)
                        .on_press(AppState::reveal_selected_media)
                        .build(p.k)
                        .key("inspector-reveal-media"),
                )
                .child(copy_path_button(
                    media.file_path.clone(),
                    "inspector-copy-media-path",
                    p,
                )),
        )
        .child(Divider::horizontal().build(p.k));

    if !clips.is_empty() {
        let mut clips_box = col()
            .w_full()
            .gap(METRICS.gap_xs)
            .child(text("Clips").font(p.card_title()).color(p.text()));
        for clip in clips {
            let range_label = format!(
                "{} – {}",
                format_duration(clip.start_seconds),
                format_duration(clip.end_seconds)
            );
            let clip_path = clip.file_path.clone();
            let clip_name = std::path::Path::new(&clip.file_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&clip.file_path);
            clips_box = clips_box.child(
                row()
                    .key(format!("inspector-clip-{}", clip.id))
                    .w_full()
                    .padding(METRICS.pad_sm)
                    .radius(p.k.radius.sm)
                    .fill(p.bg_subtle())
                    .border(METRICS.border_w, p.border())
                    .items_center()
                    .gap(METRICS.gap_sm)
                    .on_press(move |s: &mut AppState, _tx: &mut rune::Tx| {
                        s.reveal_path(clip_path.clone());
                    })
                    .child(pill(&range_label, p.bg_base(), p.text(), p))
                    .child(
                        text(clip_name)
                            .font(p.k.ty.small)
                            .color(p.muted())
                            .grow(1.0)
                            .min_w(0.0),
                    ),
            );
        }
        content = content
            .child(clips_box)
            .child(Divider::horizontal().build(p.k));
    }

    let mut tr_box = col()
        .w_full()
        .gap(METRICS.gap_xs)
        .child(text("Transcript").font(p.card_title()).color(p.text()));
    if let Some(tr) = transcript {
        for seg in &tr.segments {
            tr_box = tr_box.child(
                row()
                    .w_full()
                    .gap(METRICS.gap_sm)
                    .padding(METRICS.pad_xs)
                    .child(
                        text(format_timestamp_ms(seg.start_ms))
                            .font(p.k.ty.small_medium)
                            .color(p.muted())
                            .w(METRICS.timestamp_w),
                    )
                    .child(
                        text(&seg.text)
                            .font(p.k.ty.small)
                            .color(p.text())
                            .wrap()
                            .grow(1.0)
                            .min_w(0.0),
                    ),
            );
        }
    } else {
        tr_box = tr_box.child(
            text("No transcript cached for this item.")
                .font(p.k.ty.small)
                .color(p.muted()),
        );
    }

    content.child(tr_box)
}

fn copy_path_button(path: String, key: &'static str, p: Paint) -> El {
    row()
        .key(key)
        .h_fit()
        .px(METRICS.pad_sm)
        .py(METRICS.pad_pill_y)
        .items_center()
        .gap(METRICS.gap_xs)
        .radius(p.k.radius.sm)
        .fill(p.bg_subtle())
        .border(METRICS.border_w, p.border())
        .on_press(move |s: &mut AppState, tx: &mut rune::Tx| {
            tx.copy(&path);
            s.notice = Some("Path copied to clipboard.".to_owned());
        })
        .child(icon(&icons::COPY, METRICS.icon_sm).color(p.text()))
        .child(text("Copy Path").font(p.k.ty.small_medium).color(p.text()))
}

fn kv_row(label: &str, value: &str, p: Paint) -> El {
    row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .child(
            text(label)
                .font(p.label())
                .color(p.muted())
                .w(METRICS.tool_name_w),
        )
        .child(
            text(value)
                .font(p.k.ty.mono)
                .color(p.text())
                .wrap()
                .grow(1.0)
                .min_w(0.0),
        )
}
