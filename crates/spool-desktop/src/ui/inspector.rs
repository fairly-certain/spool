//! Right inspector pane for selected job details or selected media transcript and clips.

use rune::{El, HasPopup, PopupItem, PopupMenu, Tx, col, el, icon, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Divider, IconButton, IconButtonVariant, TextInput,
};
use spool_protocol::{ClipRecord, JobRecord, JobState, MediaRecord, TranscriptRecord};

use crate::state::{AppState, LocalTranscriber, Section, is_active_job};
use crate::theme::{METRICS, Paint};
use crate::ui::{
    format_bytes, format_duration, format_speed, format_timestamp_ms, icons, pill, scroll_pane,
    status_pill,
};

const TRANSCRIPT_INITIAL_SEGMENTS: usize = 80;

const REVEAL_LABEL: &str = if cfg!(target_os = "macos") {
    "Reveal in Finder"
} else {
    "Show in Files"
};

pub(super) fn view(state: &AppState, p: Paint) -> El {
    let body = match state.section {
        Section::QueueActive | Section::QueueCompleted | Section::QueueFailed => {
            state.selected_job().map_or_else(
                || empty_inspector("Select a job to inspect details.", p),
                |job| job_inspector(job, state.progress.get(&job.id), p),
            )
        }
        Section::LibraryAll | Section::LibraryTranscripts => state.selected_media().map_or_else(
            || empty_inspector("Select a media item to view its transcript and clips.", p),
            |media| {
                let meta = state.media_meta.get(&media.id);
                let has_transcript = meta.is_some_and(|m| m.has_transcript);
                let details = state.media_details.get(&media.id);
                let transcript = details.and_then(|d| d.transcript.as_ref());
                let clips = details.map_or(&[][..], |d| d.clips.as_slice());
                media_inspector(state, media, has_transcript, transcript, clips, p)
            },
        ),
        Section::Subscriptions | Section::Events | Section::Tools => el(),
    };

    let content = col().w_full().padding(METRICS.pad_outer).child(body);

    col()
        .key("spool-inspector")
        .w(METRICS.inspector_w)
        .h_full()
        .min_h(0.0)
        .fill(p.bg_base())
        .child(scroll_pane(
            "inspector-scroll-area",
            "inspector-scroll",
            content,
            p,
        ))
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
    let provenance = job
        .source_agent
        .as_deref()
        .map_or_else(|| "you".to_owned(), |agent| format!("agent:{agent}"));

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
        .child(kv_row("State", job.state.as_str(), false, p))
        .child(kv_row("Preset", job.preset.as_str(), false, p))
        .child(kv_row("Source", &provenance, false, p));

    if let Some(ev) = progress {
        if let Some(pct) = ev.percent {
            content = content.child(kv_row("Progress", &format!("{pct}%"), false, p));
        }
        if ev.bytes_downloaded > 0 {
            let bytes_label = ev.total_bytes.map_or_else(
                || format_bytes(ev.bytes_downloaded),
                |total| {
                    format!(
                        "{} / {}",
                        format_bytes(ev.bytes_downloaded),
                        format_bytes(total)
                    )
                },
            );
            content = content.child(kv_row("Downloaded", &bytes_label, false, p));
        }
        if job.state != JobState::Paused {
            if let Some(speed) = ev.speed_bytes_per_sec {
                content = content.child(kv_row("Speed", &format_speed(speed), false, p));
            }
            if let Some(eta) = ev.eta_seconds {
                content = content.child(kv_row("ETA", &format_duration(eta), false, p));
            }
        }
        if let Some(msg) = &ev.message {
            content = content.child(kv_row("Stream", msg, false, p));
        }
    }

    if let Some(output) = &job.output_path {
        content = content.child(kv_row("Output", output, true, p));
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
        if job.state == JobState::Paused {
            actions = actions.child(
                Button::new("Resume")
                    .variant(ButtonVariant::Neutral)
                    .on_press(AppState::resume_selected_job)
                    .build(p.k)
                    .key("inspector-resume-job"),
            );
        } else if matches!(job.state, JobState::Downloading | JobState::Probing) {
            actions = actions.child(
                Button::new("Pause")
                    .variant(ButtonVariant::Neutral)
                    .on_press(AppState::pause_selected_job)
                    .build(p.k)
                    .key("inspector-pause-job"),
            );
        }
        actions = actions.child(
            Button::new("Cancel")
                .variant(ButtonVariant::Danger)
                .on_press(AppState::cancel_selected_job)
                .build(p.k)
                .key("inspector-cancel-job"),
        );
    } else if job.state.is_terminal() {
        if matches!(job.state, JobState::Failed | JobState::Cancelled) {
            actions = actions.child(
                Button::new("Retry")
                    .variant(ButtonVariant::Neutral)
                    .on_press(AppState::retry_selected_job)
                    .build(p.k)
                    .key("inspector-retry-job"),
            );
        }
        actions = actions.child(
            Button::new("Remove")
                .variant(ButtonVariant::Neutral)
                .on_press(AppState::delete_selected_job)
                .build(p.k)
                .key("inspector-remove-job"),
        );
    }

    content.child(actions)
}

fn media_inspector(
    state: &AppState,
    media: &MediaRecord,
    has_transcript: bool,
    transcript: Option<&TranscriptRecord>,
    clips: &[ClipRecord],
    p: Paint,
) -> El {
    let media_id = media.id;
    let missing = state.is_media_missing(media_id);
    let can_transcribe = state.selected_transcriber != LocalTranscriber::Off && !missing;

    let mut meta_row = row()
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
        );
    if missing {
        meta_row = meta_row.child(status_pill("Missing on disk", p.warning_colors(), p));
    }

    let primary_action = if missing {
        Button::new("Re-download")
            .variant(ButtonVariant::Neutral)
            .on_press(move |s: &mut AppState| s.redownload_media(media_id))
            .build(p.k)
            .key("inspector-redownload-media")
    } else {
        Button::new("Open")
            .variant(ButtonVariant::Neutral)
            .on_press(AppState::open_selected_media)
            .build(p.k)
            .key("inspector-open-media")
    };
    let reveal_label = if missing { "Open Folder" } else { REVEAL_LABEL };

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
        .child(meta_row)
        .child(Divider::horizontal().build(p.k))
        .child(kv_row("Saved to", &media.file_path, true, p))
        .child(
            row()
                .w_full()
                .flex_wrap()
                .gap(METRICS.gap_sm)
                .child(primary_action)
                .child(
                    Button::new(reveal_label)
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

    if !media.chapters.is_empty() {
        let mut chapters_box = col()
            .w_full()
            .gap(METRICS.gap_xs)
            .child(text("Chapters").font(p.card_title()).color(p.text()));
        for (idx, ch) in media.chapters.iter().enumerate() {
            let start = ch.start_seconds;
            let end = ch
                .end_seconds
                .or_else(|| media.chapters.get(idx + 1).map(|next| next.start_seconds))
                .or(media.duration_seconds);
            let title_owned = ch.title.clone();
            let ts_label = format_duration(start);
            chapters_box = chapters_box.child(
                row()
                    .key(format!("inspector-chapter-{idx}"))
                    .w_full()
                    .padding(METRICS.pad_xs)
                    .radius(p.k.radius.sm)
                    .fill(p.bg_subtle())
                    .hover_fill(p.bg_elevated())
                    .border(METRICS.border_w, p.border())
                    .items_center()
                    .gap(METRICS.gap_sm)
                    .on_press(move |s: &mut AppState, _tx: &mut Tx| {
                        s.select_chapter_for_clip(start, end, &title_owned);
                    })
                    .child(pill(&ts_label, p.bg_base(), p.muted(), p))
                    .child(
                        text(&ch.title)
                            .font(p.k.ty.small)
                            .color(p.text())
                            .max_lines(1)
                            .truncate_fade()
                            .grow(1.0)
                            .min_w(0.0),
                    ),
            );
        }
        content = content
            .child(chapters_box)
            .child(Divider::horizontal().build(p.k));
    }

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
        let clip_path_menu = clip.file_path.clone();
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
                .hover_fill(p.bg_elevated())
                .border(METRICS.border_w, p.border())
                .items_center()
                .gap(METRICS.gap_sm)
                .has_popup(HasPopup::Menu)
                .on_press(move |s: &mut AppState, _tx: &mut Tx| {
                    s.open_path(clip_path.clone());
                })
                .on_secondary_press(move |_s: &mut AppState, at, tx: &mut Tx| {
                    let menu = PopupMenu::new()
                        .item(PopupItem::new("open", "Open"))
                        .item(PopupItem::new("reveal", REVEAL_LABEL))
                        .item(PopupItem::new("copy-path", "Copy Path"));
                    let path_pick = clip_path_menu.clone();
                    tx.popup_menu(menu, at, move |st: &mut AppState, picked, tx: &mut Tx| {
                        match picked {
                            Some("open") => st.open_path(path_pick.clone()),
                            Some("reveal") => st.reveal_path(path_pick.clone()),
                            Some("copy-path") => {
                                tx.copy(&path_pick);
                                st.notice = Some("Path copied to clipboard.".to_owned());
                            }
                            _ => {}
                        }
                    });
                })
                .child(pill(&range_label, p.bg_base(), p.text(), p))
                .child(
                    text(clip_name)
                        .font(p.k.ty.small)
                        .color(p.muted())
                        .max_lines(1)
                        .elide_head()
                        .grow(1.0)
                        .min_w(0.0),
                ),
        );
    }
    clips_box = clips_box.child(
        row()
            .w_full()
            .items_center()
            .gap(METRICS.gap_xs)
            .child(
                TextInput::new(&state.clip_from_input)
                    .label("Clip start")
                    .placeholder("0:10")
                    .width(Some(METRICS.clip_input_w))
                    .on_edit(|s: &mut AppState| &mut s.clip_from_input)
                    .on_submit(|s: &mut AppState, _tx: &mut Tx| s.submit_clip_selected())
                    .build(p.k)
                    .key("inspector-clip-from"),
            )
            .child(
                TextInput::new(&state.clip_to_input)
                    .label("Clip end")
                    .placeholder("0:45")
                    .width(Some(METRICS.clip_input_w))
                    .on_edit(|s: &mut AppState| &mut s.clip_to_input)
                    .on_submit(|s: &mut AppState, _tx: &mut Tx| s.submit_clip_selected())
                    .build(p.k)
                    .key("inspector-clip-to"),
            )
            .child(
                Button::new("Cut")
                    .variant(ButtonVariant::Neutral)
                    .on_press(AppState::submit_clip_selected)
                    .build(p.k)
                    .key("inspector-clip-cut"),
            ),
    );
    content = content
        .child(clips_box)
        .child(Divider::horizontal().build(p.k));

    let mut tr_header = row().w_full().items_center().gap(METRICS.gap_xs).child(
        text("Transcript")
            .font(p.card_title())
            .color(p.text())
            .grow(1.0),
    );
    if has_transcript || transcript.is_some() {
        tr_header = tr_header
            .child(
                Button::new("Copy")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut AppState, tx: &mut Tx| {
                        s.copy_transcript(media_id, tx);
                    })
                    .build(p.k)
                    .key("inspector-copy-transcript"),
            )
            .child(
                IconButton::new(&icons::REFRESH)
                    .variant(IconButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .help("Refresh Transcript")
                    .on_press(AppState::fetch_selected_transcript)
                    .build(p.k)
                    .key("inspector-refresh-transcript"),
            );
    }
    if can_transcribe && (has_transcript || transcript.is_some()) {
        tr_header = tr_header.child(
            Button::new("Transcribe")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(AppState::transcribe_selected_audio)
                .build(p.k)
                .key("inspector-transcribe-header"),
        );
    }

    let mut tr_box = col().w_full().gap(METRICS.gap_xs).child(tr_header);
    if let Some(tr) = transcript {
        let total_segments = tr.segments.len();
        let show_windowed =
            total_segments > TRANSCRIPT_INITIAL_SEGMENTS && !state.transcript_show_all;
        let visible_segments = if show_windowed {
            &tr.segments[..TRANSCRIPT_INITIAL_SEGMENTS]
        } else {
            &tr.segments[..]
        };
        for seg in visible_segments {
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
        if show_windowed {
            tr_box = tr_box.child(
                Button::new(format!("Show all {total_segments} segments"))
                    .variant(ButtonVariant::Neutral)
                    .on_press(|s: &mut AppState| s.transcript_show_all = true)
                    .build(p.k)
                    .key("inspector-show-all-segments"),
            );
        }
    } else if has_transcript {
        tr_box = tr_box.child(
            text("Loading transcript...")
                .font(p.k.ty.small)
                .color(p.muted()),
        );
    } else {
        let mut actions = row().w_full().flex_wrap().gap(METRICS.gap_sm).child(
            Button::new("Fetch Transcript")
                .variant(ButtonVariant::Neutral)
                .on_press(AppState::fetch_selected_transcript)
                .build(p.k)
                .key("inspector-fetch-transcript"),
        );
        if can_transcribe {
            actions = actions.child(
                Button::new("Transcribe")
                    .variant(ButtonVariant::Neutral)
                    .on_press(AppState::transcribe_selected_audio)
                    .build(p.k)
                    .key("inspector-transcribe-audio"),
            );
        }
        tr_box = tr_box
            .child(
                text("No transcript cached for this item.")
                    .font(p.k.ty.small)
                    .color(p.muted()),
            )
            .child(actions);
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
        .hover_fill(p.bg_elevated())
        .border(METRICS.border_w, p.border())
        .on_press(move |s: &mut AppState, tx: &mut Tx| {
            tx.copy(&path);
            s.notice = Some("Path copied to clipboard.".to_owned());
        })
        .child(icon(&icons::COPY, METRICS.icon_sm).color(p.text()))
        .child(text("Copy Path").font(p.k.ty.small_medium).color(p.text()))
}

fn kv_row(label: &str, value: &str, elide_path: bool, p: Paint) -> El {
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
