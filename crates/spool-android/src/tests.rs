//! Unit, HTTP client integration, manifest sanity, and Rune UI tests for `spool-android`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::client::{ClientError, SpoolClient, percent_encode_query_value};
use crate::config::{
    DEFAULT_ENDPOINT, EMULATOR_ENDPOINT, SandboxConfig, extract_shared_url, load_config,
    normalize_endpoint, save_config,
};
use crate::state::{AppState, ConnectionState, Tab};
use crate::theme::METRICS;
use crate::ui;
use rune::{Env, Key, KeyEvent, Mods, Runtime, SharedContent};
use spool_protocol::{
    ApiDoctorResponse, ApiErrorBody, ApiGrabRequest, ApiHealthResponse, ApiJobResponse,
    ApiLibraryResponse, ApiMediaDetailResponse, ApiQueueResponse, BrowserCookies, JobId, JobRecord,
    JobState, MediaId, MediaRecord, MediaSummaryMeta, OutputFormat, Preset, ProgressEvent,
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
        title: title.to_owned(),
        uploader: Some("Example Author".to_owned()),
        duration_seconds: Some(185),
        file_path: "/sandbox/media/xyz.mp4".to_owned(),
        codec: Some("h264".to_owned()),
        size_bytes: 12_345_678,
        thumbnail_path: None,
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
    body: String,
}

impl MockReply {
    fn json(status: u16, reason: &'static str, body: String) -> Self {
        Self {
            status,
            reason,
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
            let response = format!(
                "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply.status,
                reply.reason,
                reply.body.len(),
                reply.body
            );
            stream.write_all(response.as_bytes()).expect("write reply");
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
    let activity_tag = manifest
        .split_once("<activity")
        .and_then(|(_, rest)| rest.split_once('>'))
        .expect("<activity> tag present")
        .0;
    assert!(
        activity_tag.contains(r#"android:name="dev.rune.RuneActivity""#)
            && activity_tag.contains(r#"android:hardwareAccelerated="false""#)
            && activity_tag.contains(r#"android:launchMode="singleTask""#)
            && activity_tag.contains(r#"android:windowSoftInputMode="adjustNothing""#),
        "RuneActivity flags must match Rune Android requirements"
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
    let saved = SandboxConfig {
        endpoint_url: "http://10.0.2.2:7780".to_owned(),
        bearer_token: Some("secret-token".to_owned()),
    };
    save_config(&path, &saved).expect("save config");
    assert_eq!(load_config(&path), saved);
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
    };
    let err_resp = ApiErrorBody {
        error: "invalid bearer token".to_owned(),
        code: "unauthorized".to_owned(),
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
    })
    .expect("build client");

    assert_eq!(client.health().expect("health"), health);
    assert_eq!(client.queue(25).expect("queue"), queue);
    let grab_req = ApiGrabRequest {
        url: "https://example.com/watch?v=abc".to_owned(),
        preset: Some(Preset::Video1080p),
        quality: Some(VideoQuality::Fhd1080p),
        output_format: Some(OutputFormat::Mp4),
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

    // Header connection pill jumps to Sandbox tab.
    let (cx, cy) = rt.find("header-connection-pill").expect("connection pill");
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.tab, Tab::Sandbox);

    // Preset button fills emulator host URL.
    let (px, py) = rt.find("preset-emulator-host").expect("emulator preset");
    rt.pointer_down(px, py);
    rt.pointer_up(px, py);
    rt.frame(1.0 / 60.0);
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
            })
            .expect("doctor"),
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
        },
    )
    .expect("save config");

    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let state = AppState::new_with_config_path(Some(cfg_path));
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
