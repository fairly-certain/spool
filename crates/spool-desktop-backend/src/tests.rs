//! Unit tests for `spool-desktop-backend` (Rune-free).

use std::collections::HashMap;
#[cfg(unix)]
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, mpsc};
#[cfg(unix)]
use std::time::Duration;

use spool_protocol::{
    AppearanceMode, BrowserCookies, CookiePolicy, CookieSource, EventKind, JobId, JobRecord,
    JobState, OutputFormat, Preset, VideoQuality,
};
use spool_store::SpoolStore;

use crate::cookies::{
    load_cookie_auth_domains, load_cookie_config, load_persisted_settings,
    managed_cookie_file_path, prepare_job_requeue, remember_cookie_auth_domain,
};
use crate::downloads::{
    ActiveJobGuard, CancelMap, DownloadWork, MAX_CONCURRENT_DOWNLOADS, STOP_CANCEL, StopModeMap,
    WorkerWork, check_queued_work_stopped, register_cancel_state, set_stop_state,
};
use crate::ipc::EventPushHub;
#[cfg(unix)]
use crate::ipc::{run_notify_socket, wake_notify_socket};
use crate::media::build_clip_output_path;
use crate::thumbs::{ThumbCache, ThumbDecoder};
use crate::{
    BackendCommand, LocalTranscriber, SETTING_APPEARANCE, SETTING_COOKIE_FILE,
    SETTING_COOKIE_POLICY, SETTING_COOKIE_PROFILE, SETTING_COOKIES, SETTING_FORMAT,
    SETTING_QUALITY, SETTING_TRANSCRIBER, SharedLog, SpoolPaths, ensure_private_dir,
};

fn noop_log() -> SharedLog {
    Arc::new(|_| {})
}

struct FakeThumbDecoder {
    decoded: Mutex<Vec<PathBuf>>,
    evicted: Mutex<Vec<String>>,
}

impl FakeThumbDecoder {
    fn new() -> Self {
        Self {
            decoded: Mutex::new(Vec::new()),
            evicted: Mutex::new(Vec::new()),
        }
    }
}

impl ThumbDecoder for FakeThumbDecoder {
    type Image = String;

    fn decode(&self, path: &Path) -> Option<Self::Image> {
        self.decoded.lock().unwrap().push(path.to_path_buf());
        Some(format!("fake:{}", path.display()))
    }

    fn evict(&self, image: &Self::Image) {
        self.evicted.lock().unwrap().push(image.clone());
    }
}

fn sample_queued_job(id: JobId) -> JobRecord {
    JobRecord {
        id,
        url: "https://example.com/watch?v=1".to_owned(),
        preset: Preset::Best,
        quality: Some(VideoQuality::Fhd1080p),
        output_format: Some(OutputFormat::Mkv),
        cookies: BrowserCookies::Firefox,
        state: JobState::Queued,
        source_agent: None,
        media_id: None,
        output_path: None,
        error: None,
        title: None,
        uploader: None,
        duration_seconds: None,
        thumbnail_path: None,
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    }
}

#[test]
fn download_pool_constant_and_queued_cancel_state() {
    assert_eq!(MAX_CONCURRENT_DOWNLOADS, 3);

    let store = SpoolStore::open_in_memory().unwrap();
    let log = noop_log();
    let cancel_flags: CancelMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let stop_modes: StopModeMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let (dl_tx, dl_rx) = mpsc::channel::<WorkerWork>();
    let dl_rx = Arc::new(std::sync::Mutex::new(dl_rx));

    let active_id = JobId::new();
    let cancelled_id = JobId::new();
    store.insert_job(&sample_queued_job(active_id)).unwrap();
    store.insert_job(&sample_queued_job(cancelled_id)).unwrap();
    register_cancel_state(&cancel_flags, &stop_modes, active_id);
    register_cancel_state(&cancel_flags, &stop_modes, cancelled_id);

    dl_tx
        .send(WorkerWork::Download(DownloadWork {
            job_id: active_id,
            url: "https://example.com/watch?v=1".to_owned(),
            preset: Preset::Best,
            quality: Some(VideoQuality::Best),
            output_format: Some(OutputFormat::Mp4),
            cookies: BrowserCookies::None,
            cookie_source: CookieSource::None,
            cookie_policy: CookiePolicy::Auto,
        }))
        .unwrap();
    dl_tx
        .send(WorkerWork::Download(DownloadWork {
            job_id: cancelled_id,
            url: "https://example.com/watch?v=2".to_owned(),
            preset: Preset::Best,
            quality: Some(VideoQuality::Best),
            output_format: Some(OutputFormat::Mp4),
            cookies: BrowserCookies::None,
            cookie_source: CookieSource::None,
            cookie_policy: CookiePolicy::Auto,
        }))
        .unwrap();

    // Cancel second job while still queued.
    set_stop_state(&cancel_flags, &stop_modes, cancelled_id, STOP_CANCEL);
    store
        .transition_job(cancelled_id, JobState::Cancelled, None, None, None, 2_000)
        .unwrap();

    let WorkerWork::Download(first) = dl_rx.lock().unwrap().recv().unwrap() else {
        panic!("expected download work");
    };
    assert_eq!(first.job_id, active_id);
    assert_eq!(
        check_queued_work_stopped(&store, first.job_id, &cancel_flags, &stop_modes, &log),
        None
    );

    let WorkerWork::Download(second) = dl_rx.lock().unwrap().recv().unwrap() else {
        panic!("expected download work");
    };
    assert_eq!(second.job_id, cancelled_id);
    assert_eq!(
        check_queued_work_stopped(&store, second.job_id, &cancel_flags, &stop_modes, &log),
        Some(STOP_CANCEL)
    );

    {
        let _g1 = ActiveJobGuard {
            cancel_flags: &cancel_flags,
            stop_modes: &stop_modes,
            job_id: Some(active_id),
        };
        let _g2 = ActiveJobGuard {
            cancel_flags: &cancel_flags,
            stop_modes: &stop_modes,
            job_id: Some(cancelled_id),
        };
    }
    assert!(cancel_flags.lock().unwrap().is_empty());
    assert!(stop_modes.lock().unwrap().is_empty());
}

#[test]
fn job_record_preserves_quality_format_and_cookies_across_recovery() {
    let store = SpoolStore::open_in_memory().unwrap();
    let id = JobId::new();
    let job = sample_queued_job(id);
    store.insert_job(&job).unwrap();

    let recovered = store.recover_interrupted_jobs(2_000).unwrap();
    assert_eq!(recovered, 1);

    let stored = store.get_job(id).unwrap().unwrap();
    assert_eq!(stored.state, JobState::Paused);
    assert_eq!(stored.quality, Some(VideoQuality::Fhd1080p));
    assert_eq!(stored.output_format, Some(OutputFormat::Mkv));
    assert_eq!(stored.cookies, BrowserCookies::Firefox);
}

fn test_paths() -> SpoolPaths {
    let data_dir = PathBuf::from(format!("/tmp/sp-desktop-test-{}", std::process::id()));
    SpoolPaths {
        db_path: data_dir.join("spool.sqlite"),
        library_dir: data_dir.join("library"),
        socket_path: data_dir.join("spool.sock"),
        data_dir,
    }
}

#[test]
fn persisted_settings_round_trip() {
    let store = SpoolStore::open_in_memory().unwrap();
    let paths = test_paths();
    let log = noop_log();
    store
        .set_setting(SETTING_COOKIES, BrowserCookies::Brave.as_str(), 100)
        .unwrap();
    store
        .set_setting(SETTING_COOKIE_PROFILE, "Profile 2", 100)
        .unwrap();
    store
        .set_setting(SETTING_COOKIE_POLICY, CookiePolicy::Always.as_str(), 100)
        .unwrap();
    store
        .set_setting(SETTING_QUALITY, VideoQuality::Uhd4k.as_str(), 100)
        .unwrap();
    store
        .set_setting(SETTING_FORMAT, OutputFormat::Webm.as_str(), 100)
        .unwrap();
    store.set_setting(SETTING_APPEARANCE, "dark", 100).unwrap();
    store.set_setting(SETTING_TRANSCRIBER, "hex", 100).unwrap();

    let loaded = load_persisted_settings(&store, &paths, &log);
    assert_eq!(loaded.cookies, Some(BrowserCookies::Brave));
    assert_eq!(
        loaded.cookie_source,
        CookieSource::Browser {
            browser: BrowserCookies::Brave,
            profile: Some("Profile 2".to_owned()),
        }
    );
    assert_eq!(loaded.cookie_policy, CookiePolicy::Always);
    assert_eq!(loaded.quality, Some(VideoQuality::Uhd4k));
    assert_eq!(loaded.format, Some(OutputFormat::Webm));
    assert_eq!(loaded.appearance, Some(AppearanceMode::Dark));
    assert_eq!(loaded.transcriber, Some(LocalTranscriber::Hex));

    // File mode defaults to managed path when ui.cookie_file is empty.
    store.set_setting(SETTING_COOKIES, "file", 200).unwrap();
    store.set_setting(SETTING_COOKIE_FILE, "", 200).unwrap();
    let file_loaded = load_persisted_settings(&store, &paths, &log);
    assert_eq!(
        file_loaded.cookie_source,
        CookieSource::File {
            path: managed_cookie_file_path(&paths).display().to_string(),
        }
    );
}

#[test]
fn retry_requeue_applies_live_cookie_setting_instead_of_stale_job_cookies() {
    let store = SpoolStore::open_in_memory().unwrap();
    let paths = test_paths();
    let log = noop_log();
    let job_id = JobId::new();
    let mut job = sample_queued_job(job_id);
    job.cookies = BrowserCookies::None;
    job.state = JobState::Failed;
    store.insert_job(&job).unwrap();

    store
        .set_setting(SETTING_COOKIES, BrowserCookies::Chrome.as_str(), 2_000)
        .unwrap();
    store
        .set_setting(SETTING_COOKIE_PROFILE, "Default", 2_000)
        .unwrap();
    store
        .set_setting(SETTING_COOKIE_POLICY, CookiePolicy::Always.as_str(), 2_000)
        .unwrap();

    let (source, policy) = prepare_job_requeue(&store, &paths, job_id, &log).unwrap();
    assert_eq!(
        source,
        CookieSource::Browser {
            browser: BrowserCookies::Chrome,
            profile: Some("Default".to_owned()),
        }
    );
    assert_eq!(policy, CookiePolicy::Always);

    let updated = store.get_job(job_id).unwrap().unwrap();
    assert_eq!(updated.cookies, BrowserCookies::Chrome);
}

#[test]
fn remember_cookie_auth_domain_merges_atomically_and_deduplicates() {
    let store = SpoolStore::open_in_memory().unwrap();
    let log = noop_log();
    remember_cookie_auth_domain(&store, "https://www.youtube.com/watch?v=abc123", &log);
    remember_cookie_auth_domain(&store, "https://x.com/example/status/42", &log);
    remember_cookie_auth_domain(&store, "https://youtu.be/abc123", &log);
    let domains = load_cookie_auth_domains(&store, &log);
    assert!(domains.contains(&"youtube.com".to_owned()));
    assert!(domains.contains(&"x.com".to_owned()));
    assert_eq!(
        domains
            .iter()
            .filter(|d| d.as_str() == "youtube.com")
            .count(),
        1
    );
}

#[test]
fn load_cookie_config_returns_none_when_cleared_in_sqlite() {
    let store = SpoolStore::open_in_memory().unwrap();
    let paths = test_paths();
    let log = noop_log();
    let (unset_source, unset_policy) = load_cookie_config(&store, &paths, &log);
    assert_eq!(unset_source, CookieSource::None);
    assert_eq!(unset_policy, CookiePolicy::Auto);

    store.set_setting(SETTING_COOKIES, "none", 1_000).unwrap();
    store
        .set_setting(SETTING_COOKIE_PROFILE, "Default", 1_000)
        .unwrap();
    let (cleared_source, _) = load_cookie_config(&store, &paths, &log);
    assert_eq!(cleared_source, CookieSource::None);
}

#[test]
fn clip_output_path_preserves_stem_and_extension() {
    let out = build_clip_output_path(
        Path::new("/library"),
        Path::new("/library/my-video.mp4"),
        10,
        45,
    );
    assert_eq!(out, PathBuf::from("/library/my-video-clip-10-45.mp4"));
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test writes temporary thumbnail bytes to verify FakeThumbDecoder caching and eviction"
)]
fn thumb_cache_decodes_once_and_evicts_on_removal() {
    let dir = PathBuf::from(format!("/tmp/sp-thumb-test-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    ensure_private_dir(&dir).unwrap();
    let thumb_path = dir.join("sample.img");
    std::fs::write(&thumb_path, b"thumb-bytes").unwrap();
    let thumb_str = thumb_path.display().to_string();

    let mut job = sample_queued_job(JobId::new());
    job.thumbnail_path = Some(thumb_str.clone());

    let decoder = FakeThumbDecoder::new();
    let mut cache = ThumbCache::new();

    let snap1 = cache.sync(std::slice::from_ref(&job), &[], &decoder, false);
    assert_eq!(snap1.get(&thumb_str), Some(&format!("fake:{thumb_str}")));
    assert_eq!(decoder.decoded.lock().unwrap().len(), 1);

    let snap2 = cache.sync(std::slice::from_ref(&job), &[], &decoder, false);
    assert!(Arc::ptr_eq(&snap1, &snap2));
    assert_eq!(decoder.decoded.lock().unwrap().len(), 1);

    let snap3 = cache.sync(&[], &[], &decoder, false);
    assert!(snap3.is_empty());
    assert_eq!(
        *decoder.evicted.lock().unwrap(),
        vec![format!("fake:{thumb_str}")]
    );

    drop(std::fs::remove_dir_all(&dir));
}

#[cfg(unix)]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test spawns and joins the notify socket thread and polls briefly for bind"
)]
fn notify_socket_blocks_and_wakes_cleanly_on_shutdown() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;

    let dir = PathBuf::from(format!("/tmp/sp-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    let sock_path = dir.join("spool.sock");
    let db_path = dir.join("spool.sqlite");
    let push_hub = Arc::new(EventPushHub::new(0));
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let log = noop_log();
    let shutdown = Arc::new(AtomicBool::new(false));

    let thread_sock = sock_path.clone();
    let thread_db = db_path;
    let thread_hub = Arc::clone(&push_hub);
    let thread_log = Arc::clone(&log);
    let thread_shutdown = Arc::clone(&shutdown);
    let handle = std::thread::spawn(move || {
        run_notify_socket(
            &thread_sock,
            &thread_db,
            &thread_hub,
            &cmd_tx,
            &thread_log,
            &thread_shutdown,
        );
    });

    // Wait briefly for bind.
    let mut bound = false;
    for _ in 0..50 {
        if sock_path.exists() {
            bound = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(bound, "notify socket was not created");

    let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let mut client = UnixStream::connect(&sock_path).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    client.write_all(b"reload\n").unwrap();
    let mut ack = [0_u8; 4];
    let n = client.read(&mut ack).unwrap();
    assert_eq!(&ack[..n], b"+\n");
    drop(client);

    let cmd = cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(cmd, BackendCommand::ReloadAll));

    shutdown.store(true, Ordering::Release);
    wake_notify_socket(&sock_path, &log);
    handle.join().unwrap();
    assert!(!sock_path.exists());
    drop(std::fs::remove_dir_all(&dir));
}

#[cfg(unix)]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test spawns and joins the notify socket thread and polls briefly for bind"
)]
fn notify_socket_push_subscriber_receives_ready_replay_and_live_item() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;

    let dir = PathBuf::from(format!("/tmp/sp-push-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    ensure_private_dir(&dir).unwrap();
    let sock_path = dir.join("spool.sock");
    let db_path = dir.join("spool.sqlite");
    let log = noop_log();

    let store = SpoolStore::open(&db_path).unwrap();
    let initial_event = store
        .record_event(
            EventKind::Trigger,
            None,
            None,
            None,
            Some("test"),
            None,
            Some("replay-me"),
            1_000,
        )
        .unwrap();
    let push_hub = Arc::new(EventPushHub::new(initial_event.seq));
    let (cmd_tx, _cmd_rx) = mpsc::channel();
    let shutdown = Arc::new(AtomicBool::new(false));

    let thread_sock = sock_path.clone();
    let thread_db = db_path;
    let thread_hub = Arc::clone(&push_hub);
    let thread_log = Arc::clone(&log);
    let thread_shutdown = Arc::clone(&shutdown);
    let handle = std::thread::spawn(move || {
        run_notify_socket(
            &thread_sock,
            &thread_db,
            &thread_hub,
            &cmd_tx,
            &thread_log,
            &thread_shutdown,
        );
    });

    let mut bound = false;
    for _ in 0..50 {
        if sock_path.exists() {
            bound = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(bound, "notify socket was not created");

    let mut client = UnixStream::connect(&sock_path).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    client
        .write_all(br#"{"subscribe":{"after_seq":0}}"#)
        .unwrap();
    client.write_all(b"\n").unwrap();

    let mut reader = BufReader::new(client);
    let mut ready_line = String::new();
    reader.read_line(&mut ready_line).unwrap();
    assert!(
        ready_line.starts_with(r#">{"type":"ready","#),
        "expected ready frame, got: {ready_line:?}"
    );

    let mut replay_line = String::new();
    reader.read_line(&mut replay_line).unwrap();
    assert!(
        replay_line.starts_with(r#">{"type":"item","event":"#) && replay_line.contains("replay-me"),
        "expected replayed item frame, got: {replay_line:?}"
    );

    store
        .record_event(
            EventKind::TranscriptMissing,
            None,
            None,
            None,
            Some("desktop"),
            None,
            Some(r#"{"reason":"missing"}"#),
            2_000,
        )
        .unwrap();
    let _: Vec<spool_protocol::SpoolEvent> = push_hub.broadcast_new_from_store(&store, &log);

    let mut live_line = String::new();
    reader.read_line(&mut live_line).unwrap();
    assert!(
        live_line.starts_with(r#">{"type":"item","event":"#)
            && live_line.contains("transcript_missing"),
        "expected live item frame, got: {live_line:?}"
    );

    drop(reader);
    shutdown.store(true, Ordering::Release);
    push_hub.close_all();
    wake_notify_socket(&sock_path, &log);
    handle.join().unwrap();
    assert!(!sock_path.exists());
    drop(std::fs::remove_dir_all(&dir));
}

#[cfg(unix)]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test spawns and joins the notify socket thread and polls briefly for bind"
)]
fn notify_socket_push_subscriber_reports_lagged_on_epoch_mismatch() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;

    let dir = PathBuf::from(format!("/tmp/sp-lag-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    ensure_private_dir(&dir).unwrap();
    let sock_path = dir.join("spool.sock");
    let db_path = dir.join("spool.sqlite");
    let log = noop_log();

    let store = SpoolStore::open(&db_path).unwrap();
    let boot_epoch = store.event_boot_epoch().unwrap();
    assert_ne!(boot_epoch, 999_999);
    let push_hub = Arc::new(EventPushHub::new(0));
    let (cmd_tx, _cmd_rx) = mpsc::channel();
    let shutdown = Arc::new(AtomicBool::new(false));

    let thread_sock = sock_path.clone();
    let thread_db = db_path;
    let thread_hub = Arc::clone(&push_hub);
    let thread_log = Arc::clone(&log);
    let thread_shutdown = Arc::clone(&shutdown);
    let handle = std::thread::spawn(move || {
        run_notify_socket(
            &thread_sock,
            &thread_db,
            &thread_hub,
            &cmd_tx,
            &thread_log,
            &thread_shutdown,
        );
    });

    let mut bound = false;
    for _ in 0..50 {
        if sock_path.exists() {
            bound = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(bound, "notify socket was not created");

    let mut client = UnixStream::connect(&sock_path).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    client
        .write_all(br#"{"subscribe":{"after_seq":1,"boot_epoch":999999}}"#)
        .unwrap();
    client.write_all(b"\n").unwrap();

    let mut reader = BufReader::new(client);
    let mut lagged_line = String::new();
    reader.read_line(&mut lagged_line).unwrap();
    assert!(
        lagged_line.starts_with(r#">{"type":"lagged","#)
            && lagged_line.contains(&format!("\"boot_epoch\":{boot_epoch}")),
        "expected lagged frame, got: {lagged_line:?}"
    );

    drop(reader);
    shutdown.store(true, Ordering::Release);
    push_hub.close_all();
    wake_notify_socket(&sock_path, &log);
    handle.join().unwrap();
    assert!(!sock_path.exists());
    drop(std::fs::remove_dir_all(&dir));
}
