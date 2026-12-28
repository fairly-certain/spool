# Cookie Auth & macOS Permission Plan (`spool`)

Long-term plan for reliable authenticated downloads (Reddit, X/Twitter, YouTube, private feeds) across macOS, Linux, CLI, MCP, `spool serve`, and `spool-desktop`.

## Problem Statement

1. Sites like Reddit increasingly block unauthenticated `yt-dlp` requests (`old.reddit.com` redirects to `/login/?reason=lor2`; `www.reddit.com/.../.json` returns `HTTP 403 Blocked` even with `curl_cffi` browser impersonation).
2. On macOS 15–27+, browser data directories (`Google/Chrome`, `BraveSoftware/Brave-Browser`, `Firefox/Profiles`, `Microsoft Edge`, `Safari/Data/Library/Cookies`) are protected by macOS App Data / Full Disk Access TCC (`EPERM`). `yt-dlp`'s `os.walk` swallows `PermissionError` and prints a misleading `ERROR: could not find <browser> cookies database`.
3. Spool currently supports only a bare 6-variant `BrowserCookies` enum (`--cookies-from-browser <browser>`), has no `cookies.txt` (`--cookies`) support, no browser profile selection, no preflight permission check, no `Auto` fallback retry policy, and drops updated cookie settings on `RetryJob`/`ResumeJob`, CLI defaults, `spool serve`, and subscription polling.

## Strict Constraints

- Preserve Spool's crate DAG: `spool-protocol` -> `spool-core` -> `spool-store` / `spool-engine` -> `spool-cli` / `spool-desktop`.
- Preserve `JobRecord.cookies: BrowserCookies` struct compatibility (no breaking struct changes to `spool-android` or existing SQLite schemas).
- Keep `unsafe_code = "forbid"`, no raw `Command::new` outside `spool-engine`, atomic `0600` writes for managed `cookies.txt`, and bounded reads (<= 4 MiB).

## Phases

### Phase 1: Foundation Contracts & Pure Parsers (`spool-protocol`, `spool-core`, `spool-store`)
- **`spool-protocol`**:
  - Add `CookieSource` (`None`, `Browser { browser, profile }`, `File { path }`), `CookiePolicy` (`Auto`, `Always`), `BrowserProfile { id, label }`, `CookieAccessState`, and `CookieHealthReport`.
  - Keep `BrowserCookies` and `JobRecord` backwards-compatible.
- **`spool-core`**:
  - Add Netscape `cookies.txt` parser and summary (`parse_netscape_cookies`) handling `#HttpOnly_` entries, domain normalisation, expiry counts, and strict rejection of empty/malformed files.
  - Add `validate_cookie_profile`, `cookie_domain_for_url`, and `classify_ytdlp_error` (`AuthRequired`, `CookiePermissionDenied`, `CookieDatabaseMissing`, `CookieKeychainDenied`, `Other`).
- **`spool-store`**:
  - Add `SpoolStore::update_job_cookies` so `RetryJob` / `ResumeJob` persist updated cookie choices without schema changes.
- **Testable outcome**: Unit tests cover round-tripping `CookieSource`/`CookiePolicy`, Netscape cookie parsing (including `#HttpOnly_`, expired entries, malformed inputs), profile injection guards, domain normalisation, `yt-dlp` error classification, and SQLite `update_job_cookies`.

### Phase 2: Engine Cookie Checks, Profile Discovery & `yt-dlp` Wiring (`spool-engine`)
- Add `crates/spool-engine/src/cookies.rs`:
  - `check_cookie_access(&CookieSource, CookiePolicy)` returning `CookieHealthReport` (`Ready` with discovered Chrome/Brave/Edge/Firefox profiles, `PermissionDenied` with exact path and macOS Full Disk Access guidance, `NotInstalled`, `FileMissing`, `FileInvalid`, `FileReady` with domain summary, expiry stats, and `world_readable` check).
  - `open_full_disk_access_settings()` on macOS (`open x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles`).
  - `import_cookie_file(src, dest)` (bounded <= 4 MiB, validated via `spool-core`, written atomically with `0600` permissions) and `clear_cookie_file(path)`.
  - macOS code-signing check detecting ad-hoc signing (`Signature=adhoc`) so `doctor` and UI warn that TCC grants do not persist across ad-hoc rebuilds.
- Update `crates/spool-engine/src/ytdlp.rs` & `lib.rs`:
  - Add `EngineError::AuthRequired` and `EngineError::CookieAccessDenied`.
  - Add `with_cookie_source` supporting `--cookies-from-browser <browser>[:<profile>]` and `--cookies <path>`.
  - Add `_with_cookie_source` runners for probe, single-pass grab, subtitles, and `list_playlist_entries_with_cookie_source`.
  - Run preflight cookie check before invoking `yt-dlp` with cookies and classify `yt-dlp` stderr failures into `AuthRequired` / `CookieAccessDenied`.
- **Testable outcome**: Unit tests for arg builders (`browser`, `browser:profile`, `file`), profile discovery against mock `Local State` / `profiles.ini`, `import_cookie_file` `0600` atomicity, and `AuthRequired`/`CookieAccessDenied` classification.

### Phase 3: CLI, MCP, HTTP Server & Desktop UI (`spool-cli`, `spool-desktop`, `scripts/`)
- **`spool-cli` (`ops.rs`, `main.rs`, `mcp.rs`, `serve.rs`)**:
  - Persist/read `ui.cookies`, `ui.cookie_profile`, `ui.cookie_file`, `ui.cookie_policy`, `ui.cookie_auth_domains` via `settings`.
  - Resolve effective `(CookieSource, CookiePolicy)` with explicit CLI/MCP overrides (`--cookies-from-browser`, `--cookie-profile`, `--cookies`, `--no-cookies`) falling back to saved settings.
  - Implement `Auto` policy retry (try unauthenticated first unless domain is remembered or policy is `Always`; on `AuthRequired`, retry once with cookies and remember the domain on success).
  - Add `spool cookies {status,set,import,clear}` subcommands.
  - Include `cookies: CookieHealthReport` in `DoctorOutcome` (`spool doctor --json` and text output).
  - Pass configured cookies into `subs_poll` and `serve.rs` endpoints (`grab`, `probe`, `transcript`) without disturbing existing uncommitted `serve.rs` work.
- **`spool-desktop` (`state.rs`, `backend.rs`, `ui/tools.rs`, `ui/queue.rs`)**:
  - Upgrade Tools cookie card with live status pill, `cookies.txt file` option, discovered profile dropdown, `Auto`/`Always` policy dropdown, macOS **Open Full Disk Access** + **Re-check** buttons when `PermissionDenied`, and `cookies.txt` path/import/clear controls with loaded domain & expiry summary.
  - Auto-recheck cookie permissions on refresh and setting changes.
  - Implement `Auto` policy fallback retry in `run_grab_job`, pass cookies into `PollSubscriptions`, and fix `RetryJob`/`ResumeJob` to apply the current cookie configuration.
  - Add a **Cookie settings** button on failed auth/cookie-permission queue cards in `ui/queue.rs`.
- **`scripts/install-macos.sh`**:
  - Warn explicitly if falling back to ad-hoc signing (`-`) that macOS Full Disk Access grants will not survive rebuilds.
- **Testable outcome**: `RUSTUP_TOOLCHAIN=ohm make check` passes (all unit tests, clippy, fmt, ast-grep, design-tokens, crate boundaries, hygiene, shellcheck, ruff). Live `spool doctor --json`, `spool cookies status --json`, and `spool probe` against the Reddit link confirm accurate diagnostics and `AuthRequired` classification.

## What's Next (Future Milestone — Tier B)
- Optional signed macOS `WKWebView` login helper (`Spool.app/Contents/Helpers/`) so users can click **Sign in to Reddit** directly inside Spool and save strictly that site's cookies into Spool's `0600` jar without Full Disk Access, Keychain prompts, or browser extensions.
