# Security Policy

Spool executes external media tools (`yt-dlp`, `ffmpeg`, `ffprobe`, and a JS runtime) as supervised subprocesses, stores downloaded metadata and transcripts locally in SQLite, and exposes a stdio MCP server for local coding agents. Security boundaries are core to the design.

## Trust Model & Boundaries

- **Subprocess supervision:** External binaries run through explicit argv arrays in `spool-engine` (never `sh -c`) with bounded stdout/stderr buffers, timeouts, and process-group termination on cancel or timeout. `ffmpeg` invocations restrict input protocols with `-protocol_whitelist file`, and file/URL inputs reject leading dashes and control characters.
- **No unsafe Rust:** Every crate in the workspace enforces `unsafe_code = "forbid"` via `[workspace.lints.rust]`.
- **Browser session cookies:** Cookie reuse (`--cookies-from-browser` or the desktop **Browser Session Cookies** selector) delegates directly to `yt-dlp` on demand. Spool never reads, copies, logs, or stores browser credentials or cookie databases.
- **Local notification socket (`spool.sock`):** Created inside a `0700` data directory with `0600` socket permissions so only the local user can signal the desktop app to refresh. Incoming messages are bounded (`256` bytes) with a short read timeout.
- **MCP server (`spool mcp serve`):** Communicates strictly over stdio (no listening network port). Lines are capped at 16 MiB and validated against JSON-RPC 2.0 and strict per-tool schemas (`additionalProperties: false`).
- **Audit trail:** CLI and MCP operations record the optional agent name, action, target, and timestamp in the local SQLite `agent_audit` table.
- **Public-repo hygiene:** `scripts/check-public-hygiene.py` runs in `make check` and pre-commit hooks to catch leaked tailnet hostnames, Apple signing identities, and non-placeholder local home paths.

## Reporting a Vulnerability

Please report suspected security issues privately using GitHub's **Report a vulnerability** button in the **Security** tab of `fairly-certain/spool` rather than opening a public issue.

Include:
- OS, architecture, and Spool version (or commit SHA)
- The surface affected (`spool-engine` subprocess handling, `spool-cli`, MCP server, `spool-desktop`, `spool.sock`, or install scripts)
- Minimal reproduction steps and expected vs observed behaviour
