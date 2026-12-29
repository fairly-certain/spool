//! Queue tab: compact header, Grab form with quality/format chips, and live job list.

use rune::{El, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, TextInput};
use spool_protocol::{JobRecord, JobState, OutputFormat, ProgressEvent, VideoQuality};

use crate::config::{DEFAULT_ENDPOINT, TERMUX_BATTERY_ACTION_URL, TERMUX_START_ACTION_URL};
use crate::state::{
    AppState, ConnectionState, Tab, is_active_job, is_dns_background_error, is_retryable_job,
    job_count_label, job_display_title,
};
use crate::theme::{METRICS, Paint};
use crate::ui::{
    chip_button, connection_pill, format_bytes, format_duration, format_speed, icons, scroll_pane,
    status_pill,
};

const QUALITY_CHIPS: &[(VideoQuality, &str, &str)] = &[
    (VideoQuality::Best, "Best", "quality-best"),
    (VideoQuality::Fhd1080p, "1080p", "quality-1080p"),
    (VideoQuality::Hd720p, "720p", "quality-720p"),
    (VideoQuality::AudioOnly, "Audio", "quality-audio"),
];

const FORMAT_CHIPS: &[(OutputFormat, &str, &str)] = &[
    (OutputFormat::Auto, "Auto", "format-auto"),
    (OutputFormat::Mp4, "MP4", "format-mp4"),
    (OutputFormat::M4a, "M4A", "format-m4a"),
    (OutputFormat::Mp3, "MP3", "format-mp3"),
];

pub(crate) fn view(state: &AppState, p: Paint) -> El {
    let header = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .px(METRICS.pad_outer)
        .pt(METRICS.pad_outer)
        .pb(METRICS.gap_sm)
        .child(icon(&icons::BRAND, METRICS.icon_brand).color(p.accent()))
        .child(
            text("Spool")
                .font(p.screen_title())
                .color(p.text())
                .grow(1.0),
        )
        .child(connection_pill(&state.connection, p));

    let has_terminal_jobs = state.jobs.iter().any(|j| j.state.is_terminal());
    let mut queue_header = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .child(
            text("Queue")
                .font(p.section_title())
                .color(p.text())
                .grow(1.0),
        )
        .child(
            text(job_count_label(state.jobs.len()))
                .font(p.caption())
                .color(p.muted()),
        );
    if has_terminal_jobs {
        queue_header = queue_header.child(
            Button::new("Clear")
                .variant(ButtonVariant::Neutral)
                .on_press(AppState::clear_queue)
                .build(p.k)
                .key("queue-clear-button"),
        );
    }

    let mut content = col().w_full().px(METRICS.pad_outer).gap(METRICS.gap_md);
    if matches!(state.connection, ConnectionState::Offline { .. })
        && state.config.endpoint_url == DEFAULT_ENDPOINT
    {
        content = content.child(waking_local_sandbox_card(p));
    } else if matches!(
        state.connection,
        ConnectionState::Connected {
            tools_ready: false,
            ..
        }
    ) {
        content = content.child(tools_missing_card(state.doctor_update_busy, p));
    }
    content = content.child(grab_card(state, p)).child(queue_header);

    if state.jobs.is_empty() {
        content = content.child(
            col()
                .w_full()
                .padding(METRICS.pad_outer)
                .gap(METRICS.gap_xs)
                .radius(METRICS.radius_md)
                .fill(p.bg_card())
                .border(METRICS.border_w, p.border())
                .child(text("Queue is empty").font(p.card_title()).color(p.text()))
                .child(
                    text("Paste a media URL above or share one into Spool from another app.")
                        .font(p.caption())
                        .color(p.muted())
                        .wrap(),
                ),
        );
    } else {
        let battery_restricted = state.config.endpoint_url == DEFAULT_ENDPOINT
            && state
                .host_status
                .as_ref()
                .is_some_and(|h| !h.termux_battery_unrestricted);
        for job in &state.jobs {
            content = content.child(job_card(
                job,
                state.progress.get(&job.id),
                battery_restricted,
                p,
            ));
        }
    }

    col()
        .key("queue-screen")
        .grow(1.0)
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(header)
        .child(scroll_pane("queue-scroll-area", "queue-scroll", content, p))
}

fn waking_local_sandbox_card(p: Paint) -> El {
    let info = p.info_colors();
    col()
        .key("queue-waking-card")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(METRICS.radius_md)
        .fill(info.bg)
        .border(METRICS.border_w, info.border)
        .child(
            text("Waking local sandbox...")
                .font(p.card_title())
                .color(info.fg),
        )
        .child(
            text("Tap Start Local Sandbox if Termux is not running yet.")
                .font(p.caption())
                .color(info.fg)
                .wrap(),
        )
        .child(
            row()
                .w_full()
                .flex_wrap()
                .gap(METRICS.gap_sm)
                .child(
                    Button::new("Start Local Sandbox")
                        .variant(ButtonVariant::Contrast)
                        .on_press(|s: &mut AppState, tx: &mut Tx| {
                            drop(tx.open_url(TERMUX_START_ACTION_URL));
                            s.error = None;
                            s.notice = Some("Starting local Spool sandbox in Termux...".to_owned());
                        })
                        .build(p.k)
                        .grow(1.0)
                        .key("queue-start-termux"),
                )
                .child(
                    Button::new("Open Sandbox")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut AppState| s.set_tab(Tab::Sandbox))
                        .build(p.k)
                        .grow(1.0)
                        .key("queue-open-sandbox-offline"),
                ),
        )
}

fn tools_missing_card(update_busy: bool, p: Paint) -> El {
    let warning = p.warning_colors();
    col()
        .key("queue-tools-warning")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(METRICS.radius_md)
        .fill(warning.bg)
        .border(METRICS.border_w, warning.border)
        .child(
            text("Sandbox tools missing. Update yt-dlp or check Sandbox settings.")
                .font(p.caption())
                .color(warning.fg)
                .wrap(),
        )
        .child(
            row()
                .w_full()
                .flex_wrap()
                .gap(METRICS.gap_sm)
                .child(
                    Button::new(if update_busy {
                        "Updating..."
                    } else {
                        "Update yt-dlp"
                    })
                    .variant(ButtonVariant::Contrast)
                    .disabled(update_busy)
                    .on_press(AppState::update_doctor)
                    .build(p.k)
                    .key("queue-update-ytdlp"),
                )
                .child(
                    Button::new("Open Sandbox")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut AppState| s.set_tab(Tab::Sandbox))
                        .build(p.k)
                        .key("queue-open-sandbox"),
                ),
        )
}

fn grab_card(state: &AppState, p: Paint) -> El {
    let mut quality_row = row().w_full().flex_wrap().gap(METRICS.gap_sm);
    for &(quality, label, key) in QUALITY_CHIPS {
        quality_row = quality_row.child(chip_button(
            key,
            label,
            state.quality == quality,
            move |s: &mut AppState| s.set_quality(quality),
            p,
        ));
    }

    let mut format_row = row().w_full().flex_wrap().gap(METRICS.gap_sm);
    for &(format, label, key) in FORMAT_CHIPS {
        format_row = format_row.child(chip_button(
            key,
            label,
            state.output_format == format,
            move |s: &mut AppState| s.set_output_format(format),
            p,
        ));
    }

    col()
        .key("grab-card")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_md)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border())
        .child(
            TextInput::new(&state.grab_url)
                .label("Media URL")
                .placeholder("https://...")
                .width(None)
                .height(METRICS.touch_h)
                .clear_button()
                .on_edit(|s: &mut AppState| &mut s.grab_url)
                .on_submit(|s: &mut AppState, _tx: &mut Tx| s.submit_grab())
                .build(p.k)
                .key("grab-url-input"),
        )
        .child(quality_row)
        .child(format_row)
        .child(
            Button::new(if state.grab_busy {
                "Grabbing..."
            } else {
                "Grab"
            })
            .variant(ButtonVariant::Contrast)
            .disabled(state.grab_busy)
            .on_press(AppState::submit_grab)
            .build(p.k)
            .key("grab-submit-button")
            .w_full()
            .h(METRICS.touch_h),
        )
}

fn job_card(
    job: &JobRecord,
    progress: Option<&ProgressEvent>,
    battery_restricted: bool,
    p: Paint,
) -> El {
    let state_colors = match job.state {
        JobState::Completed => p.success_colors(),
        JobState::Downloading | JobState::Probing | JobState::PostProcessing => p.info_colors(),
        JobState::Failed | JobState::Cancelled => p.danger_colors(),
        JobState::Queued | JobState::Paused => p.warning_colors(),
    };
    let job_id = job.id;

    let mut card = col()
        .key(format!("job-card-{}", job.id))
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border())
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(
                    text(job_display_title(job))
                        .font(p.card_title())
                        .color(p.text())
                        .max_lines(2)
                        .wrap()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(status_pill(job.state.as_str(), state_colors, p)),
        );

    if let Some(ev) = progress
        && is_active_job(job.state)
    {
        let ratio = Paint::progress_ratio(ev.percent);
        let mut meta_parts = Vec::new();
        if let Some(pct) = ev.percent {
            meta_parts.push(format!("{pct}%"));
        }
        if ev.bytes_downloaded > 0 {
            if let Some(total) = ev.total_bytes {
                meta_parts.push(format!(
                    "{} / {}",
                    format_bytes(ev.bytes_downloaded),
                    format_bytes(total)
                ));
            } else {
                meta_parts.push(format_bytes(ev.bytes_downloaded));
            }
        }
        if let Some(speed) = ev.speed_bytes_per_sec {
            meta_parts.push(format_speed(speed));
        }
        if let Some(eta) = ev.eta_seconds {
            meta_parts.push(format!("ETA {}", format_duration(eta)));
        }

        card = card.child(
            row()
                .w_full()
                .h(METRICS.progress_h)
                .radius(METRICS.radius_pill)
                .fill(p.bg_elevated())
                .child(
                    el().h_full()
                        .grow(ratio)
                        .radius(METRICS.radius_pill)
                        .fill(p.accent()),
                )
                .child(el().h_full().grow((1.0 - ratio).max(0.0))),
        );
        if !meta_parts.is_empty() {
            card = card.child(
                text(meta_parts.join(" · "))
                    .font(p.caption())
                    .color(p.muted()),
            );
        }
    }

    if let Some(err) = &job.error {
        let danger = p.danger_colors();
        card = card.child(
            col()
                .w_full()
                .padding(METRICS.pad_sm)
                .radius(METRICS.radius_sm)
                .fill(danger.bg)
                .border(METRICS.border_w, danger.border)
                .child(text(err).font(p.caption()).color(danger.fg).wrap()),
        );
        if battery_restricted && is_dns_background_error(err) {
            let warning = p.warning_colors();
            card = card.child(
                col()
                    .key(format!("queue-job-battery-hint-{job_id}"))
                    .w_full()
                    .padding(METRICS.pad_sm)
                    .gap(METRICS.gap_sm)
                    .radius(METRICS.radius_sm)
                    .fill(warning.bg)
                    .border(METRICS.border_w, warning.border)
                    .child(
                        text("Android may have paused Termux background networking. Set Termux battery usage to Unrestricted.")
                            .font(p.caption())
                            .color(warning.fg)
                            .wrap(),
                    )
                    .child(
                        Button::new("Open Termux Battery Settings")
                            .variant(ButtonVariant::Neutral)
                            .on_press(|s: &mut AppState, tx: &mut Tx| {
                                drop(tx.open_url(TERMUX_BATTERY_ACTION_URL));
                                s.notice = Some("Opening Termux battery settings...".to_owned());
                            })
                            .build(p.k)
                            .key(format!("queue-job-battery-btn-{job_id}")),
                    ),
            );
        }
    }

    if is_active_job(job.state) {
        card = card.child(
            row().w_full().justify_end().child(
                Button::new("Cancel")
                    .variant(ButtonVariant::Neutral)
                    .on_press(move |s: &mut AppState| s.cancel_job(job_id))
                    .build(p.k)
                    .key(format!("job-cancel-{job_id}")),
            ),
        );
    } else if is_retryable_job(job.state) {
        card = card.child(
            row().w_full().justify_end().child(
                Button::new("Retry")
                    .variant(ButtonVariant::Neutral)
                    .on_press(move |s: &mut AppState| s.retry_job(job_id))
                    .build(p.k)
                    .key(format!("job-retry-{job_id}")),
            ),
        );
    }

    card
}
