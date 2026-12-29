//! Library pane with search input, thumbnail pseudo-row cards, hover actions, and inline details.

use rune::{El, HasPopup, Image, PopupItem, PopupMenu, TextEdit, Tx, col, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Divider, IconButton, IconButtonVariant, TextInput,
};
use spool_protocol::MediaRecord;

use crate::state::{AppState, Section};
use crate::theme::{METRICS, Paint};
use crate::ui::{
    icons, pill, push_meta_part, push_meta_sep, scroll_pane, status_pill, thumbnail_box,
    write_bytes, write_duration,
};

const REVEAL_LABEL: &str = if cfg!(target_os = "macos") {
    "Reveal in Finder"
} else {
    "Show in Files"
};

pub(super) fn view(state: &AppState, p: Paint) -> El {
    let media_indices = state.filtered_media_indices();
    let has_query = !state.search_query.text.trim().is_empty();

    let mut search_bar = row().items_center().gap(METRICS.gap_xs).child(
        TextInput::new(&state.search_query)
            .label("Search library")
            .placeholder("Search title or transcript...")
            .width(Some(METRICS.search_w))
            .on_edit(|s: &mut AppState| &mut s.search_query)
            .on_change(|s: &mut AppState, _tx: &mut Tx| s.on_search_query_changed())
            .build(p.k)
            .key("library-search-input"),
    );

    if has_query {
        search_bar = search_bar.child(
            Button::new("Clear")
                .variant(ButtonVariant::Ghost)
                .on_press(|s: &mut AppState| {
                    s.search_query = TextEdit::default();
                    s.on_search_query_changed();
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

    if media_indices.is_empty() {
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
        for &idx in media_indices {
            let Some(item) = state.media.get(idx) else {
                continue;
            };
            let selected = state.selected_media_id == Some(item.id);
            let hovered = state.hovered_media_id == Some(item.id);
            let expanded = state.expanded_media_id == Some(item.id);
            let missing = state.is_media_missing(item.id);
            let meta = state.media_meta.get(&item.id);
            let has_transcript = meta.is_some_and(|m| m.has_transcript);
            let clip_count = meta.map_or(0, |m| m.clip_count);
            let transcript_snippet = state
                .media_details
                .get(&item.id)
                .and_then(|d| d.transcript_snippet.as_deref());
            let thumb = state.thumbnail(item.thumbnail_path.as_deref());
            rows = rows.child(media_row(
                item,
                thumb,
                selected,
                hovered,
                expanded,
                missing,
                has_transcript,
                transcript_snippet,
                clip_count,
                p,
            ));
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

#[expect(
    clippy::too_many_arguments,
    reason = "media card builder receives item record, thumbnail, interaction flags, missing state, transcript summary, clip count, and theme"
)]
fn media_row(
    item: &MediaRecord,
    thumb: Option<&Image>,
    selected: bool,
    hovered: bool,
    expanded: bool,
    missing: bool,
    has_transcript: bool,
    transcript_snippet: Option<&str>,
    clip_count: usize,
    p: Paint,
) -> El {
    let media_id = item.id;
    let show_actions = hovered || selected || expanded;
    let bg = if selected {
        p.bg_elevated()
    } else {
        p.bg_subtle()
    };
    let border = if selected { p.accent() } else { p.border() };

    let mut meta_line = String::with_capacity(64);
    if let Some(uploader) = item.uploader.as_deref().filter(|u| !u.trim().is_empty()) {
        push_meta_part(&mut meta_line, uploader);
    }
    if let Some(duration) = item.duration_seconds {
        push_meta_sep(&mut meta_line);
        write_duration(&mut meta_line, duration);
    }
    if let Some(codec) = &item.codec {
        push_meta_part(&mut meta_line, codec);
    }
    push_meta_sep(&mut meta_line);
    write_bytes(&mut meta_line, item.size_bytes);

    let middle = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(METRICS.gap_xs)
        .child(
            text(&item.title)
                .font(p.card_title())
                .color(p.text())
                .max_lines(1)
                .truncate_fade()
                .w_full(),
        )
        .child(
            text(meta_line)
                .font(p.k.ty.small)
                .color(p.muted())
                .max_lines(1)
                .truncate_fade()
                .w_full(),
        );

    let mut badges = row().shrink_by(0.0).items_center().gap(METRICS.gap_xs);
    if missing {
        badges = badges.child(status_pill("missing", p.warning_colors(), p));
    }
    if has_transcript {
        badges = badges.child(status_pill("transcript", p.info_colors(), p));
    }
    if clip_count > 0 {
        let noun = if clip_count == 1 { "clip" } else { "clips" };
        badges = badges.child(pill(
            &format!("{clip_count} {noun}"),
            p.bg_base(),
            p.muted(),
            p,
        ));
    }

    let mut right = col()
        .shrink_by(0.0)
        .items_end()
        .justify_center()
        .gap(METRICS.gap_xs)
        .child(badges);
    if show_actions {
        right = right.child(media_action_buttons(item, expanded, missing, p));
    }

    let main_row = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_md)
        .child(thumbnail_box(thumb, p))
        .child(middle)
        .child(right);

    let mut card = col()
        .key(format!("media-row-{media_id}"))
        .w_full()
        .min_h(METRICS.row_h)
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(p.k.radius.md)
        .fill(bg)
        .hover_fill(p.bg_elevated())
        .border(METRICS.border_w, border)
        .has_popup(HasPopup::Menu)
        .on_hover_change(move |s: &mut AppState, inside: bool, _tx: &mut Tx| {
            if inside {
                s.hovered_media_id = Some(media_id);
            } else if s.hovered_media_id == Some(media_id) {
                s.hovered_media_id = None;
            }
        })
        .on_press(move |s: &mut AppState, _tx: &mut Tx| {
            if s.selected_media_id == Some(media_id) {
                s.toggle_media_expanded(media_id);
            } else {
                s.select_media(media_id);
            }
        })
        .on_double_press(move |s: &mut AppState| {
            s.select_media(media_id);
            if s.is_media_missing(media_id) {
                s.redownload_media(media_id);
            } else {
                s.open_media(media_id);
            }
        })
        .on_secondary_press(move |s: &mut AppState, at, tx: &mut Tx| {
            let has_tr = s
                .media_meta
                .get(&media_id)
                .is_some_and(|m| m.has_transcript);
            let is_missing = s.is_media_missing(media_id);
            s.select_media(media_id);
            let mut menu = if is_missing {
                PopupMenu::new()
                    .item(PopupItem::new("redownload", "Re-download"))
                    .item(PopupItem::new("reveal", "Open Folder"))
            } else {
                PopupMenu::new()
                    .item(PopupItem::new("open", "Open"))
                    .item(PopupItem::new("reveal", REVEAL_LABEL))
            };
            menu = menu
                .item(PopupItem::new("copy-path", "Copy Path"))
                .item(PopupItem::new("inspector", "Open Transcript / Inspector"))
                .item(PopupItem::new("fetch-transcript", "Fetch Transcript"));
            if has_tr {
                menu = menu.item(PopupItem::new("copy-transcript", "Copy Transcript"));
            }
            menu = menu
                .separator()
                .item(PopupItem::new("delete", "Delete from Library"));

            tx.popup_menu(
                menu,
                at,
                move |st: &mut AppState, picked, tx: &mut Tx| match picked {
                    Some("open") => st.open_media(media_id),
                    Some("redownload") => st.redownload_media(media_id),
                    Some("reveal") => st.reveal_media(media_id),
                    Some("copy-path") => st.copy_media_path(media_id, tx),
                    Some("inspector") => st.open_inspector_for_media(media_id),
                    Some("fetch-transcript") => st.fetch_transcript_for(media_id),
                    Some("copy-transcript") => st.copy_transcript(media_id, tx),
                    Some("delete") => st.delete_media(media_id),
                    _ => {}
                },
            );
        })
        .child(main_row);

    if expanded {
        card = card
            .child(Divider::horizontal().build(p.k))
            .child(media_details(
                item,
                clip_count,
                has_transcript,
                transcript_snippet,
                p,
            ));
    }

    card
}

fn media_action_buttons(item: &MediaRecord, expanded: bool, missing: bool, p: Paint) -> El {
    let media_id = item.id;
    let chevron = if expanded {
        &icons::CHEVRON_UP
    } else {
        &icons::CHEVRON_DOWN
    };
    let expand_help = if expanded {
        "Collapse details"
    } else {
        "Expand details"
    };
    let primary_btn = if missing {
        IconButton::new(&icons::REFRESH)
            .variant(IconButtonVariant::Ghost)
            .control_size(ControlSize::Small)
            .help("Re-download")
            .on_press(move |s: &mut AppState| s.redownload_media(media_id))
            .build(p.k)
            .key(format!("media-redownload-{media_id}"))
    } else {
        IconButton::new(&icons::PLAY)
            .variant(IconButtonVariant::Ghost)
            .control_size(ControlSize::Small)
            .help("Open")
            .on_press(move |s: &mut AppState| s.open_media(media_id))
            .build(p.k)
            .key(format!("media-open-{media_id}"))
    };
    let reveal_help = if missing { "Open Folder" } else { REVEAL_LABEL };

    row()
        .items_center()
        .gap(METRICS.gap_xs)
        .child(primary_btn)
        .child(
            IconButton::new(&icons::FOLDER)
                .variant(IconButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .help(reveal_help)
                .on_press(move |s: &mut AppState| s.reveal_media(media_id))
                .build(p.k)
                .key(format!("media-reveal-{media_id}")),
        )
        .child(
            IconButton::new(&icons::COPY)
                .variant(IconButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .help("Copy Path")
                .on_press(move |s: &mut AppState, tx: &mut Tx| {
                    s.copy_media_path(media_id, tx);
                })
                .build(p.k)
                .key(format!("media-copy-{media_id}")),
        )
        .child(
            IconButton::new(&icons::TRANSCRIPT)
                .variant(IconButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .help("Open Transcript / Inspector")
                .on_press(move |s: &mut AppState| s.open_inspector_for_media(media_id))
                .build(p.k)
                .key(format!("media-inspector-{media_id}")),
        )
        .child(
            IconButton::new(chevron)
                .variant(IconButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .help(expand_help)
                .on_press(move |s: &mut AppState| s.toggle_media_expanded(media_id))
                .build(p.k)
                .key(format!("media-expand-{media_id}")),
        )
        .child(
            IconButton::new(&icons::TRASH)
                .variant(IconButtonVariant::GhostDanger)
                .control_size(ControlSize::Small)
                .help("Delete from Library")
                .on_press(move |s: &mut AppState| s.delete_media(media_id))
                .build(p.k)
                .key(format!("media-delete-{media_id}")),
        )
}

fn media_details(
    item: &MediaRecord,
    clip_count: usize,
    has_transcript: bool,
    transcript_snippet: Option<&str>,
    p: Paint,
) -> El {
    let mut details = col()
        .w_full()
        .gap(METRICS.gap_xs)
        .child(detail_kv("URL", &item.url, false, p))
        .child(detail_kv("Saved to", &item.file_path, true, p));

    if !item.chapters.is_empty() {
        details = details.child(detail_kv(
            "Chapters",
            &item.chapters.len().to_string(),
            false,
            p,
        ));
    }

    if clip_count > 0 {
        details = details.child(detail_kv("Clips", &clip_count.to_string(), false, p));
    }

    if let Some(snippet) = transcript_snippet {
        details = details.child(detail_kv("Transcript", snippet, false, p));
    } else if has_transcript {
        details = details.child(detail_kv("Transcript", "Loading...", false, p));
    }

    details
}

fn detail_kv(label: &str, value: &str, elide_path: bool, p: Paint) -> El {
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
