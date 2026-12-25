//! Library pane with search input, saved media rows, and native context menus.

use rune::{El, HasPopup, PopupItem, PopupMenu, TextEdit, Tx, col, row, text};
use rune_kit::{Button, ButtonVariant, TextInput};
use spool_protocol::MediaRecord;

use crate::state::{AppState, Section};
use crate::theme::{METRICS, Paint};
use crate::ui::{format_bytes, format_duration, pill, scroll_pane, status_pill};

const REVEAL_LABEL: &str = if cfg!(target_os = "macos") {
    "Reveal in Finder"
} else {
    "Show in Files"
};

pub(crate) fn view(state: &AppState, p: Paint) -> El {
    let items = state.filtered_media();
    let has_query = !state.search_query.text.trim().is_empty();

    let mut search_bar = row().items_center().gap(METRICS.gap_xs).child(
        TextInput::new(&state.search_query)
            .label("Search library")
            .placeholder("Search title or transcript...")
            .width(Some(METRICS.search_w))
            .on_edit(|s: &mut AppState| &mut s.search_query)
            .build(p.k)
            .key("library-search-input"),
    );

    if has_query {
        search_bar = search_bar.child(
            Button::new("Clear")
                .variant(ButtonVariant::Ghost)
                .on_press(|s: &mut AppState| {
                    s.search_query = TextEdit::default();
                    s.ensure_selection();
                })
                .build(p.k)
                .key("library-search-clear"),
        );
    }

    let header = row()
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
        .child(search_bar);

    let mut rows = col().w_full().px(METRICS.pad_outer).gap(METRICS.gap_sm);

    if items.is_empty() {
        let (title, hint) = if has_query {
            (
                "No matching items",
                "Try clearing your search query or searching for another term.",
            )
        } else if state.section == Section::LibraryTranscripts {
            (
                "No transcripts cached yet",
                "Transcripts attached to downloaded media appear here.",
            )
        } else {
            (
                "No saved media yet",
                "Paste a URL in the top bar and click Grab to add media to your library.",
            )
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
        for item in items {
            let selected = state.selected_media_id == Some(item.id);
            let transcript_text = state
                .transcripts
                .get(&item.id)
                .map(|tr| tr.plain_text.clone());
            let clip_count = state.clips.get(&item.id).map_or(0, Vec::len);
            rows = rows.child(media_row(item, selected, transcript_text, clip_count, p));
        }
    }

    col()
        .key("library-list")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(header)
        .child(scroll_pane(
            "library-scroll-area",
            "library-scroll",
            rows,
            p,
        ))
}

fn media_row(
    item: &MediaRecord,
    selected: bool,
    transcript_text: Option<String>,
    clip_count: usize,
    p: Paint,
) -> El {
    let media_id = item.id;
    let has_transcript = transcript_text.is_some();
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

    let path_for_dbl = item.file_path.clone();
    let path_for_menu = item.file_path.clone();

    col()
        .key(format!("media-row-{media_id}"))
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
            s.selected_media_id = Some(media_id);
        })
        .on_double_press(move |s: &mut AppState| {
            s.selected_media_id = Some(media_id);
            s.open_path(path_for_dbl.clone());
        })
        .on_secondary_press(move |s: &mut AppState, at, tx: &mut Tx| {
            s.selected_media_id = Some(media_id);
            let mut menu = PopupMenu::new()
                .item(PopupItem::new("open", "Open"))
                .item(PopupItem::new("reveal", REVEAL_LABEL))
                .item(PopupItem::new("copy-path", "Copy Path"));
            if transcript_text.is_some() {
                menu = menu.item(PopupItem::new("copy-transcript", "Copy Transcript"));
            }
            menu = menu
                .separator()
                .item(PopupItem::new("delete", "Delete from Library"));

            let path_pick = path_for_menu.clone();
            let tr_pick = transcript_text.clone();
            tx.popup_menu(
                menu,
                at,
                move |st: &mut AppState, picked, tx: &mut Tx| match picked {
                    Some("open") => st.open_path(path_pick.clone()),
                    Some("reveal") => st.reveal_path(path_pick.clone()),
                    Some("copy-path") => {
                        tx.copy(&path_pick);
                        st.notice = Some("Path copied to clipboard.".to_owned());
                    }
                    Some("copy-transcript") => {
                        if let Some(tr) = &tr_pick {
                            tx.copy(tr);
                            st.notice = Some("Transcript copied to clipboard.".to_owned());
                        }
                    }
                    Some("delete") => st.delete_media(media_id),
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
                    text(&item.title)
                        .font(p.card_title())
                        .color(p.text())
                        .max_lines(2)
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(badges),
        )
        .child(meta)
}
