//! Android host bridge reading `filesDir/host_status.json` and deriving onboarding stages.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::config::{DEFAULT_ENDPOINT, SandboxConfig};
use crate::state::ConnectionState;

/// JSON snapshot written by `SpoolActivity` under `filesDir`.
#[cfg(target_os = "android")]
pub(crate) const HOST_STATUS_FILE_NAME: &str = "host_status.json";

/// Status of Termux's `allow-external-apps=true` setting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExternalAppsStatus {
    #[default]
    Unknown,
    Probing,
    Enabled,
    Blocked,
    Timeout,
}

/// Probe result for a single Termux CLI dependency.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ToolProbeState {
    #[default]
    Unknown,
    Ok,
    Missing,
    Broken,
}

/// Snapshot of Termux tool availability reported by the Android host bridge.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ToolProbeSummary {
    pub(crate) spool: ToolProbeState,
    pub(crate) python: ToolProbeState,
    pub(crate) ffmpeg: ToolProbeState,
    pub(crate) deno: ToolProbeState,
    pub(crate) yt_dlp: ToolProbeState,
    pub(crate) spool_version: Option<String>,
}

/// Live state of the resumable 6-step local sandbox bootstrap runner.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct BootstrapStatus {
    pub(crate) running: bool,
    pub(crate) current_step: String,
    pub(crate) completed_steps: Vec<String>,
    pub(crate) failed_step: Option<String>,
    pub(crate) last_error: Option<String>,
}

/// Result of the most recent device media-save request dispatched via `SpoolActivity`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct MediaSaveStatus {
    pub(crate) seq: u64,
    pub(crate) file_name: Option<String>,
    pub(crate) ok: bool,
    pub(crate) destination: Option<String>,
    pub(crate) error: Option<String>,
}

/// Notification action tapped by the user and forwarded by `SpoolActivity`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct PendingNotificationAction {
    pub(crate) seq: u64,
    pub(crate) kind: String,
    pub(crate) profile_id: Option<String>,
    pub(crate) job_id: Option<String>,
    pub(crate) media_id: Option<String>,
}

/// Host environment snapshot written by `SpoolActivity` to `filesDir/host_status.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct HostStatus {
    pub(crate) updated_at_ms: u64,
    pub(crate) termux_installed: bool,
    pub(crate) termux_has_run_command: bool,
    pub(crate) termux_version_name: Option<String>,
    pub(crate) termux_permission_granted: bool,
    pub(crate) termux_permission_denied: bool,
    pub(crate) termux_battery_unrestricted: bool,
    pub(crate) local_port_listening: bool,
    pub(crate) external_apps_status: ExternalAppsStatus,
    pub(crate) probe_tools: ToolProbeSummary,
    pub(crate) bundled_spool_cli_available: bool,
    pub(crate) bundled_spool_cli_sha256: Option<String>,
    pub(crate) bootstrap: BootstrapStatus,
    pub(crate) clipboard_url: Option<String>,
    pub(crate) clipboard_seq: u64,
    pub(crate) last_media_save: MediaSaveStatus,
    pub(crate) notifications_granted: bool,
    pub(crate) app_in_background: bool,
    pub(crate) last_action_seq: u64,
    pub(crate) pending_actions: Vec<PendingNotificationAction>,
    pub(crate) pending_action: PendingNotificationAction,
}

/// Active stage of the gated local-sandbox onboarding wizard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnboardingStage {
    InstallTermux,
    BatteryUnrestricted,
    GrantPermission,
    UnlockTermux,
    InstallSandbox,
    Complete,
}

/// Metadata for one of the 6 resumable bootstrap sub-steps.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BootstrapStepDef {
    pub(crate) key: &'static str,
    pub(crate) label: &'static str,
    aliases: &'static [&'static str],
}

/// Ordered list of the 6 resumable Termux bootstrap steps.
pub(crate) const BOOTSTRAP_STEPS: &[BootstrapStepDef] = &[
    BootstrapStepDef {
        key: "preflight",
        label: "Preflight",
        aliases: &["preflight"],
    },
    BootstrapStepDef {
        key: "upgrade_termux",
        label: "Upgrade Termux",
        aliases: &["upgrade", "upgrade_termux", "upgrade termux"],
    },
    BootstrapStepDef {
        key: "media_tools",
        label: "Media tools",
        aliases: &["media_tools", "media-tools", "media tools"],
    },
    BootstrapStepDef {
        key: "yt_dlp_ejs",
        label: "yt-dlp + EJS",
        aliases: &[
            "yt_dlp",
            "yt_dlp_ejs",
            "yt-dlp",
            "yt-dlp-ejs",
            "yt-dlp + ejs",
        ],
    },
    BootstrapStepDef {
        key: "spool_engine",
        label: "Spool engine",
        aliases: &[
            "spool_binary",
            "spool_engine",
            "spool-engine",
            "spool engine",
            "spool",
        ],
    },
    BootstrapStepDef {
        key: "start_sandbox",
        label: "Start sandbox",
        aliases: &[
            "start_server",
            "start_sandbox",
            "start-sandbox",
            "start sandbox",
            "start",
        ],
    },
];

/// Display state of a single bootstrap sub-step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BootstrapStepState {
    Pending,
    Running,
    Done,
    Failed,
}

impl BootstrapStepDef {
    fn matches(self, raw: &str) -> bool {
        let lower = raw.trim().to_ascii_lowercase();
        self.aliases.contains(&lower.as_str())
    }
}

impl BootstrapStatus {
    /// Returns the display state for one of the ordered bootstrap steps.
    #[must_use]
    pub(crate) fn step_state(&self, step: BootstrapStepDef) -> BootstrapStepState {
        if self.completed_steps.iter().any(|done| step.matches(done)) {
            return BootstrapStepState::Done;
        }
        if self
            .failed_step
            .as_deref()
            .is_some_and(|failed| step.matches(failed))
        {
            return BootstrapStepState::Failed;
        }
        if self.running && step.matches(&self.current_step) {
            return BootstrapStepState::Running;
        }
        BootstrapStepState::Pending
    }

    /// Returns the human label for `failed_step`, if one is recorded.
    #[must_use]
    pub(crate) fn failed_step_label(&self) -> Option<&str> {
        let failed = self.failed_step.as_deref()?.trim();
        if failed.is_empty() {
            return None;
        }
        BOOTSTRAP_STEPS
            .iter()
            .find(|step| step.matches(failed))
            .map_or(Some(failed), |step| Some(step.label))
    }
}

/// Derives the current onboarding stage from host status, config, and connection state.
#[must_use]
pub(crate) fn derive_onboarding_stage(
    host: &HostStatus,
    config: &SandboxConfig,
    connection: &ConnectionState,
    battery_skipped: bool,
) -> OnboardingStage {
    if config.endpoint_url != DEFAULT_ENDPOINT
        || config.local_setup_completed
        || matches!(
            connection,
            ConnectionState::Connected {
                tools_ready: true,
                ..
            }
        )
    {
        return OnboardingStage::Complete;
    }
    derive_active_termux_stage(host, config, battery_skipped)
}

/// Derives the first incomplete Termux setup stage even when setup was previously completed.
#[must_use]
pub(crate) fn derive_active_termux_stage(
    host: &HostStatus,
    config: &SandboxConfig,
    battery_skipped: bool,
) -> OnboardingStage {
    if !host.termux_installed || (!host.termux_has_run_command && !config.manual_termux_mode) {
        return OnboardingStage::InstallTermux;
    }
    if !host.termux_battery_unrestricted && !battery_skipped {
        return OnboardingStage::BatteryUnrestricted;
    }
    if !config.manual_termux_mode && host.termux_has_run_command && !host.termux_permission_granted
    {
        return OnboardingStage::GrantPermission;
    }
    if !config.manual_termux_mode && host.external_apps_status != ExternalAppsStatus::Enabled {
        return OnboardingStage::UnlockTermux;
    }
    OnboardingStage::InstallSandbox
}

/// Returns `filesDir/host_status.json` on Android, or `None` on non-Android hosts.
#[cfg(target_os = "android")]
#[must_use]
pub(crate) fn default_host_status_path() -> Option<PathBuf> {
    rune::android::files_dir().map(|dir| dir.join(HOST_STATUS_FILE_NAME))
}

#[cfg(not(target_os = "android"))]
#[must_use]
pub(crate) const fn default_host_status_path() -> Option<PathBuf> {
    None
}

/// Reads and parses `host_status.json`, returning `None` if absent or malformed.
#[must_use]
pub(crate) fn load_host_status(path: &Path) -> Option<HostStatus> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Returns a lightweight change stamp `(mtime, len)` for polling `host_status.json`.
#[must_use]
pub(crate) fn host_status_stamp(path: &Path) -> Option<(Option<SystemTime>, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}
