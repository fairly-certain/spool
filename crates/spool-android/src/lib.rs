//! Thin native Android Rune client for Spool.
//!
//! Connects over HTTP to any `spool serve` sandbox (Android Linux Terminal VM,
//! Termux, Boat via `adb reverse` on `127.0.0.1:7780`, or a remote Tailscale host)
//! without bundling `yt-dlp` or `ffmpeg` inside the APK.

#![expect(
    clippy::redundant_pub_crate,
    reason = "workspace enables unreachable_pub, so private crate modules use pub(crate)"
)]

mod backend;
mod client;
mod config;
mod host;
mod player;
mod state;
#[cfg(test)]
mod tests;
mod theme;
mod thumbs;
mod ui;

use rune::{App, AppSpec, SharedContent, Tx};

use crate::state::AppState;
use crate::theme::METRICS;

/// Entry point invoked by `rune::android_main!` on Android.
pub fn start() {
    let mut spec = AppSpec::new(
        "Spool",
        (METRICS.phone_w, METRICS.phone_h),
        AppState::default,
        ui::view,
    );
    spec.setup = Some(|s, waker| {
        s.set_waker(waker);
    });
    spec.poll = Some(AppState::poll_backend);
    spec.fonts = rune_theme_opencode::FONTS;
    spec.families = rune_theme_opencode::FAMILIES;

    App::new(spec)
        .init(AppState::new_live)
        .on_share(|s: &mut AppState, content: SharedContent, _tx: &mut Tx| {
            s.handle_shared_content(&content);
        })
        .on_open_url(|s: &mut AppState, url: &str, _tx: &mut Tx| {
            s.handle_open_url(url);
        })
        .run();
}

rune::android_main!(start);
