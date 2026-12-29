# Spool Android UX, Onboarding & DX Waves Plan

Living implementation and verification plan for `fairly-certain/spool`.

## Constraints
- `crates/spool-android` remains `#![forbid(unsafe_code)]` with zero `spool-engine`, `spool-store`, or `rusqlite` dependencies.
- Never bundle `yt-dlp`, `ffmpeg`, `deno`, or Python inside the APK. Bundling our own cross-compiled ARM64 `spool` CLI binary in APK assets for Termux bootstrap is allowed.
- Keep `spool-cli` and `spool-desktop` build times and binary footprints unaffected (no leaking `media-av` or Android-only crates into desktop/CLI, no duplicate shared-crate builds).
- Every wave ends with `RUSTUP_TOOLCHAIN=ohm make check`, a read-only outside review by `gpt-6.3-astra` (`reasoningEffort: high`) with pragmatic triage, atomic conventional commits pushed to `main`, green GitHub CI, and end-to-end verification on a single reused `boat-android-emu` machine (`spool-waves-emu`).

## Wave 0: Developer Experience, Build Times & Fast Inner Loop
- **Goal:** Slash warm APK rebuild times from full Kotlin+DEX+aapt2+LTO rebuilds to ~1–2s packaging for Rust-only edits and provide a single-command emulator loop.
- **Deliverables:**
  - Record cold & warm baseline build times on `boat-android-emu/spool-waves-emu`.
  - Upgrade `scripts/build-android.sh`:
    - `--profile dev|fast-release|release` (with `fast-release` default for dev loops).
    - Auto-detect `~/Library/Android/sdk` on macOS when `ANDROID_HOME` is unset.
    - Content-hashed incremental caches (no `rm -rf "$OUT"`): `aapt2` resources, Rune Kotlin + `kotlin-stdlib` DEX, and app Kotlin DEX cached independently.
    - Optional `--bundle-spool-cli <path>` bundling ARM64 `spool` CLI binary + SHA-256 manifest into APK `assets/`.
  - Add `Makefile` Android targets (`android-apk`, `android-fast`, `android-loop`, `android-phone-cli`) and `scripts/android-loop.sh` (incremental build, `adb install -r`, launch, crash check, screenshot capture).
  - Re-benchmark warm Rust-only and Kotlin-only rebuilds.
- **Testable outcomes:** `shellcheck` passes on all scripts; warm Rust-only APK repackaging takes ~1–2s (vs cold baseline); `fast-release` APK installs and renders cleanly on `boat-android-emu/spool-waves-emu`.

### Build Benchmarks (recorded on `boat-android-emu/spool-waves-emu`)
| Scenario | Baseline (before Wave 0) | After Wave 0 | Notes |
| --- | --- | --- | --- |
| Cold `x86_64` APK build | 159s (debug, 67 MB) | 154.5s (`fast-release`, 47 MB) | Cold Cargo dominates first build; primes resource + Rune DEX caches |
| Warm Rust-only incremental (`fast-release`) | 20.0s (debug, full rebuild) | **3.29s** (`cargo 0.80s`, `res 0.06s hit`, `kt+dex 1.47s hit`, `pkg+sign 0.85s`) | **6.1x faster**; zero `aapt2`/`kotlinc`/`d8` work |
| Warm Kotlin-only incremental (`SpoolActivity.kt`) | 20.0s+ (21 Rune+App files + stdlib) | **7.42s** (`cargo 0.12s`, `res 0.04s hit`, `kt+dex 6.44s`, `pkg+sign 0.73s`) | Reuses cached Rune+stdlib DEX; compiles only app `.kt` |
| Final `arm64-v8a` release APK size | 34 MB (pre-Wave 0, no bundled CLI) | _pending Wave 3_ | Includes bundled ARM64 `spool` CLI asset |

## Wave 1: Foolproof Staged Onboarding, Live Termux Detection, Android 15/16 Reliability & Brand Polish
- **Goal:** Zero-mistake staged onboarding with live host state detection, automatic resumable Termux installation with zero `/sdcard` or `termux-setup-storage`, Android 15/16 `APP_BACKGROUND` protection, clean shutdown with zero orphans, branded splash, and haptics.
- **Deliverables:**
  - Zero-unsafe Kotlin->Rust host bridge (`filesDir/host_status.json` atomically written by `SpoolActivity.kt`, polled/read by `spool-android` via `rune::android::files_dir()`).
  - Accurate Termux capability detection via `packageManager.resolveService(com.termux.RUN_COMMAND)`: Not Installed vs Google Play build (no `RunCommandService`) vs GitHub/F-Droid build (`RunCommandService` present).
  - `PowerManager.isIgnoringBatteryOptimizations("com.termux")` check + 1-tap Termux App Info / Battery settings action + DNS/`Errno 7` failure diagnosis card.
  - `com.termux.RUN_COMMAND` + `com.termux.RUN_COMMAND_PENDING_INTENT` `BroadcastReceiver` returning `exit_code`, `stdout`, `stderr` for live probe and resumable 6-step bootstrapper (`flock`, `DEBIAN_FRONTEND=noninteractive`, `DPkg::Lock::Timeout=15`, `pkg upgrade` before `pkg install`, `--version`/`-version` smoke checks, managed `yt-dlp` nightly / `yt-dlp-ejs`, ephemeral 30s token-gated `127.0.0.1` loopback APK-asset handoff with SHA-256 verification for `spool`, `exec spool serve --bind 127.0.0.1:7780`).
  - Hard-gated 5-stage first-run Setup UI (collapsing completed steps, locking future steps, with "Connect to a remote Spool host instead" escape hatch; skipped completely once `local_setup_completed` or connected).
  - `POST /v1/shutdown` (loopback-only or authenticated) on `spool serve` + "Stop Local Sandbox" in Sandbox tab; smart idle `termux-wake-lock` management.
  - `RuneSplash` (`#0A0E15` + Spool mark) and subtle `rune::haptics` ticks.
- **Testable outcomes:** Unit tests for every onboarding stage transition, Play Store vs GitHub Termux branching, battery exemption gate, `host_status.json` parsing, `POST /v1/shutdown`; end-to-end emulator screenshots of staged onboarding and live sandbox connection in dark + light mode.

## Wave 2: Flagship Daily Capture, Redesigned Visual Library & Clear Media Actions
- **Goal:** Turn Queue & Library into a visual, effortless daily driver with zero confusing "Download & Share" wording.
- **Deliverables:**
  - `GET /v1/media/{id}/thumbnail` (and job thumbnail endpoint where available) in `spool serve` with path containment, byte cap, ETag/Cache-Control.
  - Bounded in-memory thumbnail LRU cache in `spool-android` + crisp 16:9 thumbnails across Queue, Library, and Detail.
  - Live debounced pre-grab preview via `POST /v1/probe` (thumbnail, title, uploader, duration, format/size guidance, playlist detection offering single vs playlist).
  - Upgraded Share Sheet quick-grab presets (Video, Audio, Best) + optional "Auto-grab on share" setting.
  - Smart dismissible clipboard URL detection chip on app resume (never auto-submitting or nagging dismissed URLs).
  - Redesigned Library list (16:9 thumbs + duration badge, filter chips, sort, storage-used summary, auto-transcribe toggle, highlighted FTS5 transcript search snippets + timestamp jump).
  - Redesigned Media Detail & Clip actions: **Play**, **Save to Gallery / Music** (Android `MediaStore` into `Movies/Spool` or `Music/Spool`, zero storage permission prompt on Android 10+), **Open with...** (`ACTION_VIEW`), **Share** (subtle "Preparing..." only if transferring remotely), **Copy Link**, and **Delete** (`DELETE /v1/library/{id}`, `DELETE /v1/clips/{id}` with confirmation and file cleanup).
- **Testable outcomes:** Server API tests for thumbnail containment/ETag and media/clip delete; Android tests for probe preview, LRU cache bounds, FTS snippet jump, filter/sort, and zero "Download & Share" copy; verified live on Boat emulator with real MediaStore save and visual dark/light screenshots.

## Wave 3: In-App Native Playback, Visual/Transcript Clipping, Notifications & Multi-Sandbox
- **Goal:** Watch, listen, clip by tapping transcript lines or chapters, track background grabs via Android notifications, and switch sandboxes in one tap.
- **Deliverables:**
  - In-app native video & audio player in Media Detail & Clips using Rune's `RuneMediaPlayer` (`MediaCodec` + `AudioTrack`), feature-gated strictly to `spool-android` so `spool-cli`/`spool-desktop` stay unaffected. Includes poster, play/pause, scrub bar, elapsed/total time, playback speed selector, fullscreen toggle, and clean background pause / decoder teardown.
  - Interactive transcript & chapter clipping: tap transcript line -> jump player / set clip start / set clip end; probe chapter chips for 1-tap chapter clipping; visual range bar + preview.
  - Contextual Android notifications (`POST_NOTIFICATIONS` requested on first grab, never cold on launch): live progress notification with Cancel action, completion notification with Play / Clip / Share actions.
  - Named multi-sandbox profiles ("This Phone", "MacBook", "Linux Box") with 1-tap switching from the header connection pill and generation-tagged state isolation.
  - Optional Netscape `cookies.txt` import handoff to local sandbox (or documented tradeoff if deferred for safety/scope).
- **Testable outcomes:** Workspace build check verifying `spool-desktop`/`spool-cli` do not pull `media-av`; unit tests for multi-sandbox switching, transcript-to-clip range actions, and notification state; live emulator test of playback, transcript clipping, notifications, and multi-sandbox switching.

## What's Next
1. Finish booting `boat-android-emu/spool-waves-emu` and record Wave 0 baseline APK build timings.
2. Implement Wave 0 (`scripts/build-android.sh`, `scripts/android-loop.sh`, `Makefile`), benchmark warm incremental speedups, commit & push.
3. Dispatch parallel Gemini Helium subagents for Wave 1 (server `/v1/shutdown` + Kotlin host bridge/loopback asset server/PendingIntent receiver + Rust staged onboarding UI & splash/haptics).
