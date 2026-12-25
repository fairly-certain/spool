//! Library pane with search input and saved media rows.

use rune::{El, col, row, text};
use rune_kit::TextInput;
use spool_protocol::MediaRecord;

use crate::state::AppState;
use crate::theme::{METRICS, Paint};
use crate::ui::{format_bytes, format_duration, pill, status_pill};

pub(crate) fn view(state: &AppState, p: Paint) -> El {
    let items = state.filtered_media();

    let header = row()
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
            TextInput::new(&state.search_query)
                .label("Search library")
                .placeholder("Search title or transcript...")
                .width(Some(METRICS.search_w))
                .on_edit(|s: &mut AppState| &mut s.search_query)
                .build(p.k)
                .key("library-search-input"),
        );

    let mut list = col()
        .key("library-list")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .padding(METRICS.pad_outer)
        .gap(METRICS.gap_sm)
        .child(header);

    if items.is_empty() {
        list = list.child(
            col()
                .w_full()
                .padding(METRICS.pad_outer)
                .radius(p.k.radius.md)
                .fill(p.bg_subtle())
                .border(METRICS.border_w, p.border())
                .gap(METRICS.gap_xs)
                .child(
                    text("No matching media.")
                        .font(p.card_title())
                        .color(p.text()),
                )
                .child(
                    text("Try clearing your search query or grab a URL first.")
                        .font(p.k.ty.small)
                        .color(p.muted()),
                ),
        );
        return list;
    }

    for item in items {
        let selected = state.selected_media_id == Some(item.id);
        let has_transcript = state.transcripts.contains_key(&item.id);
        let clip_count = state.clips.get(&item.id).map_or(0, Vec::len);
        list = list.child(media_row(item, selected, has_transcript, clip_count, p));
    }

    list
}

fn media_row(
    item: &MediaRecord,
    selected: bool,
    has_transcript: bool,
    clip_count: usize,
    p: Paint,
) -> El {
    let media_id = item.id;
    let bg = if selected {
        p.bg_elevated()
    } else {
        p.bg_subtle()
    };
    let border = if selected { p.accent() } else { p.border() };

    let mut badges = row().items_center().gap(METRICS.gap_xs);
    if has_transcript {
        badges = badges.child(status_pill("transcript", p.info_colors(), p));
    }
    if clip_count > 0 {
        badges = badges.child(pill(
            &format!("{clip_count} clips"),
            p.bg_base(),
            p.muted(),
            p,
        ));
    }
    if let Some(codec) = &item.codec {
        badges = badges.child(pill(codec, p.bg_base(), p.muted(), p));
    }

    let mut meta = row().w_full().items_center().gap(METRICS.gap_md);
    if let Some(uploader) = &item.uploader {
        meta = meta.child(text(uploader).font(p.k.ty.small).color(p.muted()));
    }
    if let Some(duration) = item.duration_seconds {
        meta = meta.child(
            text(format_duration(duration))
                .font(p.k.ty.small)
                .color(p.muted()),
        );
    }
    meta = meta.child(
        text(format_bytes(item.size_bytes))
            .font(p.k.ty.small)
            .color(p.muted()),
    );

    col()
        .key(format!("media-row-{media_id}"))
        .w_full()
        .min_h(METRICS.row_h)
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_xs)
        .radius(p.k.radius.md)
        .fill(bg)
        .border(METRICS.border_w, border)
        .on_press(move |s: &mut AppState, _tx: &mut rune::Tx| {
            s.selected_media_id = Some(media_id);
        })
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(
                    text(&item.title)
                        .font(p.card_title())
                        .color(p.text())
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(badges),
        )
        .child(meta)
}
