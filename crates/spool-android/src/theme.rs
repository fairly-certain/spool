//! Mobile design tokens and layout metrics for `spool-android`.
//!
//! All colours, typography, spacing, radii, and touch-target dimensions live here
//! and derive from `rune-theme-opencode`'s `Kit`. View modules never introduce
//! raw colour literals or raw layout numbers.

use std::sync::LazyLock;

use rune::{Color, TextStyle};
use rune_kit::{Kit, StateColors};

/// 4 pt spatial scale and mobile-first touch-target dimensions.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Metrics {
    pub(crate) phone_w: f32,
    pub(crate) phone_h: f32,
    pub(crate) pad_outer: f32,
    pub(crate) pad_card: f32,
    pub(crate) pad_sm: f32,
    pub(crate) pad_xs: f32,
    pub(crate) pad_pill_x: f32,
    pub(crate) pad_pill_y: f32,
    pub(crate) scroll_bottom_pad: f32,
    pub(crate) gap_xs: f32,
    pub(crate) gap_sm: f32,
    pub(crate) gap_md: f32,
    pub(crate) touch_h: f32,
    pub(crate) chip_h: f32,
    pub(crate) nav_h: f32,
    pub(crate) nav_pad_y: f32,
    pub(crate) dot_size: f32,
    pub(crate) step_badge_size: f32,
    pub(crate) progress_h: f32,
    pub(crate) border_w: f32,
    pub(crate) radius_sm: f32,
    pub(crate) radius_md: f32,
    pub(crate) radius_pill: f32,
    pub(crate) icon_sm: f32,
    pub(crate) icon_md: f32,
    pub(crate) icon_lg: f32,
    pub(crate) icon_brand: f32,
    pub(crate) icon_play: f32,
    pub(crate) timestamp_w: f32,
    pub(crate) tool_name_w: f32,
    pub(crate) thumb_w: f32,
    pub(crate) thumb_h: f32,
    pub(crate) job_thumb_w: f32,
    pub(crate) job_thumb_h: f32,
    pub(crate) probe_thumb_w: f32,
    pub(crate) probe_thumb_h: f32,
    pub(crate) hero_h: f32,
    pub(crate) hero_play_size: f32,
    pub(crate) badge_overlay_pad: f32,
    pub(crate) thumb_decode_w: f32,
    pub(crate) thumb_decode_h: f32,
    pub(crate) thumb_decode_scale: f32,
    pub(crate) snippet_accent_w: f32,
    pub(crate) detail_btn_h: f32,
    pub(crate) switcher_max_h: f32,
}

pub(crate) const METRICS: Metrics = Metrics {
    phone_w: 390.0,
    phone_h: 844.0,
    pad_outer: 16.0,
    pad_card: 12.0,
    pad_sm: 8.0,
    pad_xs: 4.0,
    pad_pill_x: 8.0,
    pad_pill_y: 3.0,
    scroll_bottom_pad: 24.0,
    gap_xs: 4.0,
    gap_sm: 8.0,
    gap_md: 12.0,
    touch_h: 44.0,
    chip_h: 34.0,
    nav_h: 60.0,
    nav_pad_y: 6.0,
    dot_size: 8.0,
    step_badge_size: 24.0,
    progress_h: 6.0,
    border_w: 1.0,
    radius_sm: 6.0,
    radius_md: 10.0,
    radius_pill: 999.0,
    icon_sm: 16.0,
    icon_md: 20.0,
    icon_lg: 24.0,
    icon_brand: 22.0,
    icon_play: 28.0,
    timestamp_w: 52.0,
    tool_name_w: 88.0,
    thumb_w: 112.0,
    thumb_h: 63.0,
    job_thumb_w: 88.0,
    job_thumb_h: 50.0,
    probe_thumb_w: 96.0,
    probe_thumb_h: 54.0,
    hero_h: 200.0,
    hero_play_size: 56.0,
    badge_overlay_pad: 6.0,
    thumb_decode_w: 320.0,
    thumb_decode_h: 180.0,
    thumb_decode_scale: 2.0,
    snippet_accent_w: 3.0,
    detail_btn_h: 40.0,
    switcher_max_h: 240.0,
};

/// Resolved theme tokens for a single rendered frame.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Paint {
    pub(crate) k: &'static Kit,
    pub(crate) dark: bool,
    accent_fg: Color,
    accent_text: Color,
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
            accent_fg: palette.accent_fg,
            accent_text: palette.accent_text,
            success: palette.success,
            warning: palette.warning,
            danger: palette.danger,
            info: palette.info,
        }
    }

    #[must_use]
    pub(crate) const fn bg_base(self) -> Color {
        self.k.c.bg_base
    }

    #[must_use]
    pub(crate) const fn bg_nav(self) -> Color {
        self.k.c.bg_deep
    }

    #[must_use]
    pub(crate) const fn bg_card(self) -> Color {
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
    pub(crate) const fn accent_fg(self) -> Color {
        self.accent_fg
    }

    #[must_use]
    pub(crate) const fn accent_text(self) -> Color {
        self.accent_text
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
    pub(crate) fn overlay_scrim() -> Color {
        Color::BLACK.alpha(0.72)
    }

    #[must_use]
    pub(crate) const fn overlay_fg() -> Color {
        Color::WHITE
    }

    #[must_use]
    pub(crate) fn highlight_row_bg(self) -> Color {
        self.accent().alpha(if self.dark { 0.16 } else { 0.14 })
    }

    #[must_use]
    pub(crate) const fn screen_title(self) -> TextStyle {
        TextStyle {
            size: 20.0,
            tracking: -0.25,
            ..self.k.ty.body_medium
        }
        .lh(26.0)
    }

    #[must_use]
    pub(crate) const fn section_title(self) -> TextStyle {
        TextStyle {
            size: 16.0,
            tracking: -0.1,
            ..self.k.ty.body_medium
        }
        .lh(22.0)
    }

    #[must_use]
    pub(crate) const fn card_title(self) -> TextStyle {
        self.k.ty.ui_medium
    }

    #[must_use]
    pub(crate) const fn body(self) -> TextStyle {
        self.k.ty.body
    }

    #[must_use]
    pub(crate) const fn caption(self) -> TextStyle {
        self.k.ty.small
    }

    #[must_use]
    pub(crate) const fn chip_text(self) -> TextStyle {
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
    accent_fg: Color,
    accent_text: Color,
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
    let accent_fg = hex("#141416").unwrap_or(Color::BLACK);
    let accent_text = if dark {
        rune_theme_opencode::scale("amber", true, 9)
    } else {
        hex("#92400e").unwrap_or(Color::BLACK)
    };
    let success = normalize_status(dark, k.c.success);
    let warning = normalize_status(dark, k.c.warning);
    let danger = normalize_status(dark, k.c.danger);
    let info = normalize_status(dark, k.c.info);
    ResolvedPalette {
        kit: k,
        accent_fg,
        accent_text,
        success,
        warning,
        danger,
        info,
    }
}
