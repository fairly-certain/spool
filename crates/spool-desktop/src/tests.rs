//! Unit tests for `spool-desktop` fixture scenes, filtering, selection, and preset pairing.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use spool_protocol::{
    BrowserCookies, BrowserProfile, CookieAccessState, CookieHealthReport, CookiePolicy,
    CookieSource, EventKind, HookId, HookRecord, JobState, OutputFormat, Preset, ProgressEvent,
    SubscriptionId, SubscriptionRecord, ToolKind, TranscriptRecord, VideoQuality,
};

use crate::fixtures::{scene_doctor_degraded, scene_library_transcript, scene_queue_active};
use crate::state::{LocalTranscriber, MediaDetails, Section, TRANSCRIPT_SNIPPET_CHARS};
use crate::ui::{format_bytes, format_duration, format_relative_time};
use spool_desktop_backend::{
    BackendCommand, BackendEvent, BackendHandle, PersistedSettings, StoreSnapshot,
};

#[test]
fn queue_active_fixture_has_expected_counts_and_selection() {
    let mut state = scene_queue_active();
    assert_eq!(state.section, Section::QueueActive);
    assert_eq!(state.count_active_jobs(), 2);
    assert_eq!(state.count_completed_jobs(), 1);
    assert_eq!(state.count_failed_jobs(), 0);
    assert!(state.tools_all_healthy());

    let selected = state.selected_job();
    assert_eq!(selected.map(|j| j.state), Some(JobState::Downloading));
    assert_eq!(
        selected.and_then(|j| j.source_agent.as_deref()),
        Some("claude")
    );
    let progress = selected.and_then(|j| state.progress.get(&j.id));
    assert_eq!(progress.and_then(|p| p.percent), Some(64));

    assert_eq!(state.filtered_jobs().len(), 2);
    state.set_section(Section::QueueCompleted);
    assert_eq!(state.filtered_jobs().len(), 1);
    assert_eq!(
        state.selected_job().map(|j| j.state),
        Some(JobState::Completed)
    );

    state.set_section(Section::QueueFailed);
    assert!(state.filtered_jobs().is_empty());
    assert!(state.selected_job_id.is_none());
}

#[test]
fn library_transcript_fixture_filters_by_section_and_search() {
    let mut state = scene_library_transcript();
    assert_eq!(state.section, Section::LibraryAll);
    assert_eq!(state.filtered_media().len(), 3);

    let first_id = state.media[0].id;
    assert_eq!(state.selected_media_id, Some(first_id));
    assert_eq!(
        state.media_meta.get(&first_id).map(|m| m.clip_count),
        Some(2)
    );
    assert_eq!(
        state.media_details.get(&first_id).map(|d| d.clips.len()),
        Some(2)
    );
    assert_eq!(
        state
            .media_details
            .get(&first_id)
            .and_then(|d| d.transcript.as_ref())
            .map(|t| t.segments.len()),
        Some(3)
    );

    state.set_section(Section::LibraryTranscripts);
    assert_eq!(state.filtered_media().len(), 2);

    state.search_query = rune::TextEdit::new("bounded subprocesses");
    state.ensure_selection();
    let matches = state.filtered_media();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].id, first_id);
    assert_eq!(state.selected_media_id, Some(first_id));

    state.search_query = rune::TextEdit::new("no-such-phrase-xyz");
    state.ensure_selection();
    assert!(state.filtered_media().is_empty());
    assert!(state.selected_media_id.is_none());
}

#[test]
fn doctor_degraded_fixture_reports_ffmpeg_failure() {
    let state = scene_doctor_degraded();
    assert_eq!(state.section, Section::Tools);
    assert!(!state.tools_all_healthy());
    assert_eq!(state.tools.len(), 4);

    let ffmpeg = state.tools.iter().find(|t| t.tool == ToolKind::Ffmpeg);
    assert_eq!(ffmpeg.map(|t| t.available), Some(false));
    assert_eq!(
        ffmpeg.and_then(|t| t.error.as_deref()),
        Some("dyld: Library not loaded: libx265.217.dylib")
    );
}

#[test]
fn quality_selection_round_trips_and_pairs_audio_format() {
    let mut state = scene_queue_active();
    assert_eq!(state.selected_quality, VideoQuality::Best);
    assert_eq!(state.selected_format, OutputFormat::Mp4);
    assert_eq!(state.quality_index(), 0);

    state.set_quality_index(1);
    assert_eq!(state.selected_quality, VideoQuality::Uhd4k);
    assert_eq!(state.quality_index(), 1);
    assert_eq!(state.selected_preset, Preset::Best);

    state.set_quality_index(2);
    assert_eq!(state.selected_quality, VideoQuality::Fhd1080p);
    assert_eq!(state.quality_index(), 2);

    state.set_quality_index(3);
    assert_eq!(state.selected_quality, VideoQuality::Hd720p);
    assert_eq!(state.quality_index(), 3);

    state.set_quality_index(4);
    assert_eq!(state.selected_quality, VideoQuality::Sd480p);
    assert_eq!(state.quality_index(), 4);

    // Selecting Audio quality switches video format to M4A.
    state.set_quality_index(5);
    assert_eq!(state.selected_quality, VideoQuality::AudioOnly);
    assert_eq!(state.quality_index(), 5);
    assert_eq!(state.selected_format, OutputFormat::M4a);
    assert_eq!(state.selected_preset, Preset::Audio);

    // Selecting a video quality switches audio format back to MP4.
    state.set_quality_by_label("1080p");
    assert_eq!(state.selected_quality, VideoQuality::Fhd1080p);
    assert_eq!(state.selected_format, OutputFormat::Mp4);
    assert_eq!(state.selected_preset, Preset::Best);

    state.set_quality_index(99);
    assert_eq!(state.selected_quality, VideoQuality::Fhd1080p);
}

#[test]
fn format_selection_round_trips_all_formats_and_pairs_quality() {
    let mut state = scene_queue_active();
    assert_eq!(state.selected_format, OutputFormat::Mp4);
    assert_eq!(state.format_index(), 1);

    state.set_format_index(0);
    assert_eq!(state.selected_format, OutputFormat::Auto);
    assert_eq!(state.format_index(), 0);
    assert_eq!(state.selected_preset, Preset::Best);

    state.set_format_index(2);
    assert_eq!(state.selected_format, OutputFormat::Mkv);
    assert_eq!(state.format_index(), 2);

    state.set_format_index(3);
    assert_eq!(state.selected_format, OutputFormat::Webm);
    assert_eq!(state.format_index(), 3);

    state.set_format_index(4);
    assert_eq!(state.selected_format, OutputFormat::Mp3);
    assert_eq!(state.format_index(), 4);
    assert_eq!(state.selected_quality, VideoQuality::AudioOnly);
    assert_eq!(state.selected_preset, Preset::Audio);

    state.set_format_index(5);
    assert_eq!(state.selected_format, OutputFormat::M4a);
    assert_eq!(state.format_index(), 5);
    assert_eq!(state.selected_preset, Preset::Audio);

    state.set_format_index(6);
    assert_eq!(state.selected_format, OutputFormat::Wav);
    assert_eq!(state.format_index(), 6);
    assert_eq!(state.selected_preset, Preset::Audio);

    state.set_format_index(7);
    assert_eq!(state.selected_format, OutputFormat::Flac);
    assert_eq!(state.format_index(), 7);
    assert_eq!(state.selected_preset, Preset::Audio);

    state.set_format_by_label("MP4");
    assert_eq!(state.selected_format, OutputFormat::Mp4);
    assert_eq!(state.selected_quality, VideoQuality::Best);
    assert_eq!(state.selected_preset, Preset::Best);

    state.set_format_index(99);
    assert_eq!(state.selected_format, OutputFormat::Mp4);
}

#[test]
fn inspector_toggle_and_section_clears_notice() {
    let mut state = scene_queue_active();
    assert!(!state.inspector_open);
    state.toggle_inspector();
    assert!(state.inspector_open);
    state.toggle_inspector();
    assert!(!state.inspector_open);

    state.notice = Some("Transient notice".to_owned());
    state.set_section(Section::QueueCompleted);
    assert!(state.notice.is_none());

    let lib = scene_library_transcript();
    assert!(lib.inspector_open);
    assert_eq!(lib.thumbnails.len(), 3);
}

#[test]
fn browser_cookies_selection_round_trips_and_closes_selects() {
    let mut state = scene_queue_active();
    assert_eq!(state.selected_cookies, BrowserCookies::None);
    assert_eq!(state.cookies_index(), 0);
    assert_eq!(state.cookies_label(), "No cookies");

    state.set_cookies_index(1);
    assert_eq!(state.selected_cookies, BrowserCookies::Brave);
    assert_eq!(state.cookies_index(), 1);
    assert_eq!(state.cookies_label(), "Brave");

    state.set_cookies_by_label("Firefox");
    assert_eq!(state.selected_cookies, BrowserCookies::Firefox);
    assert_eq!(state.cookies_index(), 3);

    state.set_cookies_by_label("Edge");
    assert_eq!(state.selected_cookies, BrowserCookies::Edge);
    assert_eq!(state.cookies_index(), 5);

    state.set_cookies_index(99);
    assert_eq!(state.selected_cookies, BrowserCookies::Edge);

    state.cookies_select_open = true;
    state.close_selects();
    assert!(!state.cookies_select_open);
}

#[test]
fn subscriptions_section_selection_and_delete() {
    let mut state = scene_queue_active();
    assert_eq!(Section::Subscriptions.label(), "Subscriptions");
    assert_eq!(Section::Subscriptions.heading(), "Subscriptions");

    let first_id = SubscriptionId::new();
    let second_id = SubscriptionId::new();
    state.subscriptions = vec![
        SubscriptionRecord {
            id: first_id,
            url: "https://www.youtube.com/@example-one".to_owned(),
            title: Some("Example One".to_owned()),
            preset: Preset::Best,
            last_checked_ms: None,
            created_at_ms: 1_000,
        },
        SubscriptionRecord {
            id: second_id,
            url: "https://www.youtube.com/@example-two".to_owned(),
            title: None,
            preset: Preset::Audio,
            last_checked_ms: Some(2_000),
            created_at_ms: 2_000,
        },
    ];

    state.set_section(Section::Subscriptions);
    assert_eq!(state.section, Section::Subscriptions);
    assert_eq!(state.selected_subscription_id, Some(first_id));

    state.move_selection(true);
    assert_eq!(state.selected_subscription_id, Some(second_id));
    state.move_selection(false);
    assert_eq!(state.selected_subscription_id, Some(first_id));

    state.delete_subscription(first_id);
    assert_eq!(state.subscriptions.len(), 1);
    assert_eq!(state.selected_subscription_id, Some(second_id));
}

#[test]
fn snapshot_seq_drops_stale_events_and_prunes_stale_state() {
    let mut state = scene_queue_active();
    let active_id = state.jobs[0].id;
    let completed_id = state.jobs[2].id;
    state.hovered_job_id = Some(active_id);
    state.expanded_job_id = Some(active_id);

    let fresh = StoreSnapshot {
        seq: 5,
        loaded_at_ms: 100_000,
        jobs: vec![state.jobs[2].clone()],
        media: Vec::new(),
        media_meta: HashMap::new(),
        missing_media: HashSet::new(),
        missing_job_outputs: HashSet::new(),
        total_media_count: 0,
        total_transcript_count: 0,
        subscriptions: Vec::new(),
        hooks: Vec::new(),
        recent_events: Vec::new(),
        tools: Vec::new(),
        thumbnails: Arc::new(HashMap::new()),
    };
    state.apply_backend_event(BackendEvent::Loaded(fresh), None);
    assert_eq!(state.last_snapshot_seq, 5);
    assert_eq!(state.snapshot_now_ms, Some(100_000));
    assert_eq!(state.jobs.len(), 1);
    assert!(state.progress.is_empty());
    assert!(state.hovered_job_id.is_none());
    assert!(state.expanded_job_id.is_none());

    // Older snapshot must be ignored.
    let stale = StoreSnapshot {
        seq: 4,
        loaded_at_ms: 50_000,
        jobs: Vec::new(),
        media: Vec::new(),
        media_meta: HashMap::new(),
        missing_media: HashSet::new(),
        missing_job_outputs: HashSet::new(),
        total_media_count: 0,
        total_transcript_count: 0,
        subscriptions: Vec::new(),
        hooks: Vec::new(),
        recent_events: Vec::new(),
        tools: Vec::new(),
        thumbnails: Arc::new(HashMap::new()),
    };
    state.apply_backend_event(BackendEvent::Loaded(stale), None);
    assert_eq!(state.last_snapshot_seq, 5);
    assert_eq!(state.jobs.len(), 1);

    // Trailing progress for completed job must be ignored.
    state.apply_backend_event(
        BackendEvent::Progress(ProgressEvent {
            job_id: completed_id,
            state: JobState::Downloading,
            percent: Some(99),
            bytes_downloaded: 100,
            total_bytes: Some(101),
            speed_bytes_per_sec: Some(50),
            eta_seconds: Some(1),
            message: None,
        }),
        None,
    );
    assert!(state.progress.is_empty());
}

#[test]
fn synchronous_validation_preserves_invalid_form_inputs() {
    let mut state = scene_library_transcript();

    state.url_input = rune::TextEdit::new("not-a-valid-url");
    state.submit_grab();
    assert!(state.error.is_some());
    assert_eq!(state.url_input.text, "not-a-valid-url");

    state.subscription_url_input = rune::TextEdit::new("file:///etc/passwd");
    state.submit_add_subscription();
    assert!(state.error.is_some());
    assert_eq!(state.subscription_url_input.text, "file:///etc/passwd");

    state.clip_from_input = rune::TextEdit::new("0:45");
    state.clip_to_input = rune::TextEdit::new("0:10");
    state.submit_clip_selected();
    assert!(state.error.is_some());
    assert_eq!(state.clip_from_input.text, "0:45");
    assert_eq!(state.clip_to_input.text, "0:10");

    state.clip_from_input = rune::TextEdit::new("bad");
    state.clip_to_input = rune::TextEdit::new("0:30");
    state.submit_clip_selected();
    assert!(state.error.is_some());
    assert_eq!(state.clip_from_input.text, "bad");
}

#[test]
fn media_details_precomputes_bounded_transcript_snippet() {
    let long_text = "a".repeat(TRANSCRIPT_SNIPPET_CHARS + 50);
    let tr = TranscriptRecord {
        media_id: scene_library_transcript().media[0].id,
        language: "en".to_owned(),
        plain_text: long_text,
        segments: Vec::new(),
        created_at_ms: 1_000,
    };
    let details = MediaDetails::from_parts(Some(tr), Vec::new());
    let snippet = details.transcript_snippet.as_deref().unwrap();
    assert_eq!(snippet.chars().count(), TRANSCRIPT_SNIPPET_CHARS + 1);
    assert!(snippet.ends_with('…'));
}

#[test]
fn formatting_helpers_and_single_pass_sidebar_counts() {
    assert_eq!(format_duration(18), "00:18");
    assert_eq!(format_duration(3_665), "1:01:05");

    let now = 10_000_000;
    assert_eq!(format_relative_time(now - 5_000, now), "Just now");
    assert_eq!(format_relative_time(now - 5 * 60_000, now), "5m ago");
    assert_eq!(format_relative_time(now - 2 * 3_600_000, now), "2h ago");
    assert_eq!(format_relative_time(now - 3 * 86_400_000, now), "3d ago");

    let lib = scene_library_transcript();
    let counts = lib.sidebar_counts();
    assert_eq!(counts.media_count, 3);
    assert_eq!(counts.transcript_count, 2);
}

#[test]
fn store_counts_dirty_flags_busy_state_and_notice_preserves_error() {
    let mut state = scene_queue_active();
    let active_id = state.jobs[0].id;
    let active_job = state.jobs[0].clone();

    // Identical JobUpdated returns false (not dirty).
    assert!(!state.apply_backend_event(BackendEvent::JobUpdated(active_job.clone()), None));
    let mut renamed = active_job;
    renamed.title = Some("Updated Title".to_owned());
    assert!(state.apply_backend_event(BackendEvent::JobUpdated(renamed), None));
    assert_eq!(state.jobs[0].title.as_deref(), Some("Updated Title"));

    // Identical progress event returns false (not dirty); changed returns true.
    let prog = state.progress.get(&active_id).unwrap().clone();
    assert!(!state.apply_backend_event(BackendEvent::Progress(prog.clone()), None));
    let mut prog2 = prog;
    prog2.percent = Some(75);
    assert!(state.apply_backend_event(BackendEvent::Progress(prog2), None));

    // Busy flag events toggle state and report dirty accurately.
    assert!(state.apply_backend_event(BackendEvent::ToolsRefreshStarted, None));
    assert!(state.tools_refreshing);
    assert!(!state.apply_backend_event(BackendEvent::ToolsRefreshStarted, None));
    assert!(state.apply_backend_event(BackendEvent::ToolsRefreshFinished, None));
    assert!(!state.tools_refreshing);

    assert!(state.apply_backend_event(BackendEvent::YtDlpUpdateStarted, None));
    assert!(state.yt_dlp_updating);
    assert!(state.apply_backend_event(BackendEvent::YtDlpUpdateFinished, None));
    assert!(!state.yt_dlp_updating);

    assert!(state.apply_backend_event(BackendEvent::SubsPollStarted, None));
    assert!(state.subs_polling);
    assert!(state.apply_backend_event(BackendEvent::SubsPollFinished, None));
    assert!(!state.subs_polling);

    // Routine notice must NOT clear an active error banner.
    assert!(state.apply_backend_event(BackendEvent::Error("Disk full".to_owned()), None));
    assert!(state.apply_backend_event(BackendEvent::Notice("Queued grab.".to_owned()), None));
    assert_eq!(state.error.as_deref(), Some("Disk full"));
    assert_eq!(state.notice.as_deref(), Some("Queued grab."));

    // StoreSnapshot library counts override bounded page length in sidebar_counts().
    let snap = StoreSnapshot {
        seq: 10,
        loaded_at_ms: 200_000,
        jobs: Vec::new(),
        media: Vec::new(),
        media_meta: HashMap::new(),
        missing_media: HashSet::new(),
        missing_job_outputs: HashSet::new(),
        total_media_count: 500,
        total_transcript_count: 320,
        subscriptions: Vec::new(),
        hooks: Vec::new(),
        recent_events: Vec::new(),
        tools: Vec::new(),
        thumbnails: Arc::new(HashMap::new()),
    };
    assert!(state.apply_backend_event(BackendEvent::Loaded(snap), None));
    let counts = state.sidebar_counts();
    assert_eq!(counts.media_count, 500);
    assert_eq!(counts.transcript_count, 320);

    // TranscriptSearchHits drops stale seq and updates filter when current.
    let mut lib = scene_library_transcript();
    let target_id = lib.media[2].id;
    lib.search_query = rune::TextEdit::new("fts-only-token");
    lib.on_search_query_changed();
    assert!(lib.filtered_media().is_empty());

    let mut hits = HashSet::new();
    hits.insert(target_id);
    assert!(!lib.apply_backend_event(
        BackendEvent::TranscriptSearchHits {
            seq: 0,
            media_ids: hits.clone(),
        },
        None,
    ));
    assert!(lib.apply_backend_event(
        BackendEvent::TranscriptSearchHits {
            seq: 1,
            media_ids: hits,
        },
        None,
    ));
    assert_eq!(lib.filtered_media().len(), 1);
    assert_eq!(lib.filtered_media()[0].id, target_id);
}

#[test]
fn transcript_updated_at_ms_change_invalidates_cached_details() {
    let mut lib = scene_library_transcript();
    let first_id = lib.media[0].id;
    assert!(lib.media_details.contains_key(&first_id));

    let mut next_meta = lib.media_meta.clone();
    next_meta
        .get_mut(&first_id)
        .unwrap()
        .transcript_updated_at_ms = Some(1_999_999_999_999);

    let snap = StoreSnapshot {
        seq: 2,
        loaded_at_ms: 2_000_000_000_000,
        jobs: Vec::new(),
        media: lib.media.clone(),
        media_meta: next_meta,
        missing_media: HashSet::new(),
        missing_job_outputs: HashSet::new(),
        total_media_count: lib.media.len(),
        total_transcript_count: 2,
        subscriptions: Vec::new(),
        hooks: Vec::new(),
        recent_events: Vec::new(),
        tools: Vec::new(),
        thumbnails: Arc::clone(&lib.thumbnails),
    };
    assert!(lib.apply_backend_event(BackendEvent::Loaded(snap), None));
    assert!(!lib.media_details.contains_key(&first_id));
}

#[test]
fn format_bytes_renders_small_and_large_sizes() {
    assert_eq!(format_bytes(0), "0 B");
    assert_eq!(format_bytes(1), "1 B");
    assert_eq!(format_bytes(512), "512 B");
    assert_eq!(format_bytes(1_023), "1023 B");
    assert_eq!(format_bytes(1_024), "1 KB");
    assert_eq!(format_bytes(1_572_864), "1.5 MB");
    assert_eq!(format_bytes(2_147_483_648), "2.00 GB");
}

#[test]
fn media_details_only_requested_when_inspector_open_or_card_expanded() {
    let mut state = scene_library_transcript();
    let (mock, cmd_rx, _evt_tx) = BackendHandle::mock();
    state.set_backend_for_test(mock);

    let uncached_id = state.media[2].id;
    assert!(!state.media_details.contains_key(&uncached_id));

    state.inspector_open = false;
    state.expanded_media_id = None;
    state.selected_media_id = Some(uncached_id);

    // Collapsed row + closed inspector must NOT dispatch LoadMediaDetails.
    state.ensure_selection();
    state.select_media(uncached_id);
    assert!(cmd_rx.try_recv().is_err());

    state.search_query = rune::TextEdit::new("Zero-Allocation");
    state.on_search_query_changed();
    // Only SearchTranscripts should have been sent, never LoadMediaDetails.
    while let Ok(cmd) = cmd_rx.try_recv() {
        assert!(!matches!(cmd, BackendCommand::LoadMediaDetails(_)));
    }

    // Opening the inspector dispatches LoadMediaDetails for the selected media item.
    state.toggle_inspector();
    assert!(state.inspector_open);
    let cmd = cmd_rx.try_recv().unwrap();
    assert!(matches!(cmd, BackendCommand::LoadMediaDetails(id) if id == uncached_id));
    assert!(cmd_rx.try_recv().is_err());

    // Closing the inspector and expanding the card also dispatches LoadMediaDetails when uncached.
    let mut state2 = scene_library_transcript();
    let (mock2, cmd_rx2, _evt_tx2) = BackendHandle::mock();
    state2.set_backend_for_test(mock2);
    state2.inspector_open = false;
    state2.expanded_media_id = None;
    state2.selected_media_id = Some(uncached_id);
    state2.ensure_selection();
    assert!(cmd_rx2.try_recv().is_err());

    state2.toggle_media_expanded(uncached_id);
    let cmd2 = cmd_rx2.try_recv().unwrap();
    assert!(matches!(cmd2, BackendCommand::LoadMediaDetails(id) if id == uncached_id));
}

#[test]
fn targeted_jobs_and_subscriptions_events_update_caches_without_loaded() {
    let mut state = scene_queue_active();
    let active_id = state.jobs[0].id;
    let completed_job = state.jobs[2].clone();
    assert_eq!(state.filtered_job_indices(), &[0, 1]);
    assert_eq!(state.sidebar_counts().active_jobs, 2);
    assert_eq!(state.sidebar_counts().completed_jobs, 1);
    assert_eq!(state.sidebar_counts().failed_jobs, 0);
    assert_eq!(state.sidebar_counts().subscriptions_count, 0);
    assert!(state.progress.contains_key(&active_id));

    // JobsUpdated removes active jobs, keeps only completed, and prunes progress & stale flags.
    state.hovered_job_id = Some(active_id);
    state.expanded_job_id = Some(active_id);
    assert!(state.apply_backend_event(BackendEvent::JobsUpdated(vec![completed_job]), None));
    assert!(state.filtered_job_indices().is_empty());
    assert_eq!(state.sidebar_counts().active_jobs, 0);
    assert_eq!(state.sidebar_counts().completed_jobs, 1);
    assert!(state.progress.is_empty());
    assert!(state.hovered_job_id.is_none());
    assert!(state.expanded_job_id.is_none());

    state.set_section(Section::QueueCompleted);
    assert_eq!(state.filtered_job_indices(), &[0]);

    // Identical JobsUpdated returns false (not dirty).
    let jobs_clone = state.jobs.clone();
    assert!(!state.apply_backend_event(BackendEvent::JobsUpdated(jobs_clone), None));

    // SubscriptionsUpdated updates cached count and prunes stale hover without Loaded.
    let sub_a = SubscriptionId::new();
    let sub_b = SubscriptionId::new();
    state.hovered_subscription_id = Some(sub_a);
    let subs = vec![SubscriptionRecord {
        id: sub_b,
        url: "https://www.youtube.com/@example-b".to_owned(),
        title: Some("Example B".to_owned()),
        preset: Preset::Best,
        last_checked_ms: Some(1_000),
        created_at_ms: 1_000,
    }];
    assert!(state.apply_backend_event(BackendEvent::SubscriptionsUpdated(subs.clone()), None));
    assert_eq!(state.sidebar_counts().subscriptions_count, 1);
    assert!(state.hovered_subscription_id.is_none());
    assert!(!state.apply_backend_event(BackendEvent::SubscriptionsUpdated(subs), None));
}

#[test]
fn file_status_changed_updates_missing_media_and_job_outputs() {
    let mut state = scene_library_transcript();
    let media_id = state.media[0].id;
    let media_path = state.media[0].file_path.clone();
    assert!(!state.is_media_missing(media_id));

    assert!(state.apply_backend_event(
        BackendEvent::FileStatusChanged {
            path: media_path.clone(),
            exists: false,
        },
        None,
    ));
    assert!(state.is_media_missing(media_id));
    assert!(!state.apply_backend_event(
        BackendEvent::FileStatusChanged {
            path: media_path.clone(),
            exists: false,
        },
        None,
    ));
    assert!(state.apply_backend_event(
        BackendEvent::FileStatusChanged {
            path: media_path,
            exists: true,
        },
        None,
    ));
    assert!(!state.is_media_missing(media_id));

    let mut queue = scene_queue_active();
    let completed = queue
        .jobs
        .iter()
        .find(|j| j.state == JobState::Completed)
        .unwrap();
    let job_id = completed.id;
    let job_path = completed.output_path.clone().unwrap();
    assert!(!queue.is_job_output_missing(job_id));

    assert!(queue.apply_backend_event(
        BackendEvent::FileStatusChanged {
            path: job_path,
            exists: false,
        },
        None,
    ));
    assert!(queue.is_job_output_missing(job_id));
}

#[test]
fn local_transcriber_round_trips_and_loads_from_settings() {
    assert_eq!(
        LocalTranscriber::from_str_lossy("hex"),
        LocalTranscriber::Hex
    );
    assert_eq!(
        LocalTranscriber::from_str_lossy("WhisperKit"),
        LocalTranscriber::WhisperKit
    );
    assert_eq!(
        LocalTranscriber::from_str_lossy("whisperkit-cli"),
        LocalTranscriber::WhisperKit
    );
    assert_eq!(
        LocalTranscriber::from_str_lossy("off"),
        LocalTranscriber::Off
    );
    assert_eq!(
        LocalTranscriber::from_str_lossy("unknown"),
        LocalTranscriber::Off
    );

    let mut state = scene_queue_active();
    assert_eq!(state.selected_transcriber, LocalTranscriber::Off);
    assert_eq!(state.transcriber_label(), "Captions only");

    state.set_transcriber_by_label("Hex (local)");
    assert_eq!(state.selected_transcriber, LocalTranscriber::Hex);
    assert_eq!(state.selected_transcriber.as_str(), "hex");

    state.set_transcriber_by_label("WhisperKit (local)");
    assert_eq!(state.selected_transcriber, LocalTranscriber::WhisperKit);
    assert_eq!(state.selected_transcriber.as_str(), "whisperkit");

    state.transcriber_select_open = true;
    state.close_selects();
    assert!(!state.transcriber_select_open);

    state.apply_backend_event(
        BackendEvent::SettingsLoaded(PersistedSettings {
            transcriber: Some(LocalTranscriber::Hex),
            ..PersistedSettings::default()
        }),
        None,
    );
    assert_eq!(state.selected_transcriber, LocalTranscriber::Hex);
}

#[test]
fn hook_validation_preserves_invalid_input_and_updates_sidebar_count() {
    let mut state = scene_queue_active();
    assert_eq!(Section::Events.label(), "Events");
    assert_eq!(Section::Events.nav_key(), "nav-events");
    state.set_section(Section::Events);
    assert_eq!(state.section, Section::Events);
    assert_eq!(state.sidebar_counts().enabled_hooks_count, 0);

    state.hook_command_input = rune::TextEdit::new("echo ok; rm -rf /");
    state.submit_add_hook();
    assert!(state.error.is_some());
    assert_eq!(state.hook_command_input.text, "echo ok; rm -rf /");
    assert!(state.hooks.is_empty());

    state.hook_command_input = rune::TextEdit::new("spool transcript {media_id} --from-audio");
    state.submit_add_hook();
    assert!(state.error.is_none());
    assert!(state.hook_command_input.text.is_empty());
    assert_eq!(state.hooks.len(), 1);
    assert_eq!(state.sidebar_counts().enabled_hooks_count, 1);

    let hook_id = state.hooks[0].id;
    state.toggle_hook(hook_id);
    assert!(!state.hooks[0].enabled);
    assert_eq!(state.sidebar_counts().enabled_hooks_count, 0);

    let updated = vec![HookRecord {
        id: HookId::new(),
        name: "enabled hook".to_owned(),
        event_kind: EventKind::Trigger,
        command: "notify-send hi".to_owned(),
        enabled: true,
        last_run_at_ms: None,
        last_status: None,
        last_error: None,
        created_at_ms: 1_000,
    }];
    assert!(state.apply_backend_event(BackendEvent::HooksUpdated(updated), None));
    assert_eq!(state.sidebar_counts().enabled_hooks_count, 1);
}

#[test]
fn cookie_source_profile_policy_and_open_cookie_settings() {
    let mut state = scene_queue_active();
    let (mock, cmd_rx, _evt_tx) = BackendHandle::mock();
    state.set_backend_for_test(mock);

    // Switch to Chrome and simulate discovered profiles.
    state.set_cookies_by_label("Chrome");
    assert_eq!(
        state.cookie_source,
        CookieSource::Browser {
            browser: BrowserCookies::Chrome,
            profile: None,
        }
    );
    assert_eq!(state.cookie_source_label(), "Chrome");
    assert_eq!(state.cookie_profile_label(), "Auto (most recent)");

    // Drain SaveSetting(cookies), SaveSetting(profile), CheckCookieAccess.
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::SaveSetting { key, value } if key == "ui.cookies" && value == "chrome"
    ));
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::SaveSetting { key, value } if key == "ui.cookie_profile" && value.is_empty()
    ));
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::CheckCookieAccess { .. }
    ));

    let health = CookieHealthReport {
        source: state.cookie_source.clone(),
        policy: CookiePolicy::Auto,
        status: CookieAccessState::Ready {
            profiles: vec![
                BrowserProfile {
                    id: "Default".to_owned(),
                    label: "Personal".to_owned(),
                },
                BrowserProfile {
                    id: "Profile 2".to_owned(),
                    label: "Work".to_owned(),
                },
            ],
            note: None,
        },
        ad_hoc_signed: false,
    };
    assert!(state.apply_backend_event(BackendEvent::CookieHealth(health), None));
    assert_eq!(
        state.cookie_profile_options(),
        vec!["Auto (most recent)", "Personal", "Work"]
    );

    // Selecting profile by label persists its profile ID.
    state.set_cookie_profile_by_label("Work");
    assert_eq!(
        state.cookie_source,
        CookieSource::Browser {
            browser: BrowserCookies::Chrome,
            profile: Some("Profile 2".to_owned()),
        }
    );
    assert_eq!(state.cookie_profile_label(), "Work");
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::SaveSetting { key, value } if key == "ui.cookie_profile" && value == "Profile 2"
    ));
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::CheckCookieAccess { .. }
    ));

    // Switching policy to Always persists and re-checks.
    state.set_cookie_policy_by_label("Always");
    assert_eq!(state.cookie_policy, CookiePolicy::Always);
    assert_eq!(state.cookie_policy_label(), "Always");
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::SaveSetting { key, value } if key == "ui.cookie_policy" && value == "always"
    ));
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::CheckCookieAccess {
            policy: CookiePolicy::Always,
            ..
        }
    ));

    // New cookie dropdown flags close on close_selects().
    state.cookie_profile_select_open = true;
    state.cookie_policy_select_open = true;
    assert!(state.any_select_open());
    state.close_selects();
    assert!(!state.any_select_open());

    // Switch to cookies.txt file mode and import/clear.
    state.set_cookies_by_label("cookies.txt file");
    assert!(state.cookie_file_draft);
    assert_eq!(state.cookie_source, CookieSource::None);
    assert_eq!(state.selected_cookies, BrowserCookies::None);
    assert_eq!(state.cookie_source_label(), "cookies.txt file");
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::SaveSetting { key, value } if key == "ui.cookies" && value == "none"
    ));
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::SaveSetting { key, value } if key == "ui.cookie_profile" && value.is_empty()
    ));

    // Backend confirmation of disabled browser keeps draft mode visible.
    state.apply_backend_event(
        BackendEvent::CookieHealth(CookieHealthReport {
            source: CookieSource::None,
            policy: CookiePolicy::Always,
            status: CookieAccessState::Disabled,
            ad_hoc_signed: false,
        }),
        None,
    );
    assert!(state.cookie_file_draft);
    assert_eq!(state.cookie_source_label(), "cookies.txt file");

    state.cookie_file_input = rune::TextEdit::new("/tmp/test-cookies.txt");
    state.import_cookie_file_from_input();
    // Import must not optimistically commit the raw input path.
    assert_eq!(state.cookie_source, CookieSource::None);
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::ImportCookieFile { src_path }
            if src_path.as_os_str() == "/tmp/test-cookies.txt"
    ));

    // Backend commits the managed path once import succeeds.
    state.apply_backend_event(
        BackendEvent::CookieHealth(CookieHealthReport {
            source: CookieSource::File {
                path: "/managed/cookies.txt".to_owned(),
            },
            policy: CookiePolicy::Always,
            status: CookieAccessState::FileReady {
                path: "/managed/cookies.txt".to_owned(),
                domains: vec!["youtube.com".to_owned()],
                cookie_count: 3,
                expired_count: 0,
                earliest_expiry_secs: None,
                world_readable: false,
            },
            ad_hoc_signed: false,
        }),
        None,
    );
    assert!(!state.cookie_file_draft);
    assert_eq!(
        state.cookie_source,
        CookieSource::File {
            path: "/managed/cookies.txt".to_owned(),
        }
    );
    assert_eq!(state.cookie_file_input.text, "/managed/cookies.txt");

    state.clear_cookie_file();
    assert!(!state.cookie_file_draft);
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::ClearCookieFile
    ));
    // Clear waits for backend confirmation before resetting cookie_source.
    assert_eq!(
        state.cookie_source,
        CookieSource::File {
            path: "/managed/cookies.txt".to_owned(),
        }
    );
    state.apply_backend_event(
        BackendEvent::CookieHealth(CookieHealthReport {
            source: CookieSource::None,
            policy: CookiePolicy::Always,
            status: CookieAccessState::Disabled,
            ad_hoc_signed: false,
        }),
        None,
    );
    assert_eq!(state.cookie_source, CookieSource::None);
    assert!(state.cookie_file_input.text.is_empty());

    // open_cookie_settings navigates to Tools and triggers CheckCookieAccess.
    state.set_section(Section::QueueFailed);
    state.open_cookie_settings();
    assert_eq!(state.section, Section::Tools);
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::CheckCookieAccess { .. }
    ));
}

#[test]
fn selecting_cookie_file_mode_disables_previous_browser_and_keeps_draft() {
    let mut state = scene_queue_active();
    let (mock, cmd_rx, _evt_tx) = BackendHandle::mock();
    state.set_backend_for_test(mock);

    state.set_cookies_by_label("Brave");
    assert_eq!(state.selected_cookies, BrowserCookies::Brave);
    while cmd_rx.try_recv().is_ok() {}

    assert!(state.cookie_file_input.text.is_empty());
    state.set_cookies_by_label("cookies.txt file");

    assert!(state.cookie_file_draft);
    assert_eq!(state.cookie_source_label(), "cookies.txt file");
    assert_eq!(state.cookie_source, CookieSource::None);
    assert_eq!(state.selected_cookies, BrowserCookies::None);
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::SaveSetting { key, value } if key == "ui.cookies" && value == "none"
    ));
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::SaveSetting { key, value } if key == "ui.cookie_profile" && value.is_empty()
    ));
    assert!(cmd_rx.try_recv().is_err());

    // Switching back to a browser clears draft mode.
    state.set_cookies_by_label("No cookies");
    assert!(!state.cookie_file_draft);
    assert_eq!(state.cookie_source_label(), "No cookies");
}

#[test]
fn cookie_import_commits_managed_path_and_failure_keeps_persisted_state() {
    let mut state = scene_queue_active();
    let (mock, cmd_rx, _evt_tx) = BackendHandle::mock();
    state.set_backend_for_test(mock);

    // Failed import from draft mode leaves state at persisted None and keeps input text.
    state.set_cookies_by_label("cookies.txt file");
    while cmd_rx.try_recv().is_ok() {}

    state.cookie_file_input = rune::TextEdit::new("/tmp/bad-export.txt");
    state.import_cookie_file_from_input();
    assert_eq!(state.cookie_source, CookieSource::None);
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::ImportCookieFile { src_path }
            if src_path.as_os_str() == "/tmp/bad-export.txt"
    ));
    state.apply_backend_event(
        BackendEvent::Error("Failed to import cookie file: invalid format".to_owned()),
        None,
    );
    state.apply_backend_event(
        BackendEvent::CookieHealth(CookieHealthReport {
            source: CookieSource::None,
            policy: CookiePolicy::Auto,
            status: CookieAccessState::Disabled,
            ad_hoc_signed: false,
        }),
        None,
    );
    assert_eq!(state.cookie_source, CookieSource::None);
    assert!(state.cookie_file_draft);
    assert_eq!(state.cookie_file_input.text, "/tmp/bad-export.txt");

    // Successful import commits the managed path, not the raw export path.
    let managed = "/Users/test/.local/share/spool/cookies.txt".to_owned();
    state.cookie_file_input = rune::TextEdit::new("/tmp/raw-export.txt");
    state.import_cookie_file_from_input();
    assert_eq!(state.cookie_source, CookieSource::None);
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::ImportCookieFile { src_path }
            if src_path.as_os_str() == "/tmp/raw-export.txt"
    ));
    let ready_report = CookieHealthReport {
        source: CookieSource::File {
            path: managed.clone(),
        },
        policy: CookiePolicy::Auto,
        status: CookieAccessState::FileReady {
            path: managed.clone(),
            domains: vec!["youtube.com".to_owned()],
            cookie_count: 5,
            expired_count: 0,
            earliest_expiry_secs: None,
            world_readable: false,
        },
        ad_hoc_signed: false,
    };
    assert!(state.apply_backend_event(BackendEvent::CookieHealth(ready_report.clone()), None));
    assert!(!state.cookie_file_draft);
    assert_eq!(
        state.cookie_source,
        CookieSource::File {
            path: managed.clone(),
        }
    );
    assert_eq!(state.cookie_file_input.text, managed);

    // Changing policy checks the committed managed path, never the raw pending input box.
    state.cookie_file_input = rune::TextEdit::new("/tmp/pending-export.txt");
    state.set_cookie_policy_by_label("Always");
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::SaveSetting { key, value } if key == "ui.cookie_policy" && value == "always"
    ));
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::CheckCookieAccess {
            source: CookieSource::File { path },
            policy: CookiePolicy::Always,
        } if path == managed
    ));

    // A failed import while managed cookies are active keeps the managed path committed.
    state.import_cookie_file_from_input();
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::ImportCookieFile { src_path }
            if src_path.as_os_str() == "/tmp/pending-export.txt"
    ));
    state.apply_backend_event(
        BackendEvent::Error("Failed to import cookie file: missing".to_owned()),
        None,
    );
    state.apply_backend_event(BackendEvent::CookieHealth(ready_report), None);
    assert_eq!(state.cookie_source, CookieSource::File { path: managed });
    assert_eq!(state.cookie_file_input.text, "/tmp/pending-export.txt");
}

#[test]
fn resolves_enclosing_macos_app_bundle_and_reveals_it() {
    use std::path::Path;

    assert_eq!(
        crate::state::resolve_macos_app_bundle_path(Some(Path::new(
            "/Applications/Spool.app/Contents/MacOS/spool-desktop"
        ))),
        Path::new("/Applications/Spool.app")
    );
    assert_eq!(
        crate::state::resolve_macos_app_bundle_path(Some(Path::new(
            "/Users/alice/Applications/Spool.app/Contents/MacOS/spool-desktop"
        ))),
        Path::new("/Users/alice/Applications/Spool.app")
    );

    let mut state = scene_queue_active();
    let (mock, cmd_rx, _evt_tx) = BackendHandle::mock();
    state.set_backend_for_test(mock);
    state.reveal_app_bundle();
    assert!(matches!(
        cmd_rx.try_recv().unwrap(),
        BackendCommand::RevealPath(path) if !path.is_empty()
    ));
}

#[test]
fn desktop_inspector_chapters_fill_clip_range_inputs() {
    let mut state = scene_library_transcript();
    assert!(!state.media[0].chapters.is_empty());
    let ch = state.media[0].chapters[1].clone();
    state.select_chapter_for_clip(ch.start_seconds, ch.end_seconds, &ch.title);
    assert_eq!(state.clip_from_input.text, "5:20");
    assert_eq!(state.clip_to_input.text, "13:00");
    assert!(
        state
            .notice
            .as_deref()
            .is_some_and(|n| n.contains(&ch.title))
    );
}
