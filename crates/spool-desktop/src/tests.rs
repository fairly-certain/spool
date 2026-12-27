//! Unit tests for `spool-desktop` fixture scenes, filtering, selection, and preset pairing.

use spool_protocol::{
    BrowserCookies, JobState, OutputFormat, Preset, SubscriptionId, SubscriptionRecord, ToolKind,
    VideoQuality,
};

use crate::fixtures::{scene_doctor_degraded, scene_library_transcript, scene_queue_active};
use crate::state::Section;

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
    assert_eq!(state.clips.get(&first_id).map(Vec::len), Some(2));
    assert_eq!(
        state.transcripts.get(&first_id).map(|t| t.segments.len()),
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
