//! Top command bar with URL input, Grab button, and compact Quality / Format pickers.

use rune::{El, Tx, col, row, text};
use rune_kit::{Button, ButtonVariant, SegmentedControl, TextInput};

use crate::state::{AppState, FORMAT_OPTIONS, QUALITY_OPTIONS};
use crate::theme::{METRICS, Paint};

pub(crate) fn view(state: &AppState, p: Paint) -> El {
    let quality_labels: Vec<&str> = QUALITY_OPTIONS.iter().map(|(_, label)| *label).collect();
    let format_labels: Vec<&str> = FORMAT_OPTIONS.iter().map(|(_, label)| *label).collect();

    let url_row = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .child(
            TextInput::new(&state.url_input)
                .label("Media URL")
                .placeholder("Paste a URL to grab...")
                .width(Some(METRICS.url_input_w))
                .on_edit(|s: &mut AppState| &mut s.url_input)
                .on_submit(|s: &mut AppState, _tx: &mut Tx| s.submit_grab())
                .build(p.k)
                .key("topbar-url-input")
                .grow(1.0),
        )
        .child(
            Button::new("Grab")
                .variant(ButtonVariant::Contrast)
                .on_press(AppState::submit_grab)
                .build(p.k)
                .key("topbar-grab-button"),
        );

    let options_row = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_md)
        .child(
            row()
                .items_center()
                .gap(METRICS.gap_xs)
                .child(text("Quality").font(p.label()).color(p.muted()))
                .child(
                    SegmentedControl::new(&quality_labels, Some(state.quality_index()))
                        .label("Quality")
                        .width(Some(METRICS.quality_w))
                        .on_pick(|s: &mut AppState, idx: usize, _tx: &mut Tx| {
                            s.set_quality_index(idx);
                        })
                        .build(p.k)
                        .key("topbar-quality-picker"),
                ),
        )
        .child(
            row()
                .items_center()
                .gap(METRICS.gap_xs)
                .child(text("Format").font(p.label()).color(p.muted()))
                .child(
                    SegmentedControl::new(&format_labels, Some(state.format_index()))
                        .label("Format")
                        .width(Some(METRICS.format_w))
                        .on_pick(|s: &mut AppState, idx: usize, _tx: &mut Tx| {
                            s.set_format_index(idx);
                        })
                        .build(p.k)
                        .key("topbar-format-picker"),
                ),
        );

    col()
        .key("spool-topbar")
        .w_full()
        .px(METRICS.pad_outer)
        .py(METRICS.pad_sm)
        .gap(METRICS.gap_sm)
        .fill(p.bg_base())
        .child(url_row)
        .child(options_row)
}
