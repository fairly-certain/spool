//! Sandbox tab: endpoint URL, presets, bearer token, connection status, and tool health.

use rune::{El, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, Divider, Switch, TextArea, TextInput};
use spool_protocol::ToolStatus;

use crate::config::{
    AppearanceMode, LOCAL_PROFILE_ID, TERMUX_BATTERY_ACTION_URL, TERMUX_OPEN_ACTION_URL,
    TERMUX_SETUP_COMMAND, TERMUX_START_ACTION_URL,
};
use crate::host::HostStatus;
use crate::state::{AppState, ConnectionState};
use crate::theme::{METRICS, Paint};
use crate::ui::{chip_button, icons, scroll_pane, status_pill};

const APPEARANCE_CHIPS: &[(AppearanceMode, &str, &str)] = &[
    (AppearanceMode::System, "System", "appearance-system"),
    (AppearanceMode::Dark, "Dark", "appearance-dark"),
    (AppearanceMode::Light, "Light", "appearance-light"),
];

pub(crate) fn view(state: &AppState, p: Paint) -> El {
    let header = row()
        .w_full()
        .items_center()
        .px(METRICS.pad_outer)
        .pt(METRICS.pad_outer)
        .pb(METRICS.gap_sm)
        .child(
            text("Sandbox")
                .font(p.screen_title())
                .color(p.text())
                .grow(1.0),
        );

    let mut content = col()
        .w_full()
        .px(METRICS.pad_outer)
        .gap(METRICS.gap_md)
        .child(status_banner(&state.connection, p))
        .child(profiles_card(state, p))
        .child(connection_form(state, p))
        .child(cookies_card(state, p))
        .child(appearance_card(state.config.appearance, p))
        .child(capture_prefs_card(state, p))
        .child(Divider::horizontal().build(p.k))
        .child(tool_health_section(state, p))
        .child(setup_hint_card(p));

    if state.doctor.is_none() && matches!(state.connection, ConnectionState::Offline { .. }) {
        content = content.child(
            text("Tap Check Tools once your sandbox is reachable.")
                .font(p.caption())
                .color(p.muted()),
        );
    }

    col()
        .key("sandbox-screen")
        .grow(1.0)
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(header)
        .child(scroll_pane(
            "sandbox-scroll-area",
            "sandbox-scroll",
            content,
            p,
        ))
}

fn status_banner(conn: &ConnectionState, p: Paint) -> El {
    let (title, detail, colors) = match conn {
        ConnectionState::Connected {
            version,
            tools_ready,
            active_jobs,
            media_count,
        } => {
            let colors = if *tools_ready {
                p.success_colors()
            } else {
                p.warning_colors()
            };
            let title = if *tools_ready {
                format!("Connected · Spool {version}")
            } else {
                format!("Connected · Tools missing ({version})")
            };
            let detail = format!("{active_jobs} active jobs · {media_count} library items");
            (title, detail, colors)
        }
        ConnectionState::Connecting => (
            "Connecting to sandbox...".to_owned(),
            "Checking /v1/health".to_owned(),
            p.info_colors(),
        ),
        ConnectionState::Offline { message } => (
            "Sandbox offline".to_owned(),
            message.clone(),
            p.danger_colors(),
        ),
    };

    col()
        .key("sandbox-status-banner")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_xs)
        .radius(METRICS.radius_md)
        .fill(colors.bg)
        .border(METRICS.border_w, colors.border)
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(
                    el().size(METRICS.dot_size, METRICS.dot_size)
                        .radius(METRICS.radius_pill)
                        .fill(colors.icon),
                )
                .child(text(title).font(p.card_title()).color(colors.fg)),
        )
        .child(text(detail).font(p.caption()).color(colors.fg).wrap())
}

fn profiles_card(state: &AppState, p: Paint) -> El {
    let mut card = col()
        .key("sandbox-profiles-card")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border())
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(METRICS.gap_sm)
                .child(
                    text("Saved Sandboxes")
                        .font(p.card_title())
                        .color(p.text())
                        .grow(1.0),
                )
                .child(
                    Button::new("New")
                        .variant(ButtonVariant::Neutral)
                        .on_press(AppState::new_profile_form)
                        .build(p.k)
                        .key("sandbox-new-profile"),
                ),
        );

    for profile in &state.config.profiles {
        let active = profile.id == state.config.active_profile_id;
        let is_local = profile.id == LOCAL_PROFILE_ID;
        let switch_id = profile.id.clone();
        let edit_id = profile.id.clone();
        let del_id = profile.id.clone();

        let mut actions = row().w_full().flex_wrap().gap(METRICS.gap_xs);
        if !active {
            actions = actions.child(
                Button::new("Switch")
                    .variant(ButtonVariant::Contrast)
                    .on_press(move |s: &mut AppState| s.connect_to_profile(&switch_id))
                    .build(p.k)
                    .key(format!("profile-switch-{}", profile.id)),
            );
        }
        if !is_local {
            actions = actions
                .child(
                    Button::new("Edit")
                        .variant(ButtonVariant::Neutral)
                        .on_press(move |s: &mut AppState| s.edit_profile(&edit_id))
                        .build(p.k)
                        .key(format!("profile-edit-{}", profile.id)),
                )
                .child(
                    Button::new("Delete")
                        .variant(ButtonVariant::Neutral)
                        .icon(&icons::TRASH)
                        .on_press(move |s: &mut AppState| s.delete_profile(&del_id))
                        .build(p.k)
                        .key(format!("profile-delete-{}", profile.id)),
                );
        }

        card = card.child(
            col()
                .key(format!("sandbox-profile-{}", profile.id))
                .w_full()
                .padding(METRICS.pad_sm)
                .gap(METRICS.gap_xs)
                .radius(METRICS.radius_sm)
                .fill(if active {
                    p.highlight_row_bg()
                } else {
                    p.bg_elevated()
                })
                .border(
                    METRICS.border_w,
                    if active { p.accent() } else { p.border() },
                )
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .gap(METRICS.gap_sm)
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .child(text(&profile.name).font(p.card_title()).color(p.text()))
                                .child(
                                    text(&profile.endpoint_url)
                                        .font(p.k.ty.mono)
                                        .color(p.muted())
                                        .max_lines(1),
                                ),
                        )
                        .child(if active {
                            icon(&icons::CHECK, METRICS.icon_sm).color(p.accent_text())
                        } else {
                            el()
                        }),
                )
                .child(actions),
        );
    }

    card
}

fn cookies_card(state: &AppState, p: Paint) -> El {
    let (status_label, status_colors, summary_text, configured) = match &state.cookies_status {
        Some(st) if st.configured && st.valid => (
            "Configured & valid",
            p.success_colors(),
            st.summary.clone(),
            true,
        ),
        Some(st) if st.configured => ("Invalid", p.warning_colors(), st.summary.clone(), true),
        Some(st) => ("Not configured", p.info_colors(), st.summary.clone(), false),
        None => (
            "Unknown",
            p.info_colors(),
            "Connect to check sandbox cookies.".to_owned(),
            false,
        ),
    };

    let mut card = col()
        .key("sandbox-cookies-card")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border())
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(icon(&icons::KEY, METRICS.icon_sm).color(p.accent_text()))
                .child(
                    text("Browser Cookies")
                        .font(p.card_title())
                        .color(p.text())
                        .grow(1.0),
                )
                .child(status_pill(status_label, status_colors, p)),
        )
        .child(text(summary_text).font(p.caption()).color(p.muted()).wrap())
        .child(
            TextArea::new(&state.cookies_input)
                .label("Netscape cookies.txt")
                .placeholder("Paste Netscape cookies.txt contents...")
                .rows(4)
                .return_inserts_newline(true)
                .secure()
                .width(None)
                .on_edit(|s: &mut AppState| &mut s.cookies_input)
                .build(p.k)
                .key("sandbox-cookies-input"),
        );

    if let Some(err) = &state.cookies_error {
        let danger = p.danger_colors();
        card = card.child(text(err).font(p.caption()).color(danger.fg).wrap());
    }

    let mut actions = row().w_full().gap(METRICS.gap_sm).child(
        Button::new(if state.cookies_busy {
            "Importing..."
        } else {
            "Import Cookies"
        })
        .variant(ButtonVariant::Contrast)
        .disabled(state.cookies_busy)
        .on_press(AppState::import_cookies)
        .build(p.k)
        .key("sandbox-cookies-import")
        .grow(1.0)
        .h(METRICS.touch_h),
    );
    if configured {
        actions = actions.child(
            Button::new("Clear")
                .variant(ButtonVariant::Neutral)
                .disabled(state.cookies_busy)
                .on_press(AppState::clear_cookies)
                .build(p.k)
                .key("sandbox-cookies-clear")
                .h(METRICS.touch_h),
        );
    }

    card.child(actions)
}

fn connection_form(state: &AppState, p: Paint) -> El {
    let card = col()
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_md)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border())
        .child(
            col()
                .w_full()
                .gap(METRICS.gap_xs)
                .child(text("Profile Name").font(p.card_title()).color(p.text()))
                .child(
                    TextInput::new(&state.profile_name_input)
                        .label("Sandbox profile name")
                        .placeholder("MacBook, Home Server...")
                        .width(None)
                        .height(METRICS.touch_h)
                        .on_edit(|s: &mut AppState| &mut s.profile_name_input)
                        .build(p.k)
                        .key("sandbox-profile-name-input"),
                ),
        )
        .child(
            col()
                .w_full()
                .gap(METRICS.gap_xs)
                .child(text("Endpoint URL").font(p.card_title()).color(p.text()))
                .child(
                    TextInput::new(&state.endpoint_input)
                        .label("Sandbox endpoint URL")
                        .placeholder("http://127.0.0.1:7780")
                        .width(None)
                        .height(METRICS.touch_h)
                        .on_edit(|s: &mut AppState| &mut s.endpoint_input)
                        .on_submit(|s: &mut AppState, _tx: &mut Tx| s.save_and_connect())
                        .build(p.k)
                        .key("sandbox-endpoint-input"),
                ),
        )
        .child(
            row()
                .w_full()
                .flex_wrap()
                .gap(METRICS.gap_sm)
                .child(
                    Button::new("Local Sandbox 127.0.0.1:7780")
                        .variant(ButtonVariant::Neutral)
                        .on_press(AppState::apply_local_preset)
                        .build(p.k)
                        .key("preset-local-sandbox"),
                )
                .child(
                    Button::new("Emulator Host 10.0.2.2:7780")
                        .variant(ButtonVariant::Neutral)
                        .on_press(AppState::apply_emulator_preset)
                        .build(p.k)
                        .key("preset-emulator-host"),
                ),
        )
        .child(
            col()
                .w_full()
                .gap(METRICS.gap_xs)
                .child(
                    text("Bearer Token (optional)")
                        .font(p.card_title())
                        .color(p.text()),
                )
                .child(
                    TextInput::new(&state.token_input)
                        .label("Bearer token")
                        .placeholder("Optional token for remote hosts")
                        .secure()
                        .width(None)
                        .height(METRICS.touch_h)
                        .on_edit(|s: &mut AppState| &mut s.token_input)
                        .on_submit(|s: &mut AppState, _tx: &mut Tx| s.save_and_connect())
                        .build(p.k)
                        .key("sandbox-token-input"),
                ),
        )
        .child(
            col()
                .w_full()
                .gap(METRICS.gap_sm)
                .child(
                    Button::new("Save & Connect")
                        .variant(ButtonVariant::Contrast)
                        .on_press(AppState::save_and_connect)
                        .build(p.k)
                        .key("sandbox-save-connect")
                        .w_full()
                        .h(METRICS.touch_h),
                )
                .child(
                    row()
                        .w_full()
                        .gap(METRICS.gap_sm)
                        .child(
                            Button::new(if state.doctor_busy {
                                "Checking..."
                            } else {
                                "Check Tools"
                            })
                            .variant(ButtonVariant::Neutral)
                            .disabled(state.doctor_busy)
                            .on_press(AppState::check_tools)
                            .build(p.k)
                            .key("sandbox-check-tools")
                            .grow(1.0)
                            .h(METRICS.touch_h),
                        )
                        .child(
                            Button::new(if state.doctor_update_busy {
                                "Updating..."
                            } else {
                                "Update yt-dlp"
                            })
                            .variant(ButtonVariant::Neutral)
                            .disabled(state.doctor_update_busy)
                            .on_press(AppState::update_doctor)
                            .build(p.k)
                            .key("sandbox-update-ytdlp")
                            .grow(1.0)
                            .h(METRICS.touch_h),
                        ),
                ),
        );

    if state.is_local_endpoint() && matches!(state.connection, ConnectionState::Connected { .. }) {
        card.child(
            Button::new(if state.shutdown_busy {
                "Stopping..."
            } else {
                "Stop Local Sandbox"
            })
            .variant(ButtonVariant::Neutral)
            .disabled(state.shutdown_busy)
            .on_press(AppState::shutdown_sandbox)
            .build(p.k)
            .key("sandbox-stop-local")
            .w_full()
            .h(METRICS.touch_h),
        )
    } else {
        card
    }
}

fn appearance_card(active: AppearanceMode, p: Paint) -> El {
    let mut chips = row().w_full().flex_wrap().gap(METRICS.gap_sm);
    for &(mode, label, key) in APPEARANCE_CHIPS {
        chips = chips.child(chip_button(
            key,
            label,
            active == mode,
            move |s: &mut AppState| s.set_appearance(mode),
            p,
        ));
    }
    col()
        .key("sandbox-appearance-card")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border())
        .child(text("Appearance").font(p.card_title()).color(p.text()))
        .child(chips)
}

fn capture_prefs_card(state: &AppState, p: Paint) -> El {
    col()
        .key("sandbox-capture-card")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border())
        .child(text("Capture").font(p.card_title()).color(p.text()))
        .child(preference_row(
            "toggle-auto-grab-share",
            "Auto-grab shared links",
            "Queue incoming Android share links immediately when connected.",
            state.config.auto_grab_on_share,
            AppState::toggle_auto_grab_on_share,
            p,
        ))
        .child(Divider::horizontal().build(p.k))
        .child(preference_row(
            "toggle-auto-transcribe",
            "Auto-transcribe after grab",
            "Ask the sandbox to fetch captions right after each download.",
            state.config.auto_transcribe_on_grab,
            AppState::toggle_auto_transcribe_on_grab,
            p,
        ))
}

fn preference_row(
    key: &str,
    label: &str,
    description: &str,
    checked: bool,
    on_toggle: fn(&mut AppState),
    p: Paint,
) -> El {
    row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(METRICS.gap_xs)
                .child(text(label).font(p.body()).color(p.text()))
                .child(text(description).font(p.caption()).color(p.muted()).wrap()),
        )
        .child(
            Switch::new(checked)
                .label(label)
                .hide_label()
                .key(key)
                .on_toggle(on_toggle)
                .build(p.k),
        )
}

fn tool_health_section(state: &AppState, p: Paint) -> El {
    let mut section = col().w_full().gap(METRICS.gap_sm).child(
        text("Sandbox Tool Health")
            .font(p.section_title())
            .color(p.text()),
    );

    if let Some(host) = &state.host_status {
        section = section.child(termux_battery_row(host, p));
    }

    if let Some(doctor) = &state.doctor {
        for tool in &doctor.tools {
            section = section.child(tool_row(tool, p));
        }
    } else {
        section = section.child(
            text("No tool report loaded yet.")
                .font(p.caption())
                .color(p.muted()),
        );
    }

    section
}

fn termux_battery_row(host: &HostStatus, p: Paint) -> El {
    let unrestricted = host.termux_battery_unrestricted;
    let colors = if unrestricted {
        p.success_colors()
    } else {
        p.warning_colors()
    };
    let label = if unrestricted {
        "Unrestricted"
    } else {
        "Restricted"
    };

    let mut card = col()
        .key("sandbox-termux-battery-row")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border())
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(
                    el().size(METRICS.dot_size, METRICS.dot_size)
                        .radius(METRICS.radius_pill)
                        .fill(colors.icon),
                )
                .child(
                    text("Termux Battery")
                        .font(p.card_title())
                        .color(p.text())
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(status_pill(label, colors, p)),
        );

    if !unrestricted {
        card = card.child(
            Button::new("Open Termux Battery Settings")
                .variant(ButtonVariant::Neutral)
                .on_press(|s: &mut AppState, tx: &mut Tx| {
                    drop(tx.open_url(TERMUX_BATTERY_ACTION_URL));
                    s.notice = Some("Opening Termux battery settings...".to_owned());
                })
                .build(p.k)
                .w_full()
                .key("sandbox-battery-settings"),
        );
    }

    card
}

fn tool_row(tool: &ToolStatus, p: Paint) -> El {
    let colors = if tool.available {
        p.success_colors()
    } else {
        p.danger_colors()
    };
    let label = if tool.available { "OK" } else { "Missing" };
    let version = tool
        .version
        .as_deref()
        .and_then(|v| v.lines().next())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("—");

    let mut card = col()
        .key(format!("sandbox-tool-{}", tool.tool.as_str()))
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_xs)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border())
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(
                    el().size(METRICS.dot_size, METRICS.dot_size)
                        .radius(METRICS.radius_pill)
                        .fill(colors.icon),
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
                        .color(p.muted())
                        .max_lines(1)
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(status_pill(label, colors, p)),
        );

    if let Some(err) = &tool.error {
        let danger = p.danger_colors();
        card = card.child(text(err).font(p.caption()).color(danger.fg).wrap());
    }

    card
}

fn setup_hint_card(p: Paint) -> El {
    col()
        .key("sandbox-termux-card")
        .w_full()
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border())
        .child(
            text("On-device Termux sandbox")
                .font(p.card_title())
                .color(p.text()),
        )
        .child(
            text("After running the one-time setup command in Termux, Spool starts its local server automatically whenever you open the app.")
                .font(p.caption())
                .color(p.muted())
                .wrap(),
        )
        .child(
            Button::new("Start Local Sandbox")
                .variant(ButtonVariant::Contrast)
                .on_press(|s: &mut AppState, tx: &mut Tx| {
                    drop(tx.open_url(TERMUX_START_ACTION_URL));
                    s.error = None;
                    s.notice = Some("Starting local Spool sandbox in Termux...".to_owned());
                })
                .build(p.k)
                .w_full()
                .key("sandbox-start-termux"),
        )
        .child(
            row()
                .w_full()
                .flex_wrap()
                .gap(METRICS.gap_sm)
                .child(
                    Button::new("Copy Setup Command")
                        .variant(ButtonVariant::Neutral)
                        .icon(&icons::COPY)
                        .on_press(|s: &mut AppState, tx: &mut Tx| {
                            tx.copy(TERMUX_SETUP_COMMAND.to_owned());
                            s.error = None;
                            s.notice = Some(
                                "Setup command copied. Open Termux, paste, and press Enter once."
                                    .to_owned(),
                            );
                        })
                        .build(p.k)
                        .key("sandbox-copy-termux-setup"),
                )
                .child(
                    Button::new("Open Termux")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut AppState, tx: &mut Tx| {
                            drop(tx.open_url(TERMUX_OPEN_ACTION_URL));
                            s.notice = Some("Opening Termux...".to_owned());
                        })
                        .build(p.k)
                        .key("sandbox-open-termux"),
                )
                .child(
                    Button::new("Open Setup Guide")
                        .variant(ButtonVariant::Neutral)
                        .on_press(AppState::open_setup_guide)
                        .build(p.k)
                        .key("sandbox-open-setup-guide"),
                ),
        )
        .child(
            text("Or run manually on any Linux/macOS host: spool serve --bind 127.0.0.1:7780")
                .font(p.k.ty.mono)
                .color(p.muted())
                .wrap(),
        )
}
