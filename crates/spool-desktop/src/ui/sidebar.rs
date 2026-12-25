//! Left navigation rail with queue counts, library views, tool health indicator, and theme toggle.

use rune::{El, col, el, row, text};
use rune_kit::{Button, ButtonVariant, Divider};

use crate::state::{AppState, Section};
use crate::theme::{METRICS, Paint};
use crate::ui::pill;

pub(crate) fn view(state: &AppState, dark: bool, p: Paint) -> El {
    let active_count = state.count_active_jobs();
    let completed_count = state.count_completed_jobs();
    let failed_count = state.count_failed_jobs();
    let tools_healthy = state.tools_all_healthy();

    let nav_items = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(METRICS.gap_xs)
        .child(group_label("Queue", p))
        .child(nav_row(
            Section::QueueActive,
            state.section == Section::QueueActive,
            (active_count > 0).then(|| active_count.to_string()),
            p,
        ))
        .child(nav_row(
            Section::QueueCompleted,
            state.section == Section::QueueCompleted,
            (completed_count > 0).then(|| completed_count.to_string()),
            p,
        ))
        .child(nav_row(
            Section::QueueFailed,
            state.section == Section::QueueFailed,
            (failed_count > 0).then(|| failed_count.to_string()),
            p,
        ))
        .child(group_label("Library", p))
        .child(nav_row(
            Section::LibraryAll,
            state.section == Section::LibraryAll,
            (!state.media.is_empty()).then(|| state.media.len().to_string()),
            p,
        ))
        .child(nav_row(
            Section::LibraryTranscripts,
            state.section == Section::LibraryTranscripts,
            (!state.transcripts.is_empty()).then(|| state.transcripts.len().to_string()),
            p,
        ))
        .child(group_label("System", p))
        .child(tools_nav_row(
            state.section == Section::Tools,
            tools_healthy,
            !state.tools.is_empty(),
            p,
        ));

    let theme_label = if dark { "Light theme" } else { "Dark theme" };
    let footer = col()
        .w_full()
        .gap(METRICS.gap_sm)
        .child(Divider::horizontal().build(p.k))
        .child(
            Button::new(theme_label)
                .variant(ButtonVariant::Ghost)
                .on_press(move |s: &mut AppState| s.toggle_theme(dark))
                .build(p.k)
                .key("sidebar-theme-toggle")
                .w_full(),
        );

    col()
        .key("spool-sidebar")
        .w(METRICS.sidebar_w)
        .h_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .fill(p.bg_shell())
        .child(
            row()
                .w_full()
                .px(METRICS.pad_sm)
                .py(METRICS.pad_xs)
                .items_center()
                .child(text("Spool").font(p.page_title()).color(p.text())),
        )
        .child(nav_items)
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

fn nav_row(section: Section, selected: bool, badge: Option<String>, p: Paint) -> El {
    let bg = if selected {
        p.bg_elevated()
    } else {
        p.bg_shell()
    };
    let fg = if selected { p.text() } else { p.muted() };

    let mut content = row()
        .key(format!("nav-{}", section.label().to_ascii_lowercase()))
        .w_full()
        .h(METRICS.nav_row_h)
        .px(METRICS.pad_sm)
        .radius(METRICS.radius_sm)
        .items_center()
        .gap(METRICS.gap_sm)
        .fill(bg)
        .on_press(move |s: &mut AppState, _tx: &mut rune::Tx| {
            s.section = section;
        })
        .child(text(section.label()).font(p.k.ty.ui).color(fg).grow(1.0));

    if let Some(count) = badge {
        content = content.child(pill(&count, p.bg_surface(), p.muted(), p));
    }

    content
}

fn tools_nav_row(selected: bool, healthy: bool, has_data: bool, p: Paint) -> El {
    let bg = if selected {
        p.bg_elevated()
    } else {
        p.bg_shell()
    };
    let fg = if selected { p.text() } else { p.muted() };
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
        .radius(METRICS.radius_sm)
        .items_center()
        .gap(METRICS.gap_sm)
        .fill(bg)
        .on_press(|s: &mut AppState, _tx: &mut rune::Tx| {
            s.section = Section::Tools;
        })
        .child(text("Tools").font(p.k.ty.ui).color(fg).grow(1.0))
        .child(
            el().size(METRICS.dot_size, METRICS.dot_size)
                .radius(METRICS.radius_pill)
                .fill(dot_color),
        )
}
