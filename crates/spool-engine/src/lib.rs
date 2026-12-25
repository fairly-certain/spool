//! Subprocess supervision boundary and external tool health checks for Spool.

use spool_protocol::{ToolKind, ToolStatus};
use thiserror::Error;

/// Engine errors returned by `spool-engine`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EngineError {
    #[error("invalid media URL: {0}")]
    InvalidUrl(#[from] spool_core::CoreError),
    #[error("tool '{tool:?}' is unavailable: {detail}")]
    ToolUnavailable { tool: ToolKind, detail: String },
    #[error("not yet implemented in Phase 0: {0}")]
    NotImplemented(&'static str),
}

/// Snapshot produced by [`ToolDoctor`] across supervised binaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolProbeReport {
    pub tools: Vec<ToolStatus>,
}

impl ToolProbeReport {
    /// Returns `true` when every reported tool is available and healthy.
    #[must_use]
    pub fn all_available(&self) -> bool {
        !self.tools.is_empty() && self.tools.iter().all(|status| status.available)
    }

    /// Returns the tools that are missing or failed verification.
    #[must_use]
    pub fn failing(&self) -> Vec<&ToolStatus> {
        self.tools
            .iter()
            .filter(|status| !status.available)
            .collect()
    }
}

/// Boundary coordinator for locating and verifying `yt-dlp`, `deno`/`node`, `ffmpeg`, and `ffprobe`.
#[derive(Debug, Default)]
pub struct ToolDoctor {
    tools: Vec<ToolKind>,
}

impl ToolDoctor {
    /// Creates a doctor checking the standard Spool external toolchain.
    #[must_use]
    pub fn standard() -> Self {
        Self {
            tools: vec![
                ToolKind::YtDlp,
                ToolKind::Deno,
                ToolKind::Node,
                ToolKind::Ffmpeg,
                ToolKind::Ffprobe,
            ],
        }
    }

    /// Creates a doctor checking an explicit set of tools.
    #[must_use]
    pub fn with_tools(tools: Vec<ToolKind>) -> Self {
        Self { tools }
    }

    /// Returns the ordered list of tools managed by this doctor.
    #[must_use]
    pub fn tools(&self) -> &[ToolKind] {
        &self.tools
    }

    /// Builds a placeholder report without invoking subprocesses (Phase 0 boundary).
    #[must_use]
    pub fn unprobed_report(&self) -> ToolProbeReport {
        ToolProbeReport {
            tools: self
                .tools
                .iter()
                .map(|&tool| ToolStatus {
                    tool,
                    available: false,
                    version: None,
                    path: None,
                    error: Some("probe not yet implemented".to_owned()),
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_detects_missing_tools() {
        let report = ToolProbeReport {
            tools: vec![
                ToolStatus {
                    tool: ToolKind::YtDlp,
                    available: true,
                    version: Some("2026.12.22".to_owned()),
                    path: Some("/usr/local/bin/yt-dlp".to_owned()),
                    error: None,
                },
                ToolStatus {
                    tool: ToolKind::Ffmpeg,
                    available: false,
                    version: None,
                    path: None,
                    error: Some("dylib load failed".to_owned()),
                },
            ],
        };

        assert!(!report.all_available());
        assert_eq!(report.failing().len(), 1);
        assert_eq!(report.failing()[0].tool, ToolKind::Ffmpeg);
    }

    #[test]
    fn standard_doctor_lists_expected_toolchain() {
        let doctor = ToolDoctor::standard();
        assert_eq!(doctor.tools().len(), 5);
        assert!(!doctor.unprobed_report().all_available());
    }
}
