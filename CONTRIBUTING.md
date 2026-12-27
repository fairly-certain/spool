# Contributing to Spool

Contributions are welcome. Keep pull requests focused, tested, and aligned with Spool's crate boundaries and safety invariants.

## Development workflow

1. Use macOS 14+ or Linux with Rust `1.100.0` (configured in `rust-toolchain.toml`), `ffmpeg`/`ffprobe`, and Python 3.
   On Linux, install the GUI build libraries: `libxkbcommon-dev libwayland-dev libx11-dev pkg-config libssl-dev`.
2. Enable the repository pre-commit hook once per checkout:

   ```bash
   make hooks
   ```
3. Run the full verification suite before opening a PR:

   ```bash
   make check
   ```

   This runs pin, path-dependency, design-token, crate-boundary, and public-hygiene checks, script self-tests, optional linters (`ast-grep`, `ruff`, `shellcheck`), `rustfmt --check`, `clippy -D warnings`, and `cargo test --workspace --locked`.
4. For dependency, licence, or lint-guard changes, also run:

   ```bash
   make deny
   make planted
   ```
5. For `spool-desktop` UI changes, render the headless scenes and inspect the output:

   ```bash
   make snap-all
   ```

## Architectural & safety guidelines

- **Respect the strict crate DAG.** `spool-protocol` has zero OS, UI, SQLite, or async deps; `spool-core` and `spool-store` depend only on `spool-protocol`; `spool-cli` stays free of Rune/GUI dependencies.
- **Keep `unsafe_code = "forbid"`** and do not weaken `[workspace.lints.clippy]` denies. Use the project's owned helpers (`spool_store::durable`, `spool-engine` subprocess supervisor) instead of raw `std::fs` writes, raw `rusqlite::Connection::open*`, `Command::new`, or bare `std::thread::spawn`.
- **Keep subprocess execution safe.** Always pass explicit argv arrays (never `sh -c`), check every exit code, bound stdout/stderr capture, and fail loudly on errors.
- **Keep Rune pinned to one 40-char SHA** across all Rune crates in `Cargo.toml` (`scripts/check-rune-pins.py` enforces this).
- **Keep Python and shell scripts clean.** Python scripts must pass `ruff check --select F,W,I,B,UP,SIM,ANN,ARG,PTH,RUF scripts/`; shell scripts must pass `shellcheck -S style`.
- **Never commit personal data or media.** Do not commit downloaded media, SQLite databases, Apple signing identities, tailnet hostnames, credentials, or real `/Users/<name>` / `/home/<name>` paths (use placeholders like `/Users/alice` or `/home/user`).
