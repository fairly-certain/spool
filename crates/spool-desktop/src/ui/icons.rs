//! Minimal 16×16 stroke icons and 24×24 Spool brand mark.

use rune::Icon;

pub(crate) static BRAND: Icon = Icon {
    name: "sp-brand",
    view: 24.0,
    body: r#"<circle cx="11" cy="12" r="7" stroke="currentColor" stroke-width="1.8" fill="none"/><circle cx="11" cy="12" r="2.2" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="M11 9.8V5M12.9 13.1L17.1 15.5M9.1 13.1L4.9 15.5M11 19H20.5" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static QUEUE: Icon = Icon {
    name: "sp-queue",
    view: 16.0,
    body: r#"<path d="M2.5 4H13.5M2.5 8H10M2.5 12H7.5M11.5 9.5L13.5 11.5L11.5 13.5" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static CHECK_CIRCLE: Icon = Icon {
    name: "sp-check-circle",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="5.75" stroke="currentColor" stroke-width="1.35" fill="none"/><path d="M5.5 8.15L7.2 9.85L10.6 6.35" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static ALERT: Icon = Icon {
    name: "sp-alert",
    view: 16.0,
    body: r#"<path d="M8 2.25L14 13.25H2L8 2.25Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round" fill="none"/><path d="M8 6.25V9.25" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/><circle cx="8" cy="11.25" r="0.7" fill="currentColor"/>"#,
};

pub(crate) static LIBRARY: Icon = Icon {
    name: "sp-library",
    view: 16.0,
    body: r#"<rect x="2.25" y="2.5" width="4.75" height="4.75" rx="1" stroke="currentColor" stroke-width="1.35" fill="none"/><rect x="9" y="2.5" width="4.75" height="4.75" rx="1" stroke="currentColor" stroke-width="1.35" fill="none"/><rect x="2.25" y="8.75" width="4.75" height="4.75" rx="1" stroke="currentColor" stroke-width="1.35" fill="none"/><rect x="9" y="8.75" width="4.75" height="4.75" rx="1" stroke="currentColor" stroke-width="1.35" fill="none"/>"#,
};

pub(crate) static TRANSCRIPT: Icon = Icon {
    name: "sp-transcript",
    view: 16.0,
    body: r#"<rect x="2.5" y="2.25" width="11" height="11.5" rx="1.25" stroke="currentColor" stroke-width="1.35" fill="none"/><path d="M5 5.5H11M5 8H11M5 10.5H8.5" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/>"#,
};

pub(crate) static TOOLS: Icon = Icon {
    name: "sp-tools",
    view: 16.0,
    body: r#"<path d="M10.5 2.5A3.25 3.25 0 0 0 7.5 6.85L3.1 11.25A1.2 1.2 0 0 0 4.8 12.95L9.2 8.55A3.25 3.25 0 0 0 13.5 5.5L11.4 7.6L8.4 4.6L10.5 2.5Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static REFRESH: Icon = Icon {
    name: "sp-refresh",
    view: 16.0,
    body: r#"<path d="M13 8A5 5 0 1 1 11.5 4.4M13 2.5V5.25H10.25" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static COPY: Icon = Icon {
    name: "sp-copy",
    view: 16.0,
    body: r#"<rect x="5.5" y="5.5" width="8" height="8" rx="1.2" stroke="currentColor" stroke-width="1.35" fill="none"/><path d="M10.5 5.5V3.5C10.5 2.95 10.05 2.5 9.5 2.5H3.5C2.95 2.5 2.5 2.95 2.5 3.5V9.5C2.5 10.05 2.95 10.5 3.5 10.5H5.5" stroke="currentColor" stroke-width="1.35" fill="none"/>"#,
};

pub(crate) static SUN: Icon = Icon {
    name: "sp-sun",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="2.75" stroke="currentColor" stroke-width="1.35" fill="none"/><path d="M8 1.75V3.25M8 12.75V14.25M1.75 8H3.25M12.75 8H14.25M3.6 3.6L4.65 4.65M11.35 11.35L12.4 12.4M12.4 3.6L11.35 4.65M4.65 11.35L3.6 12.4" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/>"#,
};

pub(crate) static MOON: Icon = Icon {
    name: "sp-moon",
    view: 16.0,
    body: r#"<path d="M13.25 9.6A5.5 5.5 0 0 1 6.4 2.75A5.5 5.5 0 1 0 13.25 9.6Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static CLOSE: Icon = Icon {
    name: "sp-close",
    view: 16.0,
    body: r#"<path d="M4.25 4.25L11.75 11.75M11.75 4.25L4.25 11.75" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/>"#,
};
