//! Semantic design tokens and layout metrics for `spool-desktop`.
//!
//! All colours and typography come from `rune-theme-opencode`'s `Kit` data
//! layer. View modules never introduce raw colour literals or off-scale spacing
//! numbers (enforced by `scripts/check-design-tokens.py`).

use rune_kit::Kit;

/// 4 pt spatial scale and named structural dimensions.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub(crate) struct Metrics {
    pub(crate) sidebar_w: f32,
    pub(crate) window_w: f32,
    pub(crate) window_h: f32,
    pub(crate) pad_outer: f32,
    pub(crate) gap_xs: f32,
    pub(crate) gap_sm: f32,
    pub(crate) gap_md: f32,
    pub(crate) row_h: f32,
    pub(crate) nav_row_h: f32,
}

pub(crate) const METRICS: Metrics = Metrics {
    sidebar_w: 204.0,
    window_w: 1120.0,
    window_h: 720.0,
    pad_outer: 16.0,
    gap_xs: 4.0,
    gap_sm: 8.0,
    gap_md: 16.0,
    row_h: 30.0,
    nav_row_h: 32.0,
};

/// Returns a cloned `rune-theme-opencode` [`Kit`] for the given theme polarity.
#[must_use]
pub(crate) fn kit(dark: bool) -> Kit {
    rune_theme_opencode::kit(dark).clone()
}
