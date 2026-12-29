//! Unit, HTTP client integration, manifest sanity, and Rune UI tests for `spool-android`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::backend::{BackendCommand, BackendEvent, CookieOpKind, ExportAction};
use crate::client::{ClientError, SpoolClient, percent_encode_query_value};
use crate::config::{
    AppearanceMode, DEFAULT_ENDPOINT, EMULATOR_ENDPOINT, LOCAL_PROFILE_ID,
    NOTIFY_REQUEST_ACTION_URL, SandboxConfig, SandboxProfile, build_export_path,
    cleanup_stale_export_temps, extract_shared_url, is_playlist_url, load_config,
    media_open_action_url, media_save_action_url, normalize_endpoint, notify_ack_action_url,
    notify_clear_action_url, notify_clear_profile_action_url, notify_complete_action_url,
    notify_progress_action_url, notify_reconcile_action_url, prune_export_dir, sanitize_filename,
    save_config,
};
use crate::host::{
    BOOTSTRAP_STEPS, BootstrapStatus, BootstrapStepState, ExternalAppsStatus, HostStatus,
    MediaSaveStatus, OnboardingStage, PendingNotificationAction, ToolProbeState, ToolProbeSummary,
    derive_onboarding_stage, load_host_status,
};
use crate::player::{
    InlinePlayer, InlinePlayerTarget, OpenMediaArgs, format_clip_timestamp, format_player_time,
};
use crate::state::{
    AppState, ConnectionState, LibraryFilter, LibrarySort, PlaylistGrabChoice, Tab, job_count_label,
};
use crate::theme::METRICS;
use crate::thumbs::{THUMBNAIL_CACHE_CAPACITY, ThumbnailCache};
use crate::ui;
use rune::{
    Env, Haptic, HapticOutcome, ImageCache, ImpactStrength, Key, KeyEvent, Mods, Runtime,
    SharedContent,
};
use spool_protocol::{
    ApiClearQueueResponse, ApiClipResponse, ApiCookieStatusResponse, ApiDeleteResponse,
    ApiDoctorResponse, ApiDoctorUpdateResponse, ApiErrorBody, ApiGrabRequest, ApiHealthResponse,
    ApiJobResponse, ApiLibraryResponse, ApiMediaDetailResponse, ApiPlaylistGrabRequest,
    ApiPlaylistGrabResponse, ApiQueueResponse, ApiShutdownResponse, ApiTranscriptHit,
    BrowserCookies, Chapter, ClipId, ClipRecord, FormatDescriptor, JobId, JobRecord, JobState,
    MediaId, MediaProbe, MediaRecord, MediaSummaryMeta, OutputFormat, Preset, ProgressEvent,
    ToolKind, ToolStatus, TranscriptRecord, TranscriptSegment, VideoQuality,
};

struct TempTestDir(PathBuf);

impl TempTestDir {
    fn new(label: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spool-android-test-{label}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp test dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

fn sample_job(id: JobId, state: JobState, title: Option<&str>) -> JobRecord {
    JobRecord {
        id,
        url: "https://example.com/watch?v=abc".to_owned(),
        preset: Preset::Video1080p,
        quality: Some(VideoQuality::Fhd1080p),
        output_format: Some(OutputFormat::Mp4),
        cookies: BrowserCookies::None,
        state,
        source_agent: None,
        media_id: None,
        output_path: None,
        error: None,
        title: title.map(str::to_owned),
        uploader: Some("Channel".to_owned()),
        duration_seconds: Some(120),
        thumbnail_path: None,
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_001_000,
    }
}

fn sample_media(id: MediaId, title: &str) -> MediaRecord {
    MediaRecord {
        id,
        url: "https://example.com/watch?v=xyz".to_owned(),
        external_id: None,
        title: title.to_owned(),
        uploader: Some("Example Author".to_owned()),
        duration_seconds: Some(185),
        file_path: "/sandbox/media/xyz.mp4".to_owned(),
        codec: Some("h264".to_owned()),
        size_bytes: 12_345_678,
        thumbnail_path: None,
        chapters: Vec::new(),
        created_at_ms: 1_700_000_010_000,
    }
}

#[derive(Debug, Clone)]
struct CapturedRequest {
    request_line: String,
    headers: Vec<(String, String)>,
    body: String,
}

#[derive(Debug, Clone)]
struct MockReply {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
}

impl MockReply {
    fn json(status: u16, reason: &'static str, body: String) -> Self {
        Self {
            status,
            reason,
            content_type: "application/json",
            body: body.into_bytes(),
        }
    }

    fn bytes(status: u16, reason: &'static str, content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status,
            reason,
            content_type,
            body,
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "test-owned mock HTTP server thread joined cleanly after requests finish"
)]
fn spawn_mock_server(
    replies: Vec<MockReply>,
) -> (
    String,
    Arc<Mutex<Vec<CapturedRequest>>>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("mock local_addr");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = Arc::clone(&captured);

    let handle = std::thread::spawn(move || {
        for reply in replies {
            let (mut stream, _) = listener.accept().expect("accept client");
            drop(stream.set_read_timeout(Some(Duration::from_secs(5))));
            let req = read_http_request(&mut stream);
            captured_bg.lock().expect("lock captured").push(req);
            let header = format!(
                "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                reply.status,
                reply.reason,
                reply.content_type,
                reply.body.len(),
            );
            stream.write_all(header.as_bytes()).expect("write header");
            stream.write_all(&reply.body).expect("write body");
            drop(stream.flush());
        }
    });

    (format!("http://{addr}"), captured, handle)
}

fn read_http_request(stream: &mut std::net::TcpStream) -> CapturedRequest {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = stream.read(&mut chunk).expect("read request");
        assert!(n > 0, "client closed before sending headers");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_owned();
            let value = value.trim().to_owned();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    let mut body_bytes = buf[head_end..].to_vec();
    while body_bytes.len() < content_length {
        let n = stream.read(&mut chunk).expect("read body");
        if n == 0 {
            break;
        }
        body_bytes.extend_from_slice(&chunk[..n]);
    }
    let body =
        String::from_utf8_lossy(&body_bytes[..content_length.min(body_bytes.len())]).into_owned();
    CapturedRequest {
        request_line,
        headers,
        body,
    }
}

fn find_header<'a>(req: &'a CapturedRequest, name: &str) -> Option<&'a str> {
    req.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

#[test]
fn manifest_declares_required_android_entries() {
    let manifest = include_str!("../AndroidManifest.xml");
    assert!(
        manifest.contains(r#"package="dev.fairlycertain.spool""#),
        "manifest must use package dev.fairlycertain.spool"
    );
    assert!(
        manifest.contains(r#"android:minSdkVersion="26""#)
            && manifest.contains(r#"android:targetSdkVersion="35""#),
        "manifest must target SDK 35 with minSdk 26"
    );
    assert!(
        manifest.contains(r#"android:theme="@android:style/Theme.DeviceDefault.NoActionBar""#),
        "manifest must use NoActionBar theme"
    );
    assert!(
        manifest.contains(r#"<uses-permission android:name="android.permission.INTERNET" />"#),
        "manifest must declare INTERNET"
    );
    assert!(
        manifest.contains(
            r#"<uses-permission android:name="android.permission.ACCESS_NETWORK_STATE" />"#
        ),
        "manifest must declare ACCESS_NETWORK_STATE"
    );
    assert!(
        manifest.contains(r#"android:networkSecurityConfig="@xml/network_security_config""#),
        "manifest must reference network_security_config"
    );
    let app_tag = manifest
        .split_once("<application")
        .and_then(|(_, rest)| rest.split_once('>'))
        .expect("<application> tag present")
        .0;
    assert!(
        !app_tag.contains("android:hardwareAccelerated"),
        "keep <application> hardware-accelerated"
    );
    assert!(
        manifest
            .contains(r#"<uses-permission android:name="com.termux.permission.RUN_COMMAND" />"#)
            && manifest.contains(r#"<package android:name="com.termux" />"#),
        "manifest must declare Termux RUN_COMMAND permission and package query"
    );
    assert!(
        manifest.contains(r#"android:icon="@mipmap/ic_launcher""#)
            && manifest.contains(r#"android:roundIcon="@mipmap/ic_launcher_round""#),
        "manifest must declare Spool launcher icons"
    );
    let activity_tag = manifest
        .split_once("<activity")
        .and_then(|(_, rest)| rest.split_once('>'))
        .expect("<activity> tag present")
        .0;
    assert!(
        activity_tag.contains(r#"android:name="dev.fairlycertain.spool.SpoolActivity""#)
            && activity_tag.contains(r#"android:hardwareAccelerated="false""#)
            && activity_tag.contains(r#"android:launchMode="singleTask""#)
            && activity_tag.contains(r#"android:windowSoftInputMode="adjustNothing""#),
        "SpoolActivity flags must match Rune Android requirements"
    );
    assert!(
        manifest.contains(r#"android:name="dev.rune.lib_name""#)
            && manifest.contains(r#"android:value="spool_android""#),
        "manifest must declare dev.rune.lib_name = spool_android"
    );
    assert!(
        manifest.contains("android.intent.action.SEND") && manifest.contains("text/plain"),
        "manifest must accept ACTION_SEND text/plain shares"
    );
    assert!(
        manifest.contains(r#"android:authorities="dev.fairlycertain.spool.rune.clipboard""#)
            && manifest.contains(r#"android:authorities="dev.fairlycertain.spool.rune.share""#),
        "manifest must declare RuneClipboardProvider and RuneShareProvider authorities"
    );
}

#[test]
fn network_security_config_permits_cleartext() {
    let xml = include_str!("../res/xml/network_security_config.xml");
    assert!(xml.contains(r#"cleartextTrafficPermitted="true""#));
}

#[test]
fn shared_text_url_extraction_handles_titles_bare_urls_and_rejects_non_http() {
    assert_eq!(
        extract_shared_url("https://youtu.be/dQw4w9WgXcQ"),
        Some("https://youtu.be/dQw4w9WgXcQ".to_owned())
    );
    assert_eq!(
        extract_shared_url("Great talk! https://www.youtube.com/watch?v=abc123)."),
        Some("https://www.youtube.com/watch?v=abc123".to_owned())
    );
    assert_eq!(
        extract_shared_url("Check http://127.0.0.1:7780/clip?id=1, thanks"),
        Some("http://127.0.0.1:7780/clip?id=1".to_owned())
    );
    assert_eq!(extract_shared_url("ftp://example.com/file.mp4"), None);
    assert_eq!(extract_shared_url("javascript:alert(1)"), None);
    assert_eq!(
        extract_shared_url("just some plain text without links"),
        None
    );
}

#[test]
fn endpoint_validation_and_config_atomic_round_trip() {
    assert_eq!(
        normalize_endpoint("  http://127.0.0.1:7780/  "),
        Ok(DEFAULT_ENDPOINT.to_owned())
    );
    let https_err = normalize_endpoint("https://spool.tailnet.ts.net").expect_err("reject https");
    assert!(https_err.contains("TLS"));
    assert!(normalize_endpoint("ftp://127.0.0.1:7780").is_err());

    let dir = TempTestDir::new("config");
    let path = dir.path().join("spool_android_config.json");
    let mut saved = SandboxConfig {
        endpoint_url: "http://10.0.2.2:7780".to_owned(),
        bearer_token: Some("secret-token".to_owned()),
        appearance: AppearanceMode::Dark,
        local_setup_completed: true,
        manual_termux_mode: true,
        auto_grab_on_share: true,
        auto_transcribe_on_grab: true,
        ..SandboxConfig::default()
    };
    saved.profiles.clear();
    saved.active_profile_id.clear();
    save_config(&path, &saved).expect("save config");
    let mut expected = saved;
    expected.ensure_profiles();
    assert_eq!(load_config(&path), expected);
}

#[test]
fn http_client_health_auth_queue_grab_search_and_error_decoding() {
    let job_id = JobId::new();
    let media_id = MediaId::new();

    let health = ApiHealthResponse {
        status: "ok".to_owned(),
        version: "0.1.0".to_owned(),
        api_version: 1,
        tools_ready: true,
        active_jobs: 1,
        media_count: 2,
    };
    let queue = ApiQueueResponse {
        jobs: vec![sample_job(
            job_id,
            JobState::Downloading,
            Some("Demo Video"),
        )],
        progress: vec![ProgressEvent {
            job_id,
            state: JobState::Downloading,
            percent: Some(55),
            bytes_downloaded: 1_024,
            total_bytes: Some(2_048),
            speed_bytes_per_sec: Some(512),
            eta_seconds: Some(2),
            message: None,
        }],
    };
    let grab_resp = ApiJobResponse {
        job: sample_job(job_id, JobState::Queued, Some("Queued Demo")),
    };
    let lib_resp = ApiLibraryResponse {
        media: vec![sample_media(media_id, "Rust & Android")],
        summaries: vec![MediaSummaryMeta {
            media_id,
            has_transcript: true,
            clip_count: 1,
            transcript_updated_at_ms: None,
        }],
        transcript_hits: vec![ApiTranscriptHit {
            media_id,
            snippet: "...building with Rust and Rune...".to_owned(),
            timestamp_ms: Some(12_500),
        }],
    };
    let err_resp = ApiErrorBody {
        error: "invalid bearer token".to_owned(),
        code: "unauthorized".to_owned(),
        hint: None,
        retryable: None,
    };

    let (base_url, captured, server) = spawn_mock_server(vec![
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&health).expect("health json"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&queue).expect("queue json"),
        ),
        MockReply::json(
            202,
            "Accepted",
            serde_json::to_string(&grab_resp).expect("grab json"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&lib_resp).expect("library json"),
        ),
        MockReply::json(
            401,
            "Unauthorized",
            serde_json::to_string(&err_resp).expect("error json"),
        ),
    ]);

    let client = SpoolClient::new(&SandboxConfig {
        endpoint_url: base_url,
        bearer_token: Some("tok-123".to_owned()),
        appearance: AppearanceMode::System,
        ..SandboxConfig::default()
    })
    .expect("build client");

    assert_eq!(client.health().expect("health"), health);
    assert_eq!(client.queue(25).expect("queue"), queue);
    let grab_req = ApiGrabRequest {
        url: "https://example.com/watch?v=abc".to_owned(),
        preset: Some(Preset::Video1080p),
        quality: Some(VideoQuality::Fhd1080p),
        output_format: Some(OutputFormat::Mp4),
        auto_transcribe: false,
        force: false,
    };
    assert_eq!(client.grab(&grab_req).expect("grab"), grab_resp);
    assert_eq!(
        client
            .library(Some("rust & rune/android"), 20)
            .expect("library"),
        lib_resp
    );
    let err = client.doctor().expect_err("expected 401");
    assert_eq!(
        err,
        ClientError::Api {
            status: 401,
            code: "unauthorized".to_owned(),
            message: "invalid bearer token".to_owned(),
        }
    );

    server.join().expect("server thread");

    let reqs = captured.lock().expect("lock captured");
    assert_eq!(reqs.len(), 5);
    assert_eq!(reqs[0].request_line, "GET /v1/health HTTP/1.1");
    assert_eq!(
        find_header(&reqs[0], "authorization"),
        Some("Bearer tok-123")
    );
    assert_eq!(reqs[1].request_line, "GET /v1/queue?limit=25 HTTP/1.1");
    assert_eq!(reqs[2].request_line, "POST /v1/grab HTTP/1.1");
    assert!(reqs[2].body.contains("https://example.com/watch?v=abc"));
    assert_eq!(
        reqs[3].request_line,
        format!(
            "GET /v1/library?q={}&limit=20 HTTP/1.1",
            percent_encode_query_value("rust & rune/android")
        )
    );
    assert_eq!(reqs[4].request_line, "GET /v1/doctor HTTP/1.1");
}

#[test]
fn http_client_rejects_https_endpoint_cleanly() {
    let err = SpoolClient::new(&SandboxConfig {
        endpoint_url: "https://example.com:7780".to_owned(),
        bearer_token: None,
        appearance: AppearanceMode::System,
        ..SandboxConfig::default()
    })
    .expect_err("reject https");
    assert!(matches!(err, ClientError::InvalidConfig(_)));
    assert!(err.to_string().contains("TLS"));
}

#[test]
fn ui_tabs_safe_area_keyboard_inset_and_sandbox_presets() {
    let mut rt = Runtime::new(
        AppState::default(),
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    rt.set_safe_area([44.0, 0.0, 34.0, 0.0]);
    rt.set_keyboard_inset(280.0);
    rt.frame(0.0);

    // Header connection pill opens inline sandbox switcher; "Manage sandboxes..." jumps to Sandbox.
    let (cx, cy) = rt.find("header-connection-pill").expect("connection pill");
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    rt.frame(1.0 / 60.0);
    assert!(rt.state.sandbox_switcher_open);
    rt.click("switcher-manage-sandboxes");
    assert_eq!(rt.state.tab, Tab::Sandbox);
    assert!(!rt.state.sandbox_switcher_open);

    // Preset button fills emulator host URL (scroll down inside keyboard-shrunk viewport).
    rt.set_wheel_glide(false);
    for _ in 0..12 {
        if let Some((_, py)) = rt.find("preset-emulator-host")
            && py < METRICS.phone_h - 280.0 - METRICS.nav_h - METRICS.touch_h
        {
            break;
        }
        rt.wheel(METRICS.phone_w / 2.0, 260.0, -120.0);
        rt.frame(1.0 / 60.0);
    }
    rt.click("preset-emulator-host");
    assert_eq!(rt.state.endpoint_input.text, EMULATOR_ENDPOINT);

    // Switch back to Queue tab.
    let (qx, qy) = rt.find("tab-queue").expect("queue tab");
    rt.pointer_down(qx, qy);
    rt.pointer_up(qx, qy);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.tab, Tab::Queue);
}

#[test]
fn ui_grab_submission_and_share_prefill() {
    let job_id = JobId::new();
    let grab_resp = ApiJobResponse {
        job: sample_job(job_id, JobState::Queued, Some("Shared Video")),
    };
    let (base_url, _captured, _server) = spawn_mock_server(vec![
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&ApiHealthResponse {
                status: "ok".to_owned(),
                version: "0.1.0".to_owned(),
                api_version: 1,
                tools_ready: true,
                active_jobs: 0,
                media_count: 0,
            })
            .expect("health"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&ApiQueueResponse {
                jobs: Vec::new(),
                progress: Vec::new(),
            })
            .expect("queue"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&ApiLibraryResponse {
                media: Vec::new(),
                summaries: Vec::new(),
                transcript_hits: Vec::new(),
            })
            .expect("lib"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&ApiDoctorResponse {
                all_available: true,
                tools: vec![ToolStatus {
                    tool: ToolKind::YtDlp,
                    available: true,
                    version: Some("2026.01.01".to_owned()),
                    path: Some("/usr/bin/yt-dlp".to_owned()),
                    error: None,
                }],
                cookies: None,
            })
            .expect("doctor"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&ApiCookieStatusResponse {
                configured: false,
                valid: false,
                summary: "No cookies configured.".to_owned(),
            })
            .expect("cookies"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&MediaProbe {
                url: "https://youtu.be/test123".to_owned(),
                id: Some("test123".to_owned()),
                title: "Shared Video".to_owned(),
                uploader: Some("Channel".to_owned()),
                duration_seconds: Some(120),
                thumbnail_url: None,
                chapters: Vec::new(),
                formats: Vec::new(),
                subtitle_languages: Vec::new(),
            })
            .expect("probe"),
        ),
        MockReply::json(
            202,
            "Accepted",
            serde_json::to_string(&grab_resp).expect("grab"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&ApiQueueResponse {
                jobs: vec![grab_resp.job.clone()],
                progress: Vec::new(),
            })
            .expect("queue after grab"),
        ),
    ]);

    let dir = TempTestDir::new("grab");
    let cfg_path = dir.path().join("cfg.json");
    save_config(
        &cfg_path,
        &SandboxConfig {
            endpoint_url: base_url,
            bearer_token: None,
            appearance: AppearanceMode::System,
            ..SandboxConfig::default()
        },
    )
    .expect("save config");

    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let mut state = AppState::new_with_config_path(Some(cfg_path));
    state.set_waker(Arc::new(move || {
        wake_tx.send(()).ok();
    }));

    let mut rt = Runtime::new(
        state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    rt.frame(0.0);

    // Wait via waker channel for initial health/doctor refresh.
    for _ in 0..16 {
        rt.state.poll_backend(0.0, &mut rune::Tx::default());
        if matches!(rt.state.connection, ConnectionState::Connected { .. })
            && rt.state.doctor.is_some()
        {
            break;
        }
        wake_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker event wakeup");
    }
    assert!(matches!(
        rt.state.connection,
        ConnectionState::Connected { .. }
    ));

    // Incoming Android share prefills URL and navigates to Queue.
    rt.state.set_tab(Tab::Sandbox);
    let shared = SharedContent::new().with_text("Watch this https://youtu.be/test123");
    rt.state.handle_shared_content(&shared);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.tab, Tab::Queue);
    assert_eq!(rt.state.grab_url.text, "https://youtu.be/test123");

    // Tap Grab button and confirm job reaches state.
    let (gx, gy) = rt.find("grab-submit-button").expect("grab button");
    rt.pointer_down(gx, gy);
    rt.pointer_up(gx, gy);
    rt.frame(1.0 / 60.0);

    for _ in 0..16 {
        rt.state.poll_backend(0.0, &mut rune::Tx::default());
        if !rt.state.jobs.is_empty() {
            break;
        }
        wake_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("grab event wakeup");
    }
    assert_eq!(rt.state.jobs.len(), 1);
    assert_eq!(rt.state.jobs[0].id, job_id);
}

#[test]
fn ui_library_detail_opens_and_closes_on_escape() {
    let media_id = MediaId::new();
    let media = sample_media(media_id, "Deep Dive Episode");
    let mut state = AppState::default();
    state.tab = Tab::Library;
    state.media = vec![media.clone()];
    state.media_detail = Some(ApiMediaDetailResponse {
        media,
        transcript: Some(TranscriptRecord {
            media_id,
            language: "en".to_owned(),
            plain_text: "Hello from Spool.".to_owned(),
            segments: vec![TranscriptSegment {
                start_ms: 0,
                end_ms: 2_000,
                text: "Hello from Spool.".to_owned(),
            }],
            created_at_ms: 1_700_000_010_000,
        }),
        clips: Vec::new(),
    });

    let mut rt = Runtime::new(
        state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    rt.frame(0.0);

    let key = format!("media-card-{media_id}");
    let (mx, my) = rt.find(&key).expect("media card");
    rt.pointer_down(mx, my);
    rt.pointer_up(mx, my);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.selected_media_id, Some(media_id));
    assert!(rt.find("detail-back-button").is_some());

    // Android Back (Key::Escape) closes detail view instead of exiting.
    rt.key(KeyEvent {
        key: Key::Escape,
        mods: Mods::default(),
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.selected_media_id, None);
    assert!(rt.find("detail-back-button").is_none());
}

#[test]
fn quality_format_normalization_and_sandbox_switch_clears_state() {
    let mut state = AppState::default();
    state.set_quality(VideoQuality::AudioOnly);
    assert_eq!(state.output_format, OutputFormat::M4a);

    // Returning to video quality must reset audio-only output format to Auto.
    state.set_quality(VideoQuality::Fhd1080p);
    assert_eq!(state.output_format, OutputFormat::Auto);

    // Selecting MP4 after AudioOnly must restore Best video quality.
    state.set_output_format(OutputFormat::Mp3);
    assert_eq!(state.quality, VideoQuality::AudioOnly);
    state.set_output_format(OutputFormat::Mp4);
    assert_eq!(state.quality, VideoQuality::Best);

    // Switching sandboxes clears stale jobs, library items, and selected detail.
    let job_id = JobId::new();
    let media_id = MediaId::new();
    state.jobs.push(sample_job(job_id, JobState::Queued, None));
    state.media.push(sample_media(media_id, "Old Sandbox Item"));
    state.selected_media_id = Some(media_id);
    state.apply_emulator_preset();
    state.save_and_connect();
    assert!(state.jobs.is_empty());
    assert!(state.media.is_empty());
    assert_eq!(state.selected_media_id, None);
    assert_eq!(state.config.endpoint_url, EMULATOR_ENDPOINT);
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture file creation in TempTestDir"
)]
fn appearance_mode_config_round_trip_and_backwards_compat() {
    assert!(AppearanceMode::System.resolve_dark(true));
    assert!(!AppearanceMode::System.resolve_dark(false));
    assert!(AppearanceMode::Dark.resolve_dark(false));
    assert!(!AppearanceMode::Light.resolve_dark(true));

    let dir = TempTestDir::new("appearance");
    let legacy_path = dir.path().join("legacy.json");
    std::fs::write(&legacy_path, r#"{"endpoint_url":"http://127.0.0.1:7780"}"#)
        .expect("write legacy config");
    let loaded = load_config(&legacy_path);
    assert_eq!(loaded.appearance, AppearanceMode::System);

    let cfg_path = dir.path().join("modern.json");
    let light = SandboxConfig {
        endpoint_url: DEFAULT_ENDPOINT.to_owned(),
        bearer_token: None,
        appearance: AppearanceMode::Light,
        local_setup_completed: false,
        manual_termux_mode: false,
        auto_grab_on_share: false,
        auto_transcribe_on_grab: false,
        ..SandboxConfig::default()
    };
    save_config(&cfg_path, &light).expect("save light config");
    let raw = std::fs::read_to_string(&cfg_path).expect("read config json");
    assert!(raw.contains(r#""appearance": "light""#));
    assert_eq!(load_config(&cfg_path), light);
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture file creation in TempTestDir"
)]
fn export_path_sanitizes_and_prune_keeps_five_most_recent() {
    let dir = TempTestDir::new("exports");
    let p1 = build_export_path(dir.path(), "My Video: Part 1/2?", "/sandbox/file.WEBM");
    let p1_name = p1.file_name().and_then(|n| n.to_str()).expect("file name");
    assert!(p1_name.starts_with("My Video-Part 1-2-"), "{p1_name}");
    assert!(p1_name.ends_with(".webm"), "{p1_name}");

    let p2 = build_export_path(dir.path(), "My Video: Part 1/2?", "/sandbox/file.WEBM");
    assert_ne!(p1, p2, "repeated exports must use unique immutable paths");

    let no_ext = build_export_path(dir.path(), "No Ext", "/sandbox/media_blob");
    assert!(
        no_ext
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("No Ext-") && n.ends_with(".mp4"))
    );

    let cjk = "日本語タイトルテスト".repeat(20);
    let cjk_path = build_export_path(dir.path(), &cjk, "/sandbox/video.mp4");
    let cjk_name = cjk_path
        .file_name()
        .and_then(|n| n.to_str())
        .expect("utf8 cjk file name");
    assert!(
        cjk_name.len() < 240,
        "UTF-8 byte length must stay under NAME_MAX: {}",
        cjk_name.len()
    );

    let stale_tmp = dir.path().join(".spool-export-old.tmp");
    std::fs::write(&stale_tmp, b"abandoned").expect("write stale tmp");
    cleanup_stale_export_temps(dir.path());
    assert!(!stale_tmp.exists(), "startup cleanup must remove stale tmp");

    let hidden = dir.path().join(".in-progress.tmp");
    std::fs::write(&hidden, b"tmp").expect("write hidden");
    for i in 0..7u64 {
        let p = dir.path().join(format!("export-{i}.mp4"));
        let file = std::fs::File::create(&p).expect("create export");
        file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + i))
            .expect("set mtime");
    }
    let protected = dir.path().join("export-0.mp4");
    prune_export_dir(dir.path(), 5, Some(&protected));

    assert!(hidden.exists(), "hidden temp files must not be pruned");
    assert!(protected.exists(), "protected file must remain");
    let remaining_regular = std::fs::read_dir(dir.path())
        .expect("read dir")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_str().is_some_and(|n| !n.starts_with('.')))
        .count();
    assert_eq!(remaining_regular, 5);
}

#[test]
fn http_client_update_doctor_retry_clear_and_streaming_downloads() {
    let job_id = JobId::new();
    let media_id = MediaId::new();
    let clip_id = ClipId::new();

    let update_resp = ApiDoctorUpdateResponse {
        ok: true,
        message: Some("yt-dlp is up to date".to_owned()),
        error: None,
        doctor: ApiDoctorResponse {
            all_available: true,
            tools: vec![ToolStatus {
                tool: ToolKind::YtDlp,
                available: true,
                version: Some("2026.02.01".to_owned()),
                path: Some("/usr/bin/yt-dlp".to_owned()),
                error: None,
            }],
            cookies: None,
        },
    };
    let retry_resp = ApiJobResponse {
        job: sample_job(job_id, JobState::Queued, Some("Retried Job")),
    };
    let clear_resp = ApiClearQueueResponse { cleared: 2 };
    let media_bytes: Vec<u8> = (0..(96 * 1024 + 137)).map(|i| (i % 251) as u8).collect();
    let clip_bytes = b"clip-payload-bytes".to_vec();
    let not_found = ApiErrorBody {
        error: "media file missing".to_owned(),
        code: "not_found".to_owned(),
        hint: None,
        retryable: None,
    };

    let (base_url, captured, server) = spawn_mock_server(vec![
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&update_resp).expect("update json"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&retry_resp).expect("retry json"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&clear_resp).expect("clear json"),
        ),
        MockReply::bytes(200, "OK", "video/mp4", media_bytes.clone()),
        MockReply::bytes(200, "OK", "video/mp4", clip_bytes.clone()),
        MockReply::json(
            404,
            "Not Found",
            serde_json::to_string(&not_found).expect("error json"),
        ),
    ]);

    let client = SpoolClient::new(&SandboxConfig {
        endpoint_url: base_url,
        bearer_token: Some("tok-phase2".to_owned()),
        appearance: AppearanceMode::System,
        ..SandboxConfig::default()
    })
    .expect("build client");

    assert_eq!(client.update_doctor().expect("update doctor"), update_resp);
    assert_eq!(client.retry_job(job_id).expect("retry job"), retry_resp);
    assert_eq!(client.clear_queue().expect("clear queue"), clear_resp);

    let dir = TempTestDir::new("downloads");
    let media_dest = dir.path().join("media.mp4");
    let saved_media = client
        .download_media_file(media_id, &media_dest)
        .expect("download media");
    assert_eq!(saved_media, media_dest);
    assert_eq!(std::fs::read(&media_dest).expect("read media"), media_bytes);

    let clip_dest = dir.path().join("clip.mp4");
    let saved_clip = client
        .download_clip_file(clip_id, &clip_dest)
        .expect("download clip");
    assert_eq!(saved_clip, clip_dest);
    assert_eq!(std::fs::read(&clip_dest).expect("read clip"), clip_bytes);

    let missing_dest = dir.path().join("missing.mp4");
    let err = client
        .download_media_file(media_id, &missing_dest)
        .expect_err("expected 404");
    assert_eq!(
        err,
        ClientError::Api {
            status: 404,
            code: "not_found".to_owned(),
            message: "media file missing".to_owned(),
        }
    );
    assert!(!missing_dest.exists());

    let leftover_tmps = std::fs::read_dir(dir.path())
        .expect("read download dir")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(leftover_tmps, 0);

    server.join().expect("server thread");

    let reqs = captured.lock().expect("lock captured");
    assert_eq!(reqs.len(), 6);
    assert_eq!(reqs[0].request_line, "POST /v1/doctor/update HTTP/1.1");
    assert_eq!(
        reqs[1].request_line,
        format!("POST /v1/queue/{job_id}/retry HTTP/1.1")
    );
    assert_eq!(reqs[2].request_line, "POST /v1/queue/clear HTTP/1.1");
    assert_eq!(
        reqs[3].request_line,
        format!("GET /v1/media/{media_id}/file HTTP/1.1")
    );
    assert_eq!(
        reqs[4].request_line,
        format!("GET /v1/clips/{clip_id}/file HTTP/1.1")
    );
}

#[test]
fn ui_queue_pluralisation_retry_clear_and_tools_warning() {
    assert_eq!(job_count_label(0), "0 jobs");
    assert_eq!(job_count_label(1), "1 job");
    assert_eq!(job_count_label(2), "2 jobs");

    let active_id = JobId::new();
    let failed_id = JobId::new();
    let completed_id = JobId::new();

    let mut state = AppState::default();
    state.connection = ConnectionState::Connected {
        version: "0.1.0".to_owned(),
        tools_ready: false,
        active_jobs: 1,
        media_count: 0,
    };
    state.jobs = vec![sample_job(active_id, JobState::Downloading, Some("Active"))];

    let mut rt = Runtime::new(
        state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    rt.frame(0.0);

    assert!(rt.find("queue-tools-warning").is_some());
    assert!(rt.find("queue-update-ytdlp").is_some());
    assert!(rt.find("queue-open-sandbox").is_some());
    assert!(rt.find("queue-clear-button").is_none());
    assert!(rt.find(&format!("job-retry-{active_id}")).is_none());

    // Re-render with tools ready and both retryable + terminal jobs.
    let mut ready_state = AppState::default();
    ready_state.connection = ConnectionState::Connected {
        version: "0.1.0".to_owned(),
        tools_ready: true,
        active_jobs: 1,
        media_count: 0,
    };
    ready_state.jobs = vec![
        sample_job(active_id, JobState::Downloading, Some("Active")),
        sample_job(failed_id, JobState::Failed, Some("Failed")),
        sample_job(completed_id, JobState::Completed, Some("Done")),
    ];
    let mut rt_ready = Runtime::new(
        ready_state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    rt_ready.frame(0.0);

    assert!(rt_ready.find("queue-tools-warning").is_none());
    assert!(rt_ready.find("queue-clear-button").is_some());
    assert!(rt_ready.find(&format!("job-retry-{failed_id}")).is_some());
    assert!(
        rt_ready
            .find(&format!("job-retry-{completed_id}"))
            .is_none()
    );
}

#[test]
fn ui_sandbox_appearance_chips_and_update_button() {
    let mut state = AppState::default();
    state.tab = Tab::Sandbox;
    let mut rt = Runtime::new(
        state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    rt.frame(0.0);

    assert!(rt.find("sandbox-update-ytdlp").is_some());
    // Scroll down so Appearance chips sit inside the phone viewport above the bottom nav.
    rt.set_wheel_glide(false);
    for _ in 0..12 {
        if let Some((_, ly)) = rt.find("appearance-light")
            && ly < METRICS.phone_h - METRICS.nav_h - METRICS.touch_h
        {
            break;
        }
        rt.wheel(METRICS.phone_w / 2.0, 400.0, -120.0);
        rt.frame(1.0 / 60.0);
    }
    rt.click("appearance-light");
    assert_eq!(rt.state.config.appearance, AppearanceMode::Light);

    let (dx, dy) = rt.find("appearance-dark").expect("dark chip");
    rt.pointer_down(dx, dy);
    rt.pointer_up(dx, dy);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.config.appearance, AppearanceMode::Dark);
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture file creation in TempTestDir"
)]
fn ui_library_detail_share_buttons_and_export_triggers_share() {
    let media_id = MediaId::new();
    let clip_id = ClipId::new();
    let media = sample_media(media_id, "Exportable Episode");

    let mut state = AppState::default();
    state.tab = Tab::Library;
    state.selected_media_id = Some(media_id);
    state.media = vec![media.clone()];
    state.media_detail = Some(ApiMediaDetailResponse {
        media,
        transcript: None,
        clips: vec![ClipRecord {
            id: clip_id,
            media_id,
            start_seconds: 10,
            end_seconds: 30,
            file_path: "/sandbox/clips/clip1.mp4".to_owned(),
            created_at_ms: 1_700_000_020_000,
        }],
    });

    let mut rt = Runtime::new(
        state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    rt.frame(0.0);

    assert!(rt.find("detail-share-media").is_some());
    assert!(rt.find(&format!("clip-share-{clip_id}")).is_some());

    // Triggering cached local export dispatches Share action cleanly via poll_backend.
    let dir = TempTestDir::new("cached-share");
    let file_path = dir.path().join("exportable.mp4");
    std::fs::write(&file_path, b"mp4").expect("write cached media");
    rt.state.trigger_media_action(
        media_id,
        "Exportable Episode".to_owned(),
        file_path.to_string_lossy().into_owned(),
        ExportAction::Share,
    );
    let mut tx = rune::Tx::default();
    let _: bool = rt.state.poll_backend(0.0, &mut tx);
    assert!(rt.state.export_busy_target.is_none());
}

#[test]
fn termux_setup_command_upgrades_before_installing_packages() {
    let cmd = crate::config::TERMUX_SETUP_COMMAND;
    let upgrade_idx = cmd
        .find("pkg upgrade ")
        .expect("Termux setup command must run pkg upgrade before installing packages");
    let install_idx = cmd
        .find("pkg install ")
        .expect("Termux setup command must install media tools");
    assert!(
        upgrade_idx < install_idx,
        "pkg upgrade must precede pkg install to prevent libc++ ABI mismatches on Termux"
    );
    assert!(cmd.contains("allow-external-apps=true"));
    assert!(cmd.contains("DEBIAN_FRONTEND=noninteractive"));
    assert!(cmd.contains("DPkg::Lock::Timeout=15"));
    assert!(cmd.contains("--force-confold"));
    assert!(cmd.contains("yt-dlp-ejs"));
    assert!(cmd.contains("command -v spool"));
    assert!(
        cmd.contains("exec spool serve --bind 127.0.0.1:7780"),
        "Termux setup should exec spool serve in the active session (no nohup) so closing Termux stops it cleanly and Android preserves outbound networking"
    );
    assert!(
        !cmd.contains("nohup "),
        "nohup orphans spool serve after Termux closes, causing Android 15/16 APP_BACKGROUND network blocks"
    );
    assert!(
        !cmd.contains("termux-wake-lock"),
        "spool serve owns TermuxWakeLock exclusively; shell setup must not leak a wake lock"
    );
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture file creation in TempTestDir"
)]
fn host_status_json_round_trip_and_backwards_compat_defaults() {
    let dir = TempTestDir::new("host-status");
    let partial_path = dir.path().join("partial.json");
    std::fs::write(&partial_path, r#"{"termux_installed":true}"#).expect("write partial");
    let partial = load_host_status(&partial_path).expect("parse partial host_status");
    assert!(partial.termux_installed);
    assert!(!partial.termux_has_run_command);
    assert_eq!(partial.external_apps_status, ExternalAppsStatus::Unknown);
    assert_eq!(partial.probe_tools.spool, ToolProbeState::Unknown);
    assert!(!partial.bootstrap.running);

    let full = HostStatus {
        updated_at_ms: 1_700_000_123_000,
        termux_installed: true,
        termux_has_run_command: true,
        termux_version_name: Some("0.118.1".to_owned()),
        termux_permission_granted: true,
        termux_permission_denied: false,
        termux_battery_unrestricted: true,
        local_port_listening: true,
        external_apps_status: ExternalAppsStatus::Enabled,
        probe_tools: ToolProbeSummary {
            spool: ToolProbeState::Ok,
            python: ToolProbeState::Ok,
            ffmpeg: ToolProbeState::Ok,
            deno: ToolProbeState::Missing,
            yt_dlp: ToolProbeState::Broken,
            spool_version: Some("0.1.0".to_owned()),
        },
        bundled_spool_cli_available: true,
        bundled_spool_cli_sha256: Some("abc123".to_owned()),
        bootstrap: BootstrapStatus {
            running: true,
            current_step: "media_tools".to_owned(),
            completed_steps: vec!["preflight".to_owned(), "upgrade_termux".to_owned()],
            failed_step: None,
            last_error: None,
        },
        clipboard_url: Some("https://youtu.be/abc123".to_owned()),
        clipboard_seq: 4,
        last_media_save: MediaSaveStatus {
            seq: 2,
            file_name: Some("clip.mp4".to_owned()),
            ok: true,
            destination: Some("Movies/Spool".to_owned()),
            error: None,
        },
        ..HostStatus::default()
    };
    let full_path = dir.path().join("full.json");
    std::fs::write(
        &full_path,
        serde_json::to_vec(&full).expect("encode host status"),
    )
    .expect("write full");
    assert_eq!(load_host_status(&full_path), Some(full));
}

#[test]
fn onboarding_stage_transitions_and_gated_ui() {
    let config = SandboxConfig::default();
    let offline = ConnectionState::Offline {
        message: "Connection refused".to_owned(),
    };

    // 1. Missing Termux.
    let missing = HostStatus::default();
    assert_eq!(
        derive_onboarding_stage(&missing, &config, &offline, false),
        OnboardingStage::InstallTermux
    );

    // 2. Play Store Termux without RunCommandService.
    let play_store = HostStatus {
        termux_installed: true,
        termux_has_run_command: false,
        ..HostStatus::default()
    };
    assert_eq!(
        derive_onboarding_stage(&play_store, &config, &offline, false),
        OnboardingStage::InstallTermux
    );
    let mut state = AppState::from_config(config.clone());
    state.host_status = Some(play_store);
    state.connection = offline.clone();
    assert!(state.should_show_onboarding());
    let mut rt = Runtime::new(
        state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    rt.frame(0.0);
    assert!(rt.find("onboarding-screen").is_some());
    assert!(rt.find("bottom-nav").is_none());
    assert!(rt.find("error-banner").is_none());
    assert!(rt.find("onboarding-manual-mode").is_some());

    // Tapping manual mode moves Play Store Termux past InstallTermux to BatteryUnrestricted.
    let (mx, my) = rt.find("onboarding-manual-mode").expect("manual mode btn");
    rt.pointer_down(mx, my);
    rt.pointer_up(mx, my);
    rt.frame(1.0 / 60.0);
    assert!(rt.state.config.manual_termux_mode);
    assert_eq!(
        rt.state.onboarding_stage(),
        OnboardingStage::BatteryUnrestricted
    );
    assert!(rt.find("onboarding-stage-battery").is_some());

    // Skipping battery in manual mode jumps straight to InstallSandbox manual setup.
    let (sx, sy) = rt
        .find("onboarding-skip-battery")
        .expect("skip battery btn");
    rt.pointer_down(sx, sy);
    rt.pointer_up(sx, sy);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.onboarding_stage(), OnboardingStage::InstallSandbox);
    assert!(rt.find("onboarding-copy-manual-setup").is_some());

    // 3. Automatic mode: Permission denied -> Unlock -> 6-step resumable bootstrap.
    let perm_denied = HostStatus {
        termux_installed: true,
        termux_has_run_command: true,
        termux_battery_unrestricted: true,
        termux_permission_granted: false,
        termux_permission_denied: true,
        ..HostStatus::default()
    };
    assert_eq!(
        derive_onboarding_stage(&perm_denied, &config, &offline, false),
        OnboardingStage::GrantPermission
    );
    let mut perm_state = AppState::from_config(config.clone());
    perm_state.host_status = Some(perm_denied);
    let mut rt_perm = Runtime::new(
        perm_state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    rt_perm.frame(0.0);
    assert!(rt_perm.find("onboarding-permission-denied-note").is_some());
    assert!(rt_perm.find("onboarding-open-settings").is_some());

    // 4. Unlock Termux.
    let locked = HostStatus {
        termux_installed: true,
        termux_has_run_command: true,
        termux_battery_unrestricted: true,
        termux_permission_granted: true,
        external_apps_status: ExternalAppsStatus::Blocked,
        ..HostStatus::default()
    };
    assert_eq!(
        derive_onboarding_stage(&locked, &config, &offline, false),
        OnboardingStage::UnlockTermux
    );

    // 5. 6-step resumable bootstrap with failed step retry.
    let bootstrap_failed = HostStatus {
        termux_installed: true,
        termux_has_run_command: true,
        termux_battery_unrestricted: true,
        termux_permission_granted: true,
        external_apps_status: ExternalAppsStatus::Enabled,
        bootstrap: BootstrapStatus {
            running: false,
            current_step: "media_tools".to_owned(),
            completed_steps: vec!["preflight".to_owned(), "upgrade_termux".to_owned()],
            failed_step: Some("media_tools".to_owned()),
            last_error: Some("pkg install failed".to_owned()),
        },
        ..HostStatus::default()
    };
    assert_eq!(
        derive_onboarding_stage(&bootstrap_failed, &config, &offline, false),
        OnboardingStage::InstallSandbox
    );
    assert_eq!(
        bootstrap_failed.bootstrap.step_state(BOOTSTRAP_STEPS[0]),
        BootstrapStepState::Done
    );
    assert_eq!(
        bootstrap_failed.bootstrap.step_state(BOOTSTRAP_STEPS[2]),
        BootstrapStepState::Failed
    );
    assert_eq!(
        bootstrap_failed.bootstrap.failed_step_label(),
        Some("Media tools")
    );
    // Verify exact Kotlin TermuxHostStatus.kt wire step IDs match all 6 steps.
    let kotlin_done = BootstrapStatus {
        running: false,
        current_step: "done".to_owned(),
        completed_steps: vec![
            "preflight".to_owned(),
            "upgrade".to_owned(),
            "media_tools".to_owned(),
            "yt_dlp".to_owned(),
            "spool_binary".to_owned(),
            "start_server".to_owned(),
        ],
        failed_step: None,
        last_error: None,
    };
    for &step in BOOTSTRAP_STEPS {
        assert_eq!(
            kotlin_done.step_state(step),
            BootstrapStepState::Done,
            "step {} must match Kotlin wire ID",
            step.key
        );
    }
    let mut bs_state = AppState::from_config(config);
    bs_state.host_status = Some(bootstrap_failed);
    let mut rt_bs = Runtime::new(
        bs_state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    rt_bs.frame(0.0);
    assert!(rt_bs.find("onboarding-bootstrap-error").is_some());
    assert!(rt_bs.find("onboarding-bootstrap-button").is_some());

    // 6. Remote endpoint skips onboarding.
    let remote = SandboxConfig {
        endpoint_url: EMULATOR_ENDPOINT.to_owned(),
        ..SandboxConfig::default()
    };
    assert_eq!(
        derive_onboarding_stage(&missing, &remote, &offline, false),
        OnboardingStage::Complete
    );

    // Clicking "Connect to a remote Spool host instead" exits onboarding to Sandbox.
    let (rx, ry) = rt_bs.find("onboarding-remote-instead").expect("remote btn");
    rt_bs.pointer_down(rx, ry);
    rt_bs.pointer_up(rx, ry);
    rt_bs.frame(1.0 / 60.0);
    assert_eq!(rt_bs.state.tab, Tab::Sandbox);
    assert!(!rt_bs.state.should_show_onboarding());
    assert!(rt_bs.find("sandbox-screen").is_some());
    assert!(rt_bs.find("onboarding-screen").is_none());

    // Reopening and closing the setup guide keeps onboarding dismissed.
    rt_bs.update(|s, _| s.open_setup_guide());
    rt_bs.frame(1.0 / 60.0);
    assert!(rt_bs.find("onboarding-screen").is_some());
    rt_bs.update(|s, _| s.close_setup_guide());
    rt_bs.frame(1.0 / 60.0);
    assert!(rt_bs.find("sandbox-screen").is_some());
    assert!(rt_bs.find("onboarding-screen").is_none());
}

#[test]
fn local_setup_completed_auto_persists_and_skips_onboarding_on_offline_restart() {
    // HealthUpdated alone must enter Queue immediately without persisting local_setup_completed.
    let mut health_only = AppState::from_config(SandboxConfig {
        endpoint_url: DEFAULT_ENDPOINT.to_owned(),
        ..SandboxConfig::default()
    });
    health_only.host_status = Some(HostStatus::default());
    health_only.apply_event(BackendEvent::HealthUpdated(Ok(ApiHealthResponse {
        status: "ok".to_owned(),
        version: "0.1.0".to_owned(),
        api_version: 1,
        tools_ready: true,
        active_jobs: 0,
        media_count: 0,
    })));
    assert!(!health_only.config.local_setup_completed);
    assert!(!health_only.should_show_onboarding());

    let dir = TempTestDir::new("auto-complete");
    let cfg_path = dir.path().join("cfg.json");
    let host_path = dir.path().join("host_status.json");
    let (base_url, _captured, _server) = spawn_mock_server(vec![
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&ApiHealthResponse {
                status: "ok".to_owned(),
                version: "0.1.0".to_owned(),
                api_version: 1,
                tools_ready: true,
                active_jobs: 0,
                media_count: 0,
            })
            .expect("health"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&ApiQueueResponse {
                jobs: Vec::new(),
                progress: Vec::new(),
            })
            .expect("queue"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&ApiLibraryResponse {
                media: Vec::new(),
                summaries: Vec::new(),
                transcript_hits: Vec::new(),
            })
            .expect("lib"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&ApiDoctorResponse {
                all_available: true,
                tools: Vec::new(),
                cookies: None,
            })
            .expect("doctor"),
        ),
    ]);

    // Verify auto-persist logic on default endpoint after full doctor check returns all_available.
    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    save_config(
        &cfg_path,
        &SandboxConfig {
            endpoint_url: base_url,
            ..SandboxConfig::default()
        },
    )
    .expect("save cfg");
    let mut state = AppState::new_with_all_paths(Some(cfg_path.clone()), None, Some(host_path));
    state.set_waker(Arc::new(move || {
        wake_tx.send(()).ok();
    }));
    // Simulate default endpoint so auto-persist fires once verified doctor completes.
    state.config.endpoint_url = DEFAULT_ENDPOINT.to_owned();
    let mut tx = rune::Tx::default();
    for _ in 0..16 {
        state.poll_backend(0.0, &mut tx);
        if state.doctor.is_some() && state.config.local_setup_completed {
            break;
        }
        wake_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("doctor wakeup");
    }
    assert!(state.doctor.is_some());
    assert!(state.config.local_setup_completed);

    // Reload from disk (waiting briefly for async SaveConfig on the worker thread).
    let mut reloaded = load_config(&cfg_path);
    for _ in 0..50 {
        if reloaded.local_setup_completed {
            break;
        }
        if wake_rx.recv_timeout(Duration::from_millis(20))
            == Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        {
            break;
        }
        reloaded = load_config(&cfg_path);
    }
    assert!(
        reloaded.local_setup_completed,
        "local_setup_completed must persist to disk after verified doctor check"
    );

    // On subsequent offline restart with host_status present and default endpoint, onboarding is
    // skipped and Queue shows the calm waking card instead of the full setup wizard.
    let mut offline_config = reloaded;
    offline_config.endpoint_url = DEFAULT_ENDPOINT.to_owned();
    let mut offline_state = AppState::from_config(offline_config);
    offline_state.host_status = Some(HostStatus::default());
    offline_state.connection = ConnectionState::Offline {
        message: "Connection refused".to_owned(),
    };
    assert!(!offline_state.should_show_onboarding());

    let mut rt = Runtime::new(
        offline_state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    rt.frame(0.0);
    assert!(rt.find("queue-screen").is_some());
    assert!(rt.find("onboarding-screen").is_none());
    assert!(rt.find("queue-waking-card").is_some());
    assert!(rt.find("queue-start-termux").is_some());
}

#[test]
fn remote_endpoint_hides_stop_local_sandbox_and_ignores_shutdown() {
    let mut remote_state = AppState::from_config(SandboxConfig {
        endpoint_url: "http://100.64.0.10:7780".to_owned(),
        ..SandboxConfig::default()
    });
    remote_state.tab = Tab::Sandbox;
    remote_state.connection = ConnectionState::Connected {
        version: "0.1.0".to_owned(),
        tools_ready: true,
        active_jobs: 0,
        media_count: 0,
    };
    assert!(!remote_state.is_local_endpoint());

    // Calling shutdown_sandbox() on a remote endpoint must be a no-op.
    remote_state.shutdown_sandbox();
    assert!(!remote_state.shutdown_busy);
    assert!(remote_state.error.is_none());
    assert!(remote_state.notice.is_none());

    let mut rt = Runtime::new(
        remote_state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    rt.frame(0.0);
    assert!(rt.find("sandbox-stop-local").is_none());

    // Loopback aliases remain recognised as local.
    for local_url in [
        DEFAULT_ENDPOINT,
        "http://localhost:7780",
        "http://[::1]:7780",
    ] {
        let s = AppState::from_config(SandboxConfig {
            endpoint_url: local_url.to_owned(),
            ..SandboxConfig::default()
        });
        assert!(
            s.is_local_endpoint(),
            "{local_url} must be treated as local"
        );
    }
}

#[test]
fn http_client_shutdown_endpoint() {
    let shutdown_resp = ApiShutdownResponse {
        ok: true,
        message: "Spool server shutting down.".to_owned(),
    };
    let (base_url, captured, server) = spawn_mock_server(vec![MockReply::json(
        200,
        "OK",
        serde_json::to_string(&shutdown_resp).expect("shutdown json"),
    )]);

    let client = SpoolClient::new(&SandboxConfig {
        endpoint_url: base_url,
        bearer_token: Some("tok-stop".to_owned()),
        ..SandboxConfig::default()
    })
    .expect("build client");
    assert_eq!(client.shutdown().expect("shutdown"), shutdown_resp);
    server.join().expect("server thread");

    let reqs = captured.lock().expect("lock captured");
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].request_line, "POST /v1/shutdown HTTP/1.1");
    assert_eq!(
        find_header(&reqs[0], "authorization"),
        Some("Bearer tok-stop")
    );
}

#[test]
fn ui_dns_error_job_card_shows_battery_hint_and_haptics_emit() {
    let job_id = JobId::new();
    let mut failed_job = sample_job(job_id, JobState::Failed, Some("Podcast"));
    failed_job.error = Some("[Errno 7] No address associated with hostname".to_owned());

    let mut state = AppState::from_config(SandboxConfig {
        endpoint_url: DEFAULT_ENDPOINT.to_owned(),
        local_setup_completed: true,
        ..SandboxConfig::default()
    });
    state.host_status = Some(HostStatus {
        termux_battery_unrestricted: false,
        ..HostStatus::default()
    });
    state.connection = ConnectionState::Connected {
        version: "0.1.0".to_owned(),
        tools_ready: true,
        active_jobs: 0,
        media_count: 0,
    };
    state.jobs = vec![failed_job];

    let mut rt = Runtime::new(
        state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    rt.frame(0.0);
    assert!(
        rt.find(&format!("queue-job-battery-hint-{job_id}"))
            .is_some()
    );
    assert!(
        rt.find(&format!("queue-job-battery-btn-{job_id}"))
            .is_some()
    );

    // Switching tabs emits Selection haptic when poll_backend flushes to Rune Tx.
    let (sx, sy) = rt.find("tab-sandbox").expect("sandbox tab");
    rt.pointer_down(sx, sy);
    rt.pointer_up(sx, sy);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.tab, Tab::Sandbox);
    assert!(rt.find("sandbox-stop-local").is_some());
    assert!(rt.find("sandbox-open-setup-guide").is_some());
    assert!(rt.find("sandbox-termux-battery-row").is_some());
    rt.update(|s, tx| {
        s.poll_backend(0.0, tx);
    });
    assert_eq!(rt.take_haptics(), vec![Haptic::Selection]);

    // Advance past Rune's 30 ms same-kind haptic cooldown before verifying preset Selection.
    rt.frame(0.05);
    rt.state.apply_emulator_preset();
    rt.update(|s, tx| {
        s.poll_backend(0.05, tx);
    });
    assert_eq!(rt.take_haptics(), vec![Haptic::Selection]);

    // Successful Grab emits Impact(Light).
    let active_id = JobId::new();
    rt.state
        .apply_event(BackendEvent::GrabFinished(Ok(sample_job(
            active_id,
            JobState::Queued,
            Some("New Grab"),
        ))));
    rt.update(|s, tx| {
        s.poll_backend(0.0, tx);
    });
    assert_eq!(
        rt.take_haptics(),
        vec![Haptic::Impact(ImpactStrength::Light)]
    );

    // Transitioning an active job to Completed emits Notify(Success).
    rt.state
        .apply_event(BackendEvent::QueueUpdated(Ok(ApiQueueResponse {
            jobs: vec![sample_job(active_id, JobState::Completed, Some("New Grab"))],
            progress: Vec::new(),
        })));
    rt.update(|s, tx| {
        s.poll_backend(0.0, tx);
    });
    assert_eq!(
        rt.take_haptics(),
        vec![Haptic::Notify(HapticOutcome::Success)]
    );

    // Advance past Rune's 30 ms same-kind haptic cooldown before verifying Clip Notify(Success).
    rt.frame(0.10);
    let media_id = MediaId::new();
    rt.state.apply_event(BackendEvent::ClipFinished {
        media_id,
        result: Ok(ApiClipResponse {
            clip: ClipRecord {
                id: ClipId::new(),
                media_id,
                start_seconds: 0,
                end_seconds: 10,
                file_path: "/sandbox/clip.mp4".to_owned(),
                created_at_ms: 1_700_000_020_000,
            },
        }),
    });
    rt.update(|s, tx| {
        s.poll_backend(0.0, tx);
    });
    assert_eq!(
        rt.take_haptics(),
        vec![Haptic::Notify(HapticOutcome::Success)]
    );
}

#[test]
fn thumbnail_cache_evicts_least_recently_used_at_capacity_48() {
    let image_cache = ImageCache::new(Arc::new(|| {}));
    let make_img = |shade: u8| image_cache.rgba(1, 1, vec![shade, shade, shade, 255]);
    let mut cache = ThumbnailCache::default();
    assert_eq!(cache.capacity(), THUMBNAIL_CACHE_CAPACITY);
    assert_eq!(cache.capacity(), 48);

    for i in 0..48u8 {
        cache.insert(format!("k{i}"), make_img(i));
    }
    assert_eq!(cache.len(), 48);
    assert!(cache.contains("k0"));

    // Promote k0 so k1 becomes the least-recently-used entry.
    assert!(cache.get("k0").is_some());
    cache.insert("k48".to_owned(), make_img(48));

    assert_eq!(cache.len(), 48);
    assert!(cache.contains("k0"), "promoted entry must remain cached");
    assert!(!cache.contains("k1"), "LRU entry must be evicted");
    assert!(cache.contains("k48"), "newest entry must be cached");
}

#[test]
fn media_action_urls_percent_encode_fields() {
    let save_url = media_save_action_url("my clip 100%.mp4", "video/mp4", "Talk & Q/A");
    assert!(save_url.starts_with("https://spool-local.invalid/media/save?"));
    assert!(save_url.contains("file=my%20clip%20100%25.mp4"));
    assert!(save_url.contains("mime=video%2Fmp4"));
    assert!(save_url.contains("title=Talk%20%26%20Q%2FA"));

    let open_url = media_open_action_url("song #1.m4a", "audio/mp4");
    assert!(open_url.starts_with("https://spool-local.invalid/media/open?"));
    assert!(open_url.contains("file=song%20%231.m4a"));
    assert!(open_url.contains("mime=audio%2Fmp4"));
}

#[test]
fn http_client_wave2_probe_playlist_delete_and_thumbnails() {
    let media_id = MediaId::new();
    let job_id = JobId::new();
    let clip_id = ClipId::new();

    let probe = MediaProbe {
        url: "https://example.com/watch?v=1".to_owned(),
        id: Some("1".to_owned()),
        title: "Probe Title".to_owned(),
        uploader: Some("Channel".to_owned()),
        duration_seconds: Some(95),
        thumbnail_url: Some("http://example.com/thumb.jpg".to_owned()),
        chapters: Vec::new(),
        formats: vec![FormatDescriptor {
            format_id: "22".to_owned(),
            ext: "mp4".to_owned(),
            resolution: Some("1280x720".to_owned()),
            vcodec: Some("avc1".to_owned()),
            acodec: Some("mp4a".to_owned()),
            filesize_bytes: Some(5_000_000),
        }],
        subtitle_languages: vec!["en".to_owned()],
    };
    let playlist_resp = ApiPlaylistGrabResponse {
        jobs: vec![sample_job(job_id, JobState::Queued, Some("Ep 1"))],
        total_entries: 3,
    };
    let delete_resp = ApiDeleteResponse {
        ok: true,
        deleted: true,
        message: "deleted".to_owned(),
    };
    let thumb_bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

    let (base_url, captured, server) = spawn_mock_server(vec![
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&probe).expect("probe json"),
        ),
        MockReply::json(
            202,
            "Accepted",
            serde_json::to_string(&playlist_resp).expect("playlist json"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&delete_resp).expect("del media json"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&delete_resp).expect("del clip json"),
        ),
        MockReply::bytes(200, "OK", "image/png", thumb_bytes.clone()),
        MockReply::bytes(200, "OK", "image/png", thumb_bytes.clone()),
    ]);

    let client = SpoolClient::new(&SandboxConfig {
        endpoint_url: base_url,
        ..SandboxConfig::default()
    })
    .expect("client");

    assert_eq!(
        client
            .probe("https://example.com/watch?v=1")
            .expect("probe"),
        probe
    );
    assert_eq!(
        client
            .grab_playlist(&ApiPlaylistGrabRequest {
                url: "https://example.com/playlist?list=PL123".to_owned(),
                preset: Some(Preset::Video1080p),
                quality: Some(VideoQuality::Fhd1080p),
                output_format: Some(OutputFormat::Mp4),
                limit: Some(5),
                auto_transcribe: true,
            })
            .expect("grab playlist"),
        playlist_resp
    );
    assert_eq!(
        client.delete_media(media_id).expect("delete media"),
        delete_resp
    );
    assert_eq!(
        client.delete_clip(clip_id).expect("delete clip"),
        delete_resp
    );
    assert_eq!(
        client.fetch_media_thumbnail(media_id).expect("media thumb"),
        thumb_bytes
    );
    assert_eq!(
        client.fetch_job_thumbnail(job_id).expect("job thumb"),
        thumb_bytes
    );
    assert!(
        client
            .fetch_remote_thumbnail("https://cdn.example.com/thumb.jpg")
            .is_err(),
        "remote https thumbnails must fail gracefully without TLS connector"
    );

    server.join().expect("server");
    let reqs = captured.lock().expect("reqs");
    assert_eq!(reqs.len(), 6);
    assert_eq!(reqs[0].request_line, "POST /v1/probe HTTP/1.1");
    assert_eq!(reqs[1].request_line, "POST /v1/grab/playlist HTTP/1.1");
    assert_eq!(
        reqs[2].request_line,
        format!("DELETE /v1/library/{media_id} HTTP/1.1")
    );
    assert_eq!(
        reqs[3].request_line,
        format!("DELETE /v1/clips/{clip_id} HTTP/1.1")
    );
    assert_eq!(
        reqs[4].request_line,
        format!("GET /v1/media/{media_id}/thumbnail HTTP/1.1")
    );
    assert_eq!(
        reqs[5].request_line,
        format!("GET /v1/queue/{job_id}/thumbnail HTTP/1.1")
    );
}

#[test]
fn library_filters_sorting_storage_and_fts_snippet_jump() {
    let vid_id = MediaId::new();
    let aud_id = MediaId::new();
    let clip_id = ClipId::new();

    let mut video = sample_media(vid_id, "Big Video");
    video.file_path = "/sandbox/big.mp4".to_owned();
    video.size_bytes = 200_000_000;
    video.duration_seconds = Some(600);
    video.created_at_ms = 1_000;

    let mut audio = sample_media(aud_id, "Long Podcast");
    audio.file_path = "/sandbox/pod.m4a".to_owned();
    audio.size_bytes = 20_000_000;
    audio.duration_seconds = Some(3_600);
    audio.created_at_ms = 2_000;

    let mut state = AppState::default();
    state.tab = Tab::Library;
    state.media = vec![video, audio.clone()];
    state.summaries.insert(
        vid_id,
        MediaSummaryMeta {
            media_id: vid_id,
            has_transcript: false,
            clip_count: 2,
            transcript_updated_at_ms: None,
        },
    );
    state.summaries.insert(
        aud_id,
        MediaSummaryMeta {
            media_id: aud_id,
            has_transcript: true,
            clip_count: 0,
            transcript_updated_at_ms: None,
        },
    );
    state.transcript_hits.insert(
        aud_id,
        vec![ApiTranscriptHit {
            media_id: aud_id,
            snippet: "key quote about Rune".to_owned(),
            timestamp_ms: Some(45_000),
        }],
    );

    assert_eq!(state.total_library_bytes(), 220_000_000);
    assert_eq!(
        ui::storage_summary_label(state.media.len(), state.total_library_bytes()),
        "2 items · 209.8 MB"
    );

    // Filter checks.
    state.set_library_filter(LibraryFilter::Video);
    assert_eq!(
        state
            .visible_media()
            .iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        vec![vid_id]
    );
    state.set_library_filter(LibraryFilter::Audio);
    assert_eq!(
        state
            .visible_media()
            .iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        vec![aud_id]
    );
    state.set_library_filter(LibraryFilter::Transcripts);
    assert_eq!(
        state
            .visible_media()
            .iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        vec![aud_id]
    );
    state.set_library_filter(LibraryFilter::Clips);
    assert_eq!(
        state
            .visible_media()
            .iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        vec![vid_id]
    );

    // Sort checks.
    state.set_library_filter(LibraryFilter::All);
    state.set_library_sort(LibrarySort::Newest);
    assert_eq!(
        state
            .visible_media()
            .iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        vec![aud_id, vid_id]
    );
    state.set_library_sort(LibrarySort::Largest);
    assert_eq!(
        state
            .visible_media()
            .iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        vec![vid_id, aud_id]
    );
    state.set_library_sort(LibrarySort::Longest);
    assert_eq!(
        state
            .visible_media()
            .iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        vec![aud_id, vid_id]
    );

    // Tap FTS snippet -> opens detail with highlighted_timestamp_ms set.
    let mut rt = Runtime::new(
        state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h * 2.0),
        Env::new(true, 3.0),
    );
    rt.frame(0.0);
    let hit_key = format!("transcript-hit-{aud_id}-0");
    let (hx, hy) = rt.find(&hit_key).expect("transcript snippet hit");
    rt.pointer_down(hx, hy);
    rt.pointer_up(hx, hy);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.selected_media_id, Some(aud_id));
    assert_eq!(rt.state.highlighted_timestamp_ms, Some(45_000));

    // Attach detail for audio item and verify Save to Music + clip controls + NO "Download & Share".
    let detail = ApiMediaDetailResponse {
        media: audio,
        transcript: Some(TranscriptRecord {
            media_id: aud_id,
            language: "en".to_owned(),
            plain_text: "key quote about Rune".to_owned(),
            segments: vec![TranscriptSegment {
                start_ms: 45_000,
                end_ms: 50_000,
                text: "key quote about Rune".to_owned(),
            }],
            created_at_ms: 2_000,
        }),
        clips: vec![ClipRecord {
            id: clip_id,
            media_id: aud_id,
            start_seconds: 10,
            end_seconds: 25,
            file_path: "/sandbox/clip.m4a".to_owned(),
            created_at_ms: 2_100,
        }],
    };
    rt.update(|s, _| {
        s.media_detail = Some(detail);
    });
    rt.frame(1.0 / 60.0);

    assert!(rt.find("detail-hero-play").is_some());
    assert!(rt.find("detail-play-media").is_some());
    assert!(rt.find("detail-save-media").is_some());
    assert!(rt.find("detail-open-with-media").is_some());
    assert!(rt.find("detail-share-media").is_some());
    assert!(rt.find("detail-copy-link").is_some());
    assert!(rt.find("detail-delete-media").is_some());
    assert!(rt.find(&format!("clip-play-{clip_id}")).is_some());
    assert!(rt.find(&format!("clip-save-{clip_id}")).is_some());
    assert!(rt.find(&format!("clip-share-{clip_id}")).is_some());
    assert!(rt.find(&format!("clip-delete-{clip_id}")).is_some());

    // 2-step inline delete shows Confirm delete.
    let (dx, dy) = rt.find("detail-delete-media").expect("delete button");
    rt.pointer_down(dx, dy);
    rt.pointer_up(dx, dy);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.confirm_delete_media, Some(aud_id));
    assert!(rt.find("detail-confirm-delete-media").is_some());

    // Source guarantee: never use "Download & Share" anywhere in UI source.
    let library_src = include_str!("ui/library.rs");
    let queue_src = include_str!("ui/queue.rs");
    let sandbox_src = include_str!("ui/sandbox.rs");
    assert!(!library_src.contains("Download & Share"));
    assert!(!queue_src.contains("Download & Share"));
    assert!(!sandbox_src.contains("Download & Share"));
}

#[test]
fn smart_clipboard_pill_and_playlist_detection_and_dismissal() {
    assert!(is_playlist_url(
        "https://www.youtube.com/playlist?list=PL123"
    ));
    assert!(is_playlist_url(
        "https://www.youtube.com/watch?v=abc&list=PL123"
    ));
    assert!(!is_playlist_url("https://youtu.be/abc123"));

    let mut state = AppState::default();
    state.config.local_setup_completed = true;
    state.host_status = Some(HostStatus {
        clipboard_url: Some("https://www.youtube.com/watch?v=abc&list=PL123".to_owned()),
        clipboard_seq: 1,
        ..HostStatus::default()
    });
    assert_eq!(
        state.clipboard_suggestion(),
        Some("https://www.youtube.com/watch?v=abc&list=PL123")
    );

    let mut rt = Runtime::new(
        state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    rt.frame(0.0);
    assert!(rt.find("clipboard-grab-pill").is_some());

    // Accept fills grab_url and shows playlist 2-option choice.
    let (ax, ay) = rt.find("clipboard-accept-button").expect("accept pill");
    rt.pointer_down(ax, ay);
    rt.pointer_up(ax, ay);
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.grab_url.text,
        "https://www.youtube.com/watch?v=abc&list=PL123"
    );
    assert!(rt.find("clipboard-grab-pill").is_none());
    assert!(rt.find("playlist-choice-row").is_some());
    assert_eq!(rt.state.playlist_choice, PlaylistGrabChoice::SingleVideo);

    // Dismissing a new clipboard URL suppresses it permanently for that URL.
    rt.update(|s, _| {
        s.host_status = Some(HostStatus {
            clipboard_url: Some("https://youtu.be/dismiss-me".to_owned()),
            clipboard_seq: 2,
            ..HostStatus::default()
        });
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("clipboard-grab-pill").is_some());
    let (dx, dy) = rt.find("clipboard-dismiss-button").expect("dismiss pill");
    rt.pointer_down(dx, dy);
    rt.pointer_up(dx, dy);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("clipboard-grab-pill").is_none());
    assert_eq!(rt.state.clipboard_suggestion(), None);
}

#[test]
fn share_quick_grab_bar_and_capture_toggles_persist() {
    let mut state = AppState::default();
    let shared = SharedContent::new().with_text("https://youtu.be/quick123");
    state.handle_shared_content(&shared);
    assert_eq!(state.grab_url.text, "https://youtu.be/quick123");
    assert_eq!(
        state.share_quick_grab_url.as_deref(),
        Some("https://youtu.be/quick123")
    );

    let mut rt = Runtime::new(
        state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h * 2.0),
        Env::new(true, 3.0),
    );
    rt.frame(0.0);
    assert!(rt.find("share-quick-grab-bar").is_some());
    assert!(rt.find("quick-grab-1080p").is_some());
    assert!(rt.find("quick-grab-720p").is_some());
    assert!(rt.find("quick-grab-m4a").is_some());
    assert!(rt.find("quick-grab-best").is_some());

    // Capture preference switches in Sandbox tab toggle config flags.
    rt.update(|s, _| s.set_tab(Tab::Sandbox));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("sandbox-capture-card").is_some());
    assert!(rt.find("toggle-auto-grab-share").is_some());
    assert!(rt.find("toggle-auto-transcribe").is_some());
    rt.update(|s, _| {
        s.toggle_auto_grab_on_share();
        s.toggle_auto_transcribe_on_grab();
    });
    assert!(rt.state.config.auto_grab_on_share);
    assert!(rt.state.config.auto_transcribe_on_grab);
}

#[test]
fn export_path_collapses_consecutive_dots_for_wait_what() {
    let stem = sanitize_filename("Wait... What");
    assert!(!stem.contains(".."), "stem must not contain '..': {stem}");
    assert_eq!(stem, "Wait. What");

    let multi = sanitize_filename("a..b...c....d");
    assert!(!multi.contains(".."), "stem must not contain '..': {multi}");
    assert_eq!(multi, "a.b.c.d");

    let dir = TempTestDir::new("wait-what");
    let path = build_export_path(dir.path(), "Wait... What", "/sandbox/wait.mp4");
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .expect("file name");
    assert!(
        !name.contains(".."),
        "export name must not contain '..': {name}"
    );
    assert!(name.starts_with("Wait. What-"), "{name}");
    assert!(name.ends_with(".mp4"), "{name}");
}

#[test]
fn long_transcript_windows_around_highlighted_timestamp() {
    let media_id = MediaId::new();
    let media = sample_media(media_id, "Long Episode");
    let segments: Vec<TranscriptSegment> = (0..150u64)
        .map(|i| TranscriptSegment {
            start_ms: i * 1_000,
            end_ms: (i + 1) * 1_000,
            text: format!("Segment {i}"),
        })
        .collect();

    let mut state = AppState::default();
    state.tab = Tab::Library;
    state.selected_media_id = Some(media_id);
    state.highlighted_timestamp_ms = Some(135_000);
    state.media = vec![media.clone()];
    state.media_detail = Some(ApiMediaDetailResponse {
        media,
        transcript: Some(TranscriptRecord {
            media_id,
            language: "en".to_owned(),
            plain_text: "long transcript".to_owned(),
            segments,
            created_at_ms: 1_700_000_000_000,
        }),
        clips: Vec::new(),
    });

    let mut rt = Runtime::new(
        state,
        ui::view,
        (METRICS.phone_w, METRICS.phone_h * 4.0),
        Env::new(true, 3.0),
    );
    rt.frame(0.0);

    assert!(
        rt.find("transcript-seg-135").is_some(),
        "segment 135 must render when highlighted_timestamp_ms targets it"
    );
    assert!(rt.find("transcript-seg-0").is_none());
    assert!(rt.find("transcript-jump-bar").is_some());
    assert!(rt.find("transcript-show-from-start").is_some());

    let (rx, ry) = rt
        .find("transcript-show-from-start")
        .expect("show from start button");
    rt.pointer_down(rx, ry);
    rt.pointer_up(rx, ry);
    rt.frame(1.0 / 60.0);

    assert_eq!(rt.state.highlighted_timestamp_ms, None);
    assert!(rt.find("transcript-seg-0").is_some());
    assert!(rt.find("transcript-seg-135").is_none());
    assert!(rt.find("transcript-jump-bar").is_none());
}

#[test]
fn thumbnail_cache_touch_promotes_and_failed_set_is_bounded() {
    let image_cache = ImageCache::new(Arc::new(|| {}));
    let make_img = |shade: u8| image_cache.rgba(1, 1, vec![shade, shade, shade, 255]);
    let mut cache = ThumbnailCache::default();
    for i in 0..48u8 {
        cache.insert(format!("k{i}"), make_img(i));
    }
    // touch() must promote k0 so k1 is evicted on insert.
    cache.touch("k0");
    cache.insert("k48".to_owned(), make_img(48));
    assert!(cache.contains("k0"), "touch() must promote key to MRU");
    assert!(!cache.contains("k1"), "LRU entry must be evicted");

    let mut state = AppState::default();
    for i in 0..300 {
        state.apply_event(BackendEvent::ThumbnailLoaded {
            key: format!("media:{i}"),
            image: None,
        });
    }
    assert_eq!(state.failed_thumbnail_count(), 256);

    // Manual library refresh clears failed thumbnail keys so transient errors recover.
    state.refresh_library();
    assert_eq!(state.failed_thumbnail_count(), 0);
}

#[test]
fn partial_playlist_grab_shows_queued_of_total_and_keeps_url_on_error() {
    let mut state = AppState::default();
    let url = "https://www.youtube.com/playlist?list=PL123";
    state.grab_url = rune::TextEdit::new(url);

    // Error keeps grab_url intact.
    state.apply_event(BackendEvent::PlaylistGrabFinished(Err("boom".to_owned())));
    assert_eq!(state.grab_url.text, url);
    assert!(state.error.as_deref().is_some_and(|e| e.contains("boom")));

    // Partial success displays "Queued {queued} of {total} playlist items."
    let resp = ApiPlaylistGrabResponse {
        jobs: vec![
            sample_job(JobId::new(), JobState::Queued, Some("Ep 1")),
            sample_job(JobId::new(), JobState::Queued, Some("Ep 2")),
        ],
        total_entries: 5,
    };
    state.apply_event(BackendEvent::PlaylistGrabFinished(Ok(resp)));
    assert_eq!(
        state.notice.as_deref(),
        Some("Queued 2 of 5 playlist items.")
    );
    assert!(state.error.is_none());
}

#[test]
fn stale_probe_is_ignored_when_url_changes_or_mismatches() {
    let mut state = AppState::default();
    let url_a = "https://youtu.be/aaa111";
    let url_b = "https://youtu.be/bbb222";
    state.grab_url = rune::TextEdit::new(url_a);
    let mut tx = rune::Tx::default();
    let _: bool = state.poll_backend(0.0, &mut tx);

    // Stale result for url_b arriving while grab_url holds url_a must be ignored even at seq 0.
    let probe = MediaProbe {
        url: url_b.to_owned(),
        id: Some("bbb222".to_owned()),
        title: "Wrong Video".to_owned(),
        uploader: None,
        duration_seconds: Some(60),
        thumbnail_url: None,
        chapters: Vec::new(),
        formats: Vec::new(),
        subtitle_languages: Vec::new(),
    };
    state.apply_event(BackendEvent::ProbeFinished {
        seq: 0,
        url: url_b.to_owned(),
        result: Ok(probe.clone()),
    });
    assert_eq!(state.probe_state, crate::state::ProbeState::Idle);

    // Changing grab_url to url_b clears previous probe state and ignores url_a.
    state.grab_url = rune::TextEdit::new(url_b);
    let _: bool = state.poll_backend(0.1, &mut tx);
    state.apply_event(BackendEvent::ProbeFinished {
        seq: 1,
        url: url_a.to_owned(),
        result: Ok(probe),
    });
    assert_eq!(state.probe_state, crate::state::ProbeState::Idle);
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture file creation in TempTestDir"
)]
fn auto_grab_busy_guard_and_initial_last_media_save_seq() {
    let dir = TempTestDir::new("save-seq");
    let cfg_path = dir.path().join("cfg.json");
    let host_path = dir.path().join("host_status.json");
    let initial_host = HostStatus {
        last_media_save: MediaSaveStatus {
            seq: 7,
            file_name: Some("old.mp4".to_owned()),
            ok: true,
            destination: Some("Movies/Spool".to_owned()),
            error: None,
        },
        ..HostStatus::default()
    };
    std::fs::write(
        &host_path,
        serde_json::to_vec(&initial_host).expect("encode host"),
    )
    .expect("write host status");

    // Initial load seeds last_media_save_seq from host_status.json so historical seq does not replay.
    let mut state = AppState::new_with_all_paths(Some(cfg_path), None, Some(host_path));
    state.apply_event(BackendEvent::HostStatusUpdated(initial_host));
    assert!(
        state.notice.is_none(),
        "historical last_media_save.seq must not replay notice on relaunch"
    );

    // Busy auto-grab guard keeps quick-grab bar and gives accurate notice.
    state.config.auto_grab_on_share = true;
    state.connection = ConnectionState::Connected {
        version: "0.1.0".to_owned(),
        tools_ready: true,
        active_jobs: 1,
        media_count: 0,
    };
    state.grab_busy = true;
    let shared = SharedContent::new().with_text("https://youtu.be/busy123");
    state.handle_shared_content(&shared);
    assert_eq!(
        state.share_quick_grab_url.as_deref(),
        Some("https://youtu.be/busy123")
    );
    assert_eq!(
        state.notice.as_deref(),
        Some("Shared link ready. Tap Grab when the current request finishes.")
    );
}

#[test]
fn inline_player_controls_range_preview_and_teardown() {
    let mut player = InlinePlayer::default();
    assert!(!player.is_active_ticking());

    player.open_media(OpenMediaArgs {
        media_id: "media-1".to_owned(),
        target: None,
        title: "Sample Video".to_owned(),
        is_audio: false,
        duration_hint_secs: Some(120.0),
        local_path: None,
        stream_url: "http://127.0.0.1:7780/v1/media/1/file",
        bearer_token: None,
        auto_play: true,
    });
    assert!(player.is_loaded_for("media-1"));
    assert!(player.playing);
    assert!(player.is_active_ticking());
    assert_eq!(player.rate_label(), "1x");

    player.seek(250.0);
    assert_eq!(player.position_secs, 120.0);
    player.seek(-10.0);
    assert_eq!(player.position_secs, 0.0);
    player.seek_relative(15.0);
    assert_eq!(player.position_secs, 15.0);
    player.seek_relative(-20.0);
    assert_eq!(player.position_secs, 0.0);

    assert_eq!(player.cycle_rate(), 1.25);
    assert_eq!(player.rate_label(), "1.25x");
    assert_eq!(player.cycle_rate(), 1.5);
    assert_eq!(player.cycle_rate(), 2.0);
    assert_eq!(player.cycle_rate(), 0.75);
    assert_eq!(player.cycle_rate(), 1.0);

    player.toggle_fullscreen();
    assert!(player.fullscreen);

    player.play_range(10.0, Some(20.0));
    assert!(player.playing);
    assert_eq!(player.position_secs, 10.0);
    assert_eq!(player.preview_end_secs, Some(20.0));
    player.position_secs = 19.5;
    assert!(!player.sync_from_native());
    assert!(player.playing);
    player.position_secs = 20.5;
    assert!(player.sync_from_native());
    assert!(!player.playing);
    assert_eq!(player.position_secs, 20.0);
    assert!(player.preview_end_secs.is_none());

    player.stop();
    assert!(player.media_id.is_none());
    assert!(!player.playing);
    assert!(!player.fullscreen);
    assert!(!player.is_active_ticking());

    assert_eq!(spool_core::parse_timestamp_seconds("45"), Ok(45));
    assert_eq!(spool_core::parse_timestamp_seconds("01:30"), Ok(90));
    assert_eq!(spool_core::parse_timestamp_seconds("1:02:03"), Ok(3723));
    assert!(spool_core::parse_timestamp_seconds("bad").is_err());
    assert_eq!(format_clip_timestamp(90_000), "01:30");
    assert_eq!(format_player_time(3723.0), "1:02:03");
}

#[test]
fn inline_player_releases_decoder_in_background_bookmarks_and_stops_on_navigation_and_delete() {
    let media_id = MediaId::new();
    let clip_id = ClipId::new();
    let media = sample_media(media_id, "Clip Target");
    let clip = ClipRecord {
        id: clip_id,
        media_id,
        start_seconds: 5,
        end_seconds: 15,
        file_path: "/sandbox/clips/c1.mp4".to_owned(),
        created_at_ms: 1_700_000_020_000,
    };

    let mut state = AppState::from_config(SandboxConfig::default());
    state.tab = Tab::Library;
    state.media = vec![media.clone()];
    state.open_media_detail(media_id);
    state.play_media_inline(&media);
    state.player.seek(42.0);
    state.player.set_rate(1.5);
    assert!(state.player.playing);

    // H4: Background transition saves bookmark and releases player immediately.
    state.apply_host_status(HostStatus {
        app_in_background: true,
        ..HostStatus::default()
    });
    assert!(!state.player.is_loaded());
    assert!(!state.player.playing);
    assert_eq!(
        state.resume_bookmark,
        Some(crate::state::ResumeBookmark {
            target: InlinePlayerTarget::Media(media_id),
            position_secs: 42.0,
            rate: 1.5,
        })
    );

    // Resuming same media restores position and rate and clears bookmark.
    state.apply_host_status(HostStatus {
        app_in_background: false,
        ..HostStatus::default()
    });
    state.play_media_inline(&media);
    assert!(state.player.playing);
    assert!((state.player.position_secs - 42.0).abs() < 0.01);
    assert!((state.player.rate - 1.5).abs() < 0.01);
    assert!(state.resume_bookmark.is_none());

    // Closing detail stops and releases player.
    state.close_media_detail();
    assert!(state.player.media_id.is_none());

    // Incoming share stops active player.
    state.open_media_detail(media_id);
    state.play_media_inline(&media);
    assert!(state.player.is_loaded());
    state.handle_shared_content(&SharedContent::new().with_text("https://example.com/watch?v=99"));
    assert!(!state.player.is_loaded());
    assert_eq!(state.tab, Tab::Queue);

    // Switching tabs away from Library stops player.
    state.set_tab(Tab::Library);
    state.open_media_detail(media_id);
    state.play_media_inline(&media);
    state.set_tab(Tab::Queue);
    assert!(state.player.media_id.is_none());

    // Deleting the actively playing clip stops player.
    state.set_tab(Tab::Library);
    state.open_media_detail(media_id);
    state.play_clip_inline(&clip, &media.title);
    assert!(state.player.is_loaded_for(&format!("clip:{clip_id}")));
    state.apply_event(BackendEvent::ClipDeleted {
        media_id,
        clip_id,
        result: Ok(ApiDeleteResponse {
            ok: true,
            deleted: true,
            message: "deleted".to_owned(),
        }),
    });
    assert!(state.player.media_id.is_none());

    // Deleting actively playing media stops player and closes detail.
    state.play_media_inline(&media);
    state.apply_event(BackendEvent::MediaDeleted {
        media_id,
        result: Ok(ApiDeleteResponse {
            ok: true,
            deleted: true,
            message: "deleted".to_owned(),
        }),
    });
    assert!(state.player.media_id.is_none());
    assert!(state.selected_media_id.is_none());

    // H4: Never auto-play while app_in_background is true.
    state.media = vec![media.clone()];
    state.open_media_detail(media_id);
    state.auto_play_detail_media_id = Some(media_id);
    state.apply_host_status(HostStatus {
        app_in_background: true,
        ..HostStatus::default()
    });
    state.apply_event(BackendEvent::MediaDetailLoaded {
        media_id,
        result: Ok(ApiMediaDetailResponse {
            media,
            transcript: None,
            clips: Vec::new(),
        }),
    });
    assert!(!state.player.is_loaded());
    assert!(state.auto_play_detail_media_id.is_none());
}

#[test]
fn interactive_transcript_and_chapter_clipping_studio() {
    let media_id = MediaId::new();
    let media = sample_media(media_id, "Lecture");
    let mut state = AppState::from_config(SandboxConfig::default());
    state.tab = Tab::Library;
    state.media = vec![media];
    state.open_media_detail(media_id);

    state.select_transcript_segment(2);
    assert_eq!(state.selected_transcript_segment, Some(2));
    state.select_transcript_segment(2);
    assert_eq!(state.selected_transcript_segment, None);

    state.set_clip_start_from_segment(12_000);
    state.set_clip_end_from_segment(45_100);
    assert_eq!(state.clip_from.text, "00:12");
    // M8: end_ms rounds UP to whole seconds so selected speech is not clipped early.
    assert_eq!(state.clip_to.text, "00:46");

    // M8: invalid or inverted clip_to errors instead of unlimited preview.
    state.clip_to = rune::TextEdit::new("bad");
    state.preview_clip_range();
    assert!(state.error.is_some());
    state.clip_to = rune::TextEdit::new("00:05");
    state.preview_clip_range();
    assert!(state.error.is_some());
    state.clip_to = rune::TextEdit::new("00:46");
    state.preview_clip_range();
    assert!(state.error.is_none());

    state.jump_to_transcript_segment(30_000);
    assert!(state.player.playing);
    assert_eq!(state.player.position_secs, 30.0);

    // M7: clip playback translates playhead into parent media timeline.
    let clip = ClipRecord {
        id: ClipId::new(),
        media_id,
        start_seconds: 60,
        end_seconds: 120,
        file_path: "/sandbox/clips/c1.mp4".to_owned(),
        created_at_ms: 1_700_000_020_000,
    };
    state.play_clip_inline(&clip, "Lecture");
    state.player.position_secs = 5.0;
    state.set_clip_start_from_playhead();
    state.player.position_secs = 35.0;
    state.set_clip_end_from_playhead();
    assert_eq!(state.clip_from.text, "01:05");
    assert_eq!(state.clip_to.text, "01:35");

    state.apply_event(BackendEvent::DetailChaptersLoaded {
        media_id,
        chapters: vec![Chapter {
            title: "Intro".to_owned(),
            start_seconds: 0,
            end_seconds: Some(42),
        }],
    });
    state.select_chapter(0);
    assert_eq!(state.clip_from.text, "00:00");
    assert_eq!(state.clip_to.text, "00:42");
    assert_eq!(state.clip_title.text, "Intro");

    state.preview_chapter(0);
    assert!(state.player.playing);
    assert_eq!(state.player.position_secs, 0.0);
    assert_eq!(state.player.preview_end_secs, Some(42.0));
}

#[test]
fn notifications_throttling_lifecycle_and_idempotent_actions() {
    let dir = TempTestDir::new("notifications");
    let cfg_path = dir.path().join("cfg.json");
    let mut state = AppState::new_with_config_path(Some(cfg_path));
    // Cold launch must NEVER request POST_NOTIFICATIONS.
    assert!(
        !state
            .pending_open_urls
            .iter()
            .any(|u| u == NOTIFY_REQUEST_ACTION_URL)
    );
    assert!(!state.config.notification_permission_requested);

    // First grab requests permission once.
    state.grab_url = rune::TextEdit::new("https://example.com/watch?v=1");
    state.submit_grab();
    assert!(state.config.notification_permission_requested);
    assert_eq!(
        state.pending_open_urls.pop_front().as_deref(),
        Some(NOTIFY_REQUEST_ACTION_URL)
    );
    state.grab_busy = false;
    state.submit_grab();
    assert!(state.pending_open_urls.is_empty());

    // Throttled progress updates (>=5% or stage change), reconcile, complete, and clear transitions.
    let job_id = JobId::new();
    let media_id = MediaId::new();
    let job = sample_job(job_id, JobState::Downloading, Some("Clip Test"));
    state.apply_event(BackendEvent::QueueUpdated(Ok(ApiQueueResponse {
        jobs: vec![job.clone()],
        progress: vec![ProgressEvent {
            job_id,
            state: JobState::Downloading,
            percent: Some(10),
            bytes_downloaded: 100,
            total_bytes: Some(1000),
            speed_bytes_per_sec: None,
            eta_seconds: None,
            message: None,
        }],
    })));
    // M10: first queue snapshot for a generation emits /notify/reconcile.
    let job_id_str = job_id.to_string();
    assert_eq!(
        state.pending_open_urls.pop_front(),
        Some(notify_reconcile_action_url(
            LOCAL_PROFILE_ID,
            &[job_id_str.as_str()]
        ))
    );
    assert_eq!(
        state.pending_open_urls.pop_front(),
        Some(notify_progress_action_url(
            LOCAL_PROFILE_ID,
            &job_id_str,
            "Clip Test",
            Some(10),
            "downloading",
        ))
    );

    // +2% should be throttled (no URL emitted).
    state.apply_event(BackendEvent::QueueUpdated(Ok(ApiQueueResponse {
        jobs: vec![job.clone()],
        progress: vec![ProgressEvent {
            job_id,
            state: JobState::Downloading,
            percent: Some(12),
            bytes_downloaded: 120,
            total_bytes: Some(1000),
            speed_bytes_per_sec: None,
            eta_seconds: None,
            message: None,
        }],
    })));
    assert!(state.pending_open_urls.is_empty());

    // +5% emits progress again.
    state.apply_event(BackendEvent::QueueUpdated(Ok(ApiQueueResponse {
        jobs: vec![job],
        progress: vec![ProgressEvent {
            job_id,
            state: JobState::Downloading,
            percent: Some(17),
            bytes_downloaded: 170,
            total_bytes: Some(1000),
            speed_bytes_per_sec: None,
            eta_seconds: None,
            message: None,
        }],
    })));
    assert_eq!(state.pending_open_urls.len(), 1);
    state.pending_open_urls.clear();

    // Completion emits complete URL with profile_id and media_id.
    let mut done_job = sample_job(job_id, JobState::Completed, Some("Clip Test"));
    done_job.media_id = Some(media_id);
    state.apply_event(BackendEvent::QueueUpdated(Ok(ApiQueueResponse {
        jobs: vec![done_job],
        progress: Vec::new(),
    })));
    assert_eq!(
        state.pending_open_urls.pop_front(),
        Some(notify_complete_action_url(
            LOCAL_PROFILE_ID,
            &job_id_str,
            Some(&media_id.to_string()),
            "Clip Test",
        ))
    );

    // M10: Transition to Paused clears active progress notification.
    let job_id_pause = JobId::new();
    state.apply_event(BackendEvent::QueueUpdated(Ok(ApiQueueResponse {
        jobs: vec![sample_job(
            job_id_pause,
            JobState::Downloading,
            Some("Pause Me"),
        )],
        progress: Vec::new(),
    })));
    state.pending_open_urls.clear();
    state.apply_event(BackendEvent::QueueUpdated(Ok(ApiQueueResponse {
        jobs: vec![sample_job(job_id_pause, JobState::Paused, Some("Pause Me"))],
        progress: Vec::new(),
    })));
    assert_eq!(
        state.pending_open_urls.pop_front(),
        Some(notify_clear_action_url(
            LOCAL_PROFILE_ID,
            &job_id_pause.to_string(),
        ))
    );

    // Failed active job emits clear URL.
    let job_id_2 = JobId::new();
    state.apply_event(BackendEvent::QueueUpdated(Ok(ApiQueueResponse {
        jobs: vec![sample_job(job_id_2, JobState::Downloading, Some("Fail Me"))],
        progress: Vec::new(),
    })));
    state.pending_open_urls.clear();
    state.apply_event(BackendEvent::QueueUpdated(Ok(ApiQueueResponse {
        jobs: vec![sample_job(job_id_2, JobState::Failed, Some("Fail Me"))],
        progress: Vec::new(),
    })));
    assert_eq!(
        state.pending_open_urls.pop_front(),
        Some(notify_clear_action_url(
            LOCAL_PROFILE_ID,
            &job_id_2.to_string()
        ))
    );

    // Pending notification actions are idempotent by seq, acked after dispatch, and drained in order.
    state.media = vec![sample_media(media_id, "Ready Media")];
    state.pending_open_urls.clear();
    state.apply_host_status(HostStatus {
        pending_actions: vec![
            PendingNotificationAction {
                seq: 11,
                kind: "clip".to_owned(),
                profile_id: Some(LOCAL_PROFILE_ID.to_owned()),
                job_id: None,
                media_id: Some(media_id.to_string()),
            },
            PendingNotificationAction {
                seq: 10,
                kind: "play".to_owned(),
                profile_id: Some(LOCAL_PROFILE_ID.to_owned()),
                job_id: None,
                media_id: Some(media_id.to_string()),
            },
        ],
        ..HostStatus::default()
    });
    assert_eq!(state.tab, Tab::Library);
    assert_eq!(state.selected_media_id, Some(media_id));
    // M9: clip action sets focus_clip_studio and collapses transcript.
    assert!(state.focus_clip_studio);
    assert!(state.transcript_collapsed);
    assert_eq!(state.config.last_handled_action_seq, 11);
    assert_eq!(
        state.pending_open_urls.pop_front(),
        Some(notify_ack_action_url(10))
    );
    assert_eq!(
        state.pending_open_urls.pop_front(),
        Some(notify_ack_action_url(11))
    );

    // Replaying seq=10 must not re-open detail after closing.
    state.close_media_detail();
    state.apply_host_status(HostStatus {
        pending_actions: vec![PendingNotificationAction {
            seq: 10,
            kind: "play".to_owned(),
            profile_id: Some(LOCAL_PROFILE_ID.to_owned()),
            job_id: None,
            media_id: Some(media_id.to_string()),
        }],
        ..HostStatus::default()
    });
    assert!(state.selected_media_id.is_none());

    // Low Play toggle fix: "play" action must NEVER pause an already-playing item.
    state.apply_host_status(HostStatus {
        pending_actions: vec![PendingNotificationAction {
            seq: 12,
            kind: "play".to_owned(),
            profile_id: Some(LOCAL_PROFILE_ID.to_owned()),
            job_id: None,
            media_id: Some(media_id.to_string()),
        }],
        ..HostStatus::default()
    });
    assert!(state.player.playing);
    state.apply_host_status(HostStatus {
        pending_actions: vec![PendingNotificationAction {
            seq: 13,
            kind: "play".to_owned(),
            profile_id: Some(LOCAL_PROFILE_ID.to_owned()),
            job_id: None,
            media_id: Some(media_id.to_string()),
        }],
        ..HostStatus::default()
    });
    assert!(state.player.playing);

    // "open_queue" switches to Queue tab and stops playback.
    state.apply_host_status(HostStatus {
        pending_actions: vec![PendingNotificationAction {
            seq: 14,
            kind: "open_queue".to_owned(),
            profile_id: Some(LOCAL_PROFILE_ID.to_owned()),
            job_id: None,
            media_id: None,
        }],
        ..HostStatus::default()
    });
    assert_eq!(state.tab, Tab::Queue);
    assert!(!state.player.is_loaded());

    // Action for deleted profile is safely skipped and acked.
    state.pending_open_urls.clear();
    state.apply_host_status(HostStatus {
        pending_actions: vec![PendingNotificationAction {
            seq: 15,
            kind: "play".to_owned(),
            profile_id: Some("deleted-profile".to_owned()),
            job_id: None,
            media_id: Some(media_id.to_string()),
        }],
        ..HostStatus::default()
    });
    assert_eq!(state.config.last_handled_action_seq, 15);
    assert_eq!(
        state.pending_open_urls.pop_front(),
        Some(notify_ack_action_url(15))
    );
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture writes legacy config file into TempTestDir"
)]
fn multi_sandbox_profiles_migration_and_isolation() {
    let dir = TempTestDir::new("profiles");
    let cfg_path = dir.path().join("legacy.json");
    std::fs::write(
        &cfg_path,
        r#"{"endpoint_url":"http://100.64.0.9:7780","bearer_token":"secret-tok"}"#,
    )
    .expect("write legacy config");

    let loaded = load_config(&cfg_path);
    assert_eq!(loaded.profiles.len(), 2);
    assert_eq!(loaded.profiles[0].id, LOCAL_PROFILE_ID);
    assert_eq!(loaded.profiles[0].name, "This Phone");
    assert_eq!(loaded.active_profile_id, "remote");
    assert_eq!(loaded.active_profile_name(), "Remote Host");

    let mut state = AppState::from_config(loaded);
    state.cookies_input = rune::TextEdit::new("# Netscape HTTP Cookie File\nsecret");
    state.media = vec![sample_media(MediaId::new(), "Remote Item")];
    state.player.open_media(OpenMediaArgs {
        media_id: "m1".to_owned(),
        target: None,
        title: "Remote Item".to_owned(),
        is_audio: false,
        duration_hint_secs: Some(30.0),
        local_path: None,
        stream_url: "http://100.64.0.9:7780/v1/media/1/file",
        bearer_token: Some("secret-tok"),
        auto_play: true,
    });

    // Cannot delete built-in local profile.
    state.delete_profile(LOCAL_PROFILE_ID);
    assert!(
        state
            .config
            .profiles
            .iter()
            .any(|p| p.id == LOCAL_PROFILE_ID)
    );

    // M6: applying Emulator preset must NOT leak the remote profile's bearer token.
    state.apply_emulator_preset();
    assert_eq!(state.endpoint_input.text, EMULATOR_ENDPOINT);
    assert!(state.token_input.text.is_empty());

    // Switching profile emits clear_profile, stops player, clears media/cookies, and isolates endpoint.
    state.pending_open_urls.clear();
    state.connect_to_profile(LOCAL_PROFILE_ID);
    assert_eq!(
        state.pending_open_urls.pop_front(),
        Some(notify_clear_profile_action_url("remote"))
    );
    assert_eq!(state.config.endpoint_url, DEFAULT_ENDPOINT);
    assert_eq!(state.config.active_profile_id, LOCAL_PROFILE_ID);
    assert!(state.player.media_id.is_none());
    assert!(state.media.is_empty());
    assert!(state.cookies_input.text.is_empty());

    // M5: legacy config with DEFAULT_ENDPOINT preserves bearer_token on local profile.
    let local_cfg_path = dir.path().join("legacy-local.json");
    std::fs::write(
        &local_cfg_path,
        r#"{"endpoint_url":"http://127.0.0.1:7780","bearer_token":"local-secret"}"#,
    )
    .expect("write legacy local config");
    let local_loaded = load_config(&local_cfg_path);
    assert_eq!(
        local_loaded.profiles[0].bearer_token.as_deref(),
        Some("local-secret")
    );

    // Delete non-local profile.
    state.delete_profile("remote");
    assert_eq!(state.config.profiles.len(), 1);

    // Add a new named profile and verify JSON never contains cookies.
    state.new_profile_form();
    state.profile_name_input = rune::TextEdit::new("MacBook");
    state.endpoint_input = rune::TextEdit::new("http://192.168.1.50:7780");
    state.save_and_connect();
    assert_eq!(state.config.active_profile_name(), "MacBook");
    assert!(state.config.profiles.iter().any(|p| p.name == "MacBook"));
    let encoded = serde_json::to_string(&state.config).expect("encode config");
    assert!(!encoded.contains("cookies_txt"));
    assert!(!encoded.contains("Netscape"));
}

#[test]
fn cookies_client_roundtrip_and_state_clearing() {
    let status_configured = ApiCookieStatusResponse {
        configured: true,
        valid: true,
        summary: "2 valid cookies for youtube.com".to_owned(),
    };
    let status_cleared = ApiCookieStatusResponse {
        configured: false,
        valid: false,
        summary: "No cookies configured.".to_owned(),
    };
    let (base_url, captured, server) = spawn_mock_server(vec![
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&status_cleared).expect("json"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&status_configured).expect("json"),
        ),
        MockReply::json(
            200,
            "OK",
            serde_json::to_string(&status_cleared).expect("json"),
        ),
    ]);

    let client = SpoolClient::new(&SandboxConfig {
        endpoint_url: base_url,
        ..SandboxConfig::default()
    })
    .expect("client");

    let initial = client.cookies_status().expect("GET cookies");
    assert!(!initial.configured);
    let imported = client
        .import_cookies(
            "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t1999999999\tSID\tabc",
        )
        .expect("POST cookies/import");
    assert!(imported.configured && imported.valid);
    let cleared = client.clear_cookies().expect("DELETE cookies");
    assert!(!cleared.configured);
    server.join().expect("server thread");

    let reqs = captured.lock().expect("reqs");
    assert_eq!(reqs[0].request_line, "GET /v1/cookies HTTP/1.1");
    assert_eq!(reqs[1].request_line, "POST /v1/cookies/import HTTP/1.1");
    assert!(reqs[1].body.contains("cookies_txt"));
    assert_eq!(reqs[2].request_line, "DELETE /v1/cookies HTTP/1.1");

    // Verify stale-generation & stale-seq CookiesLoaded are discarded, silent Fetch preserves
    // cookies_input, and explicit Import clears input.
    let mut state = AppState::from_config(SandboxConfig {
        profiles: vec![SandboxProfile::local_default()],
        ..SandboxConfig::default()
    });
    state.cookies_input = rune::TextEdit::new("raw-cookie-value").secure();
    state.apply_event(BackendEvent::CookiesLoaded {
        generation: 999,
        request_seq: 0,
        op: CookieOpKind::Import,
        result: Ok(status_configured.clone()),
    });
    assert!(state.cookies_status.is_none());
    assert_eq!(state.cookies_input.text, "raw-cookie-value");

    // Silent fetch preserves user's pasted draft.
    state.apply_event(BackendEvent::CookiesLoaded {
        generation: 1,
        request_seq: 0,
        op: CookieOpKind::Fetch,
        result: Ok(status_configured.clone()),
    });
    assert!(state.cookies_status.as_ref().is_some_and(|s| s.configured));
    assert_eq!(state.cookies_input.text, "raw-cookie-value");
    assert!(state.notice.is_none());

    // Explicit import completion clears input and sets notice.
    state.cookies_busy = true;
    state.apply_event(BackendEvent::CookiesLoaded {
        generation: 1,
        request_seq: 0,
        op: CookieOpKind::Import,
        result: Ok(status_configured),
    });
    assert!(state.cookies_input.text.is_empty());
    assert!(state.cookies_input.is_secure());
    assert_eq!(state.notice.as_deref(), Some("Browser cookies imported."));

    // Low Debug redaction: ImportCookies must never print raw cookie contents.
    let debug_str = format!(
        "{:?}",
        BackendCommand::ImportCookies {
            generation: 1,
            request_seq: 2,
            cookies_txt: "SUPER_SECRET_SID=abc123\n".to_owned(),
        }
    );
    assert!(!debug_str.contains("SUPER_SECRET_SID"));
    assert!(debug_str.contains("<redacted>"));

    state.connect_to_profile(LOCAL_PROFILE_ID);
    assert!(state.cookies_status.is_none());
    assert!(state.cookies_input.text.is_empty());
}

#[test]
fn wave3c_cookies_textarea_preserves_multiline_tabs_and_fullscreen_back() {
    // H1: secure TextArea preserves multiline Netscape cookies.txt including trailing tabs.
    let mut rt = Runtime::new(
        AppState::from_config(SandboxConfig::default()),
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    rt.state.set_tab(Tab::Sandbox);
    rt.frame(0.0);

    let area = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("sandbox-cookies-input"))
        .expect("sandbox-cookies-input TextArea rendered");
    rt.pointer_down(area.rect[0] + 20.0, area.rect[1] + 20.0);
    rt.pointer_up(area.rect[0] + 20.0, area.rect[1] + 20.0);
    rt.frame(0.0);
    assert!(rt.state.cookies_input.is_secure());

    let netscape_sample = "# Netscape HTTP Cookie File\n.example.com\tTRUE\t/\tTRUE\t0\tEMPTY\t";
    rt.paste(netscape_sample);
    rt.frame(0.0);
    assert_eq!(rt.state.cookies_input.text, netscape_sample);

    // Fullscreen overlay renders cleanly and Escape/Back exits fullscreen before detail.
    let media_id = MediaId::new();
    let media = sample_media(media_id, "Fullscreen Test");
    let mut fs_rt = Runtime::new(
        AppState::from_config(SandboxConfig::default()),
        ui::view,
        (METRICS.phone_w, METRICS.phone_h),
        Env::new(true, 3.0),
    );
    fs_rt.state.set_tab(Tab::Library);
    fs_rt.state.media = vec![media.clone()];
    fs_rt.state.open_media_detail(media_id);
    fs_rt.state.play_media_inline(&media);
    fs_rt.state.toggle_player_fullscreen();
    assert!(fs_rt.state.player.fullscreen);
    fs_rt.frame(0.0);
    assert!(
        fs_rt
            .elements()
            .into_iter()
            .any(|e| e.key.as_deref() == Some("player-fullscreen-overlay"))
    );
    assert!(fs_rt.state.handle_back());
    assert!(!fs_rt.state.player.fullscreen);
    assert_eq!(fs_rt.state.selected_media_id, Some(media_id));

    // Chapter cache evicts beyond 32 entries.
    for i in 0..40 {
        fs_rt.state.apply_event(BackendEvent::DetailChaptersLoaded {
            media_id: MediaId::new(),
            chapters: vec![Chapter {
                title: format!("Ch {i}"),
                start_seconds: 0,
                end_seconds: Some(10),
            }],
        });
    }
    assert_eq!(fs_rt.state.chapter_cache_len(), 32);
}

#[test]
fn wave3c_ui_views_render_cleanly_in_dark_and_light() {
    let media_id = MediaId::new();
    let media = sample_media(media_id, "Wave 3C Preview");
    let mut state = AppState::from_config(SandboxConfig::default());
    state.media = vec![media.clone()];
    state.sandbox_switcher_open = true;
    state.cookies_status = Some(ApiCookieStatusResponse {
        configured: true,
        valid: true,
        summary: "1 valid cookie".to_owned(),
    });

    for dark in [true, false] {
        state.config.appearance = if dark {
            AppearanceMode::Dark
        } else {
            AppearanceMode::Light
        };

        // Queue with switcher drawer open.
        state.tab = Tab::Queue;
        let mut queue_rt = Runtime::new(
            AppState::from_config(state.config.clone()),
            ui::view,
            (METRICS.phone_w, METRICS.phone_h),
            Env::new(dark, 3.0),
        );
        queue_rt.state.media = vec![media.clone()];
        queue_rt.state.sandbox_switcher_open = true;
        queue_rt.state.cookies_status = state.cookies_status.clone();
        queue_rt.frame(0.0);

        // Library detail with inline player controls, chapters, and clip studio.
        queue_rt.state.tab = Tab::Library;
        queue_rt.state.sandbox_switcher_open = false;
        queue_rt.state.open_media_detail(media_id);
        queue_rt.state.play_media_inline(&media);
        queue_rt.state.detail_chapters = vec![Chapter {
            title: "Part 1".to_owned(),
            start_seconds: 0,
            end_seconds: Some(60),
        }];
        queue_rt.state.focus_clip_studio = true;
        queue_rt.frame(0.0);

        // Sandbox tab with profiles and cookies cards.
        queue_rt.state.set_tab(Tab::Sandbox);
        queue_rt.frame(0.0);
    }
}

#[test]
fn update_doctor_and_retry_queues_retry_only_on_success_and_clears_on_switch() {
    let job_id = JobId::new();
    let mut state = AppState::from_config(SandboxConfig::default());

    // Recording pending retry when update succeeds.
    state.pending_retry_after_update = Some(job_id);
    state.doctor_update_busy = true;
    state.apply_event(BackendEvent::DoctorUpdateFinished(Ok(
        ApiDoctorUpdateResponse {
            ok: true,
            message: Some("Updated to nightly".to_owned()),
            error: None,
            doctor: ApiDoctorResponse {
                all_available: true,
                tools: Vec::new(),
                cookies: None,
            },
        },
    )));
    assert!(!state.doctor_update_busy);
    assert!(state.pending_retry_after_update.is_none());
    assert_eq!(
        state.notice.as_deref(),
        Some("yt-dlp updated. Job queued for retry.")
    );

    // Failed update clears pending retry and reports error without retrying.
    state.pending_retry_after_update = Some(job_id);
    state.doctor_update_busy = true;
    state.apply_event(BackendEvent::DoctorUpdateFinished(Ok(
        ApiDoctorUpdateResponse {
            ok: false,
            message: None,
            error: Some("network unreachable".to_owned()),
            doctor: ApiDoctorResponse {
                all_available: false,
                tools: Vec::new(),
                cookies: None,
            },
        },
    )));
    assert!(!state.doctor_update_busy);
    assert!(state.pending_retry_after_update.is_none());
    assert_eq!(state.error.as_deref(), Some("network unreachable"));

    // Sandbox switch clears pending retry.
    state.pending_retry_after_update = Some(job_id);
    state.connect_to_profile(LOCAL_PROFILE_ID);
    assert!(state.pending_retry_after_update.is_none());
}

#[test]
fn persisted_media_chapters_populate_detail_immediately_without_network_probe() {
    let media_id = MediaId::new();
    let mut media = sample_media(media_id, "Offline Chaptered Talk");
    media.chapters = vec![
        Chapter {
            title: "Intro".to_owned(),
            start_seconds: 0,
            end_seconds: Some(45),
        },
        Chapter {
            title: "Splat Engine".to_owned(),
            start_seconds: 45,
            end_seconds: Some(185),
        },
    ];

    let mut state = AppState::from_config(SandboxConfig::default());
    state.selected_media_id = Some(media_id);
    state.apply_event(BackendEvent::MediaDetailLoaded {
        media_id,
        result: Ok(ApiMediaDetailResponse {
            media: media.clone(),
            transcript: None,
            clips: Vec::new(),
        }),
    });
    assert_eq!(state.detail_chapters, media.chapters);
    assert_eq!(state.chapter_cache_len(), 1);
}
