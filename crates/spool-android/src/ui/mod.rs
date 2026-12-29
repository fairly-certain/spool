//! Mobile shell layout, bottom navigation, safe-area/keyboard insets, and shared view helpers.

mod icons;
mod library;
mod onboarding;
mod queue;
mod sandbox;

use std::fmt::Write as _;

use rune::{
    Cx, El, Icon, Image, Key, KeyEvent, ScrollSpec, SurfaceFit, Tx, col, el, icon, row, text,
};
use rune_kit::{Divider, StateColors};

use crate::state::{AppState, ConnectionState, Tab};
use crate::theme::{METRICS, Paint};

/// Top-level mobile view respecting Android safe areas and soft-keyboard insets.
pub(crate) fn view(state: &AppState, cx: &mut Cx<AppState>) -> El {
    let dark = state.config.appearance.resolve_dark(cx.system_dark());
    let p = Paint::new(dark);
    let [safe_top, safe_right, safe_bottom, safe_left] = cx.safe_area();
    let bottom_inset = safe_bottom.max(cx.keyboard_inset());

    let mut shell = col()
        .key("android-root")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .pt(safe_top)
        .pr(safe_right)
        .pb(bottom_inset)
        .pl(safe_left)
        .fill(p.bg_base());

    if state.should_show_onboarding() {
        if let Some(notice) = &state.notice {
            shell = shell.child(banner(notice, false, p));
        }
        shell = shell.child(
            col()
                .key("onboarding-body")
                .grow(1.0)
                .w_full()
                .min_w(0.0)
                .min_h(0.0)
                .child(onboarding::view(state, p)),
        );
        return rune_kit::root(shell, Vec::new()).on_key_preview(handle_back_key);
    }

    if state.player.fullscreen && state.player.is_loaded() && !state.player.is_audio {
        shell = shell.child(library::fullscreen_view(state, p));
        return rune_kit::root(shell, Vec::new()).on_key_preview(handle_back_key);
    }

    let content = match state.tab {
        Tab::Queue => queue::view(state, p),
        Tab::Library => library::view(state, p),
        Tab::Sandbox => sandbox::view(state, p),
    };

    if let Some(err) = &state.error {
        shell = shell.child(banner(err, true, p));
    } else if let Some(notice) = &state.notice {
        shell = shell.child(banner(notice, false, p));
    }

    shell = shell
        .child(
            col()
                .key("shell-body")
                .grow(1.0)
                .w_full()
                .min_w(0.0)
                .min_h(0.0)
                .child(content),
        )
        .child(Divider::horizontal().build(p.k))
        .child(bottom_nav(state.tab, p));

    rune_kit::root(shell, Vec::new()).on_key_preview(handle_back_key)
}

fn handle_back_key(state: &mut AppState, ev: &KeyEvent, _tx: &mut Tx) -> bool {
    if ev.key == Key::Escape {
        return state.handle_back();
    }
    false
}

fn bottom_nav(active: Tab, p: Paint) -> El {
    row()
        .key("bottom-nav")
        .w_full()
        .h(METRICS.nav_h)
        .py(METRICS.nav_pad_y)
        .px(METRICS.pad_sm)
        .items_center()
        .fill(p.bg_nav())
        .child(nav_item(
            "tab-queue",
            "Queue",
            &icons::QUEUE,
            active == Tab::Queue,
            Tab::Queue,
            p,
        ))
        .child(nav_item(
            "tab-library",
            "Library",
            &icons::LIBRARY,
            active == Tab::Library,
            Tab::Library,
            p,
        ))
        .child(nav_item(
            "tab-sandbox",
            "Sandbox",
            &icons::SANDBOX,
            active == Tab::Sandbox,
            Tab::Sandbox,
            p,
        ))
}

fn nav_item(
    key: &str,
    label: &str,
    glyph: &'static Icon,
    active: bool,
    target: Tab,
    p: Paint,
) -> El {
    let fg = if active { p.accent_text() } else { p.muted() };
    col()
        .key(key)
        .role("tab")
        .label(label)
        .a11y_selected(active)
        .focusable(true)
        .grow(1.0)
        .h_full()
        .items_center()
        .justify_center()
        .gap(METRICS.gap_xs)
        .radius(METRICS.radius_sm)
        .on_press(move |s: &mut AppState| s.set_tab(target))
        .child(icon(glyph, METRICS.icon_md).color(fg))
        .child(text(label).font(p.chip_text()).color(fg))
}

pub(crate) fn banner(message: &str, is_error: bool, p: Paint) -> El {
    let colors = if is_error {
        p.danger_colors()
    } else {
        p.info_colors()
    };
    row()
        .key(if is_error {
            "error-banner"
        } else {
            "notice-banner"
        })
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .px(METRICS.pad_outer)
        .py(METRICS.pad_sm)
        .fill(colors.bg)
        .child(
            text(message)
                .font(p.caption())
                .color(colors.fg)
                .wrap()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            row()
                .key("banner-dismiss")
                .label("Dismiss")
                .focusable(true)
                .padding(METRICS.pad_xs)
                .radius(METRICS.radius_sm)
                .on_press(move |s: &mut AppState| {
                    if is_error {
                        s.error = None;
                    } else {
                        s.notice = None;
                    }
                })
                .child(icon(&icons::CLOSE, METRICS.icon_sm).color(colors.fg)),
        )
}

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

pub(crate) fn status_pill(label: &str, colors: StateColors, p: Paint) -> El {
    row()
        .h_fit()
        .px(METRICS.pad_pill_x)
        .py(METRICS.pad_pill_y)
        .items_center()
        .radius(METRICS.radius_sm)
        .fill(colors.bg)
        .border(METRICS.border_w, colors.border)
        .child(text(label).font(p.chip_text()).color(colors.fg))
}

pub(crate) fn neutral_pill(label: &str, p: Paint) -> El {
    row()
        .h_fit()
        .px(METRICS.pad_pill_x)
        .py(METRICS.pad_pill_y)
        .items_center()
        .radius(METRICS.radius_sm)
        .fill(p.bg_elevated())
        .border(METRICS.border_w, p.border())
        .child(text(label).font(p.chip_text()).color(p.muted()))
}

pub(crate) fn chip_button(
    key: &str,
    label: &str,
    selected: bool,
    on_press: impl Fn(&mut AppState) + 'static,
    p: Paint,
) -> El {
    let (bg, border, fg) = if selected {
        (p.accent(), p.accent(), p.accent_fg())
    } else {
        (p.bg_card(), p.border(), p.text())
    };
    row()
        .key(key)
        .role("button")
        .label(label)
        .a11y_selected(selected)
        .focusable(true)
        .h(METRICS.chip_h)
        .px(METRICS.pad_card)
        .items_center()
        .justify_center()
        .radius(METRICS.radius_pill)
        .fill(bg)
        .border(METRICS.border_w, border)
        .on_press(on_press)
        .child(text(label).font(p.chip_text()).color(fg))
}

pub(crate) fn connection_pill(state: &AppState, p: Paint) -> El {
    let conn = &state.connection;
    let (status_label, colors) = match conn {
        ConnectionState::Connected {
            tools_ready: true, ..
        } => ("Connected", p.success_colors()),
        ConnectionState::Connected {
            tools_ready: false, ..
        } => ("Tools missing", p.warning_colors()),
        ConnectionState::Connecting => ("Connecting", p.info_colors()),
        ConnectionState::Offline { .. } => ("Offline", p.danger_colors()),
    };
    let profile_name = state.config.active_profile_name();
    let a11y_label = format!("{profile_name}, {status_label}");
    row()
        .key("header-connection-pill")
        .role("button")
        .label(a11y_label)
        .a11y_selected(state.sandbox_switcher_open)
        .focusable(true)
        .h_fit()
        .px(METRICS.pad_pill_x)
        .py(METRICS.pad_pill_y)
        .gap(METRICS.gap_xs)
        .items_center()
        .radius(METRICS.radius_pill)
        .fill(colors.bg)
        .border(METRICS.border_w, colors.border)
        .on_press(AppState::toggle_sandbox_switcher)
        .child(
            el().size(METRICS.dot_size, METRICS.dot_size)
                .radius(METRICS.radius_pill)
                .fill(colors.icon),
        )
        .child(
            text(profile_name)
                .font(p.chip_text())
                .color(colors.fg)
                .max_lines(1),
        )
        .child(icon(&icons::CHEVRON_DOWN, METRICS.icon_sm).color(colors.fg))
}

/// Inline multi-sandbox switcher card rendered beneath Queue or Library headers.
pub(crate) fn sandbox_switcher_drawer(state: &AppState, p: Paint) -> El {
    let mut profiles_list = col()
        .key("sandbox-switcher-profiles")
        .w_full()
        .gap(METRICS.gap_xs)
        .max_h(METRICS.switcher_max_h)
        .scroll(ScrollSpec::default());

    for profile in &state.config.profiles {
        let active = profile.id == state.config.active_profile_id;
        let profile_id = profile.id.clone();
        let row_bg = if active {
            p.highlight_row_bg()
        } else {
            p.bg_card()
        };
        profiles_list = profiles_list.child(
            row()
                .key(format!("switcher-profile-{}", profile.id))
                .role("button")
                .label(&profile.name)
                .a11y_selected(active)
                .focusable(true)
                .w_full()
                .min_h(METRICS.touch_h)
                .px(METRICS.pad_card)
                .py(METRICS.pad_sm)
                .items_center()
                .gap(METRICS.gap_sm)
                .radius(METRICS.radius_sm)
                .fill(row_bg)
                .border(
                    METRICS.border_w,
                    if active { p.accent() } else { p.border() },
                )
                .on_press(move |s: &mut AppState| s.connect_to_profile(&profile_id))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .child(text(&profile.name).font(p.card_title()).color(p.text()))
                        .child(
                            text(&profile.endpoint_url)
                                .font(p.k.ty.mono)
                                .color(p.muted())
                                .max_lines(1),
                        ),
                )
                .child(if active {
                    icon(&icons::CHECK, METRICS.icon_sm).color(p.accent_text())
                } else {
                    el().size(METRICS.icon_sm, METRICS.icon_sm)
                }),
        );
    }

    let card = col()
        .key("sandbox-switcher-drawer")
        .w_full()
        .padding(METRICS.pad_sm)
        .gap(METRICS.gap_xs)
        .radius(METRICS.radius_md)
        .fill(p.bg_elevated())
        .border(METRICS.border_w, p.border())
        .child(profiles_list)
        .child(Divider::horizontal().build(p.k))
        .child(
            row()
                .key("switcher-manage-sandboxes")
                .role("button")
                .label("Manage sandboxes")
                .focusable(true)
                .w_full()
                .h(METRICS.chip_h)
                .px(METRICS.pad_card)
                .items_center()
                .justify_between()
                .radius(METRICS.radius_sm)
                .fill(p.bg_card())
                .on_press(|s: &mut AppState| s.set_tab(Tab::Sandbox))
                .child(
                    text("Manage sandboxes...")
                        .font(p.chip_text())
                        .color(p.accent_text()),
                )
                .child(icon(&icons::SANDBOX, METRICS.icon_sm).color(p.accent_text())),
        );
    col()
        .w_full()
        .px(METRICS.pad_outer)
        .pb(METRICS.gap_sm)
        .child(card)
}

/// Rounded 16:9 thumbnail preview with cover fit, audio/video fallback icon, and optional
/// bottom-right duration pill overlay.
pub(crate) fn thumbnail_box(
    image: Option<&Image>,
    width: f32,
    height: f32,
    is_audio: bool,
    duration_secs: Option<u64>,
    p: Paint,
) -> El {
    let mut box_el = col()
        .w(width)
        .h(height)
        .shrink_by(0.0)
        .radius(METRICS.radius_sm)
        .fill(p.bg_elevated())
        .border(METRICS.border_w, p.border());

    if let Some(img) = image {
        box_el = box_el
            .clip_rounded(METRICS.radius_sm)
            .pixels_fit(img.pixels(), SurfaceFit::Fill);
        if let Some(dur) = duration_secs {
            box_el = box_el
                .justify_end()
                .items_end()
                .padding(METRICS.badge_overlay_pad)
                .child(duration_badge(dur, p));
        }
        return box_el;
    }

    let fallback = if is_audio {
        &icons::MUSIC
    } else {
        &icons::FILM
    };
    if let Some(dur) = duration_secs {
        box_el
            .justify_between()
            .child(el().h(METRICS.badge_overlay_pad))
            .child(
                row()
                    .w_full()
                    .justify_center()
                    .child(icon(fallback, METRICS.icon_md).color(p.muted())),
            )
            .child(
                row()
                    .w_full()
                    .justify_end()
                    .pr(METRICS.badge_overlay_pad)
                    .pb(METRICS.badge_overlay_pad)
                    .child(duration_badge(dur, p)),
            )
    } else {
        box_el
            .items_center()
            .justify_center()
            .child(icon(fallback, METRICS.icon_md).color(p.muted()))
    }
}

pub(crate) fn duration_badge(seconds: u64, p: Paint) -> El {
    row()
        .h_fit()
        .px(METRICS.pad_pill_x)
        .py(METRICS.pad_pill_y)
        .radius(METRICS.radius_sm)
        .fill(Paint::overlay_scrim())
        .child(
            text(format_duration(seconds))
                .font(p.chip_text())
                .color(Paint::overlay_fg()),
        )
}

pub(crate) fn storage_summary_label(count: usize, total_bytes: u64) -> String {
    let noun = if count == 1 { "item" } else { "items" };
    format!("{count} {noun} · {}", format_bytes(total_bytes))
}

pub(crate) fn format_duration(seconds: u64) -> String {
    let mut buf = String::with_capacity(8);
    let hrs = seconds / 3_600;
    let mins = (seconds % 3_600) / 60;
    let secs = seconds % 60;
    let res = if hrs > 0 {
        write!(buf, "{hrs}:{mins:02}:{secs:02}")
    } else {
        write!(buf, "{mins:02}:{secs:02}")
    };
    debug_assert!(res.is_ok(), "writing to String is infallible");
    buf
}

pub(crate) fn format_timestamp_ms(ms: u64) -> String {
    format_duration(ms / 1_000)
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const GIB: f64 = 1_073_741_824.0;
    const MIB: f64 = 1_048_576.0;
    let size = bytes as f64;
    if size >= GIB {
        format!("{:.2} GB", size / GIB)
    } else if size >= MIB {
        format!("{:.1} MB", size / MIB)
    } else if bytes >= 1_024 {
        format!("{} KB", bytes / 1_024)
    } else {
        format!("{bytes} B")
    }
}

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
