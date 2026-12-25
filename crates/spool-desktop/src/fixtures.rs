//! Deterministic headless fixture scenes for snapshot rendering and UI unit tests.
//!
//! Fixture constructors perform zero disk, network, or thread I/O.

use spool_protocol::{
    ClipId, ClipRecord, JobId, JobRecord, JobState, MediaId, MediaRecord, Preset, ProgressEvent,
    ToolKind, ToolStatus, TranscriptRecord, TranscriptSegment,
};

use crate::state::{AppState, Section};

fn healthy_tools() -> Vec<ToolStatus> {
    vec![
        ToolStatus {
            tool: ToolKind::YtDlp,
            available: true,
            version: Some("2026.12.22.232701".to_owned()),
            path: Some("/opt/homebrew/bin/yt-dlp".to_owned()),
            error: None,
        },
        ToolStatus {
            tool: ToolKind::Deno,
            available: true,
            version: Some("2.2.4".to_owned()),
            path: Some("/opt/homebrew/bin/deno".to_owned()),
            error: None,
        },
        ToolStatus {
            tool: ToolKind::Bun,
            available: true,
            version: Some("1.4.3".to_owned()),
            path: Some("/Users/micheal/.bun/bin/bun".to_owned()),
            error: None,
        },
        ToolStatus {
            tool: ToolKind::Ffmpeg,
            available: true,
            version: Some("9.1".to_owned()),
            path: Some("/opt/homebrew/bin/ffmpeg".to_owned()),
            error: None,
        },
        ToolStatus {
            tool: ToolKind::Ffprobe,
            available: true,
            version: Some("9.1".to_owned()),
            path: Some("/opt/homebrew/bin/ffprobe".to_owned()),
            error: None,
        },
    ]
}

/// Queue scene: 1 downloading job at 64% (4.2 MB/s, ETA 18s, `agent:claude`),
/// 1 queued job (`you`), and 1 completed job.
#[must_use]
pub(crate) fn scene_queue_active() -> AppState {
    let mut state = AppState::default();
    state.section = Section::QueueActive;
    state.tools = healthy_tools();

    let downloading_id = JobId::new();
    let queued_id = JobId::new();
    let completed_id = JobId::new();

    state.jobs = vec![
        JobRecord {
            id: downloading_id,
            url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_owned(),
            preset: Preset::Video1080p,
            state: JobState::Downloading,
            source_agent: Some("claude".to_owned()),
            media_id: None,
            output_path: None,
            error: None,
            created_at_ms: 1_766_698_000_000,
            updated_at_ms: 1_766_698_042_000,
        },
        JobRecord {
            id: queued_id,
            url: "https://vimeo.com/76979871".to_owned(),
            preset: Preset::Audio,
            state: JobState::Queued,
            source_agent: None,
            media_id: None,
            output_path: None,
            error: None,
            created_at_ms: 1_766_698_030_000,
            updated_at_ms: 1_766_698_030_000,
        },
        JobRecord {
            id: completed_id,
            url: "https://www.youtube.com/watch?v=jNQXAC9IVRw".to_owned(),
            preset: Preset::Best,
            state: JobState::Completed,
            source_agent: Some("claude".to_owned()),
            media_id: None,
            output_path: Some("/Users/micheal/Movies/Spool/Me at the zoo.mp4".to_owned()),
            error: None,
            created_at_ms: 1_766_697_500_000,
            updated_at_ms: 1_766_697_540_000,
        },
    ];

    state.progress.insert(
        downloading_id,
        ProgressEvent {
            job_id: downloading_id,
            state: JobState::Downloading,
            percent: Some(64),
            bytes_downloaded: 75_497_472,
            total_bytes: Some(117_964_800),
            speed_bytes_per_sec: Some(4_404_019),
            eta_seconds: Some(18),
            message: Some("1080p av01+opus".to_owned()),
        },
    );

    state.selected_job_id = Some(downloading_id);
    state
}

/// Library scene: 3 saved media items with searchable cleaned transcript segments and 2 clips.
#[must_use]
pub(crate) fn scene_library_transcript() -> AppState {
    let mut state = AppState::default();
    state.section = Section::LibraryAll;
    state.tools = healthy_tools();

    let first_id = MediaId::new();
    let second_id = MediaId::new();
    let third_id = MediaId::new();

    state.media = vec![
        MediaRecord {
            id: first_id,
            url: "https://www.youtube.com/watch?v=spool-demo-1".to_owned(),
            title: "Building Local-First Desktop Tools in Rust".to_owned(),
            uploader: Some("Fairly Certain".to_owned()),
            duration_seconds: Some(1_245),
            file_path: "/Users/micheal/Movies/Spool/local-first-rust.mp4".to_owned(),
            codec: Some("av01".to_owned()),
            size_bytes: 184_549_376,
            created_at_ms: 1_766_690_000_000,
        },
        MediaRecord {
            id: second_id,
            url: "https://www.youtube.com/watch?v=spool-demo-2".to_owned(),
            title: "SQLite WAL and FTS5 for Agent Transcripts".to_owned(),
            uploader: Some("Systems Notes".to_owned()),
            duration_seconds: Some(980),
            file_path: "/Users/micheal/Movies/Spool/sqlite-fts5.mp4".to_owned(),
            codec: Some("h264".to_owned()),
            size_bytes: 112_197_632,
            created_at_ms: 1_766_680_000_000,
        },
        MediaRecord {
            id: third_id,
            url: "https://www.youtube.com/watch?v=spool-demo-3".to_owned(),
            title: "Zero-Allocation Layout in Native GPU UIs".to_owned(),
            uploader: Some("Rune Graphics".to_owned()),
            duration_seconds: Some(642),
            file_path: "/Users/micheal/Movies/Spool/rune-layout.mp4".to_owned(),
            codec: Some("vp9".to_owned()),
            size_bytes: 79_691_776,
            created_at_ms: 1_766_670_000_000,
        },
    ];

    state.transcripts.insert(
        first_id,
        TranscriptRecord {
            media_id: first_id,
            language: "en".to_owned(),
            plain_text: "Spool keeps downloads, cleaned transcripts, and clips in one SQLite database. Every command works identically from the CLI, MCP server, and native desktop app. Because ffmpeg and yt-dlp run inside bounded subprocesses, failures surface cleanly with stderr.".to_owned(),
            segments: vec![
                TranscriptSegment {
                    start_ms: 12_000,
                    end_ms: 28_000,
                    text: "Spool keeps downloads, cleaned transcripts, and clips in one SQLite database.".to_owned(),
                },
                TranscriptSegment {
                    start_ms: 28_000,
                    end_ms: 46_000,
                    text: "Every command works identically from the CLI, MCP server, and native desktop app.".to_owned(),
                },
                TranscriptSegment {
                    start_ms: 46_000,
                    end_ms: 68_000,
                    text: "Because ffmpeg and yt-dlp run inside bounded subprocesses, failures surface cleanly with stderr.".to_owned(),
                },
            ],
            created_at_ms: 1_766_690_050_000,
        },
    );

    state.transcripts.insert(
        second_id,
        TranscriptRecord {
            media_id: second_id,
            language: "en".to_owned(),
            plain_text: "Enable WAL mode and busy timeouts before sharing a database across CLI and desktop processes.".to_owned(),
            segments: vec![TranscriptSegment {
                start_ms: 5_000,
                end_ms: 21_000,
                text: "Enable WAL mode and busy timeouts before sharing a database across CLI and desktop processes.".to_owned(),
            }],
            created_at_ms: 1_766_680_050_000,
        },
    );

    state.clips.insert(
        first_id,
        vec![
            ClipRecord {
                id: ClipId::new(),
                media_id: first_id,
                start_seconds: 12,
                end_seconds: 46,
                file_path: "/Users/micheal/Movies/Spool/clips/sqlite-overview.mp4".to_owned(),
                created_at_ms: 1_766_691_000_000,
            },
            ClipRecord {
                id: ClipId::new(),
                media_id: first_id,
                start_seconds: 46,
                end_seconds: 68,
                file_path: "/Users/micheal/Movies/Spool/clips/bounded-subprocesses.mp4".to_owned(),
                created_at_ms: 1_766_691_100_000,
            },
        ],
    );

    state.selected_media_id = Some(first_id);
    state
}

/// Doctor degraded scene: Tools view with `yt-dlp`, `bun`, and `ffprobe` healthy
/// and `ffmpeg` failing with `dyld: Library not loaded: libx265.217.dylib`.
#[must_use]
pub(crate) fn scene_doctor_degraded() -> AppState {
    let mut state = AppState::default();
    state.section = Section::Tools;
    state.tools = vec![
        ToolStatus {
            tool: ToolKind::YtDlp,
            available: true,
            version: Some("2026.12.22.232701".to_owned()),
            path: Some("/opt/homebrew/bin/yt-dlp".to_owned()),
            error: None,
        },
        ToolStatus {
            tool: ToolKind::Bun,
            available: true,
            version: Some("1.4.3".to_owned()),
            path: Some("/Users/micheal/.bun/bin/bun".to_owned()),
            error: None,
        },
        ToolStatus {
            tool: ToolKind::Ffmpeg,
            available: false,
            version: None,
            path: Some("/opt/homebrew/bin/ffmpeg".to_owned()),
            error: Some("dyld: Library not loaded: libx265.217.dylib".to_owned()),
        },
        ToolStatus {
            tool: ToolKind::Ffprobe,
            available: true,
            version: Some("9.1".to_owned()),
            path: Some("/opt/homebrew/bin/ffprobe".to_owned()),
            error: None,
        },
    ];
    state
}
