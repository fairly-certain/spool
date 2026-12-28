//! Semantic design tokens and layout metrics for `spool-desktop`.
//!
//! All colours, typography, radii, and elevation come from `rune-theme-opencode`'s
//! `Kit` data layer so light/dark adaptation and accessibility contrast stay
//! centralised. View modules never introduce raw colour literals or off-scale
//! spacing numbers (enforced by `scripts/check-design-tokens.py`).

use std::sync::LazyLock;

use rune::{Color, TextStyle};
use rune_kit::{Kit, StateColors};

/// 4 pt spatial scale and named structural dimensions.
#[expect(
    dead_code,
    reason = "Metrics defines the full spatial scale shared across desktop views and future controls"
)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Metrics {
    pub(crate) sidebar_w: f32,
    pub(crate) sidebar_top_mac: f32,
    pub(crate) window_w: f32,
    pub(crate) window_h: f32,
    pub(crate) topbar_h: f32,
    pub(crate) inspector_w: f32,
    pub(crate) inspector_label_w: f32,
    pub(crate) scroll_bottom_pad: f32,
    pub(crate) pad_outer: f32,
    pub(crate) pad_card: f32,
    pub(crate) pad_xs: f32,
    pub(crate) pad_sm: f32,
    pub(crate) pad_pill_x: f32,
    pub(crate) pad_pill_y: f32,
    pub(crate) gap_xs: f32,
    pub(crate) gap_sm: f32,
    pub(crate) gap_md: f32,
    pub(crate) row_h: f32,
    pub(crate) nav_row_h: f32,
    pub(crate) dot_size: f32,
    pub(crate) progress_h: f32,
    pub(crate) border_w: f32,
    pub(crate) radius_sm: f32,
    pub(crate) radius_md: f32,
    pub(crate) radius_pill: f32,
    pub(crate) url_input_w: f32,
    pub(crate) preset_w: f32,
    pub(crate) quality_w: f32,
    pub(crate) format_w: f32,
    pub(crate) quality_select_w: f32,
    pub(crate) format_select_w: f32,
    pub(crate) cookies_select_w: f32,
    pub(crate) cookie_profile_select_w: f32,
    pub(crate) cookie_policy_select_w: f32,
    pub(crate) transcriber_select_w: f32,
    pub(crate) hook_event_select_w: f32,
    pub(crate) trigger_source_w: f32,
    pub(crate) event_seq_w: f32,
    pub(crate) event_time_w: f32,
    pub(crate) search_w: f32,
    pub(crate) clip_input_w: f32,
    pub(crate) tool_name_w: f32,
    pub(crate) tool_ver_w: f32,
    pub(crate) timestamp_w: f32,
    pub(crate) accent_bar_w: f32,
    pub(crate) accent_bar_h: f32,
    pub(crate) icon_sm: f32,
    pub(crate) icon_brand: f32,
    pub(crate) thumb_w: f32,
    pub(crate) thumb_h: f32,
    pub(crate) radius_bar: f32,
    pub(crate) min_window_w: f32,
    pub(crate) min_window_h: f32,
}

pub(crate) const METRICS: Metrics = Metrics {
    sidebar_w: 204.0,
    sidebar_top_mac: 34.0,
    window_w: 1160.0,
    window_h: 740.0,
    topbar_h: 52.0,
    inspector_w: 328.0,
    inspector_label_w: 72.0,
    scroll_bottom_pad: 32.0,
    pad_outer: 16.0,
    pad_card: 12.0,
    pad_xs: 4.0,
    pad_sm: 8.0,
    pad_pill_x: 8.0,
    pad_pill_y: 2.0,
    gap_xs: 4.0,
    gap_sm: 8.0,
    gap_md: 16.0,
    row_h: 44.0,
    nav_row_h: 32.0,
    dot_size: 8.0,
    progress_h: 4.0,
    border_w: 1.0,
    radius_sm: 4.0,
    radius_md: 8.0,
    radius_pill: 999.0,
    url_input_w: 420.0,
    preset_w: 260.0,
    quality_w: 404.0,
    format_w: 396.0,
    quality_select_w: 96.0,
    format_select_w: 96.0,
    cookies_select_w: 152.0,
    cookie_profile_select_w: 180.0,
    cookie_policy_select_w: 176.0,
    transcriber_select_w: 164.0,
    hook_event_select_w: 160.0,
    trigger_source_w: 120.0,
    event_seq_w: 44.0,
    event_time_w: 64.0,
    search_w: 260.0,
    clip_input_w: 96.0,
    tool_name_w: 96.0,
    tool_ver_w: 180.0,
    timestamp_w: 56.0,
    accent_bar_w: 3.0,
    accent_bar_h: 18.0,
    icon_sm: 16.0,
    icon_brand: 20.0,
    thumb_w: 96.0,
    thumb_h: 54.0,
    radius_bar: 2.0,
    min_window_w: 960.0,
    min_window_h: 560.0,
};

/// Resolved theme tokens for a single frame.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Paint {
    pub(crate) k: &'static Kit,
    pub(crate) dark: bool,
    success: StateColors,
    warning: StateColors,
    danger: StateColors,
    info: StateColors,
}

impl Paint {
    #[must_use]
    pub(crate) fn new(dark: bool) -> Self {
        let palette = themed_palette(dark);
        Self {
            k: &palette.kit,
            dark,
            success: palette.success,
            warning: palette.warning,
            danger: palette.danger,
            info: palette.info,
        }
    }

    #[must_use]
    pub(crate) const fn bg_shell(self) -> Color {
        self.k.c.bg_deep
    }

    #[must_use]
    pub(crate) const fn bg_base(self) -> Color {
        self.k.c.bg_base
    }

    #[must_use]
    pub(crate) const fn bg_subtle(self) -> Color {
        self.k.c.layer_01
    }

    #[must_use]
    pub(crate) const fn bg_elevated(self) -> Color {
        self.k.c.layer_02
    }

    #[must_use]
    pub(crate) const fn text(self) -> Color {
        self.k.c.text_base
    }

    #[must_use]
    pub(crate) const fn muted(self) -> Color {
        self.k.c.text_muted
    }

    #[must_use]
    pub(crate) const fn border(self) -> Color {
        self.k.c.border_muted
    }

    #[must_use]
    pub(crate) fn accent(self) -> Color {
        rune_theme_opencode::scale("amber", self.dark, 9)
    }

    #[must_use]
    pub(crate) const fn success_colors(self) -> StateColors {
        self.success
    }

    #[must_use]
    pub(crate) const fn warning_colors(self) -> StateColors {
        self.warning
    }

    #[must_use]
    pub(crate) const fn danger_colors(self) -> StateColors {
        self.danger
    }

    #[must_use]
    pub(crate) const fn info_colors(self) -> StateColors {
        self.info
    }

    #[must_use]
    pub(crate) const fn page_title(self) -> TextStyle {
        TextStyle {
            size: 18.0,
            tracking: -0.2,
            ..self.k.ty.body_medium
        }
        .lh(24.0)
    }

    #[must_use]
    pub(crate) const fn detail_title(self) -> TextStyle {
        TextStyle {
            size: 15.0,
            tracking: -0.1,
            ..self.k.ty.body_medium
        }
        .lh(20.0)
    }

    #[must_use]
    pub(crate) const fn card_title(self) -> TextStyle {
        self.k.ty.ui_medium
    }

    #[must_use]
    pub(crate) const fn label(self) -> TextStyle {
        self.k.ty.small_medium
    }

    #[must_use]
    pub(crate) fn progress_ratio(percent: Option<u8>) -> f32 {
        let pct = f32::from(percent.unwrap_or(0).min(100));
        (pct / 100.0).clamp(0.0, 1.0)
    }
}

struct ResolvedPalette {
    kit: Kit,
    success: StateColors,
    warning: StateColors,
    danger: StateColors,
    info: StateColors,
}

fn themed_palette(dark: bool) -> &'static ResolvedPalette {
    static DARK: LazyLock<ResolvedPalette> = LazyLock::new(|| build_palette(true));
    static LIGHT: LazyLock<ResolvedPalette> = LazyLock::new(|| build_palette(false));
    if dark { &DARK } else { &LIGHT }
}

fn normalize_status(dark: bool, mut colors: StateColors) -> StateColors {
    let luminance = colors.fg.luminance();
    if !dark && luminance > 0.13 {
        colors.fg = colors.fg.mix(Color::BLACK, 1.0 - 0.13 / luminance);
    }
    colors
}

fn build_palette(dark: bool) -> ResolvedPalette {
    use rune::theme::hex;
    let mut k = rune_theme_opencode::kit(dark).clone();
    if dark {
        k.c.bg_contrast = hex("#f2f2f4").unwrap_or(Color::WHITE);
        k.c.text_contrast = hex("#141416").unwrap_or(Color::BLACK);
        k.c.icon_contrast = hex("#141416").unwrap_or(Color::BLACK);
        k.c.contrast_hover = Color::BLACK.alpha(0.09);
        k.c.contrast_pressed = Color::BLACK.alpha(0.17);
        k.c.bg_button_neutral = hex("#2c2c32").unwrap_or(k.c.bg_button_neutral);
        k.c.danger.fg = hex("#ff8a86").unwrap_or(k.c.danger.fg);
    }
    let success = normalize_status(dark, k.c.success);
    let warning = normalize_status(dark, k.c.warning);
    let danger = normalize_status(dark, k.c.danger);
    let info = normalize_status(dark, k.c.info);
    ResolvedPalette {
        kit: k,
        success,
        warning,
        danger,
        info,
    }
}
