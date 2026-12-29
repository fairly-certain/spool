# Spool Android UX, Onboarding & DX Waves Plan

Living implementation and verification plan for `fairly-certain/spool`.

**Status:** Waves 0, 1, 2, and 3 completed, outside-reviewed by `gpt-6.3-astra` (`reasoningEffort: high`), verified on Android 15 (`boat-android-emu/spool-waves-emu`), pushed to `main` with green CI, and installed as a signed 16 KiB-aligned `arm64-v8a` release APK (with bundled ARM64 `spool` CLI) onto Micheál's connected OnePlus (`CPH2663`).

## Constraints
- `crates/spool-android` remains `#![forbid(unsafe_code)]` with zero `spool-engine`, `spool-store`, or `rusqlite` dependencies.
- Never bundle `yt-dlp`, `ffmpeg`, `deno`, or Python inside the APK. Bundling our own cross-compiled ARM64 `spool` CLI binary + SHA-256 manifest in APK `assets/spool-cli/` is allowed and verified (`unzip -l` confirmed zero forbidden tools).
- Keep `spool-cli`, `spool-desktop`, and `spool-desktop-backend` build times and binary footprints unaffected (`rune/media` is gated strictly under `[target.'cfg(target_os = "android")'.dependencies]`; verified with `cargo tree --locked` on macOS/Linux).
- Every wave ended with `RUSTUP_TOOLCHAIN=ohm make check`, a read-only outside review by `gpt-6.3-astra` (`reasoningEffort: high`) with pragmatic triage, atomic conventional commits pushed to `main`, green GitHub CI, and end-to-end emulator verification.

## Wave 0: Developer Experience, Build Times & Fast Inner Loop (Done — `af95370`, `d9bea10`)
- **Delivered:**
  - Upgraded `scripts/build-android.sh`:
    - `--profile dev|fast-release|release` (`fast-release` default for dev loops).
    - Auto-detection of `~/Library/Android/sdk` and Android Studio `kotlinc` on macOS.
    - Content-hashed incremental caches (no destructive `rm -rf "$OUT"`): `aapt2` resources, Rune Kotlin + `kotlin-stdlib` DEX, and app Kotlin DEX cached independently; relative `find` so Cargo `~/.cargo` checkouts are never excluded.
    - `--bundle-spool-cli <path>` bundling ARM64 `spool` CLI binary + `sha256.txt` into APK `assets/spool-cli/`.
  - Added `scripts/android-loop.sh` and `Makefile` targets (`android-apk`, `android-release-arm64`, `android-loop`).
  - Reused a single warm `boat-android-emu/spool-waves-emu` machine across Waves 0–3, then destroyed it cleanly after verification.

### Build Benchmarks
| Scenario | Baseline (before Wave 0) | After Waves 0–3 | Notes |
| --- | --- | --- | --- |
| Cold `x86_64` APK build (Boat) | 159s (debug, 67 MB) | 154.5s (`fast-release`, 47 MB) | Cold Cargo dominates first build; primes resource + Rune DEX caches |
| Warm Rust-only incremental (`fast-release`, Boat) | 20.0s (debug, full rebuild) | **3.29s** (`cargo 0.80s`, `res 0.06s hit`, `kt+dex 1.47s hit`, `pkg+sign 0.85s`) | **6.1x faster**; zero `aapt2`/`kotlinc`/`d8` work |
| Warm Kotlin-only incremental (`SpoolActivity.kt`, Boat) | 20.0s+ (21 Rune+App files + stdlib) | **7.42s** (`cargo 0.12s`, `res 0.04s hit`, `kt+dex 6.44s`, `pkg+sign 0.73s`) | Reuses cached Rune+stdlib DEX; compiles only app `.kt` |
| Emulator install + launch + crash-check + screencap | Manual multi-step | **6.67s** (`scripts/android-loop.sh`) | Incremental install + logcat check + screencap |
| Final `arm64-v8a` release APK (macOS, Wave 3) | 34 MB (pre-Wave 0, no CLI, no `rune/media`) | **38 MB** (`libspool_android.so` 36.3 MB + `assets/spool-cli/spool` 4.4 MB) | `zipalign -c -P 16 4` OK; V3.0 signed; includes `rune/media` + bundled ARM64 `spool` CLI |

## Wave 1: Foolproof Staged Onboarding, Live Termux Detection, Android 15/16 Reliability & Brand Polish (Done — `e076c8c`)
- **Delivered:**
  - Zero-unsafe Kotlin-to-Rust host bridge (`TermuxHostStatus.kt` writing `filesDir/host_status.json`, read via `rune::android::files_dir()`).
  - Exact Termux capability detection via `packageManager.resolveService(com.termux.RUN_COMMAND)`: Not Installed vs Google Play build (manual mode option) vs GitHub/F-Droid build (automatic setup).
  - `PowerManager.isIgnoringBatteryOptimizations("com.termux")` gate + 1-tap Termux App Info / Battery action + DNS/`Errno 7` diagnosis banner.
  - `TermuxResultReceiver.kt` + `TermuxBootstrapManager.kt` + `SpoolAssetLoopbackServer.kt`: live tool `--version` probes, resumable 6-step bootstrapper (`preflight`, `upgrade_termux`, `media_tools`, `yt_dlp_ejs`, `spool_engine` over ephemeral token-gated `127.0.0.1` loopback HTTP with SHA-256 verification, `start_sandbox` via `exec spool serve --bind 127.0.0.1:7780`).
  - Gated 5-stage first-run setup UI (`ui/onboarding.rs`) with remote-host escape hatch, skipped once local setup completes after verified full doctor pass.
  - `POST /v1/shutdown` (loopback-only or bearer-authenticated) + "Stop Local Sandbox" (loopback endpoints only), Rust-owned `TermuxWakeLock` (`120s` idle auto-release), `RuneSplash` on `#0A0E15`, and subtle `rune::haptics`.
- **Astra Wave 1 review triage:** Fixed all 12 real defects (including `.cargo` Kotlin path filter regression, remote-escape onboarding trap, loopback-only Stop Sandbox, `pgrep -x`, Rust-owned wake lock, dequeued-job cancel on shutdown, process-restart bootstrap persistence, unique one-shot `PendingIntent` URIs, active client socket close + monotonic deadline on loopback asset server, tool probe exit status capture, doctor-verified completion persistence, duplicate manifest receiver).

## Wave 2: Flagship Daily Capture, Redesigned Visual Library & Clear Media Actions (Done — `14a06c2`)
- **Delivered:**
  - `GET`/`HEAD` `/v1/media/{id}/thumbnail` and `/v1/queue/{id}/thumbnail` (canonical path containment, 8 MiB cap, magic MIME sniff, strong ETag + `304`), `DELETE /v1/library/{id}` and `DELETE /v1/clips/{id}` (reference-counted safe file unlink), `auto_transcribe` on `POST /v1/grab` (preserved across retries), `POST /v1/grab/playlist`, and word-boundary FTS5 `transcript_hits` with `timestamp_ms`.
  - 48-entry thumbnail LRU cache (`thumbs.rs`) + dedicated `spool-android-thumbs` background worker + overdue poll servicing.
  - Live debounced pre-grab `/v1/probe` preview (`tx.wake_after`, stale-probe guard) with playlist single-vs-all choice, upgraded Share Sheet quick-grab presets (`auto_grab_on_share`, `auto_transcribe_on_grab`), and smart dismissible clipboard URL pill (`EXTRA_IS_SENSITIVE` respected, cleared on pause/stop).
  - Redesigned Library list (16:9 thumbs + duration badges, count + storage header, filter chips, sort, FTS5 snippet jumps into centered 120-segment transcript windows) and Media Detail / Clip actions (**Play**, **Save to Gallery / Music** via Android 10+ zero-permission `MediaStore` `IS_PENDING`, **Open with...** via `SpoolMediaProvider`, **Share**, **Copy Link**, 2-step **Delete** — zero `"Download & Share"` wording).
- **Astra Wave 2 review triage:** Fixed all 11 real defects (shared-file unlink reference checks, sensitive clipboard handling, dedicated thumbnail workers + LRU promotion, stale probe invalidation, `..` filename normalisation, playlist zero-job/partial-count handling, word-boundary FTS5 alignment, centered 120-segment window, auto-grab busy guard, initial `last_media_save_seq` seeding, `auto_transcribe` retry persistence). Kept API 26–28 legacy save guidance clean without adding broad legacy storage permissions to the manifest.

## Wave 3: In-App Native Playback, Clipping Studio, Notifications, Multi-Sandbox & Cookies (Done — `68d9aea`, `519c804`)
- **Delivered:**
  - **Server (`serve.rs`, `spool-protocol`):** RFC 9110 single byte-range streaming (`206 Partial Content`, `416 Range Not Satisfiable`, `Accept-Ranges: bytes`) for media and clip downloads; `GET /v1/cookies`, `POST /v1/cookies/import`, and `DELETE /v1/cookies` with loopback/bearer guard, 1 MiB cap, serialized `cookies_lock`, Unix `0600` temp staging, and redacted `Debug`.
  - **Kotlin (`SpoolNotificationManager.kt`, `SpoolActivity.kt`, `TermuxHostStatus.kt`, `AndroidManifest.xml`):** Contextual `POST_NOTIFICATIONS` request on first grab (never on cold launch), profile-tagged `spool_downloads` (`IMPORTANCE_LOW`, Cancel) and `spool_completed` (`IMPORTANCE_DEFAULT`, Play / Clip / Share or Open Queue for media-less jobs) channels via Android 12+ compliant `PendingIntent.getActivity`, persistent bounded `pending_actions` queue with `/notify/ack` + `/notify/clear_profile` + `/notify/reconcile`, `app_in_background` lifecycle tracking, and non-blocking coalesced background writer (`spool-host-status-io`).
  - **Rust Android (`player.rs`, `host.rs`, `config.rs`, `client.rs`, `backend.rs`, `state.rs`, `theme.rs`, `ui/*`):**
    - In-app native video & audio player (`rune/media` strictly on Android targets) with poster, play/pause, `-10s`/`+10s`, 40px-tall 0%–100% scrub bar, playback speed (`0.75x`–`2x`), full-viewport fullscreen overlay (`Back` exits fullscreen), clip-target source-time translation, background decoder release with `ResumeBookmark`, and off-UI-thread `PlayerReaper` teardown.
    - Interactive Transcript & Chapter Clipping Studio: tap any segment for `Jump`, `Set Start`, `Set End` (rounding end up to whole seconds); dedicated isolated `spool-android-probe` chapter worker + 32-entry cache; unified `spool_core::parse_timestamp_seconds` + `validate_clip_range`; visual range bar with `Start = Now`, `End = Now`, `Preview Range`, and collapsed-transcript focus when entering via Clip notification.
    - Named multi-sandbox profiles ("This Phone" + custom remotes) with backward-compatible token-preserving migration, bounded scrollable 1-tap header switcher drawer, and full generation-tagged state isolation.
    - Secure multiline `TextArea` Netscape `cookies.txt` import card preserving newlines and trailing tabs, with sequenced `Fetch`/`Import`/`Clear` responses and zero persistence of raw cookies.
    - High-contrast light-mode `accent_text` (`#92400E`) token, bounded session collections, and dirty-only playback poll updates.
- **Astra Wave 3 & holistic review triage:** Fixed all 4 High, all 15 Medium, and all 9 Low items (multiline `TextArea`, profile-tagged notification routing/reconciliation, `pending_actions` queue + dedicated host watcher + off-UI disk writes, background decoder release + off-UI reaper + unified teardown, isolated chapter probe worker, cookie operation sequencing + connect refresh + server lock + redacted `Debug`, legacy token migration + clean presets, clip-target time translation + `spool_core` clip validation, Clip notification collapsed transcript, dirty-only playback polling + on-demand transcript copy, 40px accurate scrubber, Android `--tests` compile arity, light-mode `#92400E` contrast, full-viewport fullscreen, bounded drawer/caches, `Accept-Ranges` on `416`).

## Verification Record
- **Workspace checks:** `RUSTUP_TOOLCHAIN=ohm make check` passed across all 8 workspace crates (`spool-protocol`: 19 tests, `spool-core`, `spool-store`: 36 tests, `spool-engine`, `spool-android`: 43 tests, `spool-desktop-backend`, `spool-cli`: 57 tests, `spool-desktop`), plus `check-rune-pins`, `check-path-deps`, `check-design-tokens`, `check-crate-boundaries`, `check-public-hygiene`, `ast-grep`, `ruff`, `shellcheck`, `cargo fmt`, `clippy --all-targets -- -D warnings`, and `cargo-deny`.
- **Android cross-compilation:** Verified `cargo check --target aarch64-linux-android -p spool-android --tests --locked`, `x86_64` `fast-release` APK, and `arm64-v8a` `release` APK (`38 MB`, `16 KiB zipalign: OK`, V3.0 signed, bundled `assets/spool-cli/{spool,sha256.txt}`).
- **Live Boat Android 15 emulator E2E:** Visually verified dark + light screenshots across Wave 1 onboarding/shutdown, Wave 2 thumbnails/MediaStore save/Library/Detail, and Wave 3 live H.264 inline playback over HTTP `206`, header multi-sandbox switcher, tapped transcript actions, Clip notification deep-link, multiline cookies `TextArea`, and high-contrast light mode, with zero fatal logcat errors. Boat machine `boat-android-emu/spool-waves-emu` destroyed cleanly afterwards.
- **OnePlus (`CPH2663`) Wi-Fi ADB install:** Installed `spool-android-arm64-v8a.apk` cleanly in place via `adb install -r` (2.79s, preserving app data); verified `SpoolMediaProvider`, `POST_NOTIFICATIONS`, and `RUN_COMMAND` via `dumpsys package` without unlocking the locked phone.
- **CI on `origin/main`:** Green (`519c804`, run `52436930229`).

## What's Next
- Unlock the OnePlus and tap through the updated app (inline playback, Clip Studio, header switcher, and Termux auto-upgrade of `spool` from APK assets) at your convenience.
- When ready for public APK releases, configure a dedicated release keystore (`--keystore` / CI signing secret) and GitHub Releases publishing workflow for signed `arm64-v8a` APKs.
