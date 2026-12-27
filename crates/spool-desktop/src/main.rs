#![expect(
    clippy::print_stderr,
    reason = "binary crate logs fatal/operational diagnostics to stderr"
)]
#![expect(
    clippy::redundant_pub_crate,
    reason = "workspace enables unreachable_pub, so private binary modules use pub(crate)"
)]

//! Spool Desktop — native GPU-rendered desktop app built on Rune.
//!
//! Run interactively against the local Spool SQLite store and `spool.sock`:
//!   `cargo run -p spool-desktop`
//!
//! Render headless fixture scenes without touching disk, network, or threads:
//!   `cargo run -p spool-desktop -- --list-scenes`
//!   `cargo run -p spool-desktop -- --snap /tmp/spool.png --scene queue-active --theme dark`

mod backend;
mod fixtures;
mod state;
#[cfg(test)]
mod tests;
mod theme;
mod ui;

use rune::{App, AppSpec, KeyboardDispatch, PointerDispatch};

use crate::state::AppState;
use crate::theme::METRICS;

fn main() {
    let mut spec = AppSpec::new(
        "Spool",
        (METRICS.window_w, METRICS.window_h),
        AppState::default,
        ui::view,
    );
    spec.min_size = Some((METRICS.min_window_w, METRICS.min_window_h));
    spec.setup = Some(|s, waker| {
        s.set_waker(waker);
    });
    spec.poll = Some(AppState::poll_backend);
    spec.fonts = rune_theme_opencode::FONTS;
    spec.families = rune_theme_opencode::FAMILIES;
    spec.scenes = &[
        ("queue-active", |s| *s = fixtures::scene_queue_active()),
        ("library-transcript", |s| {
            *s = fixtures::scene_library_transcript();
        }),
        ("doctor-degraded", |s| {
            *s = fixtures::scene_doctor_degraded();
        }),
        ("events-hooks", |s| {
            *s = fixtures::scene_events_hooks();
        }),
    ];

    if rune::is_headless() {
        rune::run(spec);
        return;
    }

    let app = App::new(spec)
        .keyboard_dispatch(KeyboardDispatch::Immediate)
        .pointer_dispatch(PointerDispatch::Immediate);
    app.init(AppState::new_live).run();
}
