//! Desktop UI shell and shared visual helpers for `spool-desktop`.

mod icons;
mod inspector;
mod library;
mod queue;
mod sidebar;
mod tools;
mod topbar;

use rune::{ColorScheme, Cx, El, col, el, row, text};
use rune_kit::Divider;

use crate::state::{AppState, Section};
use crate::theme::{METRICS, Paint};

/// Resolves whether the current frame should render in dark mode.
#[must_use]
pub(crate) fn is_dark(state: &AppState, cx: &Cx<AppState>) -> bool {
    match state.appearance {
        ColorScheme::Dark => true,
        ColorScheme::Light => false,
        ColorScheme::System => cx.system_dark(),
    }
}

/// Top-level 3-pane desktop layout wrapped in `rune_kit::root`.
pub(crate) fn view(state: &AppState, cx: &mut Cx<AppState>) -> El {
    let dark = is_dark(state, cx);
    let p = Paint::new(dark);

    let main_list = match state.section {
        Section::QueueActive | Section::QueueCompleted | Section::QueueFailed => {
            queue::view(state, p)
        }
        Section::LibraryAll | Section::LibraryTranscripts => library::view(state, p),
        Section::Tools => tools::view(state, p),
    };

    let body = if state.section == Section::Tools {
        row()
            .w_full()
            .grow(1.0)
            .min_w(0.0)
            .min_h(0.0)
            .child(main_list)
    } else {
        row()
            .w_full()
            .grow(1.0)
            .min_w(0.0)
            .min_h(0.0)
            .child(main_list)
            .child(Divider::vertical().build(p.k))
            .child(inspector::view(state, p))
    };

    let mut content = col()
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .fill(p.bg_base())
        .child(topbar::view(state, p))
        .child(Divider::horizontal().build(p.k));

    if let Some(err) = &state.error {
        content = content.child(status_banner(err, true, p));
    } else if let Some(notice) = &state.notice {
        content = content.child(status_banner(notice, false, p));
    }

    content = content.child(body);

    let shell = row()
        .key("spool-root")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .fill(p.bg_shell())
        .child(sidebar::view(state, dark, p))
        .child(Divider::vertical().build(p.k))
        .child(content);

    rune_kit::root(shell, Vec::new())
}

fn status_banner(message: &str, is_error: bool, p: Paint) -> El {
    let colors = if is_error {
        p.danger_colors()
    } else {
        p.info_colors()
    };
    row()
        .w_full()
        .px(METRICS.pad_outer)
        .py(METRICS.pad_xs)
        .fill(colors.bg)
        .child(
            text(message)
                .font(p.k.ty.small)
                .color(colors.fg)
                .wrap()
                .w_full(),
        )
}

/// Vertical selection accent bar (`3px`) placed on the leading edge of active nav rows.
pub(crate) fn selection_bar(active: bool, p: Paint) -> El {
    let bar = el()
        .w(METRICS.accent_bar_w)
        .h(METRICS.accent_bar_h)
        .radius(METRICS.radius_bar);
    if active { bar.fill(p.accent()) } else { bar }
}

/// Compact bordered semantic status pill matching `somewhere-desktop`.
pub(crate) fn status_pill(label: &str, colors: rune_kit::StateColors, p: Paint) -> El {
    row()
        .h_fit()
        .self_center()
        .px(METRICS.pad_pill_x)
        .py(METRICS.pad_pill_y)
        .items_center()
        .radius(p.k.radius.sm)
        .fill(colors.bg)
        .border(METRICS.border_w, colors.border)
        .child(text(label).font(p.k.ty.small_medium).color(colors.fg))
}

/// Compact bordered pill badge used for neutral counts, presets, and provenance labels.
pub(crate) fn pill(label: &str, bg: rune::Color, fg: rune::Color, p: Paint) -> El {
    row()
        .h_fit()
        .self_center()
        .px(METRICS.pad_pill_x)
        .py(METRICS.pad_pill_y)
        .items_center()
        .radius(p.k.radius.sm)
        .fill(bg)
        .border(METRICS.border_w, p.border())
        .child(text(label).font(p.k.ty.small_medium).color(fg))
}

/// Formats bytes per second as a compact human-readable rate string.
#[must_use]
pub(crate) fn format_speed(bytes_per_sec: u64) -> String {
    const MIB: f64 = 1_048_576.0;
    const KIB: f64 = 1_024.0;
    let rate = bytes_per_sec as f64;
    if rate >= MIB {
        format!("{:.1} MB/s", rate / MIB)
    } else if rate >= KIB {
        format!("{:.0} KB/s", rate / KIB)
    } else {
        format!("{bytes_per_sec} B/s")
    }
}

/// Formats a byte count into MB or GB.
#[must_use]
pub(crate) fn format_bytes(bytes: u64) -> String {
    const GIB: f64 = 1_073_741_824.0;
    const MIB: f64 = 1_048_576.0;
    let size = bytes as f64;
    if size >= GIB {
        format!("{:.2} GB", size / GIB)
    } else if size >= MIB {
        format!("{:.1} MB", size / MIB)
    } else {
        format!("{} KB", bytes / 1_024)
    }
}

/// Formats seconds as `MM:SS` or `HH:MM:SS`.
#[must_use]
pub(crate) fn format_duration(seconds: u64) -> String {
    let hrs = seconds / 3_600;
    let mins = (seconds % 3_600) / 60;
    let secs = seconds % 60;
    if hrs > 0 {
        format!("{hrs}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

/// Formats milliseconds as `MM:SS` or `HH:MM:SS`.
#[must_use]
pub(crate) fn format_timestamp_ms(ms: u64) -> String {
    format_duration(ms / 1_000)
}
