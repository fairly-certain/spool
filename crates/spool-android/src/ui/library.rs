//! Library tab: FTS5 search, media list, and in-app detail view with transcripts and clips.

use rune::{El, Share, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, Divider, IconButton, IconButtonVariant, TextInput};
use spool_protocol::{ClipRecord, MediaRecord, MediaSummaryMeta, TranscriptRecord};

use crate::state::AppState;
use crate::theme::{METRICS, Paint};
use crate::ui::{
    format_bytes, format_duration, format_timestamp_ms, icons, neutral_pill, scroll_pane,
};

const MAX_DISPLAYED_SEGMENTS: usize = 120;

pub(crate) fn view(state: &AppState, p: Paint) -> El {
    if let Some(media_id) = state.selected_media_id {
        return detail_view(state, media_id, p);
    }
    list_view(state, p)
}

fn list_view(state: &AppState, p: Paint) -> El {
    let header = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .px(METRICS.pad_outer)
        .pt(METRICS.pad_outer)
        .pb(METRICS.gap_sm)
        .child(
            text("Library")
                .font(p.screen_title())
                .color(p.text())
                .grow(1.0),
        )
        .child(
            IconButton::new(&icons::REFRESH)
                .variant(IconButtonVariant::Neutral)
                .help("Refresh library")
                .on_press(AppState::refresh_library)
                .build(p.k)
                .key("library-refresh-button"),
        );

    let search_bar = row()
        .w_full()
        .px(METRICS.pad_outer)
        .pb(METRICS.gap_sm)
        .gap(METRICS.gap_sm)
        .child(
            TextInput::new(&state.search_input)
                .label("Search library")
                .placeholder("Search titles or transcripts...")
                .width(None)
                .height(METRICS.touch_h)
                .clear_button()
                .on_edit(|s: &mut AppState| &mut s.search_input)
                .on_submit(|s: &mut AppState, _tx: &mut Tx| s.refresh_library())
                .build(p.k)
                .key("library-search-input")
                .grow(1.0)
                .min_w(0.0),
        );

    let mut items = col().w_full().px(METRICS.pad_outer).gap(METRICS.gap_sm);

    if state.media.is_empty() {
        let has_query = !state.search_input.text.trim().is_empty();
        items = items.child(
            col()
                .w_full()
                .padding(METRICS.pad_outer)
                .gap(METRICS.gap_xs)
                .radius(METRICS.radius_md)
                .fill(p.bg_card())
                .border(METRICS.border_w, p.border())
                .child(
                    text(if has_query {
                        "No matching media"
                    } else {
                        "Library is empty"
                    })
                    .font(p.card_title())
                    .color(p.text()),
                )
                .child(
                    text(if has_query {
                        "Try clearing your search or searching for another phrase."
                    } else {
                        "Completed grabs from your sandbox appear here with transcripts and clips."
                    })
                    .font(p.caption())
                    .color(p.muted())
                    .wrap(),
                ),
        );
    } else {
        for media in &state.media {
            let meta = state.summaries.get(&media.id);
            items = items.child(media_card(media, meta, p));
        }
    }

    col()
        .key("library-screen")
        .grow(1.0)
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(header)
        .child(search_bar)
        .child(scroll_pane(
            "library-scroll-area",
            "library-scroll",
            items,
            p,
        ))
}

fn media_card(media: &MediaRecord, meta: Option<&MediaSummaryMeta>, p: Paint) -> El {
    let media_id = media.id;
    let mut meta_parts = Vec::new();
    if let Some(uploader) = media.uploader.as_deref().filter(|u| !u.trim().is_empty()) {
        meta_parts.push(uploader.to_owned());
    }
    if let Some(dur) = media.duration_seconds {
        meta_parts.push(format_duration(dur));
    }
    if let Some(codec) = &media.codec {
        meta_parts.push(codec.clone());
    }
    meta_parts.push(format_bytes(media.size_bytes));

    let has_transcript = meta.is_some_and(|m| m.has_transcript);
    let clip_count = meta.map_or(0, |m| m.clip_count);

    let mut badges = row().w_full().flex_wrap().gap(METRICS.gap_xs);
    if has_transcript {
        badges = badges.child(neutral_pill("Transcript", p));
    }
    if clip_count > 0 {
        let label = if clip_count == 1 {
            "1 clip".to_owned()
        } else {
            format!("{clip_count} clips")
        };
        badges = badges.child(neutral_pill(&label, p));
    }

    let mut card = col()
        .key(format!("media-card-{media_id}"))
        .role("button")
        .label(&media.title)
        .focusable(true)
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_xs)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border())
        .on_press(move |s: &mut AppState| s.open_media_detail(media_id))
        .child(
            text(&media.title)
                .font(p.card_title())
                .color(p.text())
                .max_lines(2)
                .wrap(),
        )
        .child(
            text(meta_parts.join(" · "))
                .font(p.caption())
                .color(p.muted())
                .wrap(),
        );

    if has_transcript || clip_count > 0 {
        card = card.child(badges);
    }

    card
}

fn detail_view(state: &AppState, media_id: spool_protocol::MediaId, p: Paint) -> El {
    let list_media = state.media.iter().find(|m| m.id == media_id);
    let detail = state
        .media_detail
        .as_ref()
        .filter(|d| d.media.id == media_id);
    let media = detail.map(|d| &d.media).or(list_media);

    let header = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .px(METRICS.pad_outer)
        .pt(METRICS.pad_outer)
        .pb(METRICS.gap_sm)
        .child(
            row()
                .key("detail-back-button")
                .role("button")
                .label("Back")
                .focusable(true)
                .h(METRICS.touch_h)
                .px(METRICS.pad_sm)
                .items_center()
                .gap(METRICS.gap_xs)
                .radius(METRICS.radius_sm)
                .on_press(AppState::close_media_detail)
                .child(icon(&icons::BACK, METRICS.icon_md).color(p.text()))
                .child(text("Back").font(p.body()).color(p.text())),
        )
        .child(el().grow(1.0));

    let mut content = col().w_full().px(METRICS.pad_outer).gap(METRICS.gap_md);

    if let Some(m) = media {
        let mut meta_parts = Vec::new();
        if let Some(uploader) = m.uploader.as_deref().filter(|u| !u.trim().is_empty()) {
            meta_parts.push(uploader.to_owned());
        }
        if let Some(dur) = m.duration_seconds {
            meta_parts.push(format_duration(dur));
        }
        if let Some(codec) = &m.codec {
            meta_parts.push(codec.clone());
        }
        meta_parts.push(format_bytes(m.size_bytes));

        let export_title = m.title.clone();
        let export_path = m.file_path.clone();
        let export_id = m.id;
        content = content.child(
            col()
                .w_full()
                .gap(METRICS.gap_sm)
                .child(
                    text(&m.title)
                        .font(p.section_title())
                        .color(p.text())
                        .wrap(),
                )
                .child(
                    text(meta_parts.join(" · "))
                        .font(p.caption())
                        .color(p.muted())
                        .wrap(),
                )
                .child(
                    Button::new(if state.export_busy {
                        "Downloading..."
                    } else {
                        "Download & Share"
                    })
                    .variant(ButtonVariant::Neutral)
                    .icon(&icons::SHARE)
                    .disabled(state.export_busy)
                    .on_press(move |s: &mut AppState| {
                        s.export_media(export_id, export_title.clone(), export_path.clone());
                    })
                    .build(p.k)
                    .key("detail-share-media")
                    .w_full()
                    .h(METRICS.touch_h),
                ),
        );
    }

    if state.detail_loading && detail.is_none() {
        content = content.child(
            text("Loading media details...")
                .font(p.body())
                .color(p.muted()),
        );
    }

    let title_for_share = media.map_or_else(|| "Transcript".to_owned(), |m| m.title.clone());
    let transcript = detail.and_then(|d| d.transcript.as_ref());
    let clips = detail.map_or(&[][..], |d| d.clips.as_slice());

    content = content
        .child(Divider::horizontal().build(p.k))
        .child(transcript_section(
            transcript,
            &title_for_share,
            state.transcript_busy,
            p,
        ))
        .child(Divider::horizontal().build(p.k))
        .child(clip_section(state, clips, &title_for_share, p));

    col()
        .key("library-detail-screen")
        .grow(1.0)
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(header)
        .child(scroll_pane(
            "detail-scroll-area",
            "detail-scroll",
            content,
            p,
        ))
}

fn transcript_section(
    transcript: Option<&TranscriptRecord>,
    share_title: &str,
    busy: bool,
    p: Paint,
) -> El {
    let has_transcript = transcript.is_some();
    let fetch_label = if busy {
        "Fetching..."
    } else if has_transcript {
        "Refresh Transcript"
    } else {
        "Fetch Transcript"
    };

    let mut actions = row().w_full().flex_wrap().gap(METRICS.gap_sm).child(
        Button::new(fetch_label)
            .variant(ButtonVariant::Contrast)
            .disabled(busy)
            .on_press(move |s: &mut AppState| s.fetch_transcript(has_transcript))
            .build(p.k)
            .key("detail-fetch-transcript"),
    );

    if let Some(tr) = transcript
        && !tr.plain_text.is_empty()
    {
        let copy_text = tr.plain_text.clone();
        let share_text = tr.plain_text.clone();
        let title = share_title.to_owned();
        actions = actions
            .child(
                Button::new("Copy Transcript")
                    .variant(ButtonVariant::Neutral)
                    .icon(&icons::COPY)
                    .on_press(move |s: &mut AppState, tx: &mut Tx| {
                        tx.copy(copy_text.clone());
                        s.notice = Some("Transcript copied.".to_owned());
                    })
                    .build(p.k)
                    .key("detail-copy-transcript"),
            )
            .child(
                Button::new("Share")
                    .variant(ButtonVariant::Neutral)
                    .icon(&icons::SHARE)
                    .on_press(move |s: &mut AppState, tx: &mut Tx| {
                        let payload = Share::new().title(title.clone()).text(share_text.clone());
                        tx.share(
                            payload,
                            "detail-share-transcript",
                            |state: &mut AppState, res, _| {
                                if let Err(err) = res {
                                    state.error = Some(err.to_string());
                                }
                            },
                        );
                        s.notice = Some("Opening share sheet...".to_owned());
                    })
                    .build(p.k)
                    .key("detail-share-transcript"),
            );
    }

    let mut section = col()
        .w_full()
        .gap(METRICS.gap_sm)
        .child(text("Transcript").font(p.section_title()).color(p.text()))
        .child(actions);

    if let Some(tr) = transcript {
        if tr.segments.is_empty() {
            section = section.child(
                col()
                    .w_full()
                    .padding(METRICS.pad_card)
                    .radius(METRICS.radius_md)
                    .fill(p.bg_card())
                    .border(METRICS.border_w, p.border())
                    .child(text(&tr.plain_text).font(p.body()).color(p.text()).wrap()),
            );
        } else {
            let mut seg_list = col()
                .w_full()
                .padding(METRICS.pad_card)
                .gap(METRICS.gap_sm)
                .radius(METRICS.radius_md)
                .fill(p.bg_card())
                .border(METRICS.border_w, p.border());
            for seg in tr.segments.iter().take(MAX_DISPLAYED_SEGMENTS) {
                seg_list = seg_list.child(
                    row()
                        .w_full()
                        .gap(METRICS.gap_sm)
                        .child(
                            text(format_timestamp_ms(seg.start_ms))
                                .font(p.k.ty.mono)
                                .color(p.muted())
                                .w(METRICS.timestamp_w),
                        )
                        .child(
                            text(&seg.text)
                                .font(p.body())
                                .color(p.text())
                                .wrap()
                                .grow(1.0)
                                .min_w(0.0),
                        ),
                );
            }
            if tr.segments.len() > MAX_DISPLAYED_SEGMENTS {
                let remaining = tr.segments.len() - MAX_DISPLAYED_SEGMENTS;
                seg_list = seg_list.child(
                    text(format!("+{remaining} more segments"))
                        .font(p.caption())
                        .color(p.muted()),
                );
            }
            section = section.child(seg_list);
        }
    } else {
        section = section.child(
            text("No transcript cached yet.")
                .font(p.caption())
                .color(p.muted()),
        );
    }

    section
}

fn clip_section(state: &AppState, clips: &[ClipRecord], media_title: &str, p: Paint) -> El {
    let mut section = col()
        .w_full()
        .gap(METRICS.gap_sm)
        .child(text("Clips").font(p.section_title()).color(p.text()))
        .child(
            row()
                .w_full()
                .gap(METRICS.gap_sm)
                .child(
                    TextInput::new(&state.clip_from)
                        .label("Clip start")
                        .placeholder("From (0:10)")
                        .width(None)
                        .height(METRICS.touch_h)
                        .on_edit(|s: &mut AppState| &mut s.clip_from)
                        .build(p.k)
                        .key("clip-from-input")
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(
                    TextInput::new(&state.clip_to)
                        .label("Clip end")
                        .placeholder("To (0:30)")
                        .width(None)
                        .height(METRICS.touch_h)
                        .on_edit(|s: &mut AppState| &mut s.clip_to)
                        .build(p.k)
                        .key("clip-to-input")
                        .grow(1.0)
                        .min_w(0.0),
                ),
        )
        .child(
            Button::new(if state.clip_busy {
                "Creating Clip..."
            } else {
                "Create Clip"
            })
            .variant(ButtonVariant::Neutral)
            .disabled(state.clip_busy)
            .on_press(AppState::create_clip)
            .build(p.k)
            .key("detail-create-clip")
            .w_full()
            .h(METRICS.touch_h),
        );

    if !clips.is_empty() {
        for clip in clips {
            let range = format!(
                "{} – {}",
                format_duration(clip.start_seconds),
                format_duration(clip.end_seconds)
            );
            let clip_id = clip.id;
            let clip_title = format!(
                "{media_title} clip {}-{}",
                clip.start_seconds, clip.end_seconds
            );
            let clip_path = clip.file_path.clone();
            section = section.child(
                col()
                    .key(format!("clip-row-{clip_id}"))
                    .w_full()
                    .padding(METRICS.pad_card)
                    .gap(METRICS.gap_xs)
                    .radius(METRICS.radius_md)
                    .fill(p.bg_card())
                    .border(METRICS.border_w, p.border())
                    .child(
                        row()
                            .w_full()
                            .items_center()
                            .gap(METRICS.gap_sm)
                            .child(
                                text(range)
                                    .font(p.card_title())
                                    .color(p.text())
                                    .grow(1.0)
                                    .min_w(0.0),
                            )
                            .child(
                                Button::new("Share")
                                    .variant(ButtonVariant::Neutral)
                                    .icon(&icons::SHARE)
                                    .disabled(state.export_busy)
                                    .on_press(move |s: &mut AppState| {
                                        s.export_clip(
                                            clip_id,
                                            clip_title.clone(),
                                            clip_path.clone(),
                                        );
                                    })
                                    .build(p.k)
                                    .key(format!("clip-share-{clip_id}")),
                            ),
                    )
                    .child(
                        text(&clip.file_path)
                            .font(p.k.ty.mono)
                            .color(p.muted())
                            .wrap(),
                    ),
            );
        }
    }

    section
}
