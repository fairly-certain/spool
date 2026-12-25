//! Top command bar with URL input, preset segmented control, and primary Grab button.

use rune::{El, Tx, row};
use rune_kit::{Button, ButtonVariant, SegmentedControl, TextInput};

use crate::state::{AppState, PRESET_OPTIONS};
use crate::theme::{METRICS, Paint};

pub(crate) fn view(state: &AppState, p: Paint) -> El {
    let preset_labels: Vec<&str> = PRESET_OPTIONS.iter().map(|(_, label)| *label).collect();

    row()
        .key("spool-topbar")
        .w_full()
        .h(METRICS.topbar_h)
        .px(METRICS.pad_outer)
        .items_center()
        .gap(METRICS.gap_sm)
        .fill(p.bg_base())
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
            SegmentedControl::new(&preset_labels, Some(state.preset_index()))
                .label("Preset")
                .width(Some(METRICS.preset_w))
                .on_pick(|s: &mut AppState, idx: usize, _tx: &mut Tx| {
                    s.set_preset_index(idx);
                })
                .build(p.k)
                .key("topbar-preset-picker"),
        )
        .child(
            Button::new("Grab")
                .variant(ButtonVariant::Contrast)
                .on_press(AppState::submit_grab)
                .build(p.k)
                .key("topbar-grab-button"),
        )
}
