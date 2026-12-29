//! Visual Library tab with FTS5 transcript hits, filters, sorting, and redesigned Media Detail.

use rune::{El, SurfaceFit, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, Divider, IconButton, IconButtonVariant, TextInput};
use spool_protocol::{
    ApiTranscriptHit, Chapter, ClipRecord, MediaId, MediaRecord, MediaSummaryMeta,
    TranscriptRecord, TranscriptSegment,
};

use crate::backend::{ExportAction, ExportTarget};
use crate::config::is_audio_path;
use crate::player::format_player_time;
use crate::state::{AppState, LibraryFilter, LibrarySort};
use crate::theme::{METRICS, Paint};
use crate::ui::{
    chip_button, connection_pill, format_bytes, format_duration, format_timestamp_ms, icons,
    neutral_pill, sandbox_switcher_drawer, scroll_pane, storage_summary_label, thumbnail_box,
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

/// Full-viewport video stage rendered when inline video playback enters fullscreen mode.
pub(crate) fn fullscreen_view(state: &AppState, p: Paint) -> El {
    let cur = format_player_time(state.player.position_secs);
    let dur_opt = state.player.duration_secs;
    let dur_label = dur_opt.map_or_else(|| "--:--".to_owned(), format_player_time);

    let top_bar = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(METRICS.gap_sm)
        .px(METRICS.pad_outer)
        .py(METRICS.pad_sm)
        .fill(Paint::overlay_scrim())
        .child(
            text(&state.player.title)
                .font(p.card_title())
                .color(Paint::overlay_fg())
                .max_lines(1)
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            Button::new("Exit Fullscreen")
                .variant(ButtonVariant::Neutral)
                .icon(&icons::COMPRESS)
                .on_press(AppState::toggle_player_fullscreen)
                .build(p.k)
                .key("player-exit-fullscreen"),
        );

    #[cfg(target_os = "android")]
    let stage = if let Some(handle) = state.player.native_handle() {
        col()
            .key("fullscreen-video-stage")
            .grow(1.0)
            .w_full()
            .min_h(0.0)
            .fill(Paint::overlay_scrim())
            .video(handle, SurfaceFit::Fit)
    } else {
        col()
            .key("fullscreen-video-stage")
            .grow(1.0)
            .w_full()
            .min_h(0.0)
            .items_center()
            .justify_center()
            .fill(Paint::overlay_scrim())
            .child(icon(&icons::FILM, METRICS.icon_lg).color(Paint::overlay_fg()))
    };

    #[cfg(not(target_os = "android"))]
    let stage = col()
        .key("fullscreen-video-stage")
        .grow(1.0)
        .w_full()
        .min_h(0.0)
        .items_center()
        .justify_center()
        .fill(Paint::overlay_scrim())
        .child(icon(&icons::FILM, METRICS.icon_lg).color(Paint::overlay_fg()));

    let controls = col()
        .w_full()
        .gap(METRICS.gap_xs)
        .px(METRICS.pad_outer)
        .py(METRICS.pad_sm)
        .fill(Paint::overlay_scrim())
        .child(scrub_bar_el(state.player.progress_ratio(), dur_opt, p))
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_xs)
                .child(
                    text(format!("{cur} / {dur_label}"))
                        .font(p.k.ty.mono)
                        .color(Paint::overlay_fg())
                        .grow(1.0),
                )
                .child(
                    Button::new("-10s")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut AppState| s.seek_player_relative(-10.0))
                        .build(p.k)
                        .key("fullscreen-seek-back"),
                )
                .child(
                    Button::new(if state.player.playing {
                        "Pause"
                    } else {
                        "Play"
                    })
                    .variant(ButtonVariant::Contrast)
                    .icon(if state.player.playing {
                        &icons::PAUSE
                    } else {
                        &icons::PLAY
                    })
                    .on_press(AppState::toggle_player_play)
                    .build(p.k)
                    .key("fullscreen-toggle-play"),
                )
                .child(
                    Button::new("+10s")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut AppState| s.seek_player_relative(10.0))
                        .build(p.k)
                        .key("fullscreen-seek-forward"),
                )
                .child(chip_button(
                    "fullscreen-rate-button",
                    &state.player.rate_label(),
                    (state.player.rate - 1.0).abs() > 0.01,
                    AppState::cycle_player_rate,
                    p,
                )),
        );

    col()
        .key("player-fullscreen-overlay")
        .grow(1.0)
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .fill(Paint::overlay_scrim())
        .child(top_bar)
        .child(stage)
        .child(controls)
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
        .child(connection_pill(state, p))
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

    let mut screen = col()
        .key("library-screen")
        .grow(1.0)
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(header);
    if state.sandbox_switcher_open {
        screen = screen.child(sandbox_switcher_drawer(state, p));
    }
    screen.child(search_bar).child(controls).child(scroll_pane(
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
        content = content.child(detail_hero(state, m, p));
        if state.player.media_id.is_some() {
            content = content.child(inline_player_controls(state, m, p));
        }
        content = content.child(detail_summary_and_actions(state, m, p));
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
            state,
            transcript,
            state.highlighted_timestamp_ms,
            state.transcript_busy,
            p,
        ))
        .child(Divider::horizontal().build(p.k))
        .child(clip_section(
            state,
            media_id,
            media,
            clips,
            &title_for_share,
            p,
        ));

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
    let is_audio = state
        .player
        .media_id
        .as_ref()
        .map_or_else(|| is_audio_path(&m.file_path), |_| state.player.is_audio);
    let thumb = state.media_thumbnail(media_id);
    let media_for_play = m.clone();
    let active_player = state.player.media_id.is_some();
    let stage_h = if !is_audio && state.player.fullscreen {
        METRICS.hero_h + METRICS.hero_h
    } else {
        METRICS.hero_h
    };

    #[cfg(target_os = "android")]
    if active_player
        && !is_audio
        && let Some(handle) = state.player.native_handle()
    {
        let mut frame = col()
            .key("detail-hero-video")
            .w_full()
            .h(stage_h)
            .radius(METRICS.radius_md)
            .fill(Paint::overlay_scrim())
            .clip_rounded(METRICS.radius_md)
            .video(handle, SurfaceFit::Fit);
        if state.player.fullscreen {
            frame = frame.child(
                row()
                    .w_full()
                    .justify_end()
                    .padding(METRICS.badge_overlay_pad)
                    .child(
                        IconButton::new(&icons::COMPRESS)
                            .variant(IconButtonVariant::Neutral)
                            .help("Exit fullscreen")
                            .on_press(AppState::toggle_player_fullscreen)
                            .build(p.k)
                            .key("player-exit-fullscreen"),
                    ),
            );
        }
        return frame;
    }

    if active_player && is_audio {
        return col()
            .key("detail-hero-audio")
            .w_full()
            .padding(METRICS.pad_outer)
            .gap(METRICS.gap_sm)
            .items_center()
            .justify_center()
            .radius(METRICS.radius_md)
            .fill(p.bg_elevated())
            .border(METRICS.border_w, p.accent())
            .child(icon(&icons::MUSIC, METRICS.icon_lg).color(p.accent_text()))
            .child(
                text(&state.player.title)
                    .font(p.card_title())
                    .color(p.text())
                    .max_lines(2)
                    .wrap(),
            )
            .child(
                text(if state.player.loading {
                    "Buffering audio..."
                } else if state.player.playing {
                    "Playing audio"
                } else if state.player.ended {
                    "Finished"
                } else {
                    "Paused"
                })
                .font(p.caption())
                .color(p.muted()),
            );
    }

    let mut hero = col()
        .key("detail-hero")
        .w_full()
        .h(stage_h)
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

    let play_glyph = if active_player && state.player.playing {
        &icons::PAUSE
    } else {
        &icons::PLAY
    };
    let play_button = row()
        .key("detail-hero-play")
        .role("button")
        .label(if active_player && state.player.playing {
            "Pause"
        } else {
            "Play"
        })
        .focusable(true)
        .size(METRICS.hero_play_size, METRICS.hero_play_size)
        .radius(METRICS.radius_pill)
        .fill(Paint::overlay_scrim())
        .items_center()
        .justify_center()
        .on_press(move |s: &mut AppState| {
            if s.player.media_id.is_some() {
                s.toggle_player_play();
            } else {
                s.play_media_inline(&media_for_play);
            }
        })
        .child(icon(play_glyph, METRICS.icon_play).color(Paint::overlay_fg()));

    let top_bar = if active_player && !is_audio && state.player.fullscreen {
        row()
            .w_full()
            .justify_end()
            .padding(METRICS.badge_overlay_pad)
            .child(
                IconButton::new(&icons::COMPRESS)
                    .variant(IconButtonVariant::Neutral)
                    .help("Exit fullscreen")
                    .on_press(AppState::toggle_player_fullscreen)
                    .build(p.k)
                    .key("player-exit-fullscreen"),
            )
    } else {
        el().h(METRICS.badge_overlay_pad)
    };

    hero = hero.child(top_bar).child(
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

    let badge_text = if active_player {
        let cur = format_player_time(state.player.position_secs);
        let dur = state
            .player
            .duration_secs
            .or_else(|| m.duration_seconds.map(|d| d as f64))
            .map_or_else(|| "--:--".to_owned(), format_player_time);
        Some(format!("{cur} / {dur}"))
    } else {
        m.duration_seconds.map(format_duration)
    };
    if let Some(badge) = badge_text {
        hero.child(
            row()
                .w_full()
                .justify_end()
                .pr(METRICS.badge_overlay_pad)
                .pb(METRICS.badge_overlay_pad)
                .child(
                    row()
                        .h_fit()
                        .px(METRICS.pad_pill_x)
                        .py(METRICS.pad_pill_y)
                        .radius(METRICS.radius_sm)
                        .fill(Paint::overlay_scrim())
                        .child(text(badge).font(p.chip_text()).color(Paint::overlay_fg())),
                ),
        )
    } else {
        hero.child(el().h(METRICS.badge_overlay_pad))
    }
}

fn scrub_bar_el(ratio: f32, dur_opt: Option<f64>, p: Paint) -> El {
    const SCRUB_STEPS: usize = 20;
    let filled_steps = ((ratio * SCRUB_STEPS as f32).round() as usize).min(SCRUB_STEPS);
    let mut scrub_bar = row()
        .key("player-scrub-bar")
        .w_full()
        .h(METRICS.detail_btn_h);
    for step in 0..SCRUB_STEPS {
        let target_ratio = (step as f64) / ((SCRUB_STEPS - 1) as f64);
        let pct_label = ((step * 100) / (SCRUB_STEPS - 1)).min(100);
        let track_color = if step < filled_steps {
            p.accent()
        } else {
            p.bg_elevated()
        };
        scrub_bar = scrub_bar.child(
            row()
                .key(format!("player-scrub-{step}"))
                .role("button")
                .label(format!("Seek {pct_label}%"))
                .focusable(true)
                .grow(1.0)
                .h_full()
                .items_center()
                .on_press(move |s: &mut AppState| {
                    if let Some(d) = dur_opt.filter(|d| *d > 0.0) {
                        s.seek_player(d * target_ratio);
                    }
                })
                .child(el().w_full().h(METRICS.progress_h).fill(track_color)),
        );
    }
    scrub_bar
}

fn inline_player_controls(state: &AppState, m: &MediaRecord, p: Paint) -> El {
    let cur = format_player_time(state.player.position_secs);
    let dur_opt = state
        .player
        .duration_secs
        .or_else(|| m.duration_seconds.map(|d| d as f64));
    let dur_label = dur_opt.map_or_else(|| "--:--".to_owned(), format_player_time);
    let ratio = state.player.progress_ratio();

    let mut card = col()
        .key("inline-player-controls")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border());

    if let Some(err) = &state.player.error {
        let danger = p.danger_colors();
        let fallback_id = m.id;
        let fallback_title = m.title.clone();
        let fallback_path = m.file_path.clone();
        card = card.child(
            col()
                .key("inline-player-error")
                .w_full()
                .padding(METRICS.pad_sm)
                .gap(METRICS.gap_sm)
                .radius(METRICS.radius_sm)
                .fill(danger.bg)
                .border(METRICS.border_w, danger.border)
                .child(
                    text(format!("Playback error: {err}"))
                        .font(p.caption())
                        .color(danger.fg)
                        .wrap(),
                )
                .child(
                    Button::new("Open with...")
                        .variant(ButtonVariant::Neutral)
                        .icon(&icons::OPEN_EXTERNAL)
                        .on_press(move |s: &mut AppState| {
                            s.trigger_media_action(
                                fallback_id,
                                fallback_title.clone(),
                                fallback_path.clone(),
                                ExportAction::OpenWith,
                            );
                        })
                        .build(p.k)
                        .key("player-error-open-external"),
                ),
        );
    }

    let scrub_bar = scrub_bar_el(ratio, dur_opt, p);

    let mut readout_row = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(METRICS.gap_sm)
        .child(
            text(format!("{cur} / {dur_label}"))
                .key("player-time-readout")
                .font(p.k.ty.mono)
                .color(p.muted()),
        );
    if let Some(end) = state.player.preview_end_secs {
        readout_row = readout_row.child(neutral_pill(
            &format!("Preview to {}", format_player_time(end)),
            p,
        ));
    }

    let mut controls_row = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_xs)
        .child(
            Button::new("-10s")
                .variant(ButtonVariant::Neutral)
                .on_press(|s: &mut AppState| s.seek_player_relative(-10.0))
                .build(p.k)
                .key("player-seek-back"),
        )
        .child(
            Button::new(if state.player.playing {
                "Pause"
            } else {
                "Play"
            })
            .variant(ButtonVariant::Contrast)
            .icon(if state.player.playing {
                &icons::PAUSE
            } else {
                &icons::PLAY
            })
            .on_press(AppState::toggle_player_play)
            .build(p.k)
            .key("player-toggle-play")
            .grow(1.0),
        )
        .child(
            Button::new("+10s")
                .variant(ButtonVariant::Neutral)
                .on_press(|s: &mut AppState| s.seek_player_relative(10.0))
                .build(p.k)
                .key("player-seek-forward"),
        )
        .child(chip_button(
            "player-rate-button",
            &state.player.rate_label(),
            (state.player.rate - 1.0).abs() > 0.01,
            AppState::cycle_player_rate,
            p,
        ));

    if !state.player.is_audio {
        controls_row = controls_row.child(
            IconButton::new(if state.player.fullscreen {
                &icons::COMPRESS
            } else {
                &icons::EXPAND
            })
            .variant(IconButtonVariant::Neutral)
            .help(if state.player.fullscreen {
                "Exit fullscreen"
            } else {
                "Fullscreen"
            })
            .on_press(AppState::toggle_player_fullscreen)
            .build(p.k)
            .key("player-fullscreen-toggle"),
        );
    }

    card.child(scrub_bar).child(readout_row).child(controls_row)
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

    let media_for_play = m.clone();
    let media_key = media_id.to_string();
    let is_this_playing = state.player.is_loaded_for(&media_key) && state.player.playing;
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
            Button::new(if is_this_playing { "Pause" } else { "Play" })
                .variant(ButtonVariant::Contrast)
                .icon(if is_this_playing {
                    &icons::PAUSE
                } else {
                    &icons::PLAY
                })
                .on_press(move |s: &mut AppState| s.play_media_inline(&media_for_play))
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
    state: &AppState,
    transcript: Option<&TranscriptRecord>,
    highlighted_ts: Option<u64>,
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
        actions = actions
            .child(
                Button::new("Copy Transcript")
                    .variant(ButtonVariant::Neutral)
                    .icon(&icons::COPY)
                    .on_press(|s: &mut AppState, tx: &mut Tx| s.copy_selected_transcript(tx))
                    .build(p.k)
                    .key("detail-copy-transcript"),
            )
            .child(
                Button::new("Share")
                    .variant(ButtonVariant::Neutral)
                    .icon(&icons::SHARE)
                    .on_press(|s: &mut AppState, tx: &mut Tx| s.share_selected_transcript(tx))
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
        if state.transcript_collapsed {
            let line_count = if tr.segments.is_empty() {
                tr.plain_text.lines().count().max(1)
            } else {
                tr.segments.len()
            };
            let label = if line_count == 1 {
                "Show Transcript (1 line)".to_owned()
            } else {
                format!("Show Transcript ({line_count} lines)")
            };
            section = section.child(
                Button::new(label)
                    .variant(ButtonVariant::Neutral)
                    .on_press(AppState::toggle_transcript_collapsed)
                    .build(p.k)
                    .key("transcript-toggle-collapse")
                    .w_full(),
            );
            return section;
        }
        if state.focus_clip_studio {
            section = section.child(
                Button::new("Hide Transcript")
                    .variant(ButtonVariant::Neutral)
                    .on_press(AppState::toggle_transcript_collapsed)
                    .build(p.k)
                    .key("transcript-toggle-collapse"),
            );
        }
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
                let is_selected = state.selected_transcript_segment == Some(idx);
                let start_ms = seg.start_ms;
                let end_ms = seg.end_ms;
                let mut seg_container = col()
                    .key(format!("transcript-seg-{idx}"))
                    .w_full()
                    .gap(METRICS.gap_xs)
                    .padding(if is_highlighted || is_selected {
                        METRICS.pad_xs
                    } else {
                        0.0
                    })
                    .radius(METRICS.radius_sm);
                if is_highlighted || is_selected {
                    seg_container = seg_container.fill(p.highlight_row_bg());
                }
                if is_selected {
                    seg_container = seg_container.border(METRICS.border_w, p.accent());
                }
                let seg_row = row()
                    .role("button")
                    .label(&seg.text)
                    .a11y_selected(is_selected)
                    .focusable(true)
                    .w_full()
                    .gap(METRICS.gap_sm)
                    .fill(if is_highlighted || is_selected {
                        p.highlight_row_bg()
                    } else {
                        p.bg_card()
                    })
                    .on_press(move |s: &mut AppState| s.select_transcript_segment(idx))
                    .child(
                        text(format_timestamp_ms(start_ms))
                            .font(p.k.ty.mono)
                            .color(if is_highlighted || is_selected {
                                p.accent_text()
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
                    );
                seg_container = seg_container.child(seg_row);
                if is_selected {
                    seg_container = seg_container.child(
                        row()
                            .key(format!("transcript-seg-actions-{idx}"))
                            .w_full()
                            .flex_wrap()
                            .gap(METRICS.gap_xs)
                            .pt(METRICS.gap_xs)
                            .child(
                                Button::new("Jump")
                                    .variant(ButtonVariant::Contrast)
                                    .icon(&icons::PLAY)
                                    .on_press(move |s: &mut AppState| {
                                        s.jump_to_transcript_segment(start_ms);
                                    })
                                    .build(p.k)
                                    .key(format!("transcript-jump-{idx}")),
                            )
                            .child(
                                Button::new("Set Start")
                                    .variant(ButtonVariant::Neutral)
                                    .on_press(move |s: &mut AppState| {
                                        s.set_clip_start_from_segment(start_ms);
                                    })
                                    .build(p.k)
                                    .key(format!("transcript-set-start-{idx}")),
                            )
                            .child(
                                Button::new("Set End")
                                    .variant(ButtonVariant::Neutral)
                                    .on_press(move |s: &mut AppState| {
                                        s.set_clip_end_from_segment(end_ms);
                                    })
                                    .build(p.k)
                                    .key(format!("transcript-set-end-{idx}")),
                            ),
                    );
                }
                seg_list = seg_list.child(seg_container);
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
    media: Option<&MediaRecord>,
    clips: &[ClipRecord],
    media_title: &str,
    p: Paint,
) -> El {
    let mut studio = col()
        .key("clip-studio")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(
            METRICS.border_w,
            if state.focus_clip_studio {
                p.accent()
            } else {
                p.border()
            },
        );

    if !state.detail_chapters.is_empty() {
        studio = studio.child(chapters_strip(&state.detail_chapters, media, p));
    }

    let total_dur = media
        .and_then(|m| m.duration_seconds.map(|d| d as f64))
        .or(state.player.duration_secs);
    if let Some(dur) = total_dur.filter(|d| *d > 0.0 && d.is_finite()) {
        studio = studio.child(clip_timeline_bar(state, dur, p));
    }

    if !state.clip_title.text.trim().is_empty() {
        studio = studio.child(
            text(format!("Chapter: {}", state.clip_title.text.trim()))
                .font(p.caption())
                .color(p.muted())
                .max_lines(1),
        );
    }

    let now_controls = row()
        .w_full()
        .flex_wrap()
        .gap(METRICS.gap_xs)
        .child(
            Button::new("Start = Now")
                .variant(ButtonVariant::Neutral)
                .on_press(AppState::set_clip_start_from_playhead)
                .build(p.k)
                .key("clip-start-now"),
        )
        .child(
            Button::new("End = Now")
                .variant(ButtonVariant::Neutral)
                .on_press(AppState::set_clip_end_from_playhead)
                .build(p.k)
                .key("clip-end-now"),
        )
        .child(
            Button::new("Preview Range")
                .variant(ButtonVariant::Neutral)
                .icon(&icons::PLAY)
                .on_press(AppState::preview_clip_range)
                .build(p.k)
                .key("clip-preview-range"),
        );

    studio = studio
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
        .child(now_controls)
        .child(
            Button::new(if state.clip_busy {
                "Creating Clip..."
            } else {
                "Create Clip"
            })
            .variant(ButtonVariant::Contrast)
            .disabled(state.clip_busy)
            .on_press(AppState::create_clip)
            .build(p.k)
            .key("detail-create-clip")
            .w_full()
            .h(METRICS.touch_h),
        );

    let mut section = col()
        .w_full()
        .gap(METRICS.gap_sm)
        .child(text("Clips").font(p.section_title()).color(p.text()))
        .child(studio);

    for clip in clips {
        section = section.child(clip_card(state, media_id, clip, media_title, p));
    }

    section
}

fn chapters_strip(chapters: &[Chapter], media: Option<&MediaRecord>, p: Paint) -> El {
    let mut wrap = row()
        .key("detail-chapters-strip")
        .w_full()
        .flex_wrap()
        .gap(METRICS.gap_xs);
    for (idx, chapter) in chapters.iter().enumerate() {
        let end = chapter
            .end_seconds
            .or_else(|| media.and_then(|m| m.duration_seconds));
        let dur_label = end.map_or_else(
            || format_duration(chapter.start_seconds),
            |e| format_duration(e.saturating_sub(chapter.start_seconds)),
        );
        let chip_label = format!("{} · {dur_label}", chapter.title);
        wrap = wrap.child(
            row()
                .key(format!("chapter-chip-{idx}"))
                .items_center()
                .gap(METRICS.gap_xs)
                .pl(METRICS.pad_pill_x)
                .pr(METRICS.pad_xs)
                .py(METRICS.pad_pill_y)
                .radius(METRICS.radius_pill)
                .fill(p.bg_elevated())
                .border(METRICS.border_w, p.border())
                .child(
                    row()
                        .role("button")
                        .label(&chip_label)
                        .focusable(true)
                        .items_center()
                        .on_press(move |s: &mut AppState| s.select_chapter(idx))
                        .child(
                            text(chip_label)
                                .font(p.chip_text())
                                .color(p.text())
                                .max_lines(1),
                        ),
                )
                .child(
                    row()
                        .key(format!("chapter-preview-{idx}"))
                        .role("button")
                        .label(format!("Preview {}", chapter.title))
                        .focusable(true)
                        .padding(METRICS.pad_xs)
                        .radius(METRICS.radius_pill)
                        .on_press(move |s: &mut AppState| s.preview_chapter(idx))
                        .child(icon(&icons::PLAY, METRICS.icon_sm).color(p.accent_text())),
                ),
        );
    }
    col()
        .w_full()
        .gap(METRICS.gap_xs)
        .child(text("Chapters").font(p.chip_text()).color(p.muted()))
        .child(wrap)
}

fn clip_timeline_bar(state: &AppState, duration_secs: f64, p: Paint) -> El {
    let (from_opt, to_opt) = state.parsed_clip_range();
    let start_ratio = from_opt.map_or(0.0, |s| (s / duration_secs).clamp(0.0, 1.0)) as f32;
    let end_ratio = to_opt
        .map_or(start_ratio, |e| (e / duration_secs).clamp(0.0, 1.0) as f32)
        .max(start_ratio);
    let range_ratio = (end_ratio - start_ratio).max(0.0);
    let tail_ratio = (1.0 - end_ratio).max(0.0);
    let playhead_ratio =
        (state.player.source_position_secs() / duration_secs).clamp(0.0, 1.0) as f32;

    let mut bar = row()
        .key("clip-timeline-bar")
        .w_full()
        .h(METRICS.progress_h)
        .radius(METRICS.radius_pill)
        .fill(p.bg_elevated())
        .clip_rounded(METRICS.radius_pill);
    if start_ratio > 0.0 {
        bar = bar.child(el().h_full().grow(start_ratio));
    }
    if range_ratio > 0.0 {
        bar = bar.child(el().h_full().grow(range_ratio).fill(p.accent()));
    }
    if tail_ratio > 0.0 {
        bar = bar.child(el().h_full().grow(tail_ratio));
    }

    let playhead_row = row()
        .w_full()
        .h(METRICS.progress_h)
        .items_center()
        .child(el().h_full().grow(playhead_ratio.max(0.0)))
        .child(
            el().w(METRICS.snippet_accent_w)
                .h_full()
                .radius(METRICS.radius_pill)
                .fill(p.text()),
        )
        .child(el().h_full().grow((1.0 - playhead_ratio).max(0.0)));

    col()
        .w_full()
        .gap(METRICS.gap_xs)
        .child(bar)
        .child(playhead_row)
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
    let clip_for_play = clip.clone();
    let clip_title_for_play = media_title.to_owned();
    let clip_key = format!("clip:{clip_id}");
    let clip_is_playing = state.player.is_loaded_for(&clip_key) && state.player.playing;
    let save_title = base_title.clone();
    let save_path = clip.file_path.clone();
    let share_title = base_title;
    let share_path = clip.file_path.clone();

    let mut actions = row()
        .w_full()
        .flex_wrap()
        .gap(METRICS.gap_xs)
        .child(
            Button::new(if clip_is_playing { "Pause" } else { "Play" })
                .variant(ButtonVariant::Contrast)
                .icon(if clip_is_playing {
                    &icons::PAUSE
                } else {
                    &icons::PLAY
                })
                .on_press(move |s: &mut AppState| {
                    s.play_clip_inline(&clip_for_play, &clip_title_for_play);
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
