//! Deterministic headless fixture scenes for snapshot rendering and UI unit tests.
//!
//! Fixture constructors perform zero disk, network, or thread I/O.

use std::collections::HashMap;
use std::sync::Arc;

use rune::{Image, ImageCache};
use spool_protocol::{
    BrowserCookies, Chapter, ClipId, ClipRecord, EventKind, HookId, HookRecord, JobId, JobRecord,
    JobState, MediaId, MediaRecord, MediaSummaryMeta, OutputFormat, Preset, ProgressEvent,
    SpoolEvent, ToolKind, ToolStatus, TranscriptRecord, TranscriptSegment, VideoQuality,
};

use crate::state::{AppState, MediaDetails, Section};

fn synthetic_thumb(
    cache: &ImageCache,
    top_left: [f32; 3],
    bottom_right: [f32; 3],
    accent: [f32; 3],
) -> Image {
    let (w, h) = (192u32, 108u32);
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let fy = y as f32 / h as f32;
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let t = (fx * 0.65 + fy * 0.35).clamp(0.0, 1.0);
            let mut r = top_left[0] * (1.0 - t) + bottom_right[0] * t;
            let mut g = top_left[1] * (1.0 - t) + bottom_right[1] * t;
            let mut b = top_left[2] * (1.0 - t) + bottom_right[2] * t;

            // Subtle cinema bar / horizon motif so thumbnails look crisp and distinct.
            let dx = fx - 0.5;
            let dy = fy - 0.5;
            let ring = (dx * dx * 2.2 + dy * dy * 4.0).sqrt();
            if (0.28..0.33).contains(&ring) {
                r = r * 0.35 + accent[0] * 0.65;
                g = g * 0.35 + accent[1] * 0.65;
                b = b * 0.35 + accent[2] * 0.65;
            } else if fy > 0.78 && fx > 0.08 && fx < 0.52 {
                r = r * 0.45 + accent[0] * 0.55;
                g = g * 0.45 + accent[1] * 0.55;
                b = b * 0.45 + accent[2] * 0.55;
            }

            let idx = ((y * w + x) * 4) as usize;
            rgba[idx] = r.clamp(0.0, 255.0) as u8;
            rgba[idx + 1] = g.clamp(0.0, 255.0) as u8;
            rgba[idx + 2] = b.clamp(0.0, 255.0) as u8;
            rgba[idx + 3] = 255;
        }
    }
    cache.rgba(w, h, Arc::<[u8]>::from(rgba))
}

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
            tool: ToolKind::Bun,
            available: true,
            version: Some("1.4.3".to_owned()),
            path: Some("/Users/alice/.bun/bin/bun".to_owned()),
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

    let cache = ImageCache::new(Arc::new(|| {}));
    let thumb_downloading = "fixture://thumb/downloading.img";
    let thumb_completed = "fixture://thumb/completed.img";
    let mut thumbs = HashMap::new();
    thumbs.insert(
        thumb_downloading.to_owned(),
        synthetic_thumb(
            &cache,
            [28.0, 38.0, 62.0],
            [18.0, 20.0, 34.0],
            [232.0, 165.0, 64.0],
        ),
    );
    thumbs.insert(
        thumb_completed.to_owned(),
        synthetic_thumb(
            &cache,
            [34.0, 64.0, 58.0],
            [20.0, 32.0, 42.0],
            [122.0, 206.0, 164.0],
        ),
    );
    state.thumbnails = Arc::new(thumbs);

    state.jobs = vec![
        JobRecord {
            id: downloading_id,
            url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_owned(),
            preset: Preset::Video1080p,
            quality: Some(VideoQuality::Fhd1080p),
            output_format: Some(OutputFormat::Mp4),
            cookies: BrowserCookies::None,
            state: JobState::Downloading,
            source_agent: Some("claude".to_owned()),
            media_id: None,
            output_path: None,
            error: None,
            title: Some("Designing Local-First Media Pipelines in Rust".to_owned()),
            uploader: Some("Fairly Certain".to_owned()),
            duration_seconds: Some(845),
            thumbnail_path: Some(thumb_downloading.to_owned()),
            created_at_ms: 1_766_698_000_000,
            updated_at_ms: 1_766_698_042_000,
        },
        JobRecord {
            id: queued_id,
            url: "https://vimeo.com/76979871".to_owned(),
            preset: Preset::Audio,
            quality: Some(VideoQuality::AudioOnly),
            output_format: Some(OutputFormat::M4a),
            cookies: BrowserCookies::None,
            state: JobState::Queued,
            source_agent: None,
            media_id: None,
            output_path: None,
            error: None,
            title: Some("Field Recording: Atlantic Wind & Harbour Bells".to_owned()),
            uploader: Some("Audio Archive".to_owned()),
            duration_seconds: Some(412),
            thumbnail_path: None,
            created_at_ms: 1_766_698_030_000,
            updated_at_ms: 1_766_698_030_000,
        },
        JobRecord {
            id: completed_id,
            url: "https://www.youtube.com/watch?v=jNQXAC9IVRw".to_owned(),
            preset: Preset::Best,
            quality: Some(VideoQuality::Best),
            output_format: Some(OutputFormat::Mp4),
            cookies: BrowserCookies::None,
            state: JobState::Completed,
            source_agent: Some("claude".to_owned()),
            media_id: None,
            output_path: Some("/Users/alice/Movies/Spool/Me at the zoo.mp4".to_owned()),
            error: None,
            title: Some("Me at the zoo".to_owned()),
            uploader: Some("jawed".to_owned()),
            duration_seconds: Some(19),
            thumbnail_path: Some(thumb_completed.to_owned()),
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
            bytes_downloaded: 13_421_773,
            total_bytes: Some(21_076_378),
            speed_bytes_per_sec: Some(4_404_019),
            eta_seconds: Some(18),
            message: Some("1080p av01+opus".to_owned()),
        },
    );

    state.selected_job_id = Some(downloading_id);
    state.expanded_job_id = Some(downloading_id);
    state.inspector_open = false;
    state.rebuild_derived_caches();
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

    let cache = ImageCache::new(Arc::new(|| {}));
    let thumb_1 = "fixture://thumb/media-1.img";
    let thumb_2 = "fixture://thumb/media-2.img";
    let thumb_3 = "fixture://thumb/media-3.img";
    let mut thumbs = HashMap::new();
    thumbs.insert(
        thumb_1.to_owned(),
        synthetic_thumb(
            &cache,
            [28.0, 52.0, 88.0],
            [18.0, 26.0, 44.0],
            [238.0, 174.0, 68.0],
        ),
    );
    thumbs.insert(
        thumb_2.to_owned(),
        synthetic_thumb(
            &cache,
            [56.0, 44.0, 32.0],
            [26.0, 22.0, 28.0],
            [116.0, 198.0, 184.0],
        ),
    );
    thumbs.insert(
        thumb_3.to_owned(),
        synthetic_thumb(
            &cache,
            [42.0, 36.0, 68.0],
            [22.0, 42.0, 56.0],
            [220.0, 148.0, 112.0],
        ),
    );
    state.thumbnails = Arc::new(thumbs);

    state.media = vec![
        MediaRecord {
            id: first_id,
            url: "https://www.youtube.com/watch?v=spool-demo-1".to_owned(),
            external_id: Some("spool-demo-1".to_owned()),
            title: "Building Local-First Desktop Tools in Rust".to_owned(),
            uploader: Some("Fairly Certain".to_owned()),
            duration_seconds: Some(1_245),
            file_path: "/Users/alice/Movies/Spool/local-first-rust.mp4".to_owned(),
            codec: Some("av01".to_owned()),
            size_bytes: 184_549_376,
            thumbnail_path: Some(thumb_1.to_owned()),
            chapters: vec![
                Chapter {
                    title: "Architecture & Crate DAG".to_owned(),
                    start_seconds: 0,
                    end_seconds: Some(320),
                },
                Chapter {
                    title: "SQLite WAL & Event Log".to_owned(),
                    start_seconds: 320,
                    end_seconds: Some(780),
                },
                Chapter {
                    title: "Native Rune UI".to_owned(),
                    start_seconds: 780,
                    end_seconds: Some(1_245),
                },
            ],
            created_at_ms: 1_766_690_000_000,
        },
        MediaRecord {
            id: second_id,
            url: "https://www.youtube.com/watch?v=spool-demo-2".to_owned(),
            external_id: Some("spool-demo-2".to_owned()),
            title: "SQLite WAL and FTS5 for Agent Transcripts".to_owned(),
            uploader: Some("Systems Notes".to_owned()),
            duration_seconds: Some(980),
            file_path: "/Users/alice/Movies/Spool/sqlite-fts5.mp4".to_owned(),
            codec: Some("h264".to_owned()),
            size_bytes: 112_197_632,
            thumbnail_path: Some(thumb_2.to_owned()),
            chapters: Vec::new(),
            created_at_ms: 1_766_680_000_000,
        },
        MediaRecord {
            id: third_id,
            url: "https://www.youtube.com/watch?v=spool-demo-3".to_owned(),
            external_id: Some("spool-demo-3".to_owned()),
            title: "Zero-Allocation Layout in Native GPU UIs".to_owned(),
            uploader: Some("Rune Graphics".to_owned()),
            duration_seconds: Some(642),
            file_path: "/Users/alice/Movies/Spool/rune-layout.mp4".to_owned(),
            codec: Some("vp9".to_owned()),
            size_bytes: 79_691_776,
            thumbnail_path: Some(thumb_3.to_owned()),
            chapters: Vec::new(),
            created_at_ms: 1_766_670_000_000,
        },
    ];

    let first_transcript = TranscriptRecord {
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
    };

    let second_transcript = TranscriptRecord {
        media_id: second_id,
        language: "en".to_owned(),
        plain_text: "Enable WAL mode and busy timeouts before sharing a database across CLI and desktop processes.".to_owned(),
        segments: vec![TranscriptSegment {
            start_ms: 5_000,
            end_ms: 21_000,
            text: "Enable WAL mode and busy timeouts before sharing a database across CLI and desktop processes.".to_owned(),
        }],
        created_at_ms: 1_766_680_050_000,
    };

    let first_clips = vec![
        ClipRecord {
            id: ClipId::new(),
            media_id: first_id,
            start_seconds: 12,
            end_seconds: 46,
            file_path: "/Users/alice/Movies/Spool/clips/sqlite-overview.mp4".to_owned(),
            created_at_ms: 1_766_691_000_000,
        },
        ClipRecord {
            id: ClipId::new(),
            media_id: first_id,
            start_seconds: 46,
            end_seconds: 68,
            file_path: "/Users/alice/Movies/Spool/clips/bounded-subprocesses.mp4".to_owned(),
            created_at_ms: 1_766_691_100_000,
        },
    ];

    state.media_meta.insert(
        first_id,
        MediaSummaryMeta {
            media_id: first_id,
            has_transcript: true,
            clip_count: first_clips.len(),
            transcript_updated_at_ms: Some(1_766_690_050_000),
        },
    );
    state.media_meta.insert(
        second_id,
        MediaSummaryMeta {
            media_id: second_id,
            has_transcript: true,
            clip_count: 0,
            transcript_updated_at_ms: Some(1_766_680_050_000),
        },
    );
    state.media_meta.insert(
        third_id,
        MediaSummaryMeta {
            media_id: third_id,
            has_transcript: false,
            clip_count: 0,
            transcript_updated_at_ms: None,
        },
    );

    state.media_details.insert(
        first_id,
        MediaDetails::from_parts(Some(first_transcript), first_clips),
    );
    state.media_details.insert(
        second_id,
        MediaDetails::from_parts(Some(second_transcript), Vec::new()),
    );

    state.selected_media_id = Some(first_id);
    state.inspector_open = true;
    state.rebuild_derived_caches();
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
            path: Some("/Users/alice/.bun/bin/bun".to_owned()),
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
    state.rebuild_derived_caches();
    state
}

/// Events & Automations scene: configured hooks, manual trigger form, and recent durable events.
#[must_use]
pub(crate) fn scene_events_hooks() -> AppState {
    let mut state = AppState::default();
    state.section = Section::Events;
    state.tools = healthy_tools();
    let now_ms = 1_766_698_200_000;
    state.snapshot_now_ms = Some(now_ms);
    let media_id = MediaId::new();
    let job_id = JobId::new();

    state.hooks = vec![
        HookRecord {
            id: HookId::new(),
            name: "Auto-transcribe with Hex".to_owned(),
            event_kind: EventKind::TranscriptMissing,
            command: "spool transcript {media_id} --from-audio --transcriber hex".to_owned(),
            enabled: true,
            last_run_at_ms: Some(now_ms - 120_000),
            last_status: Some("ok".to_owned()),
            last_error: None,
            created_at_ms: now_ms - 86_400_000,
        },
        HookRecord {
            id: HookId::new(),
            name: "Summarise new transcripts".to_owned(),
            event_kind: EventKind::TranscriptSaved,
            command: "/Users/alice/.local/bin/summarise-video {media_id} {file_path}".to_owned(),
            enabled: true,
            last_run_at_ms: Some(now_ms - 45_000),
            last_status: Some("ok".to_owned()),
            last_error: None,
            created_at_ms: now_ms - 43_200_000,
        },
        HookRecord {
            id: HookId::new(),
            name: "Disabled webhook".to_owned(),
            event_kind: EventKind::Trigger,
            command: "curl -sS -X POST https://example.com/hook -d {event_json}".to_owned(),
            enabled: false,
            last_run_at_ms: Some(now_ms - 3_600_000),
            last_status: Some("exit 7".to_owned()),
            last_error: Some("Failed to connect to host".to_owned()),
            created_at_ms: now_ms - 172_800_000,
        },
    ];

    state.recent_events = vec![
        SpoolEvent {
            seq: 42,
            event_id: "evt-fixture-42".to_owned(),
            at_ms: now_ms - 15_000,
            kind: EventKind::TranscriptSaved,
            job_id: None,
            media_id: Some(media_id),
            clip_id: None,
            source: Some("hex".to_owned()),
            actor_name: None,
            detail: Some("Saved 184 segments from local Parakeet transcription".to_owned()),
        },
        SpoolEvent {
            seq: 41,
            event_id: "evt-fixture-41".to_owned(),
            at_ms: now_ms - 48_000,
            kind: EventKind::TranscriptMissing,
            job_id: Some(job_id),
            media_id: Some(media_id),
            clip_id: None,
            source: Some("yt-dlp".to_owned()),
            actor_name: None,
            detail: Some("HTTP 429 fetching captions; queued local fallback".to_owned()),
        },
        SpoolEvent {
            seq: 40,
            event_id: "evt-fixture-40".to_owned(),
            at_ms: now_ms - 52_000,
            kind: EventKind::MediaAdded,
            job_id: Some(job_id),
            media_id: Some(media_id),
            clip_id: None,
            source: Some("you".to_owned()),
            actor_name: None,
            detail: Some("Designing Local-First Media Pipelines in Rust".to_owned()),
        },
        SpoolEvent {
            seq: 39,
            event_id: "evt-fixture-39".to_owned(),
            at_ms: now_ms - 180_000,
            kind: EventKind::Trigger,
            job_id: None,
            media_id: None,
            clip_id: None,
            source: Some("ui".to_owned()),
            actor_name: None,
            detail: Some("digest:evening".to_owned()),
        },
    ];

    state.rebuild_derived_caches();
    state
}
