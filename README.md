<p align="center">
  <img src="assets/brand/spool-icon.svg" alt="Spool icon" width="84" height="84">
</p>

<h1 align="center">Spool</h1>

<p align="center">
  <strong>Local-first, agent-native media grabber, subtitle/transcript store, and clip/frame engine for macOS and Linux.</strong><br>
  Built in Rust with <a href="https://github.com/fairly-certain/rune">Anomaly Rune</a> · Part of the <a href="https://fairlycertain.dev">Fairly Certain</a> suite.
</p>

<p align="center">
  <a href="https://github.com/fairly-certain/spool/actions/workflows/ci.yml"><img src="https://github.com/fairly-certain/spool/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-2B2E33.svg" alt="Licence: Apache-2.0"></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux-2B2E33.svg" alt="Platform: macOS | Linux">
  <img src="https://img.shields.io/badge/rust-1.100%2B-2B2E33.svg" alt="Rust 1.100+">
</p>

> [!NOTE]
> **Early alpha software.** Spool is in active development and is currently tailored to the author's own workflows while being made more general. Expect rough edges and breaking changes. Feedback and issues are welcome.

Spool owns the download queue, SQLite WAL + FTS5 library, cleaned transcripts, timestamp clipping, keyframe extraction, CLI/MCP API, and native Rune desktop app. Site extraction and media muxing are delegated to upstream `yt-dlp`, `bun`/`deno`/`node`, and `ffmpeg`/`ffprobe` as supervised subprocesses.

## Screenshots

<p align="center">
  <img src="docs/screenshots/queue-active-dark.png" alt="Spool native desktop active queue showing live download progress, speed, ETA, codec metadata, and pause/cancel controls" width="900">
</p>

<p align="center">
  <img src="docs/screenshots/library-transcript-dark.png" alt="Spool media library and transcript inspector showing FTS5 search, clips, timestamped transcript, and GPU-resized thumbnails" width="900">
</p>

<details>
<summary>Tool health view (light theme)</summary>

<p align="center">
  <img src="docs/screenshots/doctor-degraded-light.png" alt="Spool tool health view reporting a failing ffmpeg binary alongside healthy yt-dlp, bun, and ffprobe plus browser session cookie settings" width="900">
</p>

</details>

## What it does

### Native desktop app (`spool-desktop`)

- **Concurrent download queue**: 3-worker download pool with live byte, speed, and ETA progress, pause/resume, and queue clear/remove controls.
- **Format & quality controls**: pick quality ceilings (`Best`, `4K`, `1080p`, `720p`, `480p`, `Audio`) and target containers or audio formats (`Auto`, `MP4`, `MKV`, `WebM`, `MP3`, `M4A`, `WAV`, `FLAC`).
- **Library, transcripts, and clips**: GPU-resized video thumbnails, off-thread SQLite FTS5 search across titles, uploaders, IDs, and transcripts, persisted video chapters in the media inspector (click a chapter to fill clip bounds), in-app transcript copy/refresh and local audio transcription (`Hex` / `WhisperKit`), zero-watcher missing-file detection with graceful folder reveal and one-click re-download, and direct clip creation.
- **Subscriptions, Events & sessions**: Subscriptions tab with 4-worker parallel polling, an **Events** tab to configure shell-free event hooks, emit triggers, and inspect recent events, plus optional Browser Session Cookies for Chrome, Brave, Firefox, Safari, and Edge (no credentials are stored in Spool).
- **Light and dark themes**: built with `rune-kit` and `rune-theme-opencode`, receiving live CLI updates over a local `0600` Unix socket (`spool.sock`).

### Media & transcript engine (`spool-engine`)

- **Single-pass `yt-dlp` grabs**: uses `-N 4` concurrent fragments and `--buffer-size 16K`, probes the final muxed codec via `ffprobe`, prefers the unpacked PyInstaller onedir bundle (`yt-dlp-bundle/yt-dlp_macos`) on macOS for fast startup, and selects a compatible JS runtime (`bun` 1.0–1.3.*, then `deno`, then `node`, falling back to `bun`).
- **Deterministic clips, audio, and frames**: `ffmpeg` stream-copy clipping with `-movflags +faststart` for ISO BMFF containers (`mp4`, `m4a`, `m4v`, `mov`), audio extraction (`wav`/`m4a`/`mp3`/`flac`, including `--mono-16k` 16 kHz mono WAV for speech-to-text models), `-protocol_whitelist file`, and bounded-parallel keyframe input seeking (up to 4 workers) for sparse intervals and explicit timestamps.
- **Cleaned transcripts & external STT hooks**: resolves regional caption variants (`en` -> `en-US`/`en-orig`), normalises VTT/SRT rolling captions into plain text, timestamped segments, or JSON stored in SQLite FTS5, supports opt-in local audio transcription (`--from-audio --transcriber hex|whisperkit|<cmd>` or `SPOOL_TRANSCRIBER_CMD`), and accepts external transcript ingestion (`--ingest` / `spool_transcript_ingest`).

### Reactive events & external listeners

Spool writes a durable, monotonic event log (`events` table with a persistent 53-bit `boot_epoch` cursor) atomically alongside every job, media, transcript, clip, and subscription mutation, and streams live push frames over `spool.sock` (falling back to `PRAGMA data_version` polling when the desktop app is closed). Stored events are automatically pruned after 30 days or 50,000 rows (configurable via `events.retention_days` and `events.max_rows`, or run on demand with `spool events --prune`), and event `detail` metadata is capped UTF-8-safely at 4 KiB. External tools, agents, or local Whisper/Hex/LLM workers can react cleanly without polling loops:

```sh
spool wait --after-seq 0 --kind media_added,transcript_missing --timeout-sec 45 --json
spool events --follow --kind media_added --forever     # live NDJSON event stream
spool hooks add --on media_added --cmd "spool transcript {media_id} --from-audio --transcriber hex"
spool hooks list && spool hooks test <hook-id>
spool audio <media-id-or-path> --mono-16k              # 16 kHz mono WAV for STT models
spool transcript <media-id> --from-audio --transcriber hex
spool transcript <media-id> --ingest notes.vtt --source whisper
spool trigger --source custom-worker --media <media-id> --detail "transcribed"
```

### Agent-native CLI & MCP server (`spool-cli`)

Every CLI command accepts `--json` for machine-readable output, `--data-dir` / `--library-dir` overrides, and `--agent <name>` for audit logging in `agent_audit`.

```sh
spool doctor --update                                  # check tools (including bun & cookies) and update managed yt-dlp
spool probe https://example.com/watch?v=123 --json     # compact metadata, chapters, codec summary (--full for raw formats)
spool grab URL1 URL2 --concurrency 3 --with-transcript # concurrent multi-URL grab with idempotent reuse & subtitles
spool transcript <id-prefix-or-url> --format chapters --max-chars 6000
spool audio <media-id-or-path> --mono-16k
spool clip <media-id-or-path> --from 01:15 --to 02:30
spool frames <media-id-or-path> --chapters --contact-sheet
spool library search "sqlite wal" --json               # searches transcripts, titles, uploaders, and IDs
spool subs poll --limit 10 --grab
spool events --limit 20 --json
spool wait --kind transcript_missing --timeout-sec 45 --json
```

`spool mcp serve` runs a newline-delimited JSON-RPC 2.0 stdio MCP server (with bounded non-blocking worker threads for `spool_wait` so `ping` and read calls stay responsive) exposing 15 tools: `spool_probe`, `spool_grab`, `spool_transcript`, `spool_transcript_ingest`, `spool_audio`, `spool_clip`, `spool_frames`, `spool_queue`, `spool_library`, `spool_subs`, `spool_events`, `spool_wait`, `spool_trigger`, `spool_hooks`, and `spool_doctor`.

Register it in any MCP-compatible client:

```json
{
  "mcpServers": {
    "spool": {
      "command": "spool",
      "args": ["mcp", "serve"]
    }
  }
}
```

### HTTP API server (`spool serve`) & Android thin client

`spool serve` exposes the local library, queue, clip/media file streaming, events, and tool health over HTTP/1.1 JSON (`/v1/*`) for thin clients such as `spool-android`:

```sh
# Loopback default (127.0.0.1:7780, no token required)
spool serve

# Non-loopback bind requires both --allow-remote and a bearer token (or SPOOL_SERVE_TOKEN)
spool serve --bind 0.0.0.0:7780 --allow-remote --token "$SPOOL_SERVE_TOKEN"
```

Inside an Android Linux Terminal VM, Termux, or an Android emulator environment, run `spool serve` locally on `127.0.0.1:7780` (or point the app at a remote instance protected with `--allow-remote --token`). Build the thin-client APK without Gradle:

```sh
bash scripts/build-android.sh --abi x86_64    # or --abi arm64-v8a --release
```

### Optional suite seams

All cross-tool integrations are opt-in and off by default:

- `--from-shelf`: read the most recent HTTP(S) URL from [Shelf](https://github.com/fairly-certain/shelf) when grabbing.
- `--to-shelf`: send downloaded file paths (`grab`) or cleaned transcript text (`transcript`) back to Shelf.
- `--route <proxy-or-name>`: pass an explicit proxy URL or named route resolved from `SPOOL_ROUTE_<UPPER_ALNUM>`.
- `--offload <provider>`: delegate a grab to a remote provider via `sw`.

## Install

### Prerequisites

- **Rust**: `1.100.0` or newer (selected automatically by [`rust-toolchain.toml`](rust-toolchain.toml)).
- **Media tools**: `ffmpeg` and `ffprobe` on `PATH`.
- **`yt-dlp`**: managed automatically via `spool doctor --update` (uses the unpacked onedir bundle on macOS), or install your own on `PATH`.
- **JS runtime**: `bun`, `deno`, or `node` (needed by `yt-dlp` for site challenges).
- **Linux GUI build dependencies**: `libxkbcommon-dev`, `libwayland-dev`, `libx11-dev`, `pkg-config`, and `libssl-dev`.

### Build and install

```sh
git clone https://github.com/fairly-certain/spool.git
cd spool

# macOS: builds Spool.app and ~/.local/bin/spool (ad-hoc signed)
bash scripts/install-macos.sh --profile release --dir /Applications

# Linux: builds ~/.local/bin/spool-desktop, ~/.local/bin/spool, and desktop entry
bash scripts/install-linux.sh --profile release

# CLI only (zero Rune/GUI dependencies)
cargo install --path crates/spool-cli
```

On macOS, `install-macos.sh` ad-hoc signs `Spool.app` (`codesign --force --deep --sign -`) and verifies the bundle before swapping it into place. You can also run `make install` (picks the right platform script and opens the app on macOS) or `make install-cli`.

## Development & Architecture

Spool enforces a strict workspace crate DAG with `unsafe_code = "forbid"` across every crate:

| Path | Role |
| :--- | :--- |
| `crates/spool-protocol` | Pure wire and storage contract types (`JobId`, `MediaId`, `JobState`, `ProgressEvent`, `Preset`, `ToolHealth`). Zero OS, UI, SQLite, or async deps. |
| `crates/spool-core` | URL validation, presets, job state transitions, and deterministic VTT/SRT rolling-caption cleaner. Depends only on `spool-protocol`. |
| `crates/spool-store` | SQLite WAL + FTS5 library, jobs, transcripts, clips, audit log, and atomic file helpers (`spool_store::durable`). Depends only on `spool-protocol`. |
| `crates/spool-engine` | Supervised `yt-dlp`, `ffmpeg`, `ffprobe`, and JS runtime execution plus `ToolDoctor` health checks. Depends on `spool-protocol` and `spool-core`. |
| `crates/spool-cli` | `spool` CLI, `spool mcp serve` stdio MCP server, and `spool serve` HTTP/1.1 API server. Zero Rune/GUI deps. |
| `crates/spool-desktop` | Native Anomaly Rune desktop UI (`rune-kit` + `rune-theme-opencode`). |
| `crates/spool-android` | Thin Android client targeting `spool serve` (`rune`, `rune-http`, `rune-kit`, `rune-theme-opencode`, `spool-core`, `spool-protocol`). |

Common commands:

```sh
make hooks      # enable .githooks/pre-commit
make check      # pins, path-deps, tokens, boundaries, hygiene, scripts-test, ast-grep, ruff, shellcheck, fmt, clippy, test
make deny       # cargo-deny licence, advisory, ban, and source checks
make planted    # verify clippy.toml disallowed-methods guards still fire
make snap-all   # render headless dark/light scene snapshots to /tmp/spool-snaps
```

See [AGENTS.md](AGENTS.md) for guardrail rules and [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request.

## Licence

Licensed under the [Apache License, Version 2.0](LICENSE). See [NOTICE](NOTICE).
