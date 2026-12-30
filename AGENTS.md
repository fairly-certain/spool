# Agent Guidelines for `spool`

## Shared Working Tree & Orientation
- Run `git rev-parse --show-toplevel && git status -sb` before editing. Stage only explicit paths you touched; never run `git add -A`, `git stash`, or revert another agent's dirty files.
- Start with `README.md` for architecture, install, and CLI/MCP usage, then inspect the relevant workspace crate. Reference the scope or phase in commits (for example, `feat(engine): ...`, `fix(cli): ...`).
- Never commit downloaded media, local SQLite databases, or private user payloads into Git.

## Crate Boundaries (Strict DAG)
All workspace crates inherit `[lints] workspace = true`, which enforces `unsafe_code = "forbid"`.
- `spool-protocol`: pure contract types (`JobId`, `MediaId`, `JobState`, `ProgressEvent`, `Preset`, `ToolHealth`). Zero OS, UI, SQLite, or async deps.
- `spool-core`: URL validation, presets, job state machine, and deterministic VTT/SRT cleaner. Depends only on `spool-protocol`.
- `spool-store`: SQLite WAL + FTS5 library, jobs, transcripts, clips, and `spool_store::durable` atomic file helpers. Depends on `spool-protocol` (not `spool-core`).
- `spool-engine`: supervised `yt-dlp`, `ffmpeg`, `ffprobe`, and `deno`/`node` execution plus `doctor` health checks. Depends on `spool-protocol` and `spool-core`.
- `spool-cli`: `spool` CLI, `spool mcp serve` stdio MCP server, and `spool serve` HTTP/1.1 API server. Zero Rune/GUI deps.
- `spool-desktop-backend`: Rune-free desktop backend (coordinator thread, bounded download pool, hook runner, `spool.sock` IPC, settings, and generic thumbnail cache). Depends on `spool-protocol`, `spool-core`, `spool-store`, and `spool-engine` (zero `rune*`, `spool-cli`, `spool-desktop`, or `spool-android` deps).
- `spool-desktop`: native Rune UI binary using `rune-kit` and `rune-theme-opencode`, wired to `spool-desktop-backend`.
- `spool-android`: thin Android client over `spool serve`. Depends only on `spool-protocol`, `spool-core`, `rune`, `rune-http`, `rune-kit`, and `rune-theme-opencode` (no `rusqlite`, `rustix`, `spool-store`, `spool-engine`, `spool-cli`, `spool-desktop-backend`, or `spool-desktop`).

## Build & Check Loop (Ohm)
- Run `make hooks` once per checkout to enable `.githooks/pre-commit`.
- Run `RUSTUP_TOOLCHAIN=ohm make check` for local development (`pins`, `path-deps`, `tokens`, `boundaries`, `hygiene`, `scripts-test`, `ast-grep`, `ruff`, `shellcheck`, `fmt`, `clippy`, `test`).
- Run `make deny` for `cargo-deny` licence, advisory, ban, and source checks (`deny.toml`), and `make planted` to prove every `clippy.toml` `disallowed-methods` entry still fires.
- `OHM_DEV_GOALS` in `Makefile` scopes `CARGO_BUILD_BUILD_DIR` (`~/.cache/ohm-build-dir`) to local dev goals. Keep stock Rust (`1.100.0`) for release builds, `make install-cli`, and CI.
- `make fmt` is check-only; use `make fmt-fix` to rewrite formatting.
- Pin a single `fairly-certain/rune` 40-char SHA across all Rune crates so Cargo compiles one copy and caches stay warm.

## Guardrails (`Cargo.toml`, `clippy.toml`, `ast-grep`, & Scripts)
- `[workspace.lints.clippy]` denies strict correctness, cleanliness, and style lints across all crates (including `expect_used`, `print_stderr`, `exit`, `allow_attributes`, `allow_attributes_without_reason`, `disallowed_methods`, and `disallowed_types`). Only binary entry points (`spool-cli`, `spool-desktop`) opt in to `print_stderr`; all four library crates stay stderr-free.
- Path-scoped invariants and canonical owners (`spool-store::durable`, `spool-engine`, `spool-desktop-backend`) are also indexed in `.offcut/contracts.toml` (`offcut lint .offcut/contracts.toml`).
- `std::thread::sleep`, `Instant::now`, `SystemTime::now`, raw `std::fs::{write,rename,copy,File::create,OpenOptions::open}`, raw `rusqlite::Connection::open*`, `std::process::Command::new`, and `std::thread::{spawn,Builder::spawn,yield_now}` are disallowed outside explicit `#[expect(clippy::disallowed_methods, reason = "home(<class>): <why>")]` owners.
- `ast-grep` rules (`sgconfig.yml`, `lint/ast-grep/`) enforce no raw `Command::new` outside `spool-engine` and no bare `std::thread` spawns in `spool-desktop/src/`.
- Always execute subprocesses with explicit argv arrays (never `sh -c`), check every exit code, capture bounded stderr, and never cache empty output as success.
- `scripts/check-rune-pins.py`, `scripts/check-path-deps.py`, `scripts/check-design-tokens.py`, `scripts/check-crate-boundaries.py`, and `scripts/check-public-hygiene.py` all include `--self-test` and run on `make check` and in `.githooks/pre-commit`.
- Python scripts must pass `ruff check --select F,W,I,B,UP,SIM,ANN,ARG,PTH,RUF scripts/`; shell scripts must pass `shellcheck -S style`.
