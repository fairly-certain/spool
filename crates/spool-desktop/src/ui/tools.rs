//! Tools health view displaying supervised CLI binaries, versions, errors, and actions.

use rune::{El, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant, Placement, Select, SelectAppearance};
use spool_protocol::ToolStatus;

use crate::state::AppState;
use crate::theme::{METRICS, Paint};
use crate::ui::{icons, scroll_pane, status_pill};

const COOKIES_LABELS: &[&str] = &["No cookies", "Brave", "Chrome", "Firefox", "Safari", "Edge"];
const TRANSCRIBER_LABELS: &[&str] = &["Captions only", "Hex (local)", "WhisperKit (local)"];

pub(super) fn view(state: &AppState, p: Paint, layer: &mut Vec<El>) -> El {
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
        .child(
            Button::new(if state.tools_refreshing {
                "Refreshing..."
            } else {
                "Refresh"
            })
            .variant(ButtonVariant::Neutral)
            .icon(&icons::REFRESH)
            .disabled(state.tools_refreshing)
            .on_press(AppState::refresh_tools)
            .build(p.k)
            .key("tools-refresh-button"),
        )
        .child(
            Button::new(if state.yt_dlp_updating {
                "Updating..."
            } else {
                "Update yt-dlp"
            })
            .variant(ButtonVariant::Contrast)
            .disabled(state.yt_dlp_updating)
            .on_press(AppState::update_yt_dlp)
            .build(p.k)
            .key("tools-update-ytdlp-button"),
        );

    let mut rows = col().w_full().px(METRICS.pad_outer).gap(METRICS.gap_sm);

    if state.tools.is_empty() {
        let empty_msg = if state.tools_refreshing {
            "Probing installed tools..."
        } else {
            "No tool checks recorded yet. Click Refresh to probe installed binaries."
        };
        rows = rows.child(
            col()
                .w_full()
                .padding(METRICS.pad_outer)
                .radius(p.k.radius.md)
                .fill(p.bg_subtle())
                .border(METRICS.border_w, p.border())
                .child(text(empty_msg).font(p.k.ty.small).color(p.muted()).wrap()),
        );
    } else {
        for tool in &state.tools {
            rows = rows.child(tool_row(tool, p));
        }
    }

    rows = rows
        .child(cookies_card(state, p, layer))
        .child(transcriber_card(state, p, layer));

    col()
        .key("tools-pane")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(header)
        .child(scroll_pane("tools-scroll-area", "tools-scroll", rows, p))
}

fn clean_version(raw: Option<&str>) -> &str {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "—";
    };
    let first_line = s.lines().next().unwrap_or(s).trim();
    if let Some(after_ver) = first_line.strip_prefix("ffmpeg version ") {
        return after_ver.split_whitespace().next().unwrap_or(after_ver);
    }
    if let Some(after_ver) = first_line.strip_prefix("ffprobe version ") {
        return after_ver.split_whitespace().next().unwrap_or(after_ver);
    }
    first_line.split_whitespace().next().unwrap_or(first_line)
}

fn tool_row(tool: &ToolStatus, p: Paint) -> El {
    let status_colors = if tool.available {
        p.success_colors()
    } else {
        p.danger_colors()
    };
    let status_label = if tool.available { "Healthy" } else { "Failed" };
    let version = clean_version(tool.version.as_deref());
    let path = tool.path.as_deref().unwrap_or("not found");

    let mut card = col()
        .key(format!("tool-row-{}", tool.tool.as_str()))
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(p.k.radius.md)
        .fill(p.bg_subtle())
        .border(METRICS.border_w, p.border())
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(
                    el().size(METRICS.dot_size, METRICS.dot_size)
                        .radius(METRICS.radius_pill)
                        .fill(status_colors.icon),
                )
                .child(
                    text(tool.tool.binary_name())
                        .font(p.card_title())
                        .color(p.text())
                        .w(METRICS.tool_name_w),
                )
                .child(
                    text(version)
                        .font(p.k.ty.mono)
                        .color(p.text())
                        .w(METRICS.tool_ver_w),
                )
                .child(
                    text(path)
                        .font(p.k.ty.mono)
                        .color(p.muted())
                        .max_lines(1)
                        .elide_head()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(status_pill(status_label, status_colors, p)),
        );

    if let Some(err) = &tool.error {
        let danger = p.danger_colors();
        card = card.child(
            col()
                .w_full()
                .px(METRICS.pad_sm)
                .py(METRICS.pad_xs)
                .radius(p.k.radius.sm)
                .fill(danger.bg)
                .border(METRICS.border_w, danger.border)
                .child(text(err).font(p.k.ty.mono).color(danger.fg).wrap().w_full()),
        );
    }

    card
}

fn cookies_card(state: &AppState, p: Paint, layer: &mut Vec<El>) -> El {
    let cookies_select = Select::new("tools-cookies-select", COOKIES_LABELS)
        .appearance(SelectAppearance::Field)
        .placement(Placement::BottomEnd)
        .width(METRICS.cookies_select_w)
        .label("Browser cookies")
        .current(Some(state.cookies_label()))
        .open(state.cookies_select_open)
        .on_toggle(|s: &mut AppState| {
            let next = !s.cookies_select_open;
            s.close_selects();
            s.cookies_select_open = next;
        })
        .on_close(|s: &mut AppState| s.cookies_select_open = false)
        .on_choose(|s: &mut AppState, picked: &str, _tx: &mut Tx| {
            s.set_cookies_by_label(picked);
        })
        .build(p.k, layer);

    row()
        .key("tools-cookies-card")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_md)
        .items_center()
        .radius(p.k.radius.md)
        .fill(p.bg_subtle())
        .border(METRICS.border_w, p.border())
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(METRICS.gap_xs)
                .child(
                    text("Browser Session Cookies")
                        .font(p.card_title())
                        .color(p.text()),
                )
                .child(
                    text(
                        "Reuse cookies from an installed browser for logged-in X/Twitter or YouTube videos. No credentials are stored in Spool.",
                    )
                    .font(p.k.ty.small)
                    .color(p.muted())
                    .wrap()
                    .w_full(),
                ),
        )
        .child(cookies_select)
}

fn transcriber_card(state: &AppState, p: Paint, layer: &mut Vec<El>) -> El {
    let transcriber_select = Select::new("tools-transcriber-select", TRANSCRIBER_LABELS)
        .appearance(SelectAppearance::Field)
        .placement(Placement::BottomEnd)
        .width(METRICS.transcriber_select_w)
        .label("Local audio transcriber")
        .current(Some(state.transcriber_label()))
        .open(state.transcriber_select_open)
        .on_toggle(|s: &mut AppState| {
            let next = !s.transcriber_select_open;
            s.close_selects();
            s.transcriber_select_open = next;
        })
        .on_close(|s: &mut AppState| s.transcriber_select_open = false)
        .on_choose(|s: &mut AppState, picked: &str, _tx: &mut Tx| {
            s.set_transcriber_by_label(picked);
        })
        .build(p.k, layer);

    row()
        .key("tools-transcriber-card")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_md)
        .items_center()
        .radius(p.k.radius.md)
        .fill(p.bg_subtle())
        .border(METRICS.border_w, p.border())
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(METRICS.gap_xs)
                .child(
                    text("Local Audio Transcriber")
                        .font(p.card_title())
                        .color(p.text()),
                )
                .child(
                    text(
                        "Transcribe local audio when captions are unavailable or when triggered manually.",
                    )
                    .font(p.k.ty.small)
                    .color(p.muted())
                    .wrap()
                    .w_full(),
                ),
        )
        .child(transcriber_select)
}
