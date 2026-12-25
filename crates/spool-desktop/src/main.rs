//! Spool Desktop — native GPU-rendered desktop app built on Rune.

mod theme;

use rune::{App, AppSpec, ColorScheme, Cx, El, KeyboardDispatch, PointerDispatch, col, text};

use crate::theme::{METRICS, kit};

#[derive(Debug, Clone)]
struct AppState {
    appearance: ColorScheme,
    status: &'static str,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            appearance: ColorScheme::System,
            status: "Phase 0 scaffold ready.",
        }
    }
}

fn is_dark(state: &AppState, cx: &Cx<AppState>) -> bool {
    match state.appearance {
        ColorScheme::Dark => true,
        ColorScheme::Light => false,
        ColorScheme::System => cx.system_dark(),
    }
}

fn view(state: &AppState, cx: &mut Cx<AppState>) -> El {
    let k = kit(is_dark(state, cx));
    col()
        .key("spool-root")
        .w_full()
        .h_full()
        .padding(METRICS.pad_outer)
        .gap(METRICS.gap_sm)
        .fill(k.c.bg_base)
        .child(text("Spool").font(k.ty.ui).color(k.c.text_base))
        .child(text(state.status).font(k.ty.small).color(k.c.text_muted))
}

fn main() {
    let mut spec = AppSpec::new(
        "Spool",
        (METRICS.window_w, METRICS.window_h),
        AppState::default,
        view,
    );
    spec.min_size = Some((860.0, 560.0));
    spec.fonts = rune_theme_opencode::FONTS;
    spec.families = rune_theme_opencode::FAMILIES;

    if rune::is_headless() {
        rune::run(spec);
        return;
    }

    let app = App::new(spec)
        .keyboard_dispatch(KeyboardDispatch::Immediate)
        .pointer_dispatch(PointerDispatch::Immediate);
    app.init(AppState::default).run();
}
