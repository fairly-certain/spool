//! Minimal 16×16 stroke icons and 24×24 Spool brand mark for `spool-android`.

use rune::Icon;

pub(crate) static BRAND: Icon = Icon {
    name: "spa-brand",
    view: 24.0,
    body: r#"<circle cx="11" cy="12" r="7" stroke="currentColor" stroke-width="1.8" fill="none"/><circle cx="11" cy="12" r="2.2" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="M11 9.8V5M12.9 13.1L17.1 15.5M9.1 13.1L4.9 15.5M11 19H20.5" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static QUEUE: Icon = Icon {
    name: "spa-queue",
    view: 16.0,
    body: r#"<path d="M2.5 4H13.5M2.5 8H10M2.5 12H7.5M11.5 9.5L13.5 11.5L11.5 13.5" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static LIBRARY: Icon = Icon {
    name: "spa-library",
    view: 16.0,
    body: r#"<rect x="2.25" y="2.5" width="4.75" height="4.75" rx="1" stroke="currentColor" stroke-width="1.35" fill="none"/><rect x="9" y="2.5" width="4.75" height="4.75" rx="1" stroke="currentColor" stroke-width="1.35" fill="none"/><rect x="2.25" y="8.75" width="4.75" height="4.75" rx="1" stroke="currentColor" stroke-width="1.35" fill="none"/><rect x="9" y="8.75" width="4.75" height="4.75" rx="1" stroke="currentColor" stroke-width="1.35" fill="none"/>"#,
};

pub(crate) static SANDBOX: Icon = Icon {
    name: "spa-sandbox",
    view: 16.0,
    body: r#"<rect x="2" y="2.75" width="12" height="10.5" rx="1.5" stroke="currentColor" stroke-width="1.35" fill="none"/><path d="M4.75 6.25L7 8L4.75 9.75M8.5 9.75H11.25" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static BACK: Icon = Icon {
    name: "spa-back",
    view: 16.0,
    body: r#"<path d="M9.75 3.5L5.25 8L9.75 12.5M5.5 8H13.25" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static REFRESH: Icon = Icon {
    name: "spa-refresh",
    view: 16.0,
    body: r#"<path d="M13 8A5 5 0 1 1 11.5 4.4M13 2.5V5.25H10.25" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static COPY: Icon = Icon {
    name: "spa-copy",
    view: 16.0,
    body: r#"<rect x="5.5" y="5.5" width="8" height="8" rx="1.2" stroke="currentColor" stroke-width="1.35" fill="none"/><path d="M10.5 5.5V3.5C10.5 2.95 10.05 2.5 9.5 2.5H3.5C2.95 2.5 2.5 2.95 2.5 3.5V9.5C2.5 10.05 2.95 10.5 3.5 10.5H5.5" stroke="currentColor" stroke-width="1.35" fill="none"/>"#,
};

pub(crate) static SHARE: Icon = Icon {
    name: "spa-share",
    view: 16.0,
    body: r#"<path d="M8 2.25V9.5M5.25 5L8 2.25L10.75 5M3.25 9.5V12.25C3.25 12.8 3.7 13.25 4.25 13.25H11.75C12.3 13.25 12.75 12.8 12.75 12.25V9.5" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static CLOSE: Icon = Icon {
    name: "spa-close",
    view: 16.0,
    body: r#"<path d="M4.25 4.25L11.75 11.75M11.75 4.25L4.25 11.75" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/>"#,
};

pub(crate) static CHECK: Icon = Icon {
    name: "spa-check",
    view: 16.0,
    body: r#"<path d="M3.25 8.5L6.5 11.75L12.75 4.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static PLAY: Icon = Icon {
    name: "spa-play",
    view: 16.0,
    body: r#"<path d="M4.5 3L12.75 8L4.5 13V3Z" fill="currentColor" stroke="currentColor" stroke-width="1.1" stroke-linejoin="round"/>"#,
};

pub(crate) static SAVE: Icon = Icon {
    name: "spa-save",
    view: 16.0,
    body: r#"<path d="M8 2.25V9.75M5 6.75L8 9.75L11 6.75M3 12.75H13" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static OPEN_EXTERNAL: Icon = Icon {
    name: "spa-open-external",
    view: 16.0,
    body: r#"<path d="M9.5 2.5H13.5V6.5M13.25 2.75L7 9M12.5 9.25V12.25C12.5 12.8 12.05 13.25 11.5 13.25H3.75C3.2 13.25 2.75 12.8 2.75 12.25V4.5C2.75 3.95 3.2 3.5 3.75 3.5H6.75" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static TRASH: Icon = Icon {
    name: "spa-trash",
    view: 16.0,
    body: r#"<path d="M2.75 4.25H13.25M6 4.25V2.75H10V4.25M4.5 4.25L5 13C5 13.3 5.25 13.5 5.5 13.5H10.5C10.75 13.5 11 13.3 11 13L11.5 4.25" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static FILM: Icon = Icon {
    name: "spa-film",
    view: 16.0,
    body: r#"<rect x="2" y="3" width="12" height="10" rx="1.4" stroke="currentColor" stroke-width="1.35" fill="none"/><path d="M5 3V13M11 3V13M2 6.5H5M2 9.5H5M11 6.5H14M11 9.5H14" stroke="currentColor" stroke-width="1.2" fill="none"/>"#,
};

pub(crate) static MUSIC: Icon = Icon {
    name: "spa-music",
    view: 16.0,
    body: r#"<path d="M6.25 11.25V4L12.75 2.75V10" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/><circle cx="4.5" cy="11.25" r="1.75" stroke="currentColor" stroke-width="1.35" fill="none"/><circle cx="11" cy="10" r="1.75" stroke="currentColor" stroke-width="1.35" fill="none"/>"#,
};

pub(crate) static LINK: Icon = Icon {
    name: "spa-link",
    view: 16.0,
    body: r#"<path d="M6.5 9.5L9.5 6.5M5.75 7.25L4.25 8.75C3.15 9.85 3.15 11.65 4.25 12.75C5.35 13.85 7.15 13.85 8.25 12.75L9.75 11.25M6.25 4.75L7.75 3.25C8.85 2.15 10.65 2.15 11.75 3.25C12.85 4.35 12.85 6.15 11.75 7.25L10.25 8.75" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static LIST: Icon = Icon {
    name: "spa-list",
    view: 16.0,
    body: r#"<path d="M2.5 4H13.5M2.5 8H10.5M2.5 12H8M11 10.5L13.5 12L11 13.5V10.5Z" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static PAUSE: Icon = Icon {
    name: "spa-pause",
    view: 16.0,
    body: r#"<rect x="4" y="3" width="2.8" height="10" rx="0.8" fill="currentColor"/><rect x="9.2" y="3" width="2.8" height="10" rx="0.8" fill="currentColor"/>"#,
};

pub(crate) static CHEVRON_DOWN: Icon = Icon {
    name: "spa-chevron-down",
    view: 16.0,
    body: r#"<path d="M4.25 6.25L8 10L11.75 6.25" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static EXPAND: Icon = Icon {
    name: "spa-expand",
    view: 16.0,
    body: r#"<path d="M2.75 6V2.75H6M10 2.75H13.25V6M13.25 10V13.25H10M6 13.25H2.75V10" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static COMPRESS: Icon = Icon {
    name: "spa-compress",
    view: 16.0,
    body: r#"<path d="M6 2.75V6H2.75M13.25 6H10V2.75M10 13.25V10H13.25M2.75 10H6V13.25" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub(crate) static KEY: Icon = Icon {
    name: "spa-key",
    view: 16.0,
    body: r#"<circle cx="5.75" cy="8" r="3" stroke="currentColor" stroke-width="1.35" fill="none"/><path d="M8.75 8H13.5M11.75 8V10.5M13.25 8V9.75" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};
