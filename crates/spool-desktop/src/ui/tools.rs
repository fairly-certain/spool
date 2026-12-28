//! Tools health view displaying supervised CLI binaries, versions, errors, and actions.

use rune::{El, Tx, col, el, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Placement, Select, SelectAppearance, TextInput,
};
use spool_protocol::{CookieAccessState, CookieSource, ToolStatus};

use crate::state::{AppState, COOKIE_POLICY_LABELS, COOKIE_SOURCE_LABELS};
use crate::theme::{METRICS, Paint};
use crate::ui::{icons, pill, scroll_pane, status_pill};

const TRANSCRIBER_LABELS: &[&str] = &["Captions only", "Hex (local)", "WhisperKit (local)"];

pub(super) fn view(state: &AppState, p: Paint, layer: &mut Vec<El>) -> El {
    let header = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .px(METRICS.pad_outer)
        .pt(METRICS.pad_outer)
        .pb(METRICS.gap_sm)
        .child(
            text(state.section.heading())
                .font(p.page_title())
                .color(p.text())
                .grow(1.0),
        )
        .child(
            Button::new(if state.tools_refreshing {
                "Refreshing..."
            } else {
                "Refresh"
            })
            .variant(ButtonVariant::Neutral)
            .icon(&icons::REFRESH)
            .disabled(state.tools_refreshing)
            .on_press(AppState::refresh_tools)
            .build(p.k)
            .key("tools-refresh-button"),
        )
        .child(
            Button::new(if state.yt_dlp_updating {
                "Updating..."
            } else {
                "Update yt-dlp"
            })
            .variant(ButtonVariant::Contrast)
            .disabled(state.yt_dlp_updating)
            .on_press(AppState::update_yt_dlp)
            .build(p.k)
            .key("tools-update-ytdlp-button"),
        );

    let mut rows = col().w_full().px(METRICS.pad_outer).gap(METRICS.gap_sm);

    if state.tools.is_empty() {
        let empty_msg = if state.tools_refreshing {
            "Probing installed tools..."
        } else {
            "No tool checks recorded yet. Click Refresh to probe installed binaries."
        };
        rows = rows.child(
            col()
                .w_full()
                .padding(METRICS.pad_outer)
                .radius(p.k.radius.md)
                .fill(p.bg_subtle())
                .border(METRICS.border_w, p.border())
                .child(text(empty_msg).font(p.k.ty.small).color(p.muted()).wrap()),
        );
    } else {
        for tool in &state.tools {
            rows = rows.child(tool_row(tool, p));
        }
    }

    rows = rows
        .child(cookies_card(state, p, layer))
        .child(transcriber_card(state, p, layer));

    col()
        .key("tools-pane")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(header)
        .child(scroll_pane("tools-scroll-area", "tools-scroll", rows, p))
}

fn clean_version(raw: Option<&str>) -> &str {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "—";
    };
    let first_line = s.lines().next().unwrap_or(s).trim();
    if let Some(after_ver) = first_line.strip_prefix("ffmpeg version ") {
        return after_ver.split_whitespace().next().unwrap_or(after_ver);
    }
    if let Some(after_ver) = first_line.strip_prefix("ffprobe version ") {
        return after_ver.split_whitespace().next().unwrap_or(after_ver);
    }
    first_line.split_whitespace().next().unwrap_or(first_line)
}

fn tool_row(tool: &ToolStatus, p: Paint) -> El {
    let status_colors = if tool.available {
        p.success_colors()
    } else {
        p.danger_colors()
    };
    let status_label = if tool.available { "Healthy" } else { "Failed" };
    let version = clean_version(tool.version.as_deref());
    let path = tool.path.as_deref().unwrap_or("not found");

    let mut card = col()
        .key(format!("tool-row-{}", tool.tool.as_str()))
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(p.k.radius.md)
        .fill(p.bg_subtle())
        .border(METRICS.border_w, p.border())
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(
                    el().size(METRICS.dot_size, METRICS.dot_size)
                        .radius(METRICS.radius_pill)
                        .fill(status_colors.icon),
                )
                .child(
                    text(tool.tool.binary_name())
                        .font(p.card_title())
                        .color(p.text())
                        .w(METRICS.tool_name_w),
                )
                .child(
                    text(version)
                        .font(p.k.ty.mono)
                        .color(p.text())
                        .w(METRICS.tool_ver_w),
                )
                .child(
                    text(path)
                        .font(p.k.ty.mono)
                        .color(p.muted())
                        .max_lines(1)
                        .elide_head()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(status_pill(status_label, status_colors, p)),
        );

    if let Some(err) = &tool.error {
        let danger = p.danger_colors();
        card = card.child(
            col()
                .w_full()
                .px(METRICS.pad_sm)
                .py(METRICS.pad_xs)
                .radius(p.k.radius.sm)
                .fill(danger.bg)
                .border(METRICS.border_w, danger.border)
                .child(text(err).font(p.k.ty.mono).color(danger.fg).wrap().w_full()),
        );
    }

    card
}

fn cookies_card(state: &AppState, p: Paint, layer: &mut Vec<El>) -> El {
    let cookies_select = Select::new("tools-cookies-select", COOKIE_SOURCE_LABELS)
        .appearance(SelectAppearance::Field)
        .placement(Placement::BottomEnd)
        .width(METRICS.cookies_select_w)
        .label("Cookie source")
        .current(Some(state.cookie_source_label()))
        .open(state.cookies_select_open)
        .on_toggle(|s: &mut AppState| {
            let next = !s.cookies_select_open;
            s.close_selects();
            s.cookies_select_open = next;
        })
        .on_close(|s: &mut AppState| s.cookies_select_open = false)
        .on_choose(|s: &mut AppState, picked: &str, _tx: &mut Tx| {
            s.set_cookies_by_label(picked);
        })
        .build(p.k, layer);

    let status_badge = match &state.cookie_health.status {
        CookieAccessState::Disabled => pill(
            state.cookie_health.status.status_label(),
            p.bg_base(),
            p.muted(),
            p,
        ),
        CookieAccessState::Ready { .. } | CookieAccessState::FileReady { .. } => status_pill(
            state.cookie_health.status.status_label(),
            p.success_colors(),
            p,
        ),
        CookieAccessState::PermissionDenied { .. }
        | CookieAccessState::NotInstalled { .. }
        | CookieAccessState::FileMissing { .. } => status_pill(
            state.cookie_health.status.status_label(),
            p.warning_colors(),
            p,
        ),
        CookieAccessState::FileInvalid { .. } => status_pill(
            state.cookie_health.status.status_label(),
            p.danger_colors(),
            p,
        ),
    };

    let mut card = col()
        .key("tools-cookies-card")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(p.k.radius.md)
        .fill(p.bg_subtle())
        .border(METRICS.border_w, p.border())
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(
                    text("Browser & Session Cookies")
                        .font(p.card_title())
                        .color(p.text()),
                )
                .child(status_badge)
                .child(el().grow(1.0))
                .child(cookies_select),
        )
        .child(
            text(
                "Reuse cookies from an installed browser or an imported cookies.txt file for Reddit, X/Twitter, and YouTube. Auto mode tries unauthenticated first and retries with cookies only when needed.",
            )
            .font(p.k.ty.small)
            .color(p.muted())
            .wrap()
            .w_full(),
        );

    let policy_select = Select::new("tools-cookie-policy-select", COOKIE_POLICY_LABELS)
        .appearance(SelectAppearance::Field)
        .placement(Placement::BottomEnd)
        .width(METRICS.cookie_policy_select_w)
        .label("Cookie policy")
        .current(Some(state.cookie_policy_label()))
        .open(state.cookie_policy_select_open)
        .on_toggle(|s: &mut AppState| {
            let next = !s.cookie_policy_select_open;
            s.close_selects();
            s.cookie_policy_select_open = next;
        })
        .on_close(|s: &mut AppState| s.cookie_policy_select_open = false)
        .on_choose(|s: &mut AppState, picked: &str, _tx: &mut Tx| {
            s.set_cookie_policy_by_label(picked);
        })
        .build(p.k, layer);

    let show_file_controls =
        matches!(state.cookie_source, CookieSource::File { .. }) || state.cookie_file_draft;
    if show_file_controls {
        let controls = row()
            .w_full()
            .items_center()
            .flex_wrap()
            .gap(METRICS.gap_sm)
            .child(
                TextInput::new(&state.cookie_file_input)
                    .label("Cookie file path")
                    .placeholder("~/Downloads/cookies.txt")
                    .on_edit(|s: &mut AppState| &mut s.cookie_file_input)
                    .on_submit(|s: &mut AppState, _tx: &mut Tx| {
                        s.import_cookie_file_from_input();
                    })
                    .build(p.k)
                    .key("tools-cookie-file-input")
                    .grow(1.0)
                    .min_w(0.0),
            )
            .child(
                Button::new("Import")
                    .variant(ButtonVariant::Contrast)
                    .control_size(ControlSize::Small)
                    .on_press(AppState::import_cookie_file_from_input)
                    .build(p.k)
                    .key("tools-cookie-import-button"),
            )
            .child(
                Button::new("Clear")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(AppState::clear_cookie_file)
                    .build(p.k)
                    .key("tools-cookie-clear-button"),
            )
            .child(policy_select);
        card = card.child(controls);

        match &state.cookie_health.status {
            CookieAccessState::FileReady {
                domains,
                cookie_count,
                expired_count,
                world_readable,
                ..
            } => {
                let domain_summary = format_domain_summary(domains);
                card = card.child(
                    text(format!(
                        "Loaded {cookie_count} cookies for {domain_summary}"
                    ))
                    .font(p.k.ty.small)
                    .color(p.muted())
                    .wrap()
                    .w_full(),
                );
                if *expired_count > 0 || *world_readable {
                    let warning = p.warning_colors();
                    let mut parts = Vec::new();
                    if *expired_count > 0 {
                        parts.push(format!("{expired_count} expired"));
                    }
                    if *world_readable {
                        parts.push("file permissions are too open (use chmod 600)".to_owned());
                    }
                    card = card.child(
                        text(parts.join(" · "))
                            .font(p.k.ty.small)
                            .color(warning.fg)
                            .wrap()
                            .w_full(),
                    );
                }
            }
            CookieAccessState::FileMissing { path } => {
                let warning = p.warning_colors();
                card = card.child(
                    col()
                        .w_full()
                        .padding(METRICS.pad_sm)
                        .radius(p.k.radius.sm)
                        .fill(warning.bg)
                        .border(METRICS.border_w, warning.border)
                        .child(
                            text(format!("Cookie file not found: {path}"))
                                .font(p.k.ty.mono)
                                .color(warning.fg)
                                .wrap()
                                .w_full(),
                        ),
                );
            }
            CookieAccessState::FileInvalid { path, detail } => {
                let danger = p.danger_colors();
                card = card.child(
                    col()
                        .w_full()
                        .padding(METRICS.pad_sm)
                        .gap(METRICS.gap_xs)
                        .radius(p.k.radius.sm)
                        .fill(danger.bg)
                        .border(METRICS.border_w, danger.border)
                        .child(
                            text(path)
                                .font(p.k.ty.mono)
                                .color(danger.fg)
                                .max_lines(1)
                                .elide_head()
                                .w_full(),
                        )
                        .child(
                            text(detail)
                                .font(p.k.ty.small)
                                .color(danger.fg)
                                .wrap()
                                .w_full(),
                        ),
                );
            }
            CookieAccessState::Disabled
            | CookieAccessState::Ready { .. }
            | CookieAccessState::PermissionDenied { .. }
            | CookieAccessState::NotInstalled { .. } => {}
        }
    } else if matches!(state.cookie_source, CookieSource::Browser { .. }) {
        let mut controls = row()
            .w_full()
            .items_center()
            .flex_wrap()
            .gap(METRICS.gap_sm);
        if let CookieAccessState::Ready { profiles, .. } = &state.cookie_health.status
            && !profiles.is_empty()
        {
            let profile_options = state.cookie_profile_options();
            let profile_refs: Vec<&str> = profile_options.iter().map(String::as_str).collect();
            let current_profile = state.cookie_profile_label();
            let profile_select = Select::new("tools-cookie-profile-select", &profile_refs)
                .appearance(SelectAppearance::Field)
                .placement(Placement::BottomStart)
                .width(METRICS.cookie_profile_select_w)
                .label("Browser profile")
                .current(Some(&current_profile))
                .open(state.cookie_profile_select_open)
                .on_toggle(|s: &mut AppState| {
                    let next = !s.cookie_profile_select_open;
                    s.close_selects();
                    s.cookie_profile_select_open = next;
                })
                .on_close(|s: &mut AppState| s.cookie_profile_select_open = false)
                .on_choose(|s: &mut AppState, picked: &str, _tx: &mut Tx| {
                    s.set_cookie_profile_by_label(picked);
                })
                .build(p.k, layer);
            controls = controls.child(profile_select);
        }
        controls = controls.child(policy_select).child(
            Button::new("Re-check")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .icon(&icons::REFRESH)
                .on_press(AppState::check_cookie_access)
                .build(p.k)
                .key("tools-cookie-recheck-button"),
        );
        card = card.child(controls);

        match &state.cookie_health.status {
            CookieAccessState::Ready {
                note: Some(note), ..
            } => {
                card = card.child(
                    text(note)
                        .font(p.k.ty.small)
                        .color(p.muted())
                        .wrap()
                        .w_full(),
                );
            }
            CookieAccessState::PermissionDenied { path, guidance } => {
                let warning = p.warning_colors();
                let mut actions = row().w_full().items_center().gap(METRICS.gap_sm);
                if cfg!(target_os = "macos") {
                    actions = actions
                        .child(
                            Button::new("Open Full Disk Access")
                                .variant(ButtonVariant::Contrast)
                                .control_size(ControlSize::Small)
                                .on_press(AppState::open_full_disk_access_settings)
                                .build(p.k)
                                .key("tools-cookie-open-fda-button"),
                        )
                        .child(
                            Button::new("Reveal Spool.app")
                                .variant(ButtonVariant::Neutral)
                                .control_size(ControlSize::Small)
                                .icon(&icons::FOLDER)
                                .on_press(AppState::reveal_app_bundle)
                                .build(p.k)
                                .key("tools-cookie-reveal-app-button"),
                        );
                }
                actions = actions.child(
                    Button::new("Re-check")
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Small)
                        .on_press(AppState::check_cookie_access)
                        .build(p.k)
                        .key("tools-cookie-denied-recheck-button"),
                );
                card = card.child(
                    col()
                        .w_full()
                        .padding(METRICS.pad_sm)
                        .gap(METRICS.gap_xs)
                        .radius(p.k.radius.sm)
                        .fill(warning.bg)
                        .border(METRICS.border_w, warning.border)
                        .child(
                            text(path)
                                .font(p.k.ty.mono)
                                .color(warning.fg)
                                .max_lines(1)
                                .elide_head()
                                .w_full(),
                        )
                        .child(
                            text(guidance)
                                .font(p.k.ty.small)
                                .color(warning.fg)
                                .wrap()
                                .w_full(),
                        )
                        .child(actions),
                );
            }
            CookieAccessState::NotInstalled { path } => {
                let warning = p.warning_colors();
                card = card.child(
                    col()
                        .w_full()
                        .padding(METRICS.pad_sm)
                        .gap(METRICS.gap_xs)
                        .radius(p.k.radius.sm)
                        .fill(warning.bg)
                        .border(METRICS.border_w, warning.border)
                        .child(
                            text(format!(
                                "Browser cookies not found at {path}. Switch browser or import a cookies.txt file."
                            ))
                            .font(p.k.ty.small)
                            .color(warning.fg)
                            .wrap()
                            .w_full(),
                        ),
                );
            }
            CookieAccessState::Disabled
            | CookieAccessState::Ready { note: None, .. }
            | CookieAccessState::FileMissing { .. }
            | CookieAccessState::FileInvalid { .. }
            | CookieAccessState::FileReady { .. } => {}
        }

        if cfg!(target_os = "macos") && state.cookie_health.ad_hoc_signed {
            let warning = p.warning_colors();
            card = card.child(
                text(
                    "Warning: ad-hoc signed builds lose macOS Full Disk Access permissions after rebuilding.",
                )
                .font(p.k.ty.small)
                .color(warning.fg)
                .wrap()
                .w_full(),
            );
        }
    }

    card
}

fn format_domain_summary(domains: &[String]) -> String {
    const MAX_SHOWN: usize = 5;
    if domains.is_empty() {
        return "no domains".to_owned();
    }
    if domains.len() <= MAX_SHOWN {
        return domains.join(", ");
    }
    let shown = domains[..MAX_SHOWN].join(", ");
    let remaining = domains.len() - MAX_SHOWN;
    format!("{shown} (+{remaining} more)")
}

fn transcriber_card(state: &AppState, p: Paint, layer: &mut Vec<El>) -> El {
    let transcriber_select = Select::new("tools-transcriber-select", TRANSCRIBER_LABELS)
        .appearance(SelectAppearance::Field)
        .placement(Placement::BottomEnd)
        .width(METRICS.transcriber_select_w)
        .label("Local audio transcriber")
        .current(Some(state.transcriber_label()))
        .open(state.transcriber_select_open)
        .on_toggle(|s: &mut AppState| {
            let next = !s.transcriber_select_open;
            s.close_selects();
            s.transcriber_select_open = next;
        })
        .on_close(|s: &mut AppState| s.transcriber_select_open = false)
        .on_choose(|s: &mut AppState, picked: &str, _tx: &mut Tx| {
            s.set_transcriber_by_label(picked);
        })
        .build(p.k, layer);

    row()
        .key("tools-transcriber-card")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_md)
        .items_center()
        .radius(p.k.radius.md)
        .fill(p.bg_subtle())
        .border(METRICS.border_w, p.border())
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(METRICS.gap_xs)
                .child(
                    text("Local Audio Transcriber")
                        .font(p.card_title())
                        .color(p.text()),
                )
                .child(
                    text(
                        "Transcribe local audio when captions are unavailable or when triggered manually.",
                    )
                    .font(p.k.ty.small)
                    .color(p.muted())
                    .wrap()
                    .w_full(),
                ),
        )
        .child(transcriber_select)
}
