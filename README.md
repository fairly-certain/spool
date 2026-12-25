# Spool

Local-first, agent-native media grabber, subtitle/transcript store, and clip/frame engine for macOS and Linux.

Spool owns the queue, SQLite WAL + FTS5 library, cleaned transcripts, timestamp clipping, keyframe extraction, CLI/MCP API, and native Rune desktop app. Site extraction and media muxing are delegated to upstream `yt-dlp`, `deno`/`node`, and `ffmpeg`/`ffprobe` as supervised subprocesses.

## Workspace Layout

- `crates/spool-protocol`: wire and storage contract types (zero OS, UI, SQLite, or async deps).
- `crates/spool-core`: URL validation, presets, job state transitions, and VTT/SRT rolling-caption cleaner.
- `crates/spool-store`: SQLite WAL + FTS5 library, job records, cleaned transcripts, and durable file helpers.
- `crates/spool-engine`: supervised `yt-dlp`, `ffmpeg`, `ffprobe`, and `deno` runner plus tool health checks (`doctor`).
- `crates/spool-cli`: `spool` CLI and `spool mcp serve` stdio MCP server (zero Rune/GUI deps).
- `crates/spool-desktop`: native Rune desktop UI (`rune-kit` + `rune-theme-opencode`).

## Development

```sh
RUSTUP_TOOLCHAIN=ohm make check   # pins, path-deps, tokens, scripts-test, fmt, clippy, test
make build                        # build all workspace crates
make install-cli                  # install release `spool` binary to ~/.local/bin/spool
make snap                         # render a headless desktop scene snapshot
```

Release and install builds use stock Rust `1.100.0` (see `rust-toolchain.toml`).

## Licence

Apache License 2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
