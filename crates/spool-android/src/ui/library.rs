//! Visual Library tab with FTS5 transcript hits, filters, sorting, and redesigned Media Detail.

use rune::{El, Share, SurfaceFit, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, Divider, IconButton, IconButtonVariant, TextInput};
use spool_protocol::{
    ApiTranscriptHit, ClipRecord, MediaId, MediaRecord, MediaSummaryMeta, TranscriptRecord,
    TranscriptSegment,
};

use crate::backend::{ExportAction, ExportTarget};
use crate::config::is_audio_path;
use crate::state::{AppState, LibraryFilter, LibrarySort};
use crate::theme::{METRICS, Paint};
use crate::ui::{
    chip_button, duration_badge, format_bytes, format_duration, format_timestamp_ms, icons,
    neutral_pill, scroll_pane, storage_summary_label, thumbnail_box,
};

const MAX_DISPLAYED_SEGMENTS: usize = 120;

const FILTER_CHIPS: &[(LibraryFilter, &str, &str)] = &[
    (LibraryFilter::All, "All", "filter-all"),
    (LibraryFilter::Video, "Video", "filter-video"),
    (LibraryFilter::Audio, "Audio", "filter-audio"),
    (
        LibraryFilter::Transcripts,
        "Transcripts",
        "filter-transcripts",
    ),
    (LibraryFilter::Clips, "Clips", "filter-clips"),
];

const SORT_CHIPS: &[(LibrarySort, &str, &str)] = &[
    (LibrarySort::Newest, "Newest", "sort-newest"),
    (LibrarySort::Largest, "Largest", "sort-largest"),
    (LibrarySort::Longest, "Longest", "sort-longest"),
];

pub(crate) fn view(state: &AppState, p: Paint) -> El {
    if let Some(media_id) = state.selected_media_id {
        return detail_view(state, media_id, p);
    }
    list_view(state, p)
}

fn list_view(state: &AppState, p: Paint) -> El {
    let storage_text = storage_summary_label(state.media.len(), state.total_library_bytes());
    let header = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .px(METRICS.pad_outer)
        .pt(METRICS.pad_outer)
        .pb(METRICS.gap_sm)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(text("Library").font(p.screen_title()).color(p.text()))
                .child(
                    text(storage_text)
                        .key("library-storage-summary")
                        .font(p.caption())
                        .color(p.muted()),
                ),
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

    let mut filter_row = row().key("library-filters").flex_wrap().gap(METRICS.gap_xs);
    for &(filter, label, key) in FILTER_CHIPS {
        filter_row = filter_row.child(chip_button(
            key,
            label,
            state.library_filter == filter,
            move |s: &mut AppState| s.set_library_filter(filter),
            p,
        ));
    }

    let mut sort_row = row().key("library-sort").flex_wrap().gap(METRICS.gap_xs);
    for &(sort, label, key) in SORT_CHIPS {
        sort_row = sort_row.child(chip_button(
            key,
            label,
            state.library_sort == sort,
            move |s: &mut AppState| s.set_library_sort(sort),
            p,
        ));
    }

    let controls = col()
        .w_full()
        .px(METRICS.pad_outer)
        .pb(METRICS.gap_sm)
        .gap(METRICS.gap_xs)
        .child(filter_row)
        .child(sort_row);

    let visible = state.visible_media();
    let mut items = col().w_full().px(METRICS.pad_outer).gap(METRICS.gap_sm);

    if visible.is_empty() {
        let has_query = !state.search_input.text.trim().is_empty();
        let filtered_empty = !state.media.is_empty() && state.library_filter != LibraryFilter::All;
        items = items.child(
            col()
                .w_full()
                .padding(METRICS.pad_outer)
                .gap(METRICS.gap_xs)
                .radius(METRICS.radius_md)
                .fill(p.bg_card())
                .border(METRICS.border_w, p.border())
                .child(
                    text(if has_query || filtered_empty {
                        "No matching media"
                    } else {
                        "Library is empty"
                    })
                    .font(p.card_title())
                    .color(p.text()),
                )
                .child(
                    text(if filtered_empty {
                        "Try another filter chip to view all saved items."
                    } else if has_query {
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
        for media in visible {
            let meta = state.summaries.get(&media.id);
            let hits = state.transcript_hits.get(&media.id).map(Vec::as_slice);
            items = items.child(media_card(state, media, meta, hits, p));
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
        .child(controls)
        .child(scroll_pane(
            "library-scroll-area",
            "library-scroll",
            items,
            p,
        ))
}

fn media_card(
    state: &AppState,
    media: &MediaRecord,
    meta: Option<&MediaSummaryMeta>,
    hits: Option<&[ApiTranscriptHit]>,
    p: Paint,
) -> El {
    let media_id = media.id;
    let is_audio = is_audio_path(&media.file_path);
    let thumb = state.media_thumbnail(media_id);

    let mut meta_parts = Vec::new();
    if let Some(uploader) = media.uploader.as_deref().filter(|u| !u.trim().is_empty()) {
        meta_parts.push(uploader.to_owned());
    }
    meta_parts.push(format_bytes(media.size_bytes));
    if let Some(codec) = &media.codec {
        meta_parts.push(codec.clone());
    }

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

    let mut info = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(METRICS.gap_xs)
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
        info = info.child(badges);
    }

    let mut card = col()
        .key(format!("media-card-{media_id}"))
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border())
        .child(
            row()
                .role("button")
                .label(&media.title)
                .focusable(true)
                .w_full()
                .items_start()
                .gap(METRICS.gap_sm)
                .on_press(move |s: &mut AppState| s.open_media_detail(media_id))
                .child(thumbnail_box(
                    thumb,
                    METRICS.thumb_w,
                    METRICS.thumb_h,
                    is_audio,
                    media.duration_seconds,
                    p,
                ))
                .child(info),
        );

    if let Some(hit_list) = hits {
        for (idx, hit) in hit_list.iter().enumerate() {
            let ts = hit.timestamp_ms;
            let snippet_key = format!("transcript-hit-{media_id}-{idx}");
            let mut hit_row = row()
                .key(snippet_key)
                .role("button")
                .label(&hit.snippet)
                .focusable(true)
                .w_full()
                .items_start()
                .gap(METRICS.gap_sm)
                .padding(METRICS.pad_sm)
                .radius(METRICS.radius_sm)
                .fill(p.highlight_row_bg())
                .on_press(move |s: &mut AppState| s.open_media_detail_at(media_id, ts))
                .child(
                    el().w(METRICS.snippet_accent_w)
                        .h_full()
                        .radius(METRICS.radius_pill)
                        .fill(p.accent()),
                );
            if let Some(ms) = ts {
                hit_row = hit_row.child(neutral_pill(&format_timestamp_ms(ms), p));
            }
            hit_row = hit_row.child(
                text(&hit.snippet)
                    .font(p.caption())
                    .color(p.text())
                    .max_lines(2)
                    .wrap()
                    .grow(1.0)
                    .min_w(0.0),
            );
            card = card.child(hit_row);
        }
    }

    card
}

fn detail_view(state: &AppState, media_id: MediaId, p: Paint) -> El {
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
        content = content
            .child(detail_hero(state, m, p))
            .child(detail_summary_and_actions(state, m, p));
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
            state.highlighted_timestamp_ms,
            &title_for_share,
            state.transcript_busy,
            p,
        ))
        .child(Divider::horizontal().build(p.k))
        .child(clip_section(state, media_id, clips, &title_for_share, p));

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

fn detail_hero(state: &AppState, m: &MediaRecord, p: Paint) -> El {
    let media_id = m.id;
    let is_audio = is_audio_path(&m.file_path);
    let thumb = state.media_thumbnail(media_id);
    let play_title = m.title.clone();
    let play_path = m.file_path.clone();

    let mut hero = col()
        .key("detail-hero")
        .w_full()
        .h(METRICS.hero_h)
        .radius(METRICS.radius_md)
        .fill(p.bg_elevated())
        .border(METRICS.border_w, p.border())
        .justify_between()
        .items_center();

    if let Some(img) = thumb {
        hero = hero
            .clip_rounded(METRICS.radius_md)
            .pixels_fit(img.pixels(), SurfaceFit::Fill);
    }

    let play_button = row()
        .key("detail-hero-play")
        .role("button")
        .label("Play")
        .focusable(true)
        .size(METRICS.hero_play_size, METRICS.hero_play_size)
        .radius(METRICS.radius_pill)
        .fill(Paint::overlay_scrim())
        .items_center()
        .justify_center()
        .on_press(move |s: &mut AppState| {
            s.trigger_media_action(
                media_id,
                play_title.clone(),
                play_path.clone(),
                ExportAction::OpenWith,
            );
        })
        .child(icon(&icons::PLAY, METRICS.icon_play).color(Paint::overlay_fg()));

    hero = hero.child(el().h(METRICS.badge_overlay_pad)).child(
        row()
            .items_center()
            .gap(METRICS.gap_sm)
            .child(if thumb.is_none() {
                let glyph = if is_audio {
                    &icons::MUSIC
                } else {
                    &icons::FILM
                };
                icon(glyph, METRICS.icon_lg).color(p.muted())
            } else {
                el()
            })
            .child(play_button),
    );

    if let Some(dur) = m.duration_seconds {
        hero.child(
            row()
                .w_full()
                .justify_end()
                .pr(METRICS.badge_overlay_pad)
                .pb(METRICS.badge_overlay_pad)
                .child(duration_badge(dur, p)),
        )
    } else {
        hero.child(el().h(METRICS.badge_overlay_pad))
    }
}

fn detail_summary_and_actions(state: &AppState, m: &MediaRecord, p: Paint) -> El {
    let media_id = m.id;
    let is_audio = is_audio_path(&m.file_path);
    let target = ExportTarget::Media(media_id);
    let transferring = state.is_exporting(target);
    let is_saved = state.is_target_saved(target);
    let confirming_delete = state.confirm_delete_media == Some(media_id);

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

    let play_title = m.title.clone();
    let play_path = m.file_path.clone();
    let save_title = m.title.clone();
    let save_path = m.file_path.clone();
    let open_title = m.title.clone();
    let open_path = m.file_path.clone();
    let share_title = m.title.clone();
    let share_path = m.file_path.clone();
    let link_url = m.url.clone();

    let save_label = if transferring {
        "Preparing..."
    } else if is_saved {
        "Saved"
    } else if is_audio {
        "Save to Music"
    } else {
        "Save to Gallery"
    };

    let primary_row = row()
        .w_full()
        .gap(METRICS.gap_sm)
        .child(
            Button::new(if transferring { "Preparing..." } else { "Play" })
                .variant(ButtonVariant::Contrast)
                .icon(&icons::PLAY)
                .disabled(transferring)
                .on_press(move |s: &mut AppState| {
                    s.trigger_media_action(
                        media_id,
                        play_title.clone(),
                        play_path.clone(),
                        ExportAction::OpenWith,
                    );
                })
                .build(p.k)
                .key("detail-play-media")
                .grow(1.0)
                .h(METRICS.touch_h),
        )
        .child(
            Button::new(save_label)
                .variant(ButtonVariant::Neutral)
                .icon(if is_saved {
                    &icons::CHECK
                } else {
                    &icons::SAVE
                })
                .disabled(transferring)
                .on_press(move |s: &mut AppState| {
                    s.trigger_media_action(
                        media_id,
                        save_title.clone(),
                        save_path.clone(),
                        ExportAction::SaveToDevice,
                    );
                })
                .build(p.k)
                .key("detail-save-media")
                .grow(1.0)
                .h(METRICS.touch_h),
        );

    let secondary_row = row()
        .w_full()
        .flex_wrap()
        .gap(METRICS.gap_sm)
        .child(
            Button::new("Open with...")
                .variant(ButtonVariant::Neutral)
                .icon(&icons::OPEN_EXTERNAL)
                .disabled(transferring)
                .on_press(move |s: &mut AppState| {
                    s.trigger_media_action(
                        media_id,
                        open_title.clone(),
                        open_path.clone(),
                        ExportAction::OpenWith,
                    );
                })
                .build(p.k)
                .key("detail-open-with-media")
                .h(METRICS.detail_btn_h),
        )
        .child(
            Button::new(if transferring {
                "Preparing..."
            } else {
                "Share"
            })
            .variant(ButtonVariant::Neutral)
            .icon(&icons::SHARE)
            .disabled(transferring)
            .on_press(move |s: &mut AppState| {
                s.trigger_media_action(
                    media_id,
                    share_title.clone(),
                    share_path.clone(),
                    ExportAction::Share,
                );
            })
            .build(p.k)
            .key("detail-share-media")
            .h(METRICS.detail_btn_h),
        )
        .child(
            Button::new("Copy Link")
                .variant(ButtonVariant::Neutral)
                .icon(&icons::COPY)
                .on_press(move |s: &mut AppState, tx: &mut Tx| {
                    tx.copy(link_url.clone());
                    s.notice = Some("Link copied.".to_owned());
                })
                .build(p.k)
                .key("detail-copy-link")
                .h(METRICS.detail_btn_h),
        );

    let delete_row = if confirming_delete {
        row()
            .w_full()
            .gap(METRICS.gap_sm)
            .child(
                Button::new("Confirm delete")
                    .variant(ButtonVariant::Danger)
                    .icon(&icons::TRASH)
                    .disabled(state.delete_busy)
                    .on_press(move |s: &mut AppState| s.request_delete_media(media_id))
                    .build(p.k)
                    .key("detail-confirm-delete-media")
                    .h(METRICS.detail_btn_h),
            )
            .child(
                Button::new("Keep")
                    .variant(ButtonVariant::Neutral)
                    .on_press(AppState::cancel_delete_media)
                    .build(p.k)
                    .key("detail-cancel-delete-media")
                    .h(METRICS.detail_btn_h),
            )
    } else {
        row().w_full().child(
            Button::new("Delete")
                .variant(ButtonVariant::Neutral)
                .icon(&icons::TRASH)
                .disabled(state.delete_busy)
                .on_press(move |s: &mut AppState| s.request_delete_media(media_id))
                .build(p.k)
                .key("detail-delete-media")
                .h(METRICS.detail_btn_h),
        )
    };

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
        .child(primary_row)
        .child(secondary_row)
        .child(delete_row)
}

fn transcript_section(
    transcript: Option<&TranscriptRecord>,
    highlighted_ts: Option<u64>,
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
            let (win_start, win_end, matched_idx) = transcript_window(&tr.segments, highlighted_ts);
            let mut seg_list = col()
                .w_full()
                .padding(METRICS.pad_card)
                .gap(METRICS.gap_sm)
                .radius(METRICS.radius_md)
                .fill(p.bg_card())
                .border(METRICS.border_w, p.border());
            if win_start > 0
                && let Some(target_idx) = matched_idx
            {
                let jump_ms = highlighted_ts.unwrap_or(tr.segments[target_idx].start_ms);
                seg_list = seg_list.child(
                    row()
                        .key("transcript-jump-bar")
                        .w_full()
                        .items_center()
                        .gap(METRICS.gap_sm)
                        .child(
                            text(format!("Jumping to {}", format_timestamp_ms(jump_ms)))
                                .font(p.caption())
                                .color(p.muted())
                                .grow(1.0)
                                .min_w(0.0),
                        )
                        .child(
                            Button::new("Show from start")
                                .variant(ButtonVariant::Neutral)
                                .on_press(AppState::clear_highlighted_timestamp)
                                .build(p.k)
                                .key("transcript-show-from-start"),
                        ),
                );
            }
            for (offset, seg) in tr.segments[win_start..win_end].iter().enumerate() {
                let idx = win_start + offset;
                let is_highlighted = matched_idx == Some(idx);
                let mut seg_row = row()
                    .key(format!("transcript-seg-{idx}"))
                    .w_full()
                    .gap(METRICS.gap_sm)
                    .padding(if is_highlighted { METRICS.pad_xs } else { 0.0 })
                    .radius(METRICS.radius_sm);
                if is_highlighted {
                    seg_row = seg_row.fill(p.highlight_row_bg());
                }
                seg_list = seg_list.child(
                    seg_row
                        .child(
                            text(format_timestamp_ms(seg.start_ms))
                                .font(p.k.ty.mono)
                                .color(if is_highlighted {
                                    p.accent()
                                } else {
                                    p.muted()
                                })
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
            if win_end < tr.segments.len() {
                let remaining = tr.segments.len() - win_end;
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

fn transcript_window(
    segments: &[TranscriptSegment],
    highlighted_ts: Option<u64>,
) -> (usize, usize, Option<usize>) {
    let matched_idx = highlighted_ts.and_then(|ts| {
        segments
            .iter()
            .position(|seg| seg.start_ms == ts || (seg.start_ms <= ts && ts < seg.end_ms))
    });
    if segments.len() <= MAX_DISPLAYED_SEGMENTS {
        return (0, segments.len(), matched_idx);
    }
    if let Some(target) = matched_idx
        && target >= MAX_DISPLAYED_SEGMENTS
    {
        let half = MAX_DISPLAYED_SEGMENTS / 2;
        let start = target
            .saturating_sub(half)
            .min(segments.len() - MAX_DISPLAYED_SEGMENTS);
        let end = start + MAX_DISPLAYED_SEGMENTS;
        return (start, end, Some(target));
    }
    (0, MAX_DISPLAYED_SEGMENTS, matched_idx)
}

fn clip_section(
    state: &AppState,
    media_id: MediaId,
    clips: &[ClipRecord],
    media_title: &str,
    p: Paint,
) -> El {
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

    for clip in clips {
        section = section.child(clip_card(state, media_id, clip, media_title, p));
    }

    section
}

fn clip_card(
    state: &AppState,
    media_id: MediaId,
    clip: &ClipRecord,
    media_title: &str,
    p: Paint,
) -> El {
    let range = format!(
        "{} – {}",
        format_duration(clip.start_seconds),
        format_duration(clip.end_seconds)
    );
    let clip_id = clip.id;
    let target = ExportTarget::Clip(clip_id);
    let busy = state.is_exporting(target);
    let saved = state.is_target_saved(target);
    let confirming_delete = state.confirm_delete_clip == Some(clip_id);
    let base_title = format!(
        "{media_title} clip {}-{}",
        clip.start_seconds, clip.end_seconds
    );
    let play_title = base_title.clone();
    let play_path = clip.file_path.clone();
    let save_title = base_title.clone();
    let save_path = clip.file_path.clone();
    let share_title = base_title;
    let share_path = clip.file_path.clone();

    let mut actions = row()
        .w_full()
        .flex_wrap()
        .gap(METRICS.gap_xs)
        .child(
            Button::new(if busy { "Preparing..." } else { "Play" })
                .variant(ButtonVariant::Contrast)
                .icon(&icons::PLAY)
                .disabled(busy)
                .on_press(move |s: &mut AppState| {
                    s.trigger_clip_action(
                        clip_id,
                        play_title.clone(),
                        play_path.clone(),
                        ExportAction::OpenWith,
                    );
                })
                .build(p.k)
                .key(format!("clip-play-{clip_id}")),
        )
        .child(
            Button::new(if saved { "Saved" } else { "Save" })
                .variant(ButtonVariant::Neutral)
                .icon(if saved { &icons::CHECK } else { &icons::SAVE })
                .disabled(busy)
                .on_press(move |s: &mut AppState| {
                    s.trigger_clip_action(
                        clip_id,
                        save_title.clone(),
                        save_path.clone(),
                        ExportAction::SaveToDevice,
                    );
                })
                .build(p.k)
                .key(format!("clip-save-{clip_id}")),
        )
        .child(
            Button::new("Share")
                .variant(ButtonVariant::Neutral)
                .icon(&icons::SHARE)
                .disabled(busy)
                .on_press(move |s: &mut AppState| {
                    s.trigger_clip_action(
                        clip_id,
                        share_title.clone(),
                        share_path.clone(),
                        ExportAction::Share,
                    );
                })
                .build(p.k)
                .key(format!("clip-share-{clip_id}")),
        );

    if confirming_delete {
        actions = actions
            .child(
                Button::new("Confirm delete")
                    .variant(ButtonVariant::Danger)
                    .icon(&icons::TRASH)
                    .disabled(state.delete_busy)
                    .on_press(move |s: &mut AppState| s.request_delete_clip(media_id, clip_id))
                    .build(p.k)
                    .key(format!("clip-confirm-delete-{clip_id}")),
            )
            .child(
                Button::new("Keep")
                    .variant(ButtonVariant::Neutral)
                    .on_press(AppState::cancel_delete_clip)
                    .build(p.k)
                    .key(format!("clip-cancel-delete-{clip_id}")),
            );
    } else {
        actions = actions.child(
            Button::new("Delete")
                .variant(ButtonVariant::Neutral)
                .icon(&icons::TRASH)
                .disabled(state.delete_busy)
                .on_press(move |s: &mut AppState| s.request_delete_clip(media_id, clip_id))
                .build(p.k)
                .key(format!("clip-delete-{clip_id}")),
        );
    }

    col()
        .key(format!("clip-row-{clip_id}"))
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border())
        .child(text(range).font(p.card_title()).color(p.text()))
        .child(actions)
}
