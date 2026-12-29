//! Persisted UI settings and cookie configuration/health helpers.

use std::path::PathBuf;
use std::sync::mpsc::Sender;

use spool_core::{cookie_domain_for_url, parse_cookie_auth_domains, validate_media_url};
use spool_engine::check_cookie_access;
use spool_protocol::{
    AppearanceMode, BrowserCookies, CookiePolicy, CookieSource, JobId, OutputFormat, VideoQuality,
};
use spool_store::{SpoolStore, StoreError};

use crate::{
    BackendEvent, LocalTranscriber, PersistedSettings, SETTING_APPEARANCE,
    SETTING_COOKIE_AUTH_DOMAINS, SETTING_COOKIE_FILE, SETTING_COOKIE_POLICY,
    SETTING_COOKIE_PROFILE, SETTING_COOKIES, SETTING_FORMAT, SETTING_QUALITY, SETTING_TRANSCRIBER,
    SharedLog, SharedWaker, SpoolPaths, emit, log_line, now_ms,
};

pub(crate) fn managed_cookie_file_path(paths: &SpoolPaths) -> PathBuf {
    paths.data_dir.join("cookies.txt")
}

pub(crate) fn is_cookie_setting_key(key: &str) -> bool {
    matches!(
        key,
        SETTING_COOKIES
            | SETTING_COOKIE_PROFILE
            | SETTING_COOKIE_FILE
            | SETTING_COOKIE_POLICY
            | SETTING_COOKIE_AUTH_DOMAINS
    )
}

pub(crate) fn read_setting_logged(
    store: &SpoolStore,
    key: &str,
    log: &SharedLog,
) -> Option<String> {
    match store.get_setting(key) {
        Ok(val) => val,
        Err(err) => {
            log_line(
                log,
                format_args!("spool-desktop: failed to read setting '{key}': {err}"),
            );
            None
        }
    }
}

pub(crate) fn load_cookie_config(
    store: &SpoolStore,
    paths: &SpoolPaths,
    log: &SharedLog,
) -> (CookieSource, CookiePolicy) {
    let raw_cookies = read_setting_logged(store, SETTING_COOKIES, log);
    let raw_profile = read_setting_logged(store, SETTING_COOKIE_PROFILE, log);
    let raw_file = read_setting_logged(store, SETTING_COOKIE_FILE, log);
    let raw_policy = read_setting_logged(store, SETTING_COOKIE_POLICY, log);

    let source = match raw_cookies
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("file") => {
            let file_path = raw_file
                .map(|p| p.trim().to_owned())
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| managed_cookie_file_path(paths).display().to_string());
            CookieSource::from_file(file_path)
        }
        Some(other) => {
            let browser = BrowserCookies::parse(other).unwrap_or(BrowserCookies::None);
            CookieSource::from_browser(browser, raw_profile)
        }
        None => CookieSource::None,
    };

    let policy = raw_policy
        .as_deref()
        .and_then(CookiePolicy::parse)
        .unwrap_or(CookiePolicy::Auto);

    (source, policy)
}

pub(crate) fn load_cookie_auth_domains(store: &SpoolStore, log: &SharedLog) -> Vec<String> {
    read_setting_logged(store, SETTING_COOKIE_AUTH_DOMAINS, log)
        .map_or_else(Vec::new, |raw| parse_cookie_auth_domains(&raw))
}

fn domain_for_url_str(raw_url: &str) -> Option<String> {
    validate_media_url(raw_url)
        .ok()
        .and_then(|parsed| cookie_domain_for_url(&parsed))
}

pub(crate) fn remember_cookie_auth_domain(store: &SpoolStore, raw_url: &str, log: &SharedLog) {
    let Some(domain) = domain_for_url_str(raw_url) else {
        return;
    };
    if let Err(err) = store.add_setting_csv_item(SETTING_COOKIE_AUTH_DOMAINS, &domain, now_ms()) {
        log_line(
            log,
            format_args!("spool-desktop: failed to save cookie auth domain: {err}"),
        );
    }
}

pub(crate) fn should_send_cookies_first(
    store: &SpoolStore,
    source: &CookieSource,
    policy: CookiePolicy,
    raw_url: &str,
    log: &SharedLog,
) -> bool {
    if !source.is_configured() {
        return false;
    }
    if policy == CookiePolicy::Always {
        return true;
    }
    let Some(domain) = domain_for_url_str(raw_url) else {
        return false;
    };
    load_cookie_auth_domains(store, log)
        .iter()
        .any(|saved| saved == &domain)
}

pub(crate) fn emit_cookie_health_for_store<Img>(
    store: &SpoolStore,
    paths: &SpoolPaths,
    evt_tx: &Sender<BackendEvent<Img>>,
    waker: &SharedWaker,
    log: &SharedLog,
) {
    let (source, policy) = load_cookie_config(store, paths, log);
    let report = check_cookie_access(&source, policy);
    emit(evt_tx, waker, BackendEvent::CookieHealth(report));
}

pub(crate) fn prepare_job_requeue(
    store: &SpoolStore,
    paths: &SpoolPaths,
    job_id: JobId,
    log: &SharedLog,
) -> Result<(CookieSource, CookiePolicy), StoreError> {
    let (cookie_source, cookie_policy) = load_cookie_config(store, paths, log);
    store.update_job_cookies(job_id, cookie_source.browser(), now_ms())?;
    Ok((cookie_source, cookie_policy))
}

pub(crate) fn load_persisted_settings(
    store: &SpoolStore,
    paths: &SpoolPaths,
    log: &SharedLog,
) -> PersistedSettings {
    let (cookie_source, cookie_policy) = load_cookie_config(store, paths, log);
    let cookie_health = check_cookie_access(&cookie_source, cookie_policy);
    let cookies = Some(cookie_source.browser());
    let quality =
        read_setting_logged(store, SETTING_QUALITY, log).and_then(|v| VideoQuality::parse(&v));
    let format =
        read_setting_logged(store, SETTING_FORMAT, log).and_then(|v| OutputFormat::parse(&v));
    let appearance =
        read_setting_logged(store, SETTING_APPEARANCE, log).and_then(|v| AppearanceMode::parse(&v));
    let transcriber = read_setting_logged(store, SETTING_TRANSCRIBER, log)
        .map(|v| LocalTranscriber::from_str_lossy(&v));
    PersistedSettings {
        cookies,
        cookie_source,
        cookie_policy,
        cookie_health,
        quality,
        format,
        appearance,
        transcriber,
    }
}
