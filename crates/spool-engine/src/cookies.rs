//! Browser cookie discovery, macOS permission diagnostics, and atomic `cookies.txt` management.

use std::collections::BTreeSet;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(target_os = "macos")]
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use spool_core::YtdlpErrorClass;
use spool_protocol::{
    BrowserCookies, BrowserProfile, CookieAccessState, CookieHealthReport, CookiePolicy,
    CookieSource,
};

use crate::EngineError;
#[cfg(target_os = "macos")]
use crate::process::{CommandOutput, CommandSpec, run_command};

/// Maximum size accepted when reading `Local State`, `profiles.ini`, or Netscape `cookies.txt`.
pub const MAX_COOKIE_FILE_BYTES: u64 = 4 * 1024 * 1024;

#[cfg(target_os = "macos")]
const CODESIGN_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(target_os = "macos")]
const OPEN_SETTINGS_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(target_os = "macos")]
const SMALL_CMD_MAX_BYTES: usize = 64 * 1024;
const CHROMIUM_KEYCHAIN_NOTE: &str = "Chrome, Brave, and Edge may prompt macOS Keychain (Safe Storage) on first use; Firefox needs only Full Disk Access.";

static COOKIE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Resolves the standard OS cookie directory (or file for Safari) for `browser`.
///
/// Returns the first existing/accessible candidate from [`browser_data_paths`], or the
/// primary candidate path when none currently exist. Returns `None` for `BrowserCookies::None`,
/// when `HOME` is unset, or when the browser has no native store on this platform (for example
/// Safari on Linux).
#[must_use]
pub fn browser_data_path(browser: BrowserCookies) -> Option<PathBuf> {
    let candidates = browser_data_paths(browser);
    candidates
        .iter()
        .find(|path| match std::fs::symlink_metadata(path) {
            Ok(_) => true,
            Err(err) => err.kind() == ErrorKind::PermissionDenied,
        })
        .cloned()
        .or_else(|| candidates.into_iter().next())
}

/// Returns all candidate OS cookie directories (or files for Safari) for `browser`,
/// ordered to match `yt-dlp` discovery.
#[must_use]
pub fn browser_data_paths(browser: BrowserCookies) -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|val| !val.is_empty())
        .map(PathBuf::from);
    browser_data_paths_for_os(
        browser,
        Path::new(&home),
        xdg_config_home.as_deref(),
        cfg!(target_os = "macos"),
    )
}

#[cfg(test)]
pub(crate) fn browser_data_path_for_os(
    browser: BrowserCookies,
    home: &Path,
    is_macos: bool,
) -> Option<PathBuf> {
    browser_data_paths_for_os(browser, home, None, is_macos)
        .into_iter()
        .next()
}

pub(crate) fn browser_data_paths_for_os(
    browser: BrowserCookies,
    home: &Path,
    xdg_config_home: Option<&Path>,
    is_macos: bool,
) -> Vec<PathBuf> {
    let push_unique = |out: &mut Vec<PathBuf>, candidate: PathBuf| {
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    };

    let mut paths = Vec::new();
    if is_macos {
        match browser {
            BrowserCookies::None => {}
            BrowserCookies::Chrome => {
                push_unique(
                    &mut paths,
                    home.join("Library/Application Support/Google/Chrome"),
                );
            }
            BrowserCookies::Brave => {
                push_unique(
                    &mut paths,
                    home.join("Library/Application Support/BraveSoftware/Brave-Browser"),
                );
            }
            BrowserCookies::Firefox => {
                push_unique(
                    &mut paths,
                    home.join("Library/Application Support/Firefox/Profiles"),
                );
            }
            BrowserCookies::Safari => {
                push_unique(
                    &mut paths,
                    home.join(
                        "Library/Containers/com.apple.Safari/Data/Library/Cookies/Cookies.binarycookies",
                    ),
                );
                push_unique(
                    &mut paths,
                    home.join("Library/Cookies/Cookies.binarycookies"),
                );
            }
            BrowserCookies::Edge => {
                push_unique(
                    &mut paths,
                    home.join("Library/Application Support/Microsoft Edge"),
                );
            }
        }
    } else {
        let xdg = xdg_config_home.filter(|p| !p.as_os_str().is_empty());
        let config_default = home.join(".config");
        match browser {
            BrowserCookies::None | BrowserCookies::Safari => {}
            BrowserCookies::Chrome => {
                if let Some(xdg_dir) = xdg {
                    push_unique(&mut paths, xdg_dir.join("google-chrome"));
                }
                push_unique(&mut paths, config_default.join("google-chrome"));
            }
            BrowserCookies::Brave => {
                if let Some(xdg_dir) = xdg {
                    push_unique(&mut paths, xdg_dir.join("BraveSoftware/Brave-Browser"));
                }
                push_unique(
                    &mut paths,
                    config_default.join("BraveSoftware/Brave-Browser"),
                );
            }
            BrowserCookies::Firefox => {
                push_unique(&mut paths, home.join(".mozilla/firefox"));
                push_unique(
                    &mut paths,
                    home.join("snap/firefox/common/.mozilla/firefox"),
                );
                push_unique(
                    &mut paths,
                    home.join(".var/app/org.mozilla.firefox/.mozilla/firefox"),
                );
                if let Some(xdg_dir) = xdg {
                    push_unique(&mut paths, xdg_dir.join("mozilla/firefox"));
                }
            }
            BrowserCookies::Edge => {
                if let Some(xdg_dir) = xdg {
                    push_unique(&mut paths, xdg_dir.join("microsoft-edge"));
                }
                push_unique(&mut paths, config_default.join("microsoft-edge"));
            }
        }
    }
    paths
}

/// Discovers Chromium-family (Chrome, Brave, Edge) profiles containing a `Cookies` database.
///
/// Reads `<dir>/Local State` (`profile.info_cache`) when present and readable within
/// [`MAX_COOKIE_FILE_BYTES`], falling back to scanning immediate subdirectories for `Cookies`
/// or `Network/Cookies` when `Local State` is missing or unreadable. Results are sorted with
/// `Default` first, then alphabetically by profile `id`.
#[must_use]
pub fn discover_chromium_profiles(dir: &Path) -> Vec<BrowserProfile> {
    discover_chromium_profile_dbs(dir)
        .into_iter()
        .map(|(profile, _)| profile)
        .collect()
}

fn discover_chromium_profile_dbs(dir: &Path) -> Vec<(BrowserProfile, Vec<PathBuf>)> {
    let mut profiles = Vec::new();
    let local_state_path = dir.join("Local State");
    let parsed_cache = read_bounded_utf8(&local_state_path, MAX_COOKIE_FILE_BYTES)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| {
            value
                .get("profile")
                .and_then(|p| p.get("info_cache"))
                .and_then(Value::as_object)
                .cloned()
        });

    if let Some(info_cache) = parsed_cache {
        for (id, entry) in info_cache {
            if spool_core::validate_cookie_profile(&id).is_err() {
                continue;
            }
            let dbs = chromium_cookie_db_candidates(&dir.join(&id));
            if dbs.is_empty() {
                continue;
            }
            let label = entry
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map_or_else(|| id.clone(), str::to_owned);
            profiles.push((BrowserProfile { id, label }, dbs));
        }
    } else if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let dbs = chromium_cookie_db_candidates(&path);
            if dbs.is_empty() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if spool_core::validate_cookie_profile(&name).is_err() {
                continue;
            }
            profiles.push((
                BrowserProfile {
                    id: name.clone(),
                    label: name,
                },
                dbs,
            ));
        }
    }

    profiles.sort_by(|(a, _), (b, _)| {
        let a_default = a.id != "Default";
        let b_default = b.id != "Default";
        (a_default, &a.id).cmp(&(b_default, &b.id))
    });
    profiles
}

fn chromium_cookie_db_candidates(profile_dir: &Path) -> Vec<PathBuf> {
    let mut dbs = Vec::new();
    for candidate in [
        profile_dir.join("Network").join("Cookies"),
        profile_dir.join("Cookies"),
    ] {
        match std::fs::metadata(&candidate) {
            Ok(meta) if meta.is_file() => dbs.push(candidate),
            Err(err) if err.kind() == ErrorKind::PermissionDenied => dbs.push(candidate),
            _ => {}
        }
    }
    dbs
}

/// Discovers Firefox profiles containing a `cookies.sqlite` database.
///
/// Reads `profiles.ini` (inside `profiles_dir` on Linux or its parent directory on macOS)
/// and falls back to scanning immediate subdirectories of `profiles_dir` for `cookies.sqlite`.
/// Results are sorted alphabetically by profile `id`.
#[must_use]
pub fn discover_firefox_profiles(profiles_dir: &Path) -> Vec<BrowserProfile> {
    discover_firefox_profile_dbs(profiles_dir)
        .into_iter()
        .map(|(profile, _)| profile)
        .collect()
}

fn discover_firefox_profile_dbs(profiles_dir: &Path) -> Vec<(BrowserProfile, Vec<PathBuf>)> {
    let mut profiles = Vec::new();
    let mut seen_ids = BTreeSet::new();

    let ini_path = {
        let direct = profiles_dir.join("profiles.ini");
        if direct.is_file() {
            Some(direct)
        } else {
            profiles_dir
                .parent()
                .map(|parent| parent.join("profiles.ini"))
                .filter(|p| p.is_file())
        }
    };

    if let Some(ini_path) = ini_path
        && let Ok(raw) = read_bounded_utf8(&ini_path, MAX_COOKIE_FILE_BYTES)
        && let Some(ini_dir) = ini_path.parent()
    {
        for (name, path_val, is_relative) in parse_firefox_profiles_ini(&raw) {
            let profile_path = if is_relative {
                ini_dir.join(&path_val)
            } else {
                PathBuf::from(&path_val)
            };
            let db_path = profile_path.join("cookies.sqlite");
            let db_present = match std::fs::metadata(&db_path) {
                Ok(meta) => meta.is_file(),
                Err(err) => err.kind() == ErrorKind::PermissionDenied,
            };
            if !db_present {
                continue;
            }
            let id = profile_path
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .map_or_else(|| name.clone(), str::to_owned);
            if spool_core::validate_cookie_profile(&id).is_err() || !seen_ids.insert(id.clone()) {
                continue;
            }
            let label = if name.trim().is_empty() {
                id.clone()
            } else {
                name
            };
            profiles.push((BrowserProfile { id, label }, vec![db_path]));
        }
    }

    if profiles.is_empty()
        && let Ok(entries) = std::fs::read_dir(profiles_dir)
    {
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let db_path = path.join("cookies.sqlite");
            let db_present = match std::fs::metadata(&db_path) {
                Ok(meta) => meta.is_file(),
                Err(err) => err.kind() == ErrorKind::PermissionDenied,
            };
            if !db_present {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if spool_core::validate_cookie_profile(&name).is_err() || !seen_ids.insert(name.clone())
            {
                continue;
            }
            profiles.push((
                BrowserProfile {
                    id: name.clone(),
                    label: name,
                },
                vec![db_path],
            ));
        }
    }

    profiles.sort_by(|(a, _), (b, _)| a.id.cmp(&b.id));
    profiles
}

fn parse_firefox_profiles_ini(raw: &str) -> Vec<(String, String, bool)> {
    let mut sections = Vec::new();
    let mut in_profile = false;
    let mut name: Option<String> = None;
    let mut path: Option<String> = None;
    let mut is_relative = true;

    let flush = |sections: &mut Vec<(String, String, bool)>,
                 name: &mut Option<String>,
                 path: &mut Option<String>,
                 is_relative: &mut bool| {
        if let Some(p) = path.take()
            && !p.is_empty()
        {
            let label = name.take().unwrap_or_default();
            sections.push((label, p, *is_relative));
        } else {
            *name = None;
        }
        *is_relative = true;
    };

    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if in_profile {
                flush(&mut sections, &mut name, &mut path, &mut is_relative);
            }
            in_profile = line.starts_with("[Profile");
            continue;
        }
        if !in_profile {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "Name" => name = Some(value.trim().to_owned()),
            "Path" => path = Some(value.trim().to_owned()),
            "IsRelative" => is_relative = value.trim() != "0",
            _ => {}
        }
    }
    if in_profile {
        flush(&mut sections, &mut name, &mut path, &mut is_relative);
    }

    sections
}

/// Checks cookie accessibility and discovers available profiles or `cookies.txt` metadata.
#[must_use]
pub fn check_cookie_access(source: &CookieSource, policy: CookiePolicy) -> CookieHealthReport {
    check_cookie_access_with_ad_hoc(source, policy, is_current_app_ad_hoc_signed())
}

/// Checks cookie accessibility using an explicit `ad_hoc_signed` flag (useful for tests
/// and callers that cache code-signing state).
#[must_use]
pub fn check_cookie_access_with_ad_hoc(
    source: &CookieSource,
    policy: CookiePolicy,
    ad_hoc_signed: bool,
) -> CookieHealthReport {
    let status = check_cookie_source_at(source, now_epoch_secs());
    CookieHealthReport {
        source: source.clone(),
        policy,
        status,
        ad_hoc_signed,
    }
}

fn check_cookie_source_at(source: &CookieSource, now_epoch_secs: i64) -> CookieAccessState {
    match source {
        CookieSource::None => CookieAccessState::Disabled,
        CookieSource::Browser { browser, profile } => {
            if *browser == BrowserCookies::None {
                return CookieAccessState::Disabled;
            }
            let candidates = browser_data_paths(*browser);
            check_browser_candidates(*browser, &candidates, profile.as_deref())
        }
        CookieSource::File { path } => inspect_cookie_file(Path::new(path), now_epoch_secs),
    }
}

fn check_browser_candidates(
    browser: BrowserCookies,
    candidates: &[PathBuf],
    profile: Option<&str>,
) -> CookieAccessState {
    if candidates.is_empty() {
        return CookieAccessState::NotInstalled {
            path: format!("{} cookies", browser.label()),
        };
    }

    let mut best_failure: Option<(u8, CookieAccessState)> = None;
    for path in candidates {
        let state = check_browser_path(browser, path, profile);
        if matches!(state, CookieAccessState::Ready { .. }) {
            return state;
        }
        let priority = browser_failure_priority(&state);
        let replace = best_failure
            .as_ref()
            .is_none_or(|(best_priority, _)| priority > *best_priority);
        if replace {
            best_failure = Some((priority, state));
        }
    }

    best_failure.map_or_else(
        || CookieAccessState::NotInstalled {
            path: format!("{} cookies", browser.label()),
        },
        |(_, state)| state,
    )
}

const fn browser_failure_priority(state: &CookieAccessState) -> u8 {
    match state {
        CookieAccessState::PermissionDenied { .. } => 3,
        CookieAccessState::FileInvalid { .. } => 2,
        CookieAccessState::FileMissing { .. } => 1,
        CookieAccessState::NotInstalled { .. }
        | CookieAccessState::Disabled
        | CookieAccessState::Ready { .. }
        | CookieAccessState::FileReady { .. } => 0,
    }
}

fn check_browser_path(
    browser: BrowserCookies,
    path: &Path,
    profile: Option<&str>,
) -> CookieAccessState {
    let path_str = path.display().to_string();
    let probe = if browser == BrowserCookies::Safari {
        std::fs::File::open(path).map(|_| ())
    } else {
        std::fs::read_dir(path).map(|_| ())
    };

    if let Err(err) = probe {
        return if err.kind() == ErrorKind::PermissionDenied {
            CookieAccessState::PermissionDenied {
                path: path_str,
                guidance: permission_denied_guidance(),
            }
        } else if err.kind() == ErrorKind::NotFound {
            CookieAccessState::NotInstalled { path: path_str }
        } else {
            CookieAccessState::PermissionDenied {
                path: path_str,
                guidance: format!(
                    "Unable to read browser cookie store ({err}). {}",
                    permission_denied_guidance()
                ),
            }
        };
    }

    let valid_profile = match profile.map(str::trim).filter(|p| !p.is_empty()) {
        Some(requested) => match spool_core::validate_cookie_profile(requested) {
            Ok(valid) => Some(valid),
            Err(err) => {
                return CookieAccessState::FileInvalid {
                    path: path_str,
                    detail: err.to_string(),
                };
            }
        },
        None => None,
    };

    if browser == BrowserCookies::Safari {
        return CookieAccessState::Ready {
            profiles: Vec::new(),
            note: None,
        };
    }

    let profile_dbs = match browser {
        BrowserCookies::Chrome | BrowserCookies::Brave | BrowserCookies::Edge => {
            discover_chromium_profile_dbs(path)
        }
        BrowserCookies::Firefox => discover_firefox_profile_dbs(path),
        BrowserCookies::Safari | BrowserCookies::None => Vec::new(),
    };

    if let Some(valid) = valid_profile {
        let Some((_, dbs)) = profile_dbs
            .iter()
            .find(|(p, _)| p.id == valid || p.label == valid)
        else {
            return CookieAccessState::FileMissing {
                path: format!("{path_str} (profile '{valid}' not found)"),
            };
        };
        let mut opened_any = false;
        for db in dbs {
            match std::fs::File::open(db) {
                Ok(_) => opened_any = true,
                Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                    return CookieAccessState::PermissionDenied {
                        path: db.display().to_string(),
                        guidance: permission_denied_guidance(),
                    };
                }
                Err(_) => {}
            }
        }
        if !opened_any {
            return CookieAccessState::FileMissing {
                path: format!("{path_str} (profile '{valid}' not found)"),
            };
        }
    } else {
        if profile_dbs.is_empty() {
            return CookieAccessState::FileMissing { path: path_str };
        }
        let mut opened_any = false;
        for (_, dbs) in &profile_dbs {
            for db in dbs {
                match std::fs::File::open(db) {
                    Ok(_) => opened_any = true,
                    Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                        return CookieAccessState::PermissionDenied {
                            path: db.display().to_string(),
                            guidance: permission_denied_guidance(),
                        };
                    }
                    Err(_) => {}
                }
            }
        }
        if !opened_any {
            return CookieAccessState::FileMissing { path: path_str };
        }
    }

    let profiles: Vec<BrowserProfile> = profile_dbs.into_iter().map(|(p, _)| p).collect();
    let note = if cfg!(target_os = "macos")
        && matches!(
            browser,
            BrowserCookies::Chrome | BrowserCookies::Brave | BrowserCookies::Edge
        ) {
        Some(CHROMIUM_KEYCHAIN_NOTE.to_owned())
    } else {
        None
    };

    CookieAccessState::Ready { profiles, note }
}

fn inspect_cookie_file(path: &Path, now_epoch_secs: i64) -> CookieAccessState {
    let path_str = path.display().to_string();
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) => {
            return if err.kind() == ErrorKind::NotFound {
                CookieAccessState::FileMissing { path: path_str }
            } else if err.kind() == ErrorKind::PermissionDenied {
                CookieAccessState::PermissionDenied {
                    path: path_str,
                    guidance: permission_denied_guidance(),
                }
            } else {
                CookieAccessState::FileInvalid {
                    path: path_str,
                    detail: err.to_string(),
                }
            };
        }
    };

    if !meta.is_file() {
        return CookieAccessState::FileInvalid {
            path: path_str,
            detail: "path is not a regular file".to_owned(),
        };
    }
    if meta.len() > MAX_COOKIE_FILE_BYTES {
        return CookieAccessState::FileInvalid {
            path: path_str,
            detail: format!("cookie file exceeds {MAX_COOKIE_FILE_BYTES} byte limit"),
        };
    }

    let world_readable = is_world_or_group_readable(&meta);

    let raw = match read_bounded_utf8(path, MAX_COOKIE_FILE_BYTES) {
        Ok(content) => content,
        Err(BoundedReadError::Io(err)) if err.kind() == ErrorKind::NotFound => {
            return CookieAccessState::FileMissing { path: path_str };
        }
        Err(BoundedReadError::Io(err)) if err.kind() == ErrorKind::PermissionDenied => {
            return CookieAccessState::PermissionDenied {
                path: path_str,
                guidance: permission_denied_guidance(),
            };
        }
        Err(err) => {
            return CookieAccessState::FileInvalid {
                path: path_str,
                detail: err.to_string(),
            };
        }
    };

    match spool_core::parse_netscape_cookies(&raw, now_epoch_secs) {
        Ok(summary) => CookieAccessState::FileReady {
            path: path_str,
            domains: summary.domains,
            cookie_count: summary.cookie_count,
            expired_count: summary.expired_count,
            earliest_expiry_secs: summary.earliest_expiry_secs,
            world_readable,
        },
        Err(err) => CookieAccessState::FileInvalid {
            path: path_str,
            detail: err.to_string(),
        },
    }
}

#[cfg(unix)]
fn is_world_or_group_readable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o044 != 0
}

#[cfg(not(unix))]
const fn is_world_or_group_readable(_meta: &std::fs::Metadata) -> bool {
    false
}

/// Returns `true` on macOS when the running executable uses an ad-hoc code signature.
///
/// Ad-hoc builds lose macOS Full Disk Access grants whenever rebuilt.
/// Always returns `false` on non-macOS platforms.
#[must_use]
pub fn is_current_app_ad_hoc_signed() -> bool {
    static AD_HOC_SIGNED: OnceLock<bool> = OnceLock::new();
    *AD_HOC_SIGNED.get_or_init(detect_ad_hoc_signing)
}

#[cfg(target_os = "macos")]
fn detect_ad_hoc_signing() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let spec = CommandSpec {
        program: PathBuf::from("/usr/bin/codesign"),
        args: vec!["-dv".to_owned(), exe.display().to_string()],
        cwd: None,
        timeout: CODESIGN_TIMEOUT,
        max_stdout_bytes: SMALL_CMD_MAX_BYTES,
        max_stderr_bytes: SMALL_CMD_MAX_BYTES,
    };
    match run_command(&spec, None) {
        Ok(output) => {
            output.stderr.contains("Signature=adhoc") || output.stdout.contains("Signature=adhoc")
        }
        Err(_) => false,
    }
}

#[cfg(not(target_os = "macos"))]
const fn detect_ad_hoc_signing() -> bool {
    false
}

/// Opens macOS System Settings directly on the Full Disk Access pane.
#[cfg(target_os = "macos")]
pub fn open_full_disk_access_settings() -> Result<(), EngineError> {
    let spec = CommandSpec {
        program: PathBuf::from("/usr/bin/open"),
        args: vec![
            "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles".to_owned(),
        ],
        cwd: None,
        timeout: OPEN_SETTINGS_TIMEOUT,
        max_stdout_bytes: SMALL_CMD_MAX_BYTES,
        max_stderr_bytes: SMALL_CMD_MAX_BYTES,
    };
    let _: CommandOutput = run_command(&spec, None)?;
    Ok(())
}

/// Returns an error on non-macOS platforms where Full Disk Access settings do not exist.
#[cfg(not(target_os = "macos"))]
pub fn open_full_disk_access_settings() -> Result<(), EngineError> {
    Err(EngineError::InvalidArgument(
        "Full Disk Access settings are only available on macOS".to_owned(),
    ))
}

/// Validates a Netscape `cookies.txt` file at `src` and writes it atomically to `dest`
/// with owner-only (`0600`) permissions on Unix.
pub fn import_cookie_file(src: &Path, dest: &Path) -> Result<CookieAccessState, EngineError> {
    import_cookie_file_at(src, dest, now_epoch_secs())
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(cookie-import): atomic 0600 cookie file write"
)]
fn import_cookie_file_at(
    src: &Path,
    dest: &Path,
    now_epoch_secs: i64,
) -> Result<CookieAccessState, EngineError> {
    let meta = std::fs::metadata(src).map_err(|err| EngineError::Io {
        context: format!("inspecting source cookie file '{}'", src.display()),
        detail: err.to_string(),
    })?;
    if !meta.is_file() {
        return Err(EngineError::InvalidArgument(format!(
            "cookie file '{}' is not a regular file",
            src.display()
        )));
    }
    if meta.len() > MAX_COOKIE_FILE_BYTES {
        return Err(EngineError::InvalidArgument(format!(
            "cookie file '{}' exceeds {MAX_COOKIE_FILE_BYTES} byte limit",
            src.display()
        )));
    }

    let raw = read_bounded_utf8(src, MAX_COOKIE_FILE_BYTES).map_err(|err| {
        EngineError::InvalidArgument(format!(
            "cannot read cookie file '{}': {err}",
            src.display()
        ))
    })?;

    let _summary = spool_core::parse_netscape_cookies(&raw, now_epoch_secs)
        .map_err(|err| EngineError::InvalidArgument(err.to_string()))?;

    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| EngineError::Io {
            context: format!("creating cookie directory '{}'", parent.display()),
            detail: err.to_string(),
        })?;
    }

    let seq = COOKIE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = dest
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .map_or_else(
            || format!("cookies.tmp.{}.{seq}", std::process::id()),
            |name| format!("{name}.tmp.{}.{seq}", std::process::id()),
        );
    let tmp_path = dest.with_file_name(tmp_name);

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    let mut file = options.open(&tmp_path).map_err(|err| EngineError::Io {
        context: format!("creating temp cookie file '{}'", tmp_path.display()),
        detail: err.to_string(),
    })?;

    if let Err(err) = file
        .write_all(raw.as_bytes())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        drop(std::fs::remove_file(&tmp_path));
        return Err(EngineError::Io {
            context: format!("writing temp cookie file '{}'", tmp_path.display()),
            detail: err.to_string(),
        });
    }
    drop(file);

    if let Err(err) = std::fs::rename(&tmp_path, dest) {
        drop(std::fs::remove_file(&tmp_path));
        return Err(EngineError::Io {
            context: format!(
                "moving cookie file '{}' to '{}'",
                tmp_path.display(),
                dest.display()
            ),
            detail: err.to_string(),
        });
    }

    let state = inspect_cookie_file(dest, now_epoch_secs);
    match state {
        CookieAccessState::FileReady { .. } => Ok(state),
        other @ (CookieAccessState::Disabled
        | CookieAccessState::Ready { .. }
        | CookieAccessState::PermissionDenied { .. }
        | CookieAccessState::NotInstalled { .. }
        | CookieAccessState::FileMissing { .. }
        | CookieAccessState::FileInvalid { .. }) => Err(EngineError::Io {
            context: format!("verifying imported cookie file '{}'", dest.display()),
            detail: format!("unexpected state: {}", other.status_label()),
        }),
    }
}

/// Removes a managed cookie file if present. Returns `Ok(true)` if removed or `Ok(false)`
/// if the file did not exist.
pub fn clear_cookie_file(path: &Path) -> Result<bool, EngineError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(EngineError::Io {
            context: format!("removing cookie file '{}'", path.display()),
            detail: err.to_string(),
        }),
    }
}

/// RAII guard owning an isolated per-invocation copy of a `cookies.txt` file.
pub(crate) struct StagedCookieFile {
    path: PathBuf,
}

impl Drop for StagedCookieFile {
    fn drop(&mut self) {
        drop(std::fs::remove_file(&self.path));
    }
}

/// Stages a [`CookieSource::File`] into a private `0600` temp file so `yt-dlp` cannot
/// mutate, truncate, or recreate the original `cookies.txt` on exit.
///
/// Returns the original source unchanged (with `None`) for non-file cookie sources.
#[expect(
    clippy::disallowed_methods,
    reason = "home(cookie-stage): isolated per-invocation 0600 cookie file copy"
)]
pub(crate) fn stage_cookie_source(
    source: &CookieSource,
) -> Result<(CookieSource, Option<StagedCookieFile>), EngineError> {
    let CookieSource::File { path } = source else {
        return Ok((source.clone(), None));
    };

    let src = Path::new(path);
    let meta = std::fs::metadata(src).map_err(|err| EngineError::Io {
        context: format!("inspecting cookie file '{}'", src.display()),
        detail: err.to_string(),
    })?;
    if !meta.is_file() {
        return Err(EngineError::InvalidArgument(format!(
            "cookie file '{}' is not a regular file",
            src.display()
        )));
    }
    if meta.len() > MAX_COOKIE_FILE_BYTES {
        return Err(EngineError::InvalidArgument(format!(
            "cookie file '{}' exceeds {MAX_COOKIE_FILE_BYTES} byte limit",
            src.display()
        )));
    }

    let bytes = read_bounded_bytes(src, MAX_COOKIE_FILE_BYTES).map_err(|err| EngineError::Io {
        context: format!("reading cookie file '{}'", src.display()),
        detail: err.to_string(),
    })?;

    let tmp_dir = std::env::temp_dir();
    let pid = std::process::id();
    let mut last_err = None;
    let mut created = None;

    for _ in 0..16 {
        let seq = COOKIE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = tmp_dir.join(format!("spool-cookies-{pid}-{seq}.txt"));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&tmp_path) {
            Ok(file) => {
                created = Some((tmp_path, file));
                break;
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                last_err = Some(err);
            }
            Err(err) => {
                return Err(EngineError::Io {
                    context: format!("creating staged cookie file '{}'", tmp_path.display()),
                    detail: err.to_string(),
                });
            }
        }
    }

    let Some((tmp_path, mut file)) = created else {
        let detail = last_err.map_or_else(
            || "exhausted unique temp cookie filenames".to_owned(),
            |err| err.to_string(),
        );
        return Err(EngineError::Io {
            context: "creating staged cookie file".to_owned(),
            detail,
        });
    };

    if let Err(err) = file.write_all(&bytes) {
        drop(file);
        drop(std::fs::remove_file(&tmp_path));
        return Err(EngineError::Io {
            context: format!("writing staged cookie file '{}'", tmp_path.display()),
            detail: err.to_string(),
        });
    }
    drop(file);

    let staged_source = CookieSource::File {
        path: tmp_path.display().to_string(),
    };
    Ok((staged_source, Some(StagedCookieFile { path: tmp_path })))
}

/// Verifies that a configured [`CookieSource`] is readable before invoking `yt-dlp`.
pub fn preflight_cookie_source(source: &CookieSource) -> Result<(), EngineError> {
    if !source.is_configured() {
        return Ok(());
    }
    let report = check_cookie_access_with_ad_hoc(source, CookiePolicy::Always, false);
    match report.status {
        CookieAccessState::PermissionDenied { path, guidance } => {
            Err(EngineError::CookieAccessDenied {
                detail: format!("Cannot read cookies at '{path}': {guidance}"),
            })
        }
        CookieAccessState::NotInstalled { path } => Err(EngineError::CookieAccessDenied {
            detail: format!(
                "Browser cookies directory not found at '{path}'. Install the browser or switch to a cookies.txt file."
            ),
        }),
        CookieAccessState::FileMissing { path } => Err(EngineError::CookieAccessDenied {
            detail: format!("Cookie file not found at '{path}'."),
        }),
        CookieAccessState::FileInvalid { path, detail } => Err(EngineError::CookieAccessDenied {
            detail: format!("Invalid cookie file '{path}': {detail}"),
        }),
        CookieAccessState::Disabled
        | CookieAccessState::Ready { .. }
        | CookieAccessState::FileReady { .. } => Ok(()),
    }
}

/// Upgrades a raw [`EngineError::ProcessFailed`] from `yt-dlp` into an actionable
/// [`EngineError::AuthRequired`] or [`EngineError::CookieAccessDenied`] when recognised.
#[must_use]
pub fn enrich_ytdlp_error(err: EngineError, source: &CookieSource) -> EngineError {
    let EngineError::ProcessFailed { ref stderr, .. } = err else {
        return err;
    };

    match spool_core::classify_ytdlp_error(stderr) {
        YtdlpErrorClass::AuthRequired { site } => EngineError::AuthRequired {
            site,
            detail: first_meaningful_error_line(stderr),
        },
        YtdlpErrorClass::CookiePermissionDenied => EngineError::CookieAccessDenied {
            detail: format!(
                "{} {}",
                first_meaningful_error_line(stderr),
                permission_denied_guidance()
            ),
        },
        YtdlpErrorClass::CookieKeychainDenied => EngineError::CookieAccessDenied {
            detail: format!(
                "{} macOS Keychain (Safe Storage) blocked reading browser cookies. Approve the Keychain prompt, switch to Firefox (needs only Full Disk Access), or import a cookies.txt file.",
                first_meaningful_error_line(stderr)
            ),
        },
        YtdlpErrorClass::CookieDatabaseMissing { browser } => {
            if matches!(source, CookieSource::Browser { .. })
                && let Err(preflight_err) = preflight_cookie_source(source)
            {
                return preflight_err;
            }
            let target = browser.as_deref().unwrap_or("browser");
            EngineError::CookieAccessDenied {
                detail: format!(
                    "Could not find {target} cookies database. Verify the browser and profile are installed, grant access if restricted ({}), or import a cookies.txt file.",
                    permission_denied_guidance()
                ),
            }
        }
        YtdlpErrorClass::Other => err,
    }
}

fn first_meaningful_error_line(stderr: &str) -> String {
    if let Some(line) = stderr
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("ERROR:"))
    {
        return line.to_owned();
    }
    stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map_or_else(|| "yt-dlp failed".to_owned(), str::to_owned)
}

fn permission_denied_guidance() -> String {
    if cfg!(target_os = "macos") {
        "Open System Settings -> Privacy & Security -> Full Disk Access, drag Spool.app into the list (or click '+' to add it) and enable it, then quit and reopen Spool — or import a cookies.txt file instead.".to_owned()
    } else {
        "Check read permissions on the browser cookie store, or import a cookies.txt file instead."
            .to_owned()
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(cookie-clock): wall-clock epoch seconds for Netscape cookie expiry stats"
)]
fn now_epoch_secs() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    i64::try_from(secs).unwrap_or(i64::MAX)
}

#[derive(Debug)]
enum BoundedReadError {
    Io(std::io::Error),
    TooLarge(u64),
    InvalidUtf8,
}

impl std::fmt::Display for BoundedReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => err.fmt(f),
            Self::TooLarge(limit) => write!(f, "file exceeds {limit} byte limit"),
            Self::InvalidUtf8 => f.write_str("file is not valid UTF-8"),
        }
    }
}

fn read_bounded_bytes(path: &Path, max_bytes: u64) -> Result<Vec<u8>, BoundedReadError> {
    let file = std::fs::File::open(path).map_err(BoundedReadError::Io)?;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(BoundedReadError::Io)?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(BoundedReadError::TooLarge(max_bytes));
    }
    Ok(buf)
}

fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Result<String, BoundedReadError> {
    let buf = read_bounded_bytes(path, max_bytes)?;
    String::from_utf8(buf).map_err(|_| BoundedReadError::InvalidUtf8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates mock browser files inside a TempDir"
    )]
    fn write_fixture(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn browser_data_path_maps_macos_and_linux_paths() {
        let home = Path::new("/home/alice");

        assert_eq!(
            browser_data_path_for_os(BrowserCookies::None, home, true),
            None
        );
        assert_eq!(
            browser_data_path_for_os(BrowserCookies::Chrome, home, true),
            Some(home.join("Library/Application Support/Google/Chrome"))
        );
        assert_eq!(
            browser_data_path_for_os(BrowserCookies::Brave, home, true),
            Some(home.join("Library/Application Support/BraveSoftware/Brave-Browser"))
        );
        assert_eq!(
            browser_data_path_for_os(BrowserCookies::Firefox, home, true),
            Some(home.join("Library/Application Support/Firefox/Profiles"))
        );
        assert_eq!(
            browser_data_path_for_os(BrowserCookies::Safari, home, true),
            Some(home.join(
                "Library/Containers/com.apple.Safari/Data/Library/Cookies/Cookies.binarycookies"
            ))
        );
        assert_eq!(
            browser_data_path_for_os(BrowserCookies::Edge, home, true),
            Some(home.join("Library/Application Support/Microsoft Edge"))
        );

        assert_eq!(
            browser_data_path_for_os(BrowserCookies::Safari, home, false),
            None
        );
        assert_eq!(
            browser_data_path_for_os(BrowserCookies::Chrome, home, false),
            Some(home.join(".config/google-chrome"))
        );
        assert_eq!(
            browser_data_path_for_os(BrowserCookies::Brave, home, false),
            Some(home.join(".config/BraveSoftware/Brave-Browser"))
        );
        assert_eq!(
            browser_data_path_for_os(BrowserCookies::Firefox, home, false),
            Some(home.join(".mozilla/firefox"))
        );
        assert_eq!(
            browser_data_path_for_os(BrowserCookies::Edge, home, false),
            Some(home.join(".config/microsoft-edge"))
        );
    }

    #[test]
    fn discover_chromium_profiles_reads_local_state_and_sorts_default_first() {
        let dir = TempDir::new().unwrap();
        let local_state = r#"{
            "profile": {
                "info_cache": {
                    "Profile 2": { "name": "Unused (no cookies)" },
                    "Profile 1": { "name": "Work" },
                    "Default": { "name": "Personal" }
                }
            }
        }"#;
        write_fixture(&dir.path().join("Local State"), local_state);
        write_fixture(&dir.path().join("Default/Cookies"), "sqlite");
        write_fixture(&dir.path().join("Profile 1/Network/Cookies"), "sqlite");
        std::fs::create_dir_all(dir.path().join("Profile 2")).unwrap();

        let profiles = discover_chromium_profiles(dir.path());
        assert_eq!(
            profiles,
            vec![
                BrowserProfile {
                    id: "Default".to_owned(),
                    label: "Personal".to_owned(),
                },
                BrowserProfile {
                    id: "Profile 1".to_owned(),
                    label: "Work".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn discover_chromium_profiles_falls_back_to_dir_scan_without_local_state() {
        let dir = TempDir::new().unwrap();
        write_fixture(&dir.path().join("Profile B/Network/Cookies"), "sqlite");
        write_fixture(&dir.path().join("Default/Cookies"), "sqlite");
        std::fs::create_dir_all(dir.path().join("Empty")).unwrap();

        let profiles = discover_chromium_profiles(dir.path());
        assert_eq!(
            profiles,
            vec![
                BrowserProfile {
                    id: "Default".to_owned(),
                    label: "Default".to_owned(),
                },
                BrowserProfile {
                    id: "Profile B".to_owned(),
                    label: "Profile B".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn discover_firefox_profiles_reads_profiles_ini_and_checks_cookies_sqlite() {
        let dir = TempDir::new().unwrap();
        let profiles_dir = dir.path().join("Profiles");
        std::fs::create_dir_all(&profiles_dir).unwrap();

        let ini = "\
[General]
StartWithLastProfile=1

[Profile0]
Name=default-release
IsRelative=1
Path=Profiles/abcd1234.default-release

[Profile1]
Name=Work
IsRelative=1
Path=Profiles/wxyz9999.work

[Profile2]
Name=NoCookies
IsRelative=1
Path=Profiles/empty.profile
";
        write_fixture(&dir.path().join("profiles.ini"), ini);
        write_fixture(
            &profiles_dir.join("abcd1234.default-release/cookies.sqlite"),
            "sqlite",
        );
        write_fixture(&profiles_dir.join("wxyz9999.work/cookies.sqlite"), "sqlite");
        std::fs::create_dir_all(profiles_dir.join("empty.profile")).unwrap();

        let profiles = discover_firefox_profiles(&profiles_dir);
        assert_eq!(
            profiles,
            vec![
                BrowserProfile {
                    id: "abcd1234.default-release".to_owned(),
                    label: "default-release".to_owned(),
                },
                BrowserProfile {
                    id: "wxyz9999.work".to_owned(),
                    label: "Work".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn import_and_clear_cookie_file_enforce_validation_and_private_permissions() {
        let dir = TempDir::new().unwrap();
        let now = 1_700_000_000_i64;
        let valid_src = dir.path().join("src.txt");
        let invalid_src = dir.path().join("bad.txt");
        let dest = dir.path().join("nested/cookies.txt");

        let netscape = "\
# Netscape HTTP Cookie File
.reddit.com\tTRUE\t/\tTRUE\t1800000000\treddit_session\tabc123
#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t1600000000\tSID\texpired
.reddit.com\tTRUE\t/\tTRUE\t1750000000\tloid\tdef456
";
        write_fixture(&valid_src, netscape);
        write_fixture(&invalid_src, "not a cookie file\n");

        let state = import_cookie_file_at(&valid_src, &dest, now).expect("valid import");
        assert_eq!(
            state,
            CookieAccessState::FileReady {
                path: dest.display().to_string(),
                domains: vec!["reddit.com".to_owned(), "youtube.com".to_owned()],
                cookie_count: 3,
                expired_count: 1,
                earliest_expiry_secs: Some(1_750_000_000),
                world_readable: false,
            }
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "imported cookies.txt must be 0600");
        }

        let err = import_cookie_file_at(&invalid_src, &dest, now)
            .expect_err("invalid cookie file must fail");
        assert!(matches!(err, EngineError::InvalidArgument(_)));

        let still_valid = inspect_cookie_file(&dest, now);
        assert!(matches!(still_valid, CookieAccessState::FileReady { .. }));

        let report = check_cookie_source_at(
            &CookieSource::File {
                path: dest.display().to_string(),
            },
            now,
        );
        assert!(matches!(
            report,
            CookieAccessState::FileReady {
                cookie_count: 3,
                expired_count: 1,
                world_readable: false,
                ..
            }
        ));

        assert!(clear_cookie_file(&dest).expect("first clear removes file"));
        assert!(!clear_cookie_file(&dest).expect("second clear returns false"));

        let missing = check_cookie_source_at(
            &CookieSource::File {
                path: dest.display().to_string(),
            },
            now,
        );
        assert!(matches!(missing, CookieAccessState::FileMissing { .. }));
    }

    #[test]
    fn check_cookie_access_reports_disabled_and_ad_hoc_flag() {
        let report = check_cookie_access_with_ad_hoc(&CookieSource::None, CookiePolicy::Auto, true);
        assert_eq!(report.status, CookieAccessState::Disabled);
        assert!(report.ad_hoc_signed);
        assert_eq!(report.policy, CookiePolicy::Auto);
    }

    #[test]
    fn enrich_ytdlp_error_classifies_auth_permission_keychain_and_other() {
        let reddit_err = EngineError::ProcessFailed {
            program: PathBuf::from("yt-dlp"),
            exit_code: 1,
            stderr: "WARNING: something\nERROR: [Reddit] 1abc: Account authentication is required. Use --cookies-from-browser or --cookies for the authentication.\n".to_owned(),
        };
        let enriched = enrich_ytdlp_error(reddit_err, &CookieSource::None);
        assert!(matches!(
            enriched,
            EngineError::AuthRequired {
                site: Some(ref site),
                ref detail,
            } if site == "Reddit" && detail.contains("Account authentication is required")
        ));

        let safari_err = EngineError::ProcessFailed {
            program: PathBuf::from("yt-dlp"),
            exit_code: 1,
            stderr: "ERROR: [Errno 1] Operation not permitted: '/Users/alice/Library/Containers/com.apple.Safari/Data/Library/Cookies/Cookies.binarycookies'\n".to_owned(),
        };
        let enriched = enrich_ytdlp_error(
            safari_err,
            &CookieSource::from_browser(BrowserCookies::Safari, None),
        );
        assert!(matches!(
            enriched,
            EngineError::CookieAccessDenied { ref detail }
            if detail.contains("Operation not permitted")
        ));

        let keychain_err = EngineError::ProcessFailed {
            program: PathBuf::from("yt-dlp"),
            exit_code: 1,
            stderr: "ERROR: Failed to decrypt Chrome Safe Storage cookie from keychain\n"
                .to_owned(),
        };
        let enriched = enrich_ytdlp_error(
            keychain_err,
            &CookieSource::from_browser(BrowserCookies::Chrome, None),
        );
        assert!(matches!(
            enriched,
            EngineError::CookieAccessDenied { ref detail }
            if detail.contains("Keychain (Safe Storage)")
        ));

        let other_err = EngineError::ProcessFailed {
            program: PathBuf::from("yt-dlp"),
            exit_code: 1,
            stderr: "ERROR: Video unavailable in your country\n".to_owned(),
        };
        let enriched = enrich_ytdlp_error(other_err.clone(), &CookieSource::None);
        assert_eq!(enriched, other_err);
    }

    #[test]
    fn open_full_disk_access_settings_errors_off_macos() {
        #[cfg(not(target_os = "macos"))]
        {
            let err = open_full_disk_access_settings().expect_err("should fail outside macOS");
            assert!(matches!(err, EngineError::InvalidArgument(_)));
        }
    }

    #[test]
    fn browser_data_paths_cover_safari_fallback_and_linux_variants() {
        let home = Path::new("/home/alice");
        let xdg = Path::new("/custom/xdg");

        assert_eq!(
            browser_data_paths_for_os(BrowserCookies::Safari, home, None, true),
            vec![
                home.join(
                    "Library/Containers/com.apple.Safari/Data/Library/Cookies/Cookies.binarycookies"
                ),
                home.join("Library/Cookies/Cookies.binarycookies"),
            ]
        );

        assert_eq!(
            browser_data_paths_for_os(BrowserCookies::Firefox, home, Some(xdg), false),
            vec![
                home.join(".mozilla/firefox"),
                home.join("snap/firefox/common/.mozilla/firefox"),
                home.join(".var/app/org.mozilla.firefox/.mozilla/firefox"),
                xdg.join("mozilla/firefox"),
            ]
        );
        assert_eq!(
            browser_data_paths_for_os(BrowserCookies::Firefox, home, None, false),
            vec![
                home.join(".mozilla/firefox"),
                home.join("snap/firefox/common/.mozilla/firefox"),
                home.join(".var/app/org.mozilla.firefox/.mozilla/firefox"),
            ]
        );

        assert_eq!(
            browser_data_paths_for_os(BrowserCookies::Chrome, home, Some(xdg), false),
            vec![
                xdg.join("google-chrome"),
                home.join(".config/google-chrome"),
            ]
        );
        assert_eq!(
            browser_data_paths_for_os(BrowserCookies::Brave, home, Some(xdg), false),
            vec![
                xdg.join("BraveSoftware/Brave-Browser"),
                home.join(".config/BraveSoftware/Brave-Browser"),
            ]
        );
        assert_eq!(
            browser_data_paths_for_os(BrowserCookies::Edge, home, Some(xdg), false),
            vec![
                xdg.join("microsoft-edge"),
                home.join(".config/microsoft-edge"),
            ]
        );
        // Empty XDG_CONFIG_HOME is ignored.
        assert_eq!(
            browser_data_paths_for_os(BrowserCookies::Chrome, home, Some(Path::new("")), false),
            vec![home.join(".config/google-chrome")]
        );
    }

    #[test]
    fn check_browser_path_rejects_empty_chromium_dir_and_missing_profile() {
        let dir = TempDir::new().unwrap();
        let chrome_dir = dir.path().join("Chrome");
        std::fs::create_dir_all(chrome_dir.join("Crashpad")).unwrap();
        std::fs::create_dir_all(chrome_dir.join("NativeMessagingHosts")).unwrap();

        let empty_state = check_browser_path(BrowserCookies::Chrome, &chrome_dir, None);
        assert_eq!(
            empty_state,
            CookieAccessState::FileMissing {
                path: chrome_dir.display().to_string(),
            }
        );

        write_fixture(&chrome_dir.join("Default/Cookies"), "sqlite");
        let missing_profile =
            check_browser_path(BrowserCookies::Chrome, &chrome_dir, Some("Profile 99"));
        assert_eq!(
            missing_profile,
            CookieAccessState::FileMissing {
                path: format!("{} (profile 'Profile 99' not found)", chrome_dir.display()),
            }
        );

        let ready = check_browser_path(BrowserCookies::Chrome, &chrome_dir, Some("Default"));
        assert!(matches!(ready, CookieAccessState::Ready { .. }));
    }

    #[test]
    fn check_browser_candidates_returns_first_ready_and_prioritizes_failures() {
        let dir = TempDir::new().unwrap();
        let missing_dir = dir.path().join("missing");
        let empty_dir = dir.path().join("empty");
        let valid_dir = dir.path().join("valid");
        std::fs::create_dir_all(&empty_dir).unwrap();
        write_fixture(&valid_dir.join("Default/Cookies"), "sqlite");

        let ready = check_browser_candidates(
            BrowserCookies::Chrome,
            &[missing_dir.clone(), empty_dir.clone(), valid_dir],
            None,
        );
        assert!(matches!(ready, CookieAccessState::Ready { .. }));

        let best_fail = check_browser_candidates(
            BrowserCookies::Chrome,
            &[missing_dir, empty_dir.clone()],
            None,
        );
        assert_eq!(
            best_fail,
            CookieAccessState::FileMissing {
                path: empty_dir.display().to_string(),
            }
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test mutates staged temp copy to confirm original cookie file is untouched"
    )]
    fn stage_cookie_source_creates_private_copy_removed_on_drop() {
        let dir = TempDir::new().unwrap();
        let original = dir.path().join("cookies.txt");
        let contents =
            "# Netscape HTTP Cookie File\n.example.com\tTRUE\t/\tTRUE\t1800000000\tsid\tval\n";
        write_fixture(&original, contents);

        let (none_staged, none_guard) =
            stage_cookie_source(&CookieSource::None).expect("none stages cleanly");
        assert_eq!(none_staged, CookieSource::None);
        assert!(none_guard.is_none());

        let browser_src = CookieSource::from_browser(BrowserCookies::Firefox, None);
        let (browser_staged, browser_guard) =
            stage_cookie_source(&browser_src).expect("browser stages cleanly");
        assert_eq!(browser_staged, browser_src);
        assert!(browser_guard.is_none());

        let file_src = CookieSource::File {
            path: original.display().to_string(),
        };
        let (staged, guard) = stage_cookie_source(&file_src).expect("file stages cleanly");
        let guard = guard.expect("file staging must return RAII guard");
        let CookieSource::File { path: staged_path } = staged else {
            panic!("expected staged File cookie source");
        };
        let staged_pb = PathBuf::from(&staged_path);
        assert_ne!(staged_pb, original);
        assert_eq!(std::fs::read_to_string(&staged_pb).unwrap(), contents);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&staged_pb).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "staged cookie copy must be 0600");
        }

        std::fs::write(&staged_pb, "mutated by yt-dlp").unwrap();
        assert_eq!(std::fs::read_to_string(&original).unwrap(), contents);

        drop(guard);
        assert!(!staged_pb.exists(), "staged copy must be removed on drop");
        assert_eq!(std::fs::read_to_string(&original).unwrap(), contents);
    }
}
