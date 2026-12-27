//! Minimal 16×16 stroke icons and 24×24 Spool brand mark.

use rune::Icon;

pub(super) static BRAND: Icon = Icon {
    name: "sp-brand",
    view: 24.0,
    body: r#"<circle cx="11" cy="12" r="7" stroke="currentColor" stroke-width="1.8" fill="none"/><circle cx="11" cy="12" r="2.2" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="M11 9.8V5M12.9 13.1L17.1 15.5M9.1 13.1L4.9 15.5M11 19H20.5" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(super) static QUEUE: Icon = Icon {
    name: "sp-queue",
    view: 16.0,
    body: r#"<path d="M2.5 4H13.5M2.5 8H10M2.5 12H7.5M11.5 9.5L13.5 11.5L11.5 13.5" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(super) static CHECK_CIRCLE: Icon = Icon {
    name: "sp-check-circle",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="5.75" stroke="currentColor" stroke-width="1.35" fill="none"/><path d="M5.5 8.15L7.2 9.85L10.6 6.35" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(super) static ALERT: Icon = Icon {
    name: "sp-alert",
    view: 16.0,
    body: r#"<path d="M8 2.25L14 13.25H2L8 2.25Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round" fill="none"/><path d="M8 6.25V9.25" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/><circle cx="8" cy="11.25" r="0.7" fill="currentColor"/>"#,
};

pub(super) static LIBRARY: Icon = Icon {
    name: "sp-library",
    view: 16.0,
    body: r#"<rect x="2.25" y="2.5" width="4.75" height="4.75" rx="1" stroke="currentColor" stroke-width="1.35" fill="none"/><rect x="9" y="2.5" width="4.75" height="4.75" rx="1" stroke="currentColor" stroke-width="1.35" fill="none"/><rect x="2.25" y="8.75" width="4.75" height="4.75" rx="1" stroke="currentColor" stroke-width="1.35" fill="none"/><rect x="9" y="8.75" width="4.75" height="4.75" rx="1" stroke="currentColor" stroke-width="1.35" fill="none"/>"#,
};

pub(super) static TRANSCRIPT: Icon = Icon {
    name: "sp-transcript",
    view: 16.0,
    body: r#"<rect x="2.5" y="2.25" width="11" height="11.5" rx="1.25" stroke="currentColor" stroke-width="1.35" fill="none"/><path d="M5 5.5H11M5 8H11M5 10.5H8.5" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/>"#,
};

pub(super) static TOOLS: Icon = Icon {
    name: "sp-tools",
    view: 16.0,
    body: r#"<path d="M10.5 2.5A3.25 3.25 0 0 0 7.5 6.85L3.1 11.25A1.2 1.2 0 0 0 4.8 12.95L9.2 8.55A3.25 3.25 0 0 0 13.5 5.5L11.4 7.6L8.4 4.6L10.5 2.5Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round" fill="none"/>"#,
};

pub(super) static REFRESH: Icon = Icon {
    name: "sp-refresh",
    view: 16.0,
    body: r#"<path d="M13 8A5 5 0 1 1 11.5 4.4M13 2.5V5.25H10.25" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(super) static COPY: Icon = Icon {
    name: "sp-copy",
    view: 16.0,
    body: r#"<rect x="5.5" y="5.5" width="8" height="8" rx="1.2" stroke="currentColor" stroke-width="1.35" fill="none"/><path d="M10.5 5.5V3.5C10.5 2.95 10.05 2.5 9.5 2.5H3.5C2.95 2.5 2.5 2.95 2.5 3.5V9.5C2.5 10.05 2.95 10.5 3.5 10.5H5.5" stroke="currentColor" stroke-width="1.35" fill="none"/>"#,
};

pub(super) static SUN: Icon = Icon {
    name: "sp-sun",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="2.75" stroke="currentColor" stroke-width="1.35" fill="none"/><path d="M8 1.75V3.25M8 12.75V14.25M1.75 8H3.25M12.75 8H14.25M3.6 3.6L4.65 4.65M11.35 11.35L12.4 12.4M12.4 3.6L11.35 4.65M4.65 11.35L3.6 12.4" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/>"#,
};

pub(super) static MOON: Icon = Icon {
    name: "sp-moon",
    view: 16.0,
    body: r#"<path d="M13.25 9.6A5.5 5.5 0 0 1 6.4 2.75A5.5 5.5 0 1 0 13.25 9.6Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round" fill="none"/>"#,
};

pub(super) static CLOSE: Icon = Icon {
    name: "sp-close",
    view: 16.0,
    body: r#"<path d="M4.25 4.25L11.75 11.75M11.75 4.25L4.25 11.75" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/>"#,
};

pub(super) static PLAY: Icon = Icon {
    name: "sp-play",
    view: 16.0,
    body: r#"<path d="M4.75 3.25L12.75 8L4.75 12.75V3.25Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round" fill="none"/>"#,
};

pub(super) static PAUSE: Icon = Icon {
    name: "sp-pause",
    view: 16.0,
    body: r#"<rect x="4" y="3" width="3" height="10" rx="0.75" stroke="currentColor" stroke-width="1.35" fill="none"/><rect x="9" y="3" width="3" height="10" rx="0.75" stroke="currentColor" stroke-width="1.35" fill="none"/>"#,
};

pub(super) static FOLDER: Icon = Icon {
    name: "sp-folder",
    view: 16.0,
    body: r#"<path d="M2.25 4.5C2.25 3.67 2.92 3 3.75 3H6.5L8 4.75H12.25C13.08 4.75 13.75 5.42 13.75 6.25V11.5C13.75 12.33 13.08 13 12.25 13H3.75C2.92 13 2.25 12.33 2.25 11.5V4.5Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round" fill="none"/>"#,
};

pub(super) static TRASH: Icon = Icon {
    name: "sp-trash",
    view: 16.0,
    body: r#"<path d="M2.75 4.25H13.25M5.75 4.25V3C5.75 2.45 6.2 2 6.75 2H9.25C9.8 2 10.25 2.45 10.25 3V4.25M4.25 4.25L4.9 12.35C4.95 13 5.5 13.5 6.15 13.5H9.85C10.5 13.5 11.05 13 11.1 12.35L11.75 4.25" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(super) static CHEVRON_DOWN: Icon = Icon {
    name: "sp-chevron-down",
    view: 16.0,
    body: r#"<path d="M4.25 6.25L8 10L11.75 6.25" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(super) static CHEVRON_UP: Icon = Icon {
    name: "sp-chevron-up",
    view: 16.0,
    body: r#"<path d="M4.25 9.75L8 6L11.75 9.75" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(super) static FILM: Icon = Icon {
    name: "sp-film",
    view: 16.0,
    body: r#"<rect x="2.25" y="3" width="11.5" height="10" rx="1.25" stroke="currentColor" stroke-width="1.35" fill="none"/><path d="M5.25 3V13M10.75 3V13M2.25 6.25H5.25M2.25 9.75H5.25M10.75 6.25H13.75M10.75 9.75H13.75" stroke="currentColor" stroke-width="1.35"/>"#,
};

pub(super) static RSS: Icon = Icon {
    name: "sp-rss",
    view: 16.0,
    body: r#"<circle cx="4" cy="12" r="1.25" fill="currentColor"/><path d="M3 7.5A5.5 5.5 0 0 1 8.5 13M3 3A10 10 0 0 1 13 13" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" fill="none"/>"#,
};

pub(super) static BOLT: Icon = Icon {
    name: "sp-bolt",
    view: 16.0,
    body: r#"<path d="M9.1 1.75L3.25 9.25H7.75L6.9 14.25L12.75 6.75H8.25L9.1 1.75Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round" fill="none"/>"#,
};

#[expect(
    dead_code,
    reason = "INFO icon is kept in the icon set for status callouts and inline help"
)]
pub(super) static INFO: Icon = Icon {
    name: "sp-info",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="5.75" stroke="currentColor" stroke-width="1.35" fill="none"/><path d="M8 7.25V11" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/><circle cx="8" cy="5.1" r="0.7" fill="currentColor"/>"#,
};
