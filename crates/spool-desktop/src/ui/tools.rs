//! Tools health view displaying supervised CLI binaries, versions, errors, and actions.

use rune::{El, col, el, row, text};
use rune_kit::{Button, ButtonVariant};
use spool_protocol::ToolStatus;

use crate::state::AppState;
use crate::theme::{METRICS, Paint};
use crate::ui::pill;

pub(crate) fn view(state: &AppState, p: Paint) -> El {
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
            Button::new("Refresh")
                .variant(ButtonVariant::Neutral)
                .on_press(AppState::refresh_tools)
                .build(p.k)
                .key("tools-refresh-button"),
        )
        .child(
            Button::new("Update yt-dlp")
                .variant(ButtonVariant::Contrast)
                .on_press(AppState::update_yt_dlp)
                .build(p.k)
                .key("tools-update-ytdlp-button"),
        );

    let mut content = col()
        .key("tools-pane")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .padding(METRICS.pad_outer)
        .gap(METRICS.gap_sm)
        .child(header);

    if state.tools.is_empty() {
        content = content.child(
            col()
                .w_full()
                .padding(METRICS.pad_outer)
                .radius(METRICS.radius_md)
                .fill(p.bg_surface())
                .child(
                    text("No tool checks recorded yet. Click Refresh to probe installed binaries.")
                        .font(p.k.ty.small)
                        .color(p.muted()),
                ),
        );
        return content;
    }

    for tool in &state.tools {
        content = content.child(tool_row(tool, p));
    }

    content
}

fn tool_row(tool: &ToolStatus, p: Paint) -> El {
    let status_colors = if tool.available {
        p.success_colors()
    } else {
        p.danger_colors()
    };
    let status_label = if tool.available { "Healthy" } else { "Failed" };
    let version = tool.version.as_deref().unwrap_or("—");
    let path = tool.path.as_deref().unwrap_or("not found");

    let mut card = col()
        .key(format!("tool-row-{}", tool.tool.as_str()))
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_xs)
        .radius(METRICS.radius_md)
        .fill(p.bg_surface())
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
                        .font(p.k.ty.small_medium)
                        .color(p.text())
                        .w(METRICS.tool_ver_w),
                )
                .child(
                    text(path)
                        .font(p.k.ty.small)
                        .color(p.muted())
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(pill(status_label, status_colors.bg, status_colors.fg, p)),
        );

    if let Some(err) = &tool.error {
        card = card.child(
            text(err)
                .font(p.k.ty.small)
                .color(p.danger_colors().fg)
                .wrap()
                .w_full(),
        );
    }

    card
}
