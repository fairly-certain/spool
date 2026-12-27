//! Desktop UI shell and shared visual helpers for `spool-desktop`.

mod events;
mod icons;
mod inspector;
mod library;
mod queue;
mod sidebar;
mod subscriptions;
mod tools;
mod topbar;

use rune::{
    ColorScheme, Cx, El, Image, Key, KeyEvent, ScrollSpec, SurfaceFit, TextEdit, Tx, col, el, icon,
    row, text,
};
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
    let mut layer = Vec::new();

    let main_list = match state.section {
        Section::QueueActive | Section::QueueCompleted | Section::QueueFailed => {
            queue::view(state, p)
        }
        Section::LibraryAll | Section::LibraryTranscripts => library::view(state, p),
        Section::Subscriptions => subscriptions::view(state, p),
        Section::Events => events::view(state, p, &mut layer),
        Section::Tools => tools::view(state, p, &mut layer),
    };

    let body = if matches!(
        state.section,
        Section::Tools | Section::Subscriptions | Section::Events
    ) || !state.inspector_open
    {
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
        .child(topbar::view(state, p, &mut layer))
        .child(Divider::horizontal().build(p.k));

    if let Some(err) = &state.error {
        content = content.child(status_banner(err, true, p));
    }
    if let Some(notice) = &state.notice {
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

    rune_kit::root(shell, layer).on_key_preview(handle_global_shortcut)
}

fn handle_global_shortcut(state: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.key == Key::Escape {
        if state.quality_select_open
            || state.format_select_open
            || state.cookies_select_open
            || state.transcriber_select_open
            || state.hook_event_select_open
        {
            state.close_selects();
            return true;
        }
        if state.error.is_some() {
            state.error = None;
            return true;
        }
        if state.notice.is_some() {
            state.notice = None;
            return true;
        }
        if matches!(
            state.section,
            Section::LibraryAll | Section::LibraryTranscripts
        ) && !state.search_query.text.is_empty()
        {
            state.search_query = TextEdit::default();
            state.on_search_query_changed();
            return true;
        }
        return false;
    }

    if ev.is_command('1') {
        tx.blur();
        state.set_section(Section::QueueActive);
        return true;
    }
    if ev.is_command('2') {
        tx.blur();
        state.set_section(Section::QueueCompleted);
        return true;
    }
    if ev.is_command('3') {
        tx.blur();
        state.set_section(Section::QueueFailed);
        return true;
    }
    if ev.is_command('4') {
        tx.blur();
        state.set_section(Section::LibraryAll);
        return true;
    }
    if ev.is_command('5') {
        tx.blur();
        state.set_section(Section::LibraryTranscripts);
        return true;
    }
    if ev.is_command('6') {
        tx.blur();
        state.set_section(Section::Events);
        return true;
    }
    if ev.is_command('7') {
        tx.blur();
        state.set_section(Section::Tools);
        return true;
    }
    if ev.is_command('l') {
        tx.focus("topbar-url-input", true);
        return true;
    }
    if ev.is_command('f') {
        if state.section != Section::LibraryTranscripts {
            state.set_section(Section::LibraryAll);
        }
        tx.focus("library-search-input", true);
        return true;
    }
    if ev.is_command('i') {
        state.toggle_inspector();
        return true;
    }
    if ev.is_command('r') {
        state.refresh_all();
        return true;
    }

    if !tx.text_focused()
        && !state.quality_select_open
        && !state.format_select_open
        && !state.cookies_select_open
        && !state.transcriber_select_open
        && !state.hook_event_select_open
    {
        if ev.key == Key::Down {
            state.move_selection(true);
            return true;
        }
        if ev.key == Key::Up {
            state.move_selection(false);
            return true;
        }
    }

    false
}

/// Vertical scrollable viewport with soft overflow edge fade and native Rune scrollbar.
#[must_use]
pub(crate) fn scroll_pane(area_key: &str, scroll_key: &str, content: El, p: Paint) -> El {
    let viewport = col()
        .grow(1.0)
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .pb(METRICS.scroll_bottom_pad)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(METRICS.gap_md)
        .child(content);
    rune_kit::scroll_bar(p.k, area_key, scroll_key, viewport)
        .grow(1.0)
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
}

fn status_banner(message: &str, is_error: bool, p: Paint) -> El {
    let colors = if is_error {
        p.danger_colors()
    } else {
        p.info_colors()
    };
    row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .px(METRICS.pad_outer)
        .py(METRICS.pad_xs)
        .fill(colors.bg)
        .child(
            text(message)
                .font(p.k.ty.small)
                .color(colors.fg)
                .wrap()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            row()
                .key("status-banner-dismiss")
                .padding(METRICS.pad_xs)
                .radius(p.k.radius.sm)
                .hover_fill(p.bg_elevated())
                .on_press(move |s: &mut AppState, _tx: &mut Tx| {
                    if is_error {
                        s.error = None;
                    } else {
                        s.notice = None;
                    }
                })
                .child(icon(&icons::CLOSE, METRICS.icon_sm).color(colors.fg)),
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

/// Rounded 16:9 thumbnail preview box, falling back to a subtle film icon placeholder.
#[must_use]
pub(crate) fn thumbnail_box(image: Option<&Image>, p: Paint) -> El {
    let base = row()
        .w(METRICS.thumb_w)
        .h(METRICS.thumb_h)
        .shrink_by(0.0)
        .radius(p.k.radius.sm)
        .fill(p.bg_base())
        .border(METRICS.border_w, p.border());

    if let Some(img) = image {
        base.clip_rounded(p.k.radius.sm)
            .pixels_fit(img.pixels(), SurfaceFit::Fill)
    } else {
        base.items_center()
            .justify_center()
            .child(icon(&icons::FILM, METRICS.icon_sm).color(p.muted()))
    }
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

/// Appends the metadata separator `" · "` when `buf` is non-empty.
pub(crate) fn push_meta_sep(buf: &mut String) {
    if !buf.is_empty() {
        buf.push_str(" · ");
    }
}

/// Appends `part` to `buf`, separating entries with `" · "`.
pub(crate) fn push_meta_part(buf: &mut String, part: &str) {
    push_meta_sep(buf);
    buf.push_str(part);
}

/// Writes bytes per second as a compact human-readable rate string into `buf`.
pub(crate) fn write_speed(buf: &mut String, bytes_per_sec: u64) {
    use std::fmt::Write;
    const MIB: f64 = 1_048_576.0;
    const KIB: f64 = 1_024.0;
    let rate = bytes_per_sec as f64;
    let res = if rate >= MIB {
        write!(buf, "{:.1} MB/s", rate / MIB)
    } else if rate >= KIB {
        write!(buf, "{:.0} KB/s", rate / KIB)
    } else {
        write!(buf, "{bytes_per_sec} B/s")
    };
    debug_assert!(res.is_ok(), "writing to String is infallible");
}

/// Formats bytes per second as a compact human-readable rate string.
#[must_use]
pub(crate) fn format_speed(bytes_per_sec: u64) -> String {
    let mut buf = String::with_capacity(12);
    write_speed(&mut buf, bytes_per_sec);
    buf
}

/// Writes a byte count into `buf` as B, KB, MB, or GB.
pub(crate) fn write_bytes(buf: &mut String, bytes: u64) {
    use std::fmt::Write;
    const GIB: f64 = 1_073_741_824.0;
    const MIB: f64 = 1_048_576.0;
    let size = bytes as f64;
    let res = if size >= GIB {
        write!(buf, "{:.2} GB", size / GIB)
    } else if size >= MIB {
        write!(buf, "{:.1} MB", size / MIB)
    } else if bytes >= 1_024 {
        write!(buf, "{} KB", bytes / 1_024)
    } else {
        write!(buf, "{bytes} B")
    };
    debug_assert!(res.is_ok(), "writing to String is infallible");
}

/// Formats a byte count into B, KB, MB, or GB.
#[must_use]
pub(crate) fn format_bytes(bytes: u64) -> String {
    let mut buf = String::with_capacity(12);
    write_bytes(&mut buf, bytes);
    buf
}

/// Writes seconds as `MM:SS` or `HH:MM:SS` into `buf`.
pub(crate) fn write_duration(buf: &mut String, seconds: u64) {
    use std::fmt::Write;
    let hrs = seconds / 3_600;
    let mins = (seconds % 3_600) / 60;
    let secs = seconds % 60;
    let res = if hrs > 0 {
        write!(buf, "{hrs}:{mins:02}:{secs:02}")
    } else {
        write!(buf, "{mins:02}:{secs:02}")
    };
    debug_assert!(res.is_ok(), "writing to String is infallible");
}

/// Formats seconds as `MM:SS` or `HH:MM:SS`.
#[must_use]
pub(crate) fn format_duration(seconds: u64) -> String {
    let mut buf = String::with_capacity(8);
    write_duration(&mut buf, seconds);
    buf
}

/// Formats milliseconds as `MM:SS` or `HH:MM:SS`.
#[must_use]
pub(crate) fn format_timestamp_ms(ms: u64) -> String {
    format_duration(ms / 1_000)
}

/// Formats a past timestamp relative to `now_ms` (e.g. `"Just now"`, `"5m ago"`, `"2h ago"`, `"3d ago"`).
#[must_use]
pub(crate) fn format_relative_time(timestamp_ms: i64, now_ms: i64) -> String {
    let delta_secs = now_ms.saturating_sub(timestamp_ms).max(0) / 1_000;
    if delta_secs < 60 {
        "Just now".to_owned()
    } else if delta_secs < 3_600 {
        format!("{}m ago", delta_secs / 60)
    } else if delta_secs < 86_400 {
        format!("{}h ago", delta_secs / 3_600)
    } else {
        format!("{}d ago", delta_secs / 86_400)
    }
}
