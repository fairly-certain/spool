//! External tool resolution, health probing, and `yt-dlp` updates.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

use spool_protocol::{ToolKind, ToolStatus};

use crate::EngineError;
use crate::process::{CommandSpec, run_command};

const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(120);
const PROBE_MAX_OUTPUT_BYTES: usize = 64 * 1024;
const UPDATE_MAX_OUTPUT_BYTES: usize = 512 * 1024;

/// Snapshot produced by [`ToolDoctor`] across supervised binaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolProbeReport {
    pub tools: Vec<ToolStatus>,
}

impl ToolProbeReport {
    /// Returns `true` when every reported tool is available and healthy.
    #[must_use]
    pub fn all_available(&self) -> bool {
        !self.tools.is_empty() && self.tools.iter().all(|status| status.available)
    }

    /// Returns the tools that are missing or failed verification.
    #[must_use]
    pub fn failing(&self) -> Vec<&ToolStatus> {
        self.tools
            .iter()
            .filter(|status| !status.available)
            .collect()
    }
}

/// Returns `true` when the given Bun version string is within the range supported by `yt-dlp`
/// (`1.0` through `1.3.*`). Returns `false` for `>= 1.4.0`, `< 1.0`, or unparseable strings.
#[must_use]
pub fn is_bun_supported_by_ytdlp(version: &str) -> bool {
    let mut parts = version.trim().split('.');
    let (Some(major_str), Some(minor_str)) = (parts.next(), parts.next()) else {
        return false;
    };
    let (Ok(major), Ok(minor)) = (major_str.parse::<u32>(), minor_str.parse::<u32>()) else {
        return false;
    };
    major == 1 && minor <= 3
}

/// Locates and verifies `yt-dlp`, the preferred JS runtime (`bun`/`deno`/`node`),
/// `ffmpeg`, and `ffprobe`.
#[derive(Debug, Clone)]
pub struct ToolDoctor {
    tools: Vec<ToolKind>,
    search_dirs: Vec<PathBuf>,
    probe_timeout: Duration,
    use_best_js_runtime: bool,
}

impl Default for ToolDoctor {
    fn default() -> Self {
        Self::standard()
    }
}

impl ToolDoctor {
    /// Creates a doctor checking the standard Spool toolchain across default search directories:
    /// `[YtDlp, <best JS runtime>, Ffmpeg, Ffprobe]`.
    #[must_use]
    pub fn standard() -> Self {
        Self {
            tools: vec![
                ToolKind::YtDlp,
                ToolKind::Bun,
                ToolKind::Ffmpeg,
                ToolKind::Ffprobe,
            ],
            search_dirs: default_search_dirs(),
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            use_best_js_runtime: true,
        }
    }

    /// Creates a doctor checking an explicit set of tools using default search directories.
    #[must_use]
    pub fn with_tools(tools: Vec<ToolKind>) -> Self {
        Self::with_search_dirs(tools, default_search_dirs())
    }

    /// Creates a doctor checking an explicit set of tools within explicit search directories.
    #[must_use]
    pub fn with_search_dirs(tools: Vec<ToolKind>, search_dirs: Vec<PathBuf>) -> Self {
        Self {
            tools,
            search_dirs,
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            use_best_js_runtime: false,
        }
    }

    /// Returns the ordered list of tools managed by this doctor.
    #[must_use]
    pub fn tools(&self) -> &[ToolKind] {
        &self.tools
    }

    /// Returns the ordered search directories used to resolve tool binaries.
    #[must_use]
    pub fn search_dirs(&self) -> &[PathBuf] {
        &self.search_dirs
    }

    /// Resolves the first executable matching `tool` across `search_dirs`.
    #[must_use]
    pub fn resolve_binary(&self, tool: ToolKind) -> Option<PathBuf> {
        let name = tool.binary_name();
        self.search_dirs
            .iter()
            .map(|dir| dir.join(name))
            .find(|candidate| is_executable(candidate))
    }

    /// Checks `bun`, `deno`, and `node` in preference order and returns the best available runtime.
    ///
    /// Prefers `bun` only when its version satisfies [`is_bun_supported_by_ytdlp`] (`1.0`–`1.3.*`).
    /// Otherwise tries `deno`, then `node`, and finally falls back to the available `bun` runtime
    /// if neither `deno` nor `node` is installed.
    /// When none are available, returns a single unavailable `ToolKind::Bun` status.
    #[must_use]
    pub fn probe_js_runtime(&self) -> ToolStatus {
        let mut unsupported_bun = None;
        let bun_status = self.probe_one(ToolKind::Bun);
        if bun_status.available {
            if bun_status
                .version
                .as_deref()
                .is_some_and(is_bun_supported_by_ytdlp)
            {
                return bun_status;
            }
            unsupported_bun = Some(bun_status);
        }

        for tool in [ToolKind::Deno, ToolKind::Node] {
            let status = self.probe_one(tool);
            if status.available {
                return status;
            }
        }

        unsupported_bun.unwrap_or_else(|| ToolStatus {
            tool: ToolKind::Bun,
            available: false,
            version: None,
            path: None,
            error: Some("no JS runtime found (checked bun, deno, node)".to_owned()),
        })
    }

    /// Resolves the best available JS runtime (supported `bun` -> `deno` -> `node` -> `bun`)
    /// and its binary path.
    #[must_use]
    pub fn resolve_js_runtime(&self) -> Option<(ToolKind, PathBuf)> {
        let status = self.probe_js_runtime();
        if !status.available {
            return None;
        }
        status.path.map(|path| (status.tool, PathBuf::from(path)))
    }

    /// Probes every configured tool and returns a complete [`ToolProbeReport`].
    #[must_use]
    pub fn probe_all(&self) -> ToolProbeReport {
        let tools = if self.use_best_js_runtime {
            vec![
                self.probe_one(ToolKind::YtDlp),
                self.probe_js_runtime(),
                self.probe_one(ToolKind::Ffmpeg),
                self.probe_one(ToolKind::Ffprobe),
            ]
        } else {
            self.tools
                .iter()
                .map(|&tool| self.probe_one(tool))
                .collect()
        };
        ToolProbeReport { tools }
    }

    /// Probes a single tool by locating it and running its version flag with a 5s timeout.
    #[must_use]
    pub fn probe_one(&self, tool: ToolKind) -> ToolStatus {
        let Some(path) = self.resolve_binary(tool) else {
            return ToolStatus {
                tool,
                available: false,
                version: None,
                path: None,
                error: Some(format!("{} not found in search paths", tool.binary_name())),
            };
        };

        let path_str = path.display().to_string();
        let spec = CommandSpec {
            program: path,
            args: vec![version_flag(tool).to_owned()],
            cwd: None,
            timeout: self.probe_timeout,
            max_stdout_bytes: PROBE_MAX_OUTPUT_BYTES,
            max_stderr_bytes: PROBE_MAX_OUTPUT_BYTES,
        };

        match run_command(&spec, None) {
            Ok(output) => {
                let version = parse_tool_version(tool, &output.stdout)
                    .or_else(|| parse_tool_version(tool, &output.stderr));
                ToolStatus {
                    tool,
                    available: true,
                    version,
                    path: Some(path_str),
                    error: None,
                }
            }
            Err(err) => ToolStatus {
                tool,
                available: false,
                version: None,
                path: Some(path_str),
                error: Some(concise_probe_error(&err)),
            },
        }
    }

    /// Builds a placeholder report without invoking subprocesses.
    #[must_use]
    pub fn unprobed_report(&self) -> ToolProbeReport {
        ToolProbeReport {
            tools: self
                .tools
                .iter()
                .map(|&tool| ToolStatus {
                    tool,
                    available: false,
                    version: None,
                    path: None,
                    error: Some("probe not yet implemented".to_owned()),
                })
                .collect(),
        }
    }

    /// Runs `yt-dlp --update-to nightly` via the bounded subprocess supervisor.
    /// If `yt-dlp` is not yet installed, falls back to [`Self::install_yt_dlp`] into
    /// [`default_spool_bin_dir`].
    pub fn update_yt_dlp(&self) -> Result<String, EngineError> {
        let Some(path) = self.resolve_binary(ToolKind::YtDlp) else {
            let bin_dir = default_spool_bin_dir().ok_or_else(|| EngineError::ToolUnavailable {
                tool: ToolKind::YtDlp,
                detail: "yt-dlp not found and HOME is unset for default install dir".to_owned(),
            })?;
            let installed = self.install_yt_dlp(&bin_dir)?;
            return Ok(format!("Installed yt-dlp to {}", installed.display()));
        };

        let spec = CommandSpec {
            program: path,
            args: vec!["--update-to".to_owned(), "nightly".to_owned()],
            cwd: None,
            timeout: UPDATE_TIMEOUT,
            max_stdout_bytes: UPDATE_MAX_OUTPUT_BYTES,
            max_stderr_bytes: UPDATE_MAX_OUTPUT_BYTES,
        };

        let output = run_command(&spec, None)?;
        let message = output.stdout.trim();
        if message.is_empty() {
            Ok(output.stderr.trim().to_owned())
        } else {
            Ok(message.to_owned())
        }
    }

    /// Downloads the latest `yt-dlp` nightly standalone binary for the current OS into
    /// `dest_dir`, marks it executable, verifies it with `--version`, and only then
    /// atomically renames it into place so a working `yt-dlp` is never clobbered.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(doctor-install): atomic binary install"
    )]
    pub fn install_yt_dlp(&self, dest_dir: &Path) -> Result<PathBuf, EngineError> {
        let asset = yt_dlp_release_asset()?;
        let url = format!(
            "https://github.com/yt-dlp/yt-dlp-nightly-builds/releases/latest/download/{asset}"
        );

        std::fs::create_dir_all(dest_dir).map_err(|err| EngineError::Io {
            context: format!("creating install directory '{}'", dest_dir.display()),
            detail: err.to_string(),
        })?;

        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = dest_dir.join(format!(".yt-dlp.tmp.{}.{}", std::process::id(), seq));
        let final_path = dest_dir.join("yt-dlp");

        let download_spec = CommandSpec {
            program: PathBuf::from("curl"),
            args: vec![
                "-fsSL".to_owned(),
                "--proto".to_owned(),
                "=https".to_owned(),
                "--proto-redir".to_owned(),
                "=https".to_owned(),
                "--max-time".to_owned(),
                "120".to_owned(),
                "-o".to_owned(),
                tmp_path.display().to_string(),
                "--".to_owned(),
                url,
            ],
            cwd: None,
            timeout: UPDATE_TIMEOUT,
            max_stdout_bytes: UPDATE_MAX_OUTPUT_BYTES,
            max_stderr_bytes: UPDATE_MAX_OUTPUT_BYTES,
        };

        let result = (|| -> Result<(), EngineError> {
            run_command(&download_spec, None)?;

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&tmp_path)
                    .map_err(|err| EngineError::Io {
                        context: format!("reading permissions on '{}'", tmp_path.display()),
                        detail: err.to_string(),
                    })?
                    .permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&tmp_path, perms).map_err(|err| EngineError::Io {
                    context: format!("setting executable mode on '{}'", tmp_path.display()),
                    detail: err.to_string(),
                })?;
            }

            let verify_spec = CommandSpec {
                program: tmp_path.clone(),
                args: vec!["--version".to_owned()],
                cwd: None,
                timeout: self.probe_timeout,
                max_stdout_bytes: PROBE_MAX_OUTPUT_BYTES,
                max_stderr_bytes: PROBE_MAX_OUTPUT_BYTES,
            };
            run_command(&verify_spec, None)?;

            std::fs::rename(&tmp_path, &final_path).map_err(|err| EngineError::Io {
                context: format!(
                    "renaming '{}' to '{}'",
                    tmp_path.display(),
                    final_path.display()
                ),
                detail: err.to_string(),
            })?;

            Ok(())
        })();

        if let Err(err) = result {
            drop(std::fs::remove_file(&tmp_path));
            return Err(err);
        }

        Ok(final_path)
    }
}

/// Returns the default per-user bin directory managed by Spool (`$HOME/.local/share/spool/bin`).
#[must_use]
pub fn default_spool_bin_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share/spool/bin"))
}

fn yt_dlp_release_asset() -> Result<&'static str, EngineError> {
    if cfg!(target_os = "macos") {
        Ok("yt-dlp_macos")
    } else if cfg!(target_os = "linux") {
        Ok("yt-dlp_linux")
    } else {
        Err(EngineError::ToolUnavailable {
            tool: ToolKind::YtDlp,
            detail: "automatic yt-dlp installation is only supported on macOS and Linux".to_owned(),
        })
    }
}

fn version_flag(tool: ToolKind) -> &'static str {
    match tool {
        ToolKind::YtDlp | ToolKind::Bun | ToolKind::Deno | ToolKind::Node => "--version",
        ToolKind::Ffmpeg | ToolKind::Ffprobe => "-version",
    }
}

/// Parses a clean, short version string from a tool's `--version`/`-version` output.
#[must_use]
pub fn parse_tool_version(tool: ToolKind, raw_stdout: &str) -> Option<String> {
    let line = first_non_empty_line(raw_stdout)?;
    match tool {
        ToolKind::Ffmpeg | ToolKind::Ffprobe => {
            if let Some((_, rest)) = line.split_once("version ")
                && let Some(token) = rest.split_whitespace().next()
                && !token.is_empty()
            {
                return Some(token.to_owned());
            }
            Some(line)
        }
        ToolKind::Deno => {
            let trimmed = line.strip_prefix("deno ").unwrap_or(&line);
            trimmed
                .split_whitespace()
                .next()
                .filter(|token| !token.is_empty())
                .map(str::to_owned)
        }
        ToolKind::Node => {
            let trimmed = line.strip_prefix('v').unwrap_or(&line);
            let token = trimmed.split_whitespace().next().unwrap_or(trimmed);
            (!token.is_empty()).then(|| token.to_owned())
        }
        ToolKind::Bun | ToolKind::YtDlp => line
            .split_whitespace()
            .next()
            .filter(|token| !token.is_empty())
            .map(str::to_owned),
    }
}

fn default_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    if let Some(bin_dir) = default_spool_bin_dir() {
        push_unique(&mut dirs, bin_dir);
    }

    if let Some(home) = std::env::var_os("HOME") {
        push_unique(&mut dirs, PathBuf::from(home).join(".bun/bin"));
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if !dir.as_os_str().is_empty() {
                push_unique(&mut dirs, dir);
            }
        }
    }

    push_unique(&mut dirs, PathBuf::from("/opt/homebrew/bin"));
    push_unique(&mut dirs, PathBuf::from("/usr/local/bin"));
    dirs
}

fn push_unique(dirs: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !dirs.iter().any(|existing| existing == &candidate) {
        dirs.push(candidate);
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn first_non_empty_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

fn concise_probe_error(err: &EngineError) -> String {
    match err {
        EngineError::ProcessFailed {
            exit_code, stderr, ..
        } => {
            if let Some(line) = first_non_empty_line(stderr) {
                line
            } else {
                format!("exited with code {exit_code}")
            }
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(unix)]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates fake tool binaries inside a TempDir"
    )]
    fn write_tool(dir: &Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        let content = format!("#!/bin/sh\n{body}\n");
        std::fs::write(&path, content).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn probes_working_yt_dlp_and_broken_ffmpeg_dylib() {
        let dir = TempDir::new().unwrap();
        write_tool(dir.path(), "yt-dlp", "echo '2026.12.22'");
        write_tool(
            dir.path(),
            "ffmpeg",
            "echo 'dyld: Library not loaded: /opt/homebrew/opt/x265/lib/libx265.217.dylib' >&2\nexit 134",
        );

        let doctor = ToolDoctor::with_search_dirs(
            vec![ToolKind::YtDlp, ToolKind::Ffmpeg, ToolKind::Deno],
            vec![dir.path().to_path_buf()],
        );
        let report = doctor.probe_all();

        assert!(!report.all_available());
        assert_eq!(report.failing().len(), 2);

        let ytdlp = &report.tools[0];
        assert_eq!(ytdlp.tool, ToolKind::YtDlp);
        assert!(ytdlp.available);
        assert_eq!(ytdlp.version.as_deref(), Some("2026.12.22"));
        assert!(ytdlp.error.is_none());

        let ffmpeg = &report.tools[1];
        assert_eq!(ffmpeg.tool, ToolKind::Ffmpeg);
        assert!(!ffmpeg.available);
        assert_eq!(
            ffmpeg.error.as_deref(),
            Some("dyld: Library not loaded: /opt/homebrew/opt/x265/lib/libx265.217.dylib")
        );

        let deno = &report.tools[2];
        assert_eq!(deno.tool, ToolKind::Deno);
        assert!(!deno.available);
        assert!(deno.path.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn update_yt_dlp_runs_update_to_nightly() {
        let dir = TempDir::new().unwrap();
        write_tool(
            dir.path(),
            "yt-dlp",
            "if [ \"$1\" = '--update-to' ] && [ \"$2\" = 'nightly' ]; then echo 'Updated yt-dlp to nightly'; exit 0; fi\nexit 1",
        );
        let doctor =
            ToolDoctor::with_search_dirs(vec![ToolKind::YtDlp], vec![dir.path().to_path_buf()]);
        let msg = doctor.update_yt_dlp().expect("update should succeed");
        assert_eq!(msg, "Updated yt-dlp to nightly");
    }

    #[test]
    fn report_detects_missing_tools() {
        let report = ToolProbeReport {
            tools: vec![
                ToolStatus {
                    tool: ToolKind::YtDlp,
                    available: true,
                    version: Some("2026.12.22".to_owned()),
                    path: Some("/usr/local/bin/yt-dlp".to_owned()),
                    error: None,
                },
                ToolStatus {
                    tool: ToolKind::Ffmpeg,
                    available: false,
                    version: None,
                    path: None,
                    error: Some("dylib load failed".to_owned()),
                },
            ],
        };

        assert!(!report.all_available());
        assert_eq!(report.failing().len(), 1);
        assert_eq!(report.failing()[0].tool, ToolKind::Ffmpeg);
    }

    #[test]
    fn standard_doctor_lists_expected_toolchain() {
        let doctor = ToolDoctor::standard();
        assert_eq!(doctor.tools().len(), 4);
        assert!(!doctor.unprobed_report().all_available());
    }

    #[test]
    fn parse_tool_version_strips_banners_and_prefixes() {
        assert_eq!(
            parse_tool_version(
                ToolKind::Ffmpeg,
                "ffmpeg version 9.1 Copyright (c) 2000-2026 the FFmpeg developers\n",
            ),
            Some("9.1".to_owned())
        );
        assert_eq!(
            parse_tool_version(
                ToolKind::Ffprobe,
                "ffprobe version 9.1 Copyright (c) 2000-2026 the FFmpeg developers\n",
            ),
            Some("9.1".to_owned())
        );
        assert_eq!(
            parse_tool_version(ToolKind::Deno, "deno 2.9.10 (stable)\n"),
            Some("2.9.10".to_owned())
        );
        assert_eq!(
            parse_tool_version(ToolKind::Node, "v26.15.0\n"),
            Some("26.15.0".to_owned())
        );
        assert_eq!(
            parse_tool_version(ToolKind::Bun, "1.4.3\n"),
            Some("1.4.3".to_owned())
        );
        assert_eq!(
            parse_tool_version(ToolKind::YtDlp, "2026.12.22.232701\n"),
            Some("2026.12.22.232701".to_owned())
        );
        assert_eq!(parse_tool_version(ToolKind::Bun, "   \n"), None);
    }

    #[test]
    fn is_bun_supported_by_ytdlp_checks_major_and_minor() {
        assert!(is_bun_supported_by_ytdlp("1.0.0"));
        assert!(is_bun_supported_by_ytdlp("1.3.14"));
        assert!(is_bun_supported_by_ytdlp("1.3"));
        assert!(!is_bun_supported_by_ytdlp("1.4.0"));
        assert!(!is_bun_supported_by_ytdlp("1.4.3"));
        assert!(!is_bun_supported_by_ytdlp("2.0.0"));
        assert!(!is_bun_supported_by_ytdlp("0.9.9"));
        assert!(!is_bun_supported_by_ytdlp(""));
        assert!(!is_bun_supported_by_ytdlp("1"));
        assert!(!is_bun_supported_by_ytdlp("unknown"));
    }

    #[cfg(unix)]
    #[test]
    fn probe_js_runtime_selects_node_when_bun_is_unsupported() {
        let dir = TempDir::new().unwrap();
        write_tool(dir.path(), "bun", "echo '1.4.3'");
        write_tool(dir.path(), "node", "echo 'v26.15.0'");

        let doctor = ToolDoctor::with_search_dirs(vec![], vec![dir.path().to_path_buf()]);
        let status = doctor.probe_js_runtime();
        assert_eq!(status.tool, ToolKind::Node);
        assert!(status.available);
        assert_eq!(status.version.as_deref(), Some("26.15.0"));
        assert_eq!(
            doctor.resolve_js_runtime(),
            Some((ToolKind::Node, dir.path().join("node")))
        );
    }

    #[cfg(unix)]
    #[test]
    fn probe_js_runtime_prefers_supported_bun_over_node() {
        let dir = TempDir::new().unwrap();
        write_tool(dir.path(), "bun", "echo '1.3.14'");
        write_tool(dir.path(), "node", "echo 'v26.15.0'");

        let doctor = ToolDoctor::with_search_dirs(vec![], vec![dir.path().to_path_buf()]);
        let status = doctor.probe_js_runtime();
        assert_eq!(status.tool, ToolKind::Bun);
        assert!(status.available);
        assert_eq!(status.version.as_deref(), Some("1.3.14"));
        assert_eq!(
            doctor.resolve_js_runtime(),
            Some((ToolKind::Bun, dir.path().join("bun")))
        );
    }

    #[cfg(unix)]
    #[test]
    fn probe_js_runtime_falls_back_to_unsupported_bun_when_alone_and_reports_missing() {
        let dir = TempDir::new().unwrap();
        write_tool(dir.path(), "bun", "echo '1.4.3'");

        let doctor = ToolDoctor::with_search_dirs(vec![], vec![dir.path().to_path_buf()]);
        let status = doctor.probe_js_runtime();
        assert_eq!(status.tool, ToolKind::Bun);
        assert!(status.available);
        assert_eq!(status.version.as_deref(), Some("1.4.3"));
        assert_eq!(
            doctor.resolve_js_runtime(),
            Some((ToolKind::Bun, dir.path().join("bun")))
        );

        let empty_dir = TempDir::new().unwrap();
        let empty_doctor =
            ToolDoctor::with_search_dirs(vec![], vec![empty_dir.path().to_path_buf()]);
        let missing = empty_doctor.probe_js_runtime();
        assert_eq!(missing.tool, ToolKind::Bun);
        assert!(!missing.available);
        assert_eq!(
            missing.error.as_deref(),
            Some("no JS runtime found (checked bun, deno, node)")
        );
        assert!(empty_doctor.resolve_js_runtime().is_none());
    }

    #[test]
    fn default_spool_bin_dir_ends_with_spool_bin() {
        if let Some(dir) = default_spool_bin_dir() {
            assert!(dir.ends_with(".local/share/spool/bin"));
        }
    }
}
