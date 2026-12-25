//! Shared protocol types and state machine contracts for Spool.
//!
//! Leaf crate with zero OS, UI, SQLite, or async runtime dependencies.

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Strongly typed identifier for a download or processing job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JobId(pub Uuid);

impl JobId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for JobId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Strongly typed identifier for a saved media item in the local library.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MediaId(pub Uuid);

impl MediaId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for MediaId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for MediaId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Explicit lifecycle state for a Spool job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Probing,
    Downloading,
    PostProcessing,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl JobState {
    /// Returns `true` when transitioning from `self` to `next` is permitted.
    #[must_use]
    pub fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Queued,
                Self::Probing | Self::Paused | Self::Cancelled | Self::Failed
            ) | (
                Self::Probing,
                Self::Downloading | Self::Paused | Self::Completed | Self::Failed | Self::Cancelled
            ) | (
                Self::Downloading,
                Self::PostProcessing
                    | Self::Paused
                    | Self::Completed
                    | Self::Failed
                    | Self::Cancelled
            ) | (
                Self::PostProcessing,
                Self::Completed | Self::Failed | Self::Cancelled
            ) | (Self::Paused, Self::Queued | Self::Cancelled)
                | (Self::Failed | Self::Cancelled, Self::Queued)
        )
    }

    /// Returns `true` if the job will not perform more work without an explicit retry.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Built-in media download presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Preset {
    Best,
    Video1080p,
    Audio,
    SubsOnly,
    Clip,
}

/// External CLI tools supervised by `spool-engine`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolKind {
    YtDlp,
    Deno,
    Node,
    Ffmpeg,
    Ffprobe,
}

/// Health snapshot for a single supervised external tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolStatus {
    pub tool: ToolKind,
    pub available: bool,
    pub version: Option<String>,
    pub path: Option<String>,
    pub error: Option<String>,
}

/// Structured progress update emitted by the engine and shared across CLI, MCP, and UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub job_id: JobId,
    pub state: JobState,
    pub percent: Option<u8>,
    pub bytes_downloaded: u64,
    pub total_bytes: Option<u64>,
    pub speed_bytes_per_sec: Option<u64>,
    pub eta_seconds: Option<u64>,
    pub message: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_lifecycle_transitions_succeed() {
        assert!(JobState::Queued.can_transition_to(JobState::Probing));
        assert!(JobState::Probing.can_transition_to(JobState::Downloading));
        assert!(JobState::Downloading.can_transition_to(JobState::PostProcessing));
        assert!(JobState::PostProcessing.can_transition_to(JobState::Completed));
        assert!(JobState::Downloading.can_transition_to(JobState::Paused));
        assert!(JobState::Paused.can_transition_to(JobState::Queued));
        assert!(JobState::Failed.can_transition_to(JobState::Queued));
        assert!(JobState::Cancelled.can_transition_to(JobState::Queued));
    }

    #[test]
    fn invalid_lifecycle_transitions_fail() {
        assert!(!JobState::Queued.can_transition_to(JobState::Completed));
        assert!(!JobState::Queued.can_transition_to(JobState::Downloading));
        assert!(!JobState::Completed.can_transition_to(JobState::Queued));
        assert!(!JobState::Completed.can_transition_to(JobState::Failed));
        assert!(!JobState::PostProcessing.can_transition_to(JobState::Paused));
        assert!(!JobState::Paused.can_transition_to(JobState::Downloading));
    }

    #[test]
    fn progress_event_round_trips_json() {
        let event = ProgressEvent {
            job_id: JobId::new(),
            state: JobState::Downloading,
            percent: Some(42),
            bytes_downloaded: 1024,
            total_bytes: Some(2048),
            speed_bytes_per_sec: Some(512),
            eta_seconds: Some(2),
            message: Some("downloading stream".to_owned()),
        };

        let encoded = serde_json::to_string(&event);
        assert!(encoded.is_ok(), "encode failed: {encoded:?}");
        if let Ok(json) = encoded {
            let decoded: Result<ProgressEvent, _> = serde_json::from_str(&json);
            assert_eq!(decoded.ok(), Some(event));
        }
    }

    #[test]
    fn tool_status_round_trips_json() {
        let status = ToolStatus {
            tool: ToolKind::Ffmpeg,
            available: false,
            version: None,
            path: Some("/opt/homebrew/bin/ffmpeg".to_owned()),
            error: Some("missing libx265.217.dylib".to_owned()),
        };

        let encoded = serde_json::to_string(&status);
        assert!(encoded.is_ok(), "encode failed: {encoded:?}");
        if let Ok(json) = encoded {
            let decoded: Result<ToolStatus, _> = serde_json::from_str(&json);
            assert_eq!(decoded.ok(), Some(status));
        }
    }
}
