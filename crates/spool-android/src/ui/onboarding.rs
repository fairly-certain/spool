//! Gated staged onboarding wizard for setting up the local Termux sandbox on Android.

use rune::{El, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant};

use crate::config::{
    TERMUX_BATTERY_ACTION_URL, TERMUX_BOOTSTRAP_ACTION_URL, TERMUX_INSTALL_ACTION_URL,
    TERMUX_OPEN_ACTION_URL, TERMUX_PERMISSION_ACTION_URL, TERMUX_PROBE_ACTION_URL,
    TERMUX_REFRESH_ACTION_URL, TERMUX_SETTINGS_ACTION_URL, TERMUX_SETUP_COMMAND,
    TERMUX_UNLOCK_COMMAND,
};
use crate::host::{
    BOOTSTRAP_STEPS, BootstrapStepDef, BootstrapStepState, ExternalAppsStatus, HostStatus,
    OnboardingStage,
};
use crate::state::AppState;
use crate::theme::{METRICS, Paint};
use crate::ui::{icons, scroll_pane};

const STAGES: &[(OnboardingStage, &str, &str)] = &[
    (OnboardingStage::InstallTermux, "1", "Install Termux"),
    (
        OnboardingStage::BatteryUnrestricted,
        "2",
        "Allow background networking",
    ),
    (
        OnboardingStage::GrantPermission,
        "3",
        "Allow Spool to control Termux",
    ),
    (
        OnboardingStage::UnlockTermux,
        "4",
        "Enable external apps in Termux",
    ),
    (
        OnboardingStage::InstallSandbox,
        "5",
        "Install local sandbox",
    ),
];

pub(crate) fn view(state: &AppState, p: Paint) -> El {
    let mut header = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .px(METRICS.pad_outer)
        .pt(METRICS.pad_outer)
        .pb(METRICS.gap_xs)
        .child(icon(&icons::BRAND, METRICS.icon_brand).color(p.accent()))
        .child(
            text("Set up Spool")
                .font(p.screen_title())
                .color(p.text())
                .grow(1.0),
        );

    if state.force_onboarding {
        header = header.child(
            Button::new("Close")
                .variant(ButtonVariant::Neutral)
                .on_press(AppState::close_setup_guide)
                .build(p.k)
                .key("onboarding-close-button"),
        );
    }

    let mut content = col()
        .w_full()
        .px(METRICS.pad_outer)
        .gap(METRICS.gap_md)
        .child(
            text("Run downloads directly on this phone using Termux.")
                .font(p.body())
                .color(p.muted())
                .wrap(),
        );

    if let Some(host) = &state.host_status {
        let active_stage = state.onboarding_stage();
        content = content.child(stage_checklist(state, host, active_stage, p));
    } else {
        content = content.child(checking_phone_card(p));
    }

    content = content.child(
        col().w_full().pt(METRICS.gap_sm).items_center().child(
            Button::new("Connect to a remote Spool host instead")
                .variant(ButtonVariant::Neutral)
                .on_press(AppState::switch_to_remote_setup)
                .build(p.k)
                .w_full()
                .h(METRICS.touch_h)
                .key("onboarding-remote-instead"),
        ),
    );

    col()
        .key("onboarding-screen")
        .grow(1.0)
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(header)
        .child(scroll_pane(
            "onboarding-scroll-area",
            "onboarding-scroll",
            content,
            p,
        ))
}

fn checking_phone_card(p: Paint) -> El {
    col()
        .key("onboarding-checking-phone")
        .w_full()
        .padding(METRICS.pad_outer)
        .gap(METRICS.gap_xs)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border())
        .child(
            text("Checking this phone...")
                .font(p.card_title())
                .color(p.text()),
        )
        .child(
            text("Looking for Termux and local sandbox tools.")
                .font(p.caption())
                .color(p.muted())
                .wrap(),
        )
}

fn stage_checklist(
    state: &AppState,
    host: &HostStatus,
    active_stage: OnboardingStage,
    p: Paint,
) -> El {
    let active_rank = stage_rank(active_stage);
    let mut list = col().w_full().gap(METRICS.gap_sm);

    for &(stage, num, title) in STAGES {
        let rank = stage_rank(stage);
        if rank < active_rank {
            list = list.child(completed_stage_row(stage, title, p));
        } else if rank == active_rank {
            list = list.child(active_stage_card(state, host, stage, num, title, p));
        } else {
            list = list.child(future_stage_row(stage, num, title, p));
        }
    }

    list
}

const fn stage_rank(stage: OnboardingStage) -> u8 {
    match stage {
        OnboardingStage::InstallTermux => 0,
        OnboardingStage::BatteryUnrestricted => 1,
        OnboardingStage::GrantPermission => 2,
        OnboardingStage::UnlockTermux => 3,
        OnboardingStage::InstallSandbox => 4,
        OnboardingStage::Complete => 5,
    }
}

const fn stage_slug(stage: OnboardingStage) -> &'static str {
    match stage {
        OnboardingStage::InstallTermux => "install",
        OnboardingStage::BatteryUnrestricted => "battery",
        OnboardingStage::GrantPermission => "permission",
        OnboardingStage::UnlockTermux => "unlock",
        OnboardingStage::InstallSandbox => "sandbox",
        OnboardingStage::Complete => "complete",
    }
}

fn completed_stage_row(stage: OnboardingStage, title: &str, p: Paint) -> El {
    let success = p.success_colors();
    row()
        .key(format!("onboarding-done-{}", stage_slug(stage)))
        .w_full()
        .px(METRICS.pad_card)
        .py(METRICS.pad_sm)
        .items_center()
        .gap(METRICS.gap_sm)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .child(
            row()
                .size(METRICS.step_badge_size, METRICS.step_badge_size)
                .items_center()
                .justify_center()
                .radius(METRICS.radius_pill)
                .fill(success.bg)
                .child(icon(&icons::CHECK, METRICS.icon_sm).color(success.fg)),
        )
        .child(
            text(title)
                .font(p.card_title())
                .color(p.muted())
                .grow(1.0)
                .min_w(0.0),
        )
}

fn future_stage_row(stage: OnboardingStage, num: &str, title: &str, p: Paint) -> El {
    row()
        .key(format!("onboarding-locked-{}", stage_slug(stage)))
        .w_full()
        .px(METRICS.pad_card)
        .py(METRICS.pad_sm)
        .items_center()
        .gap(METRICS.gap_sm)
        .radius(METRICS.radius_md)
        .fill(p.bg_base())
        .child(
            row()
                .size(METRICS.step_badge_size, METRICS.step_badge_size)
                .items_center()
                .justify_center()
                .radius(METRICS.radius_pill)
                .fill(p.bg_elevated())
                .child(text(num).font(p.chip_text()).color(p.muted())),
        )
        .child(
            text(title)
                .font(p.body())
                .color(p.muted())
                .grow(1.0)
                .min_w(0.0),
        )
}

fn active_stage_card(
    state: &AppState,
    host: &HostStatus,
    stage: OnboardingStage,
    num: &str,
    title: &str,
    p: Paint,
) -> El {
    let mut card = col()
        .key(format!("onboarding-stage-{}", stage_slug(stage)))
        .w_full()
        .padding(METRICS.pad_outer)
        .gap(METRICS.gap_md)
        .radius(METRICS.radius_md)
        .fill(p.bg_card())
        .border(METRICS.border_w, p.border())
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(
                    row()
                        .size(METRICS.step_badge_size, METRICS.step_badge_size)
                        .items_center()
                        .justify_center()
                        .radius(METRICS.radius_pill)
                        .fill(p.accent())
                        .child(text(num).font(p.chip_text()).color(p.accent_fg())),
                )
                .child(
                    text(title)
                        .font(p.section_title())
                        .color(p.text())
                        .grow(1.0)
                        .min_w(0.0),
                ),
        );

    card = match stage {
        OnboardingStage::InstallTermux => install_termux_body(card, host, p),
        OnboardingStage::BatteryUnrestricted => battery_body(card, p),
        OnboardingStage::GrantPermission => permission_body(card, host, p),
        OnboardingStage::UnlockTermux => unlock_body(card, host, p),
        OnboardingStage::InstallSandbox => install_sandbox_body(card, state, host, p),
        OnboardingStage::Complete => card,
    };

    card
}

fn install_termux_body(card: El, host: &HostStatus, p: Paint) -> El {
    if !host.termux_installed {
        return card
            .child(
                text("Spool runs yt-dlp and ffmpeg inside Termux. Install Termux from GitHub or F-Droid so Spool can start it automatically.")
                    .font(p.body())
                    .color(p.muted())
                    .wrap(),
            )
            .child(
                Button::new("Install GitHub / F-Droid Termux")
                    .variant(ButtonVariant::Contrast)
                    .on_press(|s: &mut AppState, tx: &mut Tx| {
                        drop(tx.open_url(TERMUX_INSTALL_ACTION_URL));
                        s.error = None;
                        s.notice = Some("Opening Termux download page...".to_owned());
                    })
                    .build(p.k)
                    .w_full()
                    .h(METRICS.touch_h)
                    .key("onboarding-install-termux"),
            )
            .child(
                Button::new("Check Again")
                    .variant(ButtonVariant::Neutral)
                    .on_press(|s: &mut AppState, tx: &mut Tx| {
                        drop(tx.open_url(TERMUX_REFRESH_ACTION_URL));
                        s.notice = Some("Checking Termux...".to_owned());
                    })
                    .build(p.k)
                    .w_full()
                    .h(METRICS.touch_h)
                    .key("onboarding-check-install"),
            );
    }

    // Installed without RunCommandService (Google Play Termux build).
    let warning = p.warning_colors();
    card.child(
        col()
            .w_full()
            .padding(METRICS.pad_sm)
            .radius(METRICS.radius_sm)
            .fill(warning.bg)
            .child(
                text("Google Play Termux detected. It does not support automatic start commands from Spool.")
                    .font(p.caption())
                    .color(warning.fg)
                    .wrap(),
            ),
    )
    .child(
        text("Install the GitHub or F-Droid build for one-tap control, or continue with Play Store Termux manually.")
            .font(p.body())
            .color(p.muted())
            .wrap(),
    )
    .child(
        Button::new("Install GitHub / F-Droid Termux")
            .variant(ButtonVariant::Contrast)
            .on_press(|s: &mut AppState, tx: &mut Tx| {
                drop(tx.open_url(TERMUX_INSTALL_ACTION_URL));
                s.error = None;
                s.notice = Some("Opening Termux download page...".to_owned());
            })
            .build(p.k)
            .w_full()
            .h(METRICS.touch_h)
            .key("onboarding-install-termux"),
    )
    .child(
        Button::new("Continue with Play Store Termux manually")
            .variant(ButtonVariant::Neutral)
            .on_press(AppState::enable_manual_termux_mode)
            .build(p.k)
            .w_full()
            .h(METRICS.touch_h)
            .key("onboarding-manual-mode"),
    )
}

fn battery_body(card: El, p: Paint) -> El {
    card.child(
        text("Android 15 and 16 cut off background network access unless Termux battery usage is set to Unrestricted. Set this once so downloads do not fail with DNS errors.")
            .font(p.body())
            .color(p.muted())
            .wrap(),
    )
    .child(
        Button::new("Open Termux Battery Settings")
            .variant(ButtonVariant::Contrast)
            .on_press(|s: &mut AppState, tx: &mut Tx| {
                drop(tx.open_url(TERMUX_BATTERY_ACTION_URL));
                s.error = None;
                s.notice = Some("Opening Termux battery settings...".to_owned());
            })
            .build(p.k)
            .w_full()
            .h(METRICS.touch_h)
            .key("onboarding-battery-settings"),
    )
    .child(
        row()
            .w_full()
            .flex_wrap()
            .gap(METRICS.gap_sm)
            .child(
                Button::new("Check Again")
                    .variant(ButtonVariant::Neutral)
                    .on_press(|s: &mut AppState, tx: &mut Tx| {
                        drop(tx.open_url(TERMUX_REFRESH_ACTION_URL));
                        s.notice = Some("Checking battery setting...".to_owned());
                    })
                    .build(p.k)
                    .grow(1.0)
                    .h(METRICS.touch_h)
                    .key("onboarding-check-battery"),
            )
            .child(
                Button::new("I already set this / skip")
                    .variant(ButtonVariant::Neutral)
                    .on_press(AppState::skip_battery_step)
                    .build(p.k)
                    .grow(1.0)
                    .h(METRICS.touch_h)
                    .key("onboarding-skip-battery"),
            ),
    )
}

fn permission_body(mut card: El, host: &HostStatus, p: Paint) -> El {
    card = card.child(
        text("Allow Spool to run setup checks and start its local server inside Termux.")
            .font(p.body())
            .color(p.muted())
            .wrap(),
    );

    if host.termux_permission_denied {
        let warning = p.warning_colors();
        card = card
            .child(
                col()
                    .key("onboarding-permission-denied-note")
                    .w_full()
                    .padding(METRICS.pad_sm)
                    .radius(METRICS.radius_sm)
                    .fill(warning.bg)
                    .child(
                        text("Android blocked the permission prompt. Open App info → Permissions → Additional permissions → Run commands in Termux environment.")
                            .font(p.caption())
                            .color(warning.fg)
                            .wrap(),
                    ),
            )
            .child(
                Button::new("Open App Settings")
                    .variant(ButtonVariant::Neutral)
                    .on_press(|s: &mut AppState, tx: &mut Tx| {
                        drop(tx.open_url(TERMUX_SETTINGS_ACTION_URL));
                        s.notice = Some("Opening Spool app settings...".to_owned());
                    })
                    .build(p.k)
                    .w_full()
                    .h(METRICS.touch_h)
                    .key("onboarding-open-settings"),
            );
    }

    card.child(
        Button::new("Allow Spool to control Termux")
            .variant(ButtonVariant::Contrast)
            .on_press(|s: &mut AppState, tx: &mut Tx| {
                drop(tx.open_url(TERMUX_PERMISSION_ACTION_URL));
                s.error = None;
                s.notice = Some("Requesting Termux permission...".to_owned());
            })
            .build(p.k)
            .w_full()
            .h(METRICS.touch_h)
            .key("onboarding-grant-permission"),
    )
    .child(
        Button::new("Check Again")
            .variant(ButtonVariant::Neutral)
            .on_press(|s: &mut AppState, tx: &mut Tx| {
                drop(tx.open_url(TERMUX_PROBE_ACTION_URL));
                s.notice = Some("Checking permission...".to_owned());
            })
            .build(p.k)
            .w_full()
            .h(METRICS.touch_h)
            .key("onboarding-check-permission"),
    )
}

fn unlock_body(mut card: El, host: &HostStatus, p: Paint) -> El {
    card = card.child(
        text("Termux needs one setting before Spool can launch commands automatically. Tap below to copy the short unlock command and open Termux. Paste it once and it will return you here.")
            .font(p.body())
            .color(p.muted())
            .wrap(),
    );

    match host.external_apps_status {
        ExternalAppsStatus::Probing => {
            let info = p.info_colors();
            card = card.child(
                col()
                    .w_full()
                    .padding(METRICS.pad_sm)
                    .radius(METRICS.radius_sm)
                    .fill(info.bg)
                    .child(text("Checking Termux...").font(p.caption()).color(info.fg)),
            );
        }
        ExternalAppsStatus::Blocked => {
            let warning = p.warning_colors();
            card = card.child(
                col()
                    .w_full()
                    .padding(METRICS.pad_sm)
                    .radius(METRICS.radius_sm)
                    .fill(warning.bg)
                    .child(
                        text("External apps are still blocked in Termux. Paste the copied command in Termux, press Enter, then return here.")
                            .font(p.caption())
                            .color(warning.fg)
                            .wrap(),
                    ),
            );
        }
        ExternalAppsStatus::Timeout => {
            let warning = p.warning_colors();
            card = card.child(
                col()
                    .w_full()
                    .padding(METRICS.pad_sm)
                    .radius(METRICS.radius_sm)
                    .fill(warning.bg)
                    .child(
                        text("Timed out waiting for Termux. Make sure Termux finished opening, then tap Check Again.")
                            .font(p.caption())
                            .color(warning.fg)
                            .wrap(),
                    ),
            );
        }
        ExternalAppsStatus::Unknown | ExternalAppsStatus::Enabled => {}
    }

    card.child(
        Button::new("Copy & Open Termux")
            .variant(ButtonVariant::Contrast)
            .icon(&icons::COPY)
            .on_press(|s: &mut AppState, tx: &mut Tx| {
                tx.copy(TERMUX_UNLOCK_COMMAND.to_owned());
                drop(tx.open_url(TERMUX_OPEN_ACTION_URL));
                s.error = None;
                s.notice =
                    Some("Unlock command copied. Paste it in Termux and press Enter.".to_owned());
            })
            .build(p.k)
            .w_full()
            .h(METRICS.touch_h)
            .key("onboarding-unlock-termux"),
    )
    .child(
        Button::new("Check Again")
            .variant(ButtonVariant::Neutral)
            .on_press(|s: &mut AppState, tx: &mut Tx| {
                drop(tx.open_url(TERMUX_PROBE_ACTION_URL));
                s.notice = Some("Checking Termux external-apps setting...".to_owned());
            })
            .build(p.k)
            .w_full()
            .h(METRICS.touch_h)
            .key("onboarding-check-unlock"),
    )
}

fn install_sandbox_body(mut card: El, state: &AppState, host: &HostStatus, p: Paint) -> El {
    if state.config.manual_termux_mode {
        return card
            .child(
                text("Copy this setup command, open Termux, and paste it once to install media tools and run Spool in the foreground.")
                    .font(p.body())
                    .color(p.muted())
                    .wrap(),
            )
            .child(
                text("Manual mode expects the ARM64 spool binary on Termux PATH (or /sdcard/Download/spool with termux-setup-storage), whereas GitHub / F-Droid Termux installs it automatically.")
                    .font(p.caption())
                    .color(p.muted())
                    .wrap(),
            )
            .child(
                Button::new("Copy Setup Command")
                    .variant(ButtonVariant::Contrast)
                    .icon(&icons::COPY)
                    .on_press(|s: &mut AppState, tx: &mut Tx| {
                        tx.copy(TERMUX_SETUP_COMMAND.to_owned());
                        s.error = None;
                        s.notice = Some(
                            "Setup command copied. Open Termux, paste, and press Enter.".to_owned(),
                        );
                    })
                    .build(p.k)
                    .w_full()
                    .h(METRICS.touch_h)
                    .key("onboarding-copy-manual-setup"),
            )
            .child(
                row()
                    .w_full()
                    .flex_wrap()
                    .gap(METRICS.gap_sm)
                    .child(
                        Button::new("Open Termux")
                            .variant(ButtonVariant::Neutral)
                            .on_press(|s: &mut AppState, tx: &mut Tx| {
                                drop(tx.open_url(TERMUX_OPEN_ACTION_URL));
                                s.notice = Some("Opening Termux...".to_owned());
                            })
                            .build(p.k)
                            .grow(1.0)
                            .h(METRICS.touch_h)
                            .key("onboarding-open-termux-manual"),
                    )
                    .child(
                        Button::new("Check Connection")
                            .variant(ButtonVariant::Neutral)
                            .on_press(|s: &mut AppState, tx: &mut Tx| {
                                drop(tx.open_url(TERMUX_PROBE_ACTION_URL));
                                s.notice = Some("Checking local sandbox...".to_owned());
                            })
                            .build(p.k)
                            .grow(1.0)
                            .h(METRICS.touch_h)
                            .key("onboarding-check-manual"),
                    ),
            )
            .child(
                Button::new("Use automatic GitHub / F-Droid mode")
                    .variant(ButtonVariant::Neutral)
                    .on_press(AppState::disable_manual_termux_mode)
                    .build(p.k)
                    .w_full()
                    .key("onboarding-use-automatic"),
            );
    }

    let bootstrap = &host.bootstrap;
    let mut steps_col = col().w_full().gap(METRICS.gap_xs);
    for &step in BOOTSTRAP_STEPS {
        steps_col = steps_col.child(bootstrap_step_row(step, bootstrap.step_state(step), p));
    }
    card = card.child(steps_col);

    if let Some(err) = bootstrap
        .last_error
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        let danger = p.danger_colors();
        card = card.child(
            col()
                .key("onboarding-bootstrap-error")
                .w_full()
                .padding(METRICS.pad_sm)
                .radius(METRICS.radius_sm)
                .fill(danger.bg)
                .child(text(err).font(p.caption()).color(danger.fg).wrap()),
        );
    }

    let primary_label = if bootstrap.running {
        "Installing...".to_owned()
    } else if let Some(failed) = bootstrap.failed_step_label() {
        format!("Retry {failed}")
    } else {
        "Install Local Sandbox".to_owned()
    };

    card = card.child(
        Button::new(primary_label)
            .variant(ButtonVariant::Contrast)
            .disabled(bootstrap.running)
            .on_press(|s: &mut AppState, tx: &mut Tx| {
                drop(tx.open_url(TERMUX_BOOTSTRAP_ACTION_URL));
                s.error = None;
                s.notice = Some("Starting local sandbox install...".to_owned());
            })
            .build(p.k)
            .w_full()
            .h(METRICS.touch_h)
            .key("onboarding-bootstrap-button"),
    );

    if !bootstrap.running {
        card = card.child(
            Button::new("Check Again")
                .variant(ButtonVariant::Neutral)
                .on_press(|s: &mut AppState, tx: &mut Tx| {
                    drop(tx.open_url(TERMUX_PROBE_ACTION_URL));
                    s.notice = Some("Checking local sandbox...".to_owned());
                })
                .build(p.k)
                .w_full()
                .h(METRICS.touch_h)
                .key("onboarding-check-sandbox"),
        );
    }

    card
}

fn bootstrap_step_row(step: BootstrapStepDef, step_state: BootstrapStepState, p: Paint) -> El {
    let (indicator, fg, status_text) = match step_state {
        BootstrapStepState::Done => {
            let success = p.success_colors();
            (
                icon(&icons::CHECK, METRICS.icon_sm).color(success.fg),
                p.text(),
                "Done",
            )
        }
        BootstrapStepState::Running => {
            let info = p.info_colors();
            (
                el().size(METRICS.dot_size, METRICS.dot_size)
                    .radius(METRICS.radius_pill)
                    .fill(info.icon),
                p.text(),
                "Running",
            )
        }
        BootstrapStepState::Failed => {
            let danger = p.danger_colors();
            (
                el().size(METRICS.dot_size, METRICS.dot_size)
                    .radius(METRICS.radius_pill)
                    .fill(danger.icon),
                danger.fg,
                "Failed",
            )
        }
        BootstrapStepState::Pending => (
            el().size(METRICS.dot_size, METRICS.dot_size)
                .radius(METRICS.radius_pill)
                .fill(p.border()),
            p.muted(),
            "",
        ),
    };

    let mut line = row()
        .key(format!("bootstrap-step-{}", step.key))
        .w_full()
        .py(METRICS.pad_xs)
        .items_center()
        .gap(METRICS.gap_sm)
        .child(
            row()
                .w(METRICS.icon_md)
                .items_center()
                .justify_center()
                .child(indicator),
        )
        .child(
            text(step.label)
                .font(p.body())
                .color(fg)
                .grow(1.0)
                .min_w(0.0),
        );

    if !status_text.is_empty() {
        line = line.child(text(status_text).font(p.caption()).color(fg));
    }

    line
}
