//! Compact single-row top command bar with URL input, Quality/Format dropdowns, and Grab button.

use rune::{El, Tx, row};
use rune_kit::{Button, ButtonVariant, Placement, Select, SelectAppearance, TextInput};

use crate::state::{AppState, FORMAT_OPTIONS, QUALITY_OPTIONS};
use crate::theme::{METRICS, Paint};

pub(crate) fn view(state: &AppState, p: Paint, layer: &mut Vec<El>) -> El {
    let quality_labels: Vec<&str> = QUALITY_OPTIONS.iter().map(|(_, label)| *label).collect();
    let format_labels: Vec<&str> = FORMAT_OPTIONS.iter().map(|(_, label)| *label).collect();

    let quality_select = Select::new("topbar-quality-select", &quality_labels)
        .appearance(SelectAppearance::Field)
        .placement(Placement::BottomEnd)
        .width(METRICS.quality_select_w)
        .label("Quality")
        .current(Some(state.quality_label()))
        .open(state.quality_select_open)
        .on_toggle(|s: &mut AppState| {
            let next = !s.quality_select_open;
            s.quality_select_open = next;
            if next {
                s.format_select_open = false;
                s.cookies_select_open = false;
            }
        })
        .on_close(|s: &mut AppState| s.quality_select_open = false)
        .on_choose(|s: &mut AppState, picked: &str, _tx: &mut Tx| {
            s.set_quality_by_label(picked);
        })
        .build(p.k, layer);

    let format_select = Select::new("topbar-format-select", &format_labels)
        .appearance(SelectAppearance::Field)
        .placement(Placement::BottomEnd)
        .width(METRICS.format_select_w)
        .label("Format")
        .current(Some(state.format_label()))
        .open(state.format_select_open)
        .on_toggle(|s: &mut AppState| {
            let next = !s.format_select_open;
            s.format_select_open = next;
            if next {
                s.quality_select_open = false;
                s.cookies_select_open = false;
            }
        })
        .on_close(|s: &mut AppState| s.format_select_open = false)
        .on_choose(|s: &mut AppState, picked: &str, _tx: &mut Tx| {
            s.set_format_by_label(picked);
        })
        .build(p.k, layer);

    row()
        .key("spool-topbar")
        .w_full()
        .items_center()
        .px(METRICS.pad_outer)
        .py(METRICS.pad_sm)
        .gap(METRICS.gap_sm)
        .fill(p.bg_base())
        .child(
            TextInput::new(&state.url_input)
                .label("Media URL")
                .placeholder("Paste a URL to grab...")
                .on_edit(|s: &mut AppState| &mut s.url_input)
                .on_submit(|s: &mut AppState, _tx: &mut Tx| s.submit_grab())
                .build(p.k)
                .key("topbar-url-input")
                .grow(1.0)
                .min_w(0.0),
        )
        .child(quality_select)
        .child(format_select)
        .child(
            Button::new("Grab")
                .variant(ButtonVariant::Contrast)
                .on_press(AppState::submit_grab)
                .build(p.k)
                .key("topbar-grab-button"),
        )
}
