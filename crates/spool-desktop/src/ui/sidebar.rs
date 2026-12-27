//! Left navigation rail with vector icons, bordered count pills, active accent bar, and theme toggle.

use rune::{El, Icon, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, Divider};

use crate::state::{AppState, Section};
use crate::theme::{METRICS, Paint};
use crate::ui::{icons, scroll_pane, selection_bar, status_pill};

fn section_icon(section: Section) -> &'static Icon {
    match section {
        Section::QueueActive => &icons::QUEUE,
        Section::QueueCompleted => &icons::CHECK_CIRCLE,
        Section::QueueFailed => &icons::ALERT,
        Section::LibraryAll => &icons::LIBRARY,
        Section::LibraryTranscripts => &icons::TRANSCRIPT,
        Section::Subscriptions => &icons::RSS,
        Section::Events => &icons::BOLT,
        Section::Tools => &icons::TOOLS,
    }
}

pub(super) fn view(state: &AppState, dark: bool, p: Paint) -> El {
    let counts = state.sidebar_counts();
    let tools_healthy = state.tools_all_healthy();

    let nav_items = col()
        .w_full()
        .gap(METRICS.gap_xs)
        .child(group_label("Queue", p))
        .child(nav_row(
            Section::QueueActive,
            state.section == Section::QueueActive,
            (counts.active_jobs > 0)
                .then(|| count_pill(&counts.active_jobs.to_string(), Some(p.info_colors()), p)),
            p,
        ))
        .child(nav_row(
            Section::QueueCompleted,
            state.section == Section::QueueCompleted,
            (counts.completed_jobs > 0).then(|| {
                count_pill(
                    &counts.completed_jobs.to_string(),
                    Some(p.success_colors()),
                    p,
                )
            }),
            p,
        ))
        .child(nav_row(
            Section::QueueFailed,
            state.section == Section::QueueFailed,
            (counts.failed_jobs > 0)
                .then(|| count_pill(&counts.failed_jobs.to_string(), Some(p.danger_colors()), p)),
            p,
        ))
        .child(group_label("Library", p))
        .child(nav_row(
            Section::LibraryAll,
            state.section == Section::LibraryAll,
            (counts.media_count > 0).then(|| count_pill(&counts.media_count.to_string(), None, p)),
            p,
        ))
        .child(nav_row(
            Section::LibraryTranscripts,
            state.section == Section::LibraryTranscripts,
            (counts.transcript_count > 0)
                .then(|| count_pill(&counts.transcript_count.to_string(), None, p)),
            p,
        ))
        .child(nav_row(
            Section::Subscriptions,
            state.section == Section::Subscriptions,
            (counts.subscriptions_count > 0)
                .then(|| count_pill(&counts.subscriptions_count.to_string(), None, p)),
            p,
        ))
        .child(group_label("System", p))
        .child(nav_row(
            Section::Events,
            state.section == Section::Events,
            (counts.enabled_hooks_count > 0)
                .then(|| count_pill(&counts.enabled_hooks_count.to_string(), None, p)),
            p,
        ))
        .child(tools_nav_row(
            state.section == Section::Tools,
            tools_healthy,
            !state.tools.is_empty(),
            p,
        ));

    let theme_label = if dark { "Light theme" } else { "Dark theme" };
    let theme_icon = if dark { &icons::SUN } else { &icons::MOON };
    let footer = col()
        .w_full()
        .gap(METRICS.gap_sm)
        .child(Divider::horizontal().build(p.k))
        .child(
            Button::new(theme_label)
                .variant(ButtonVariant::Ghost)
                .icon(theme_icon)
                .on_press(move |s: &mut AppState| s.toggle_theme(dark))
                .build(p.k)
                .key("sidebar-theme-toggle")
                .w_full(),
        );

    let top_inset = if cfg!(target_os = "macos") {
        METRICS.sidebar_top_mac
    } else {
        METRICS.gap_sm
    };

    col()
        .key("spool-sidebar")
        .w(METRICS.sidebar_w)
        .h_full()
        .min_h(0.0)
        .px(METRICS.pad_card)
        .pb(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .fill(p.bg_shell())
        .child(
            row()
                .w_full()
                .pt(top_inset)
                .px(METRICS.pad_sm)
                .pb(METRICS.pad_xs)
                .items_center()
                .gap(METRICS.gap_sm)
                .child(icon(&icons::BRAND, METRICS.icon_brand).color(p.accent()))
                .child(text("Spool").font(p.detail_title()).color(p.text())),
        )
        .child(scroll_pane(
            "sidebar-scroll-area",
            "sidebar-scroll",
            nav_items,
            p,
        ))
        .child(footer)
}

fn group_label(title: &str, p: Paint) -> El {
    row()
        .w_full()
        .px(METRICS.pad_sm)
        .pt(METRICS.pad_sm)
        .pb(METRICS.pad_xs)
        .child(text(title).font(p.label()).color(p.muted()))
}

fn count_pill(label: &str, colors: Option<rune_kit::StateColors>, p: Paint) -> El {
    colors.map_or_else(
        || {
            row()
                .h_fit()
                .self_center()
                .px(METRICS.pad_pill_x)
                .py(METRICS.pad_pill_y)
                .items_center()
                .radius(p.k.radius.sm)
                .fill(p.bg_elevated())
                .border(METRICS.border_w, p.border())
                .child(text(label).font(p.k.ty.small_medium).color(p.muted()))
        },
        |c| status_pill(label, c, p),
    )
}

fn nav_row(section: Section, selected: bool, badge: Option<El>, p: Paint) -> El {
    let fill = if selected {
        p.bg_base()
    } else {
        rune::Color::TRANSPARENT
    };
    let border = if selected {
        p.border()
    } else {
        rune::Color::TRANSPARENT
    };
    let fg = if selected { p.text() } else { p.muted() };
    let font = if selected {
        p.k.ty.ui_medium
    } else {
        p.k.ty.ui
    };

    let mut content = row()
        .key(section.nav_key())
        .w_full()
        .h(METRICS.nav_row_h)
        .px(METRICS.pad_sm)
        .radius(p.k.radius.sm)
        .items_center()
        .gap(METRICS.gap_sm)
        .fill(fill)
        .hover_fill(p.bg_base())
        .border(METRICS.border_w, border)
        .on_press(move |s: &mut AppState, tx: &mut rune::Tx| {
            tx.blur();
            s.set_section(section);
        })
        .child(selection_bar(selected, p))
        .child(icon(section_icon(section), METRICS.icon_sm).color(fg))
        .child(text(section.label()).font(font).color(fg).grow(1.0));

    if let Some(pill_el) = badge {
        content = content.child(pill_el);
    }

    content
}

fn tools_nav_row(selected: bool, healthy: bool, has_data: bool, p: Paint) -> El {
    let fill = if selected {
        p.bg_base()
    } else {
        rune::Color::TRANSPARENT
    };
    let border = if selected {
        p.border()
    } else {
        rune::Color::TRANSPARENT
    };
    let fg = if selected { p.text() } else { p.muted() };
    let font = if selected {
        p.k.ty.ui_medium
    } else {
        p.k.ty.ui
    };
    let dot_color = if !has_data {
        p.muted()
    } else if healthy {
        p.success_colors().icon
    } else {
        p.danger_colors().icon
    };

    row()
        .key("nav-tools")
        .w_full()
        .h(METRICS.nav_row_h)
        .px(METRICS.pad_sm)
        .radius(p.k.radius.sm)
        .items_center()
        .gap(METRICS.gap_sm)
        .fill(fill)
        .hover_fill(p.bg_base())
        .border(METRICS.border_w, border)
        .on_press(|s: &mut AppState, tx: &mut rune::Tx| {
            tx.blur();
            s.set_section(Section::Tools);
        })
        .child(selection_bar(selected, p))
        .child(icon(section_icon(Section::Tools), METRICS.icon_sm).color(fg))
        .child(text("Tools").font(font).color(fg).grow(1.0))
        .child(
            el().size(METRICS.dot_size, METRICS.dot_size)
                .radius(METRICS.radius_pill)
                .fill(dot_color),
        )
}
