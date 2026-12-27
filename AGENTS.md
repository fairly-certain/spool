# Agent Guidelines for `spool`

## Shared Working Tree & Orientation
- Run `git rev-parse --show-toplevel && git status -sb` before editing. Stage only explicit paths you touched; never run `git add -A`, `git stash`, or revert another agent's dirty files.
- Internal roadmaps and phase plans live outside this repository at `../fairly-certain-internal/products/spool/README.md`. Reference the phase in commits (`feat(phase-1): ...`, `fix(phase-1): ...`).
- Never commit downloaded media, local SQLite databases, or private user payloads into Git.

## Crate Boundaries (Strict DAG)
All workspace crates inherit `[lints] workspace = true`, which enforces `unsafe_code = "forbid"`.
- `spool-protocol`: pure contract types (`JobId`, `MediaId`, `JobState`, `ProgressEvent`, `Preset`, `ToolHealth`). Zero OS, UI, SQLite, or async deps.
- `spool-core`: URL validation, presets, job state machine, and deterministic VTT/SRT cleaner. Depends only on `spool-protocol`.
- `spool-store`: SQLite WAL + FTS5 library, jobs, transcripts, clips, and `spool_store::durable` atomic file helpers. Depends on `spool-protocol` (not `spool-core`).
- `spool-engine`: supervised `yt-dlp`, `ffmpeg`, `ffprobe`, and `deno`/`node` execution plus `doctor` health checks. Depends on `spool-protocol` and `spool-core`.
- `spool-cli`: `spool` CLI and `spool mcp serve` stdio MCP server. Zero Rune/GUI deps.
- `spool-desktop`: native Rune UI binary using `rune-kit` and `rune-theme-opencode`.

## Build & Check Loop (Ohm)
- Run `RUSTUP_TOOLCHAIN=ohm make check` for local development (`pins`, `path-deps`, `tokens`, `boundaries`, `scripts-test`, `fmt`, `clippy`, `test`).
- `OHM_DEV_GOALS` in `Makefile` scopes `CARGO_BUILD_BUILD_DIR` (`~/.cache/ohm-build-dir`) to local dev goals. Keep stock Rust (`1.100.0`) for release builds, `make install-cli`, and CI.
- `make fmt` is check-only; use `make fmt-fix` to rewrite formatting.
- Keep all `fairly-certain/rune` pins at the exact 40-char SHA shared with `somewhere-desktop` so Ohm's shared build cache hits cleanly.

## Guardrails (`clippy.toml` & Scripts)
- `std::thread::sleep`, `Instant::now`, `SystemTime::now`, raw `std::fs::{write,rename,copy,File::create,OpenOptions::open}`, raw `rusqlite::Connection::open*`, `std::process::Command::new`, and `std::thread::{spawn,Builder::spawn,yield_now}` are disallowed outside explicit `#[expect(clippy::disallowed_methods, reason = "home(<class>): <why>")]` owners.
- Always execute subprocesses with explicit argv arrays (never `sh -c`), check every exit code, capture bounded stderr, and never cache empty output as success.
- `scripts/check-rune-pins.py`, `scripts/check-path-deps.py`, `scripts/check-design-tokens.py`, and `scripts/check-crate-boundaries.py` run on `make check`.
