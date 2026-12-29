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
    pub const fn with_search_dirs(tools: Vec<ToolKind>, search_dirs: Vec<PathBuf>) -> Self {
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
        for dir in &self.search_dirs {
            #[cfg(target_os = "macos")]
            if tool == ToolKind::YtDlp {
                let bundled = dir.join("yt-dlp-bundle").join("yt-dlp_macos");
                if is_executable(&bundled) {
                    return Some(bundled);
                }
            }
            let candidate = dir.join(name);
            if is_executable(&candidate) {
                if tool == ToolKind::Node
                    && let Some(real) = resolve_mise_node_shim(&candidate)
                {
                    return Some(real);
                }
                return Some(candidate);
            }
        }
        None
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

    /// Probes every configured tool concurrently and returns a complete [`ToolProbeReport`]
    /// in deterministic order.
    #[must_use]
    pub fn probe_all(&self) -> ToolProbeReport {
        let tools = if self.use_best_js_runtime {
            std::thread::scope(|scope| {
                let ytdlp = scope.spawn(|| self.probe_one(ToolKind::YtDlp));
                let js = scope.spawn(|| self.probe_js_runtime());
                let ffmpeg = scope.spawn(|| self.probe_one(ToolKind::Ffmpeg));
                let ffprobe = scope.spawn(|| self.probe_one(ToolKind::Ffprobe));
                vec![
                    ytdlp.join().unwrap_or_else(|_| {
                        missing_probe_status(ToolKind::YtDlp, "probe panicked")
                    }),
                    js.join()
                        .unwrap_or_else(|_| missing_probe_status(ToolKind::Bun, "probe panicked")),
                    ffmpeg.join().unwrap_or_else(|_| {
                        missing_probe_status(ToolKind::Ffmpeg, "probe panicked")
                    }),
                    ffprobe.join().unwrap_or_else(|_| {
                        missing_probe_status(ToolKind::Ffprobe, "probe panicked")
                    }),
                ]
            })
        } else if self.tools.len() <= 1 {
            self.tools
                .iter()
                .map(|&tool| self.probe_one(tool))
                .collect()
        } else {
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(self.tools.len());
                for &tool in &self.tools {
                    handles.push((tool, scope.spawn(move || self.probe_one(tool))));
                }
                handles
                    .into_iter()
                    .map(|(tool, handle)| {
                        handle
                            .join()
                            .unwrap_or_else(|_| missing_probe_status(tool, "probe panicked"))
                    })
                    .collect()
            })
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

        // On macOS, Spool's managed yt-dlp uses the unpacked PyInstaller onedir bundle
        // (~0.37s warm vs ~6s for the legacy onefile binary). Reinstalling the managed
        // bundle migrates legacy onefile installs and updates onedir installs atomically.
        #[cfg(target_os = "macos")]
        if let Some(bin_dir) = default_spool_bin_dir()
            && path.starts_with(&bin_dir)
        {
            let installed = self.install_yt_dlp(&bin_dir)?;
            return Ok(format!(
                "Updated managed yt-dlp bundle at {}",
                installed.display()
            ));
        }

        let spec = CommandSpec {
            program: path,
            args: vec!["--update-to".to_owned(), "nightly".to_owned()],
            cwd: None,
            timeout: UPDATE_TIMEOUT,
            max_stdout_bytes: UPDATE_MAX_OUTPUT_BYTES,
            max_stderr_bytes: UPDATE_MAX_OUTPUT_BYTES,
        };

        match run_command(&spec, None) {
            Ok(output) => {
                let message = output.stdout.trim();
                if message.is_empty() {
                    Ok(output.stderr.trim().to_owned())
                } else {
                    Ok(message.to_owned())
                }
            }
            Err(err) if is_externally_managed_update_error(&err) => {
                let Some(bin_dir) = default_spool_bin_dir() else {
                    return Err(err);
                };
                let installed = self.install_yt_dlp(&bin_dir)?;
                Ok(format!(
                    "Installed Spool-managed yt-dlp nightly at {}",
                    installed.display()
                ))
            }
            Err(err) => Err(err),
        }
    }

    /// Downloads the latest `yt-dlp` standalone distribution for the current OS into `dest_dir`,
    /// verifies it with `--version`, and only then atomically swaps it into place so a working
    /// `yt-dlp` is never clobbered.
    ///
    /// On macOS, installs the `PyInstaller` onedir bundle (`yt-dlp_macos.zip`) into
    /// `<dest_dir>/yt-dlp-bundle` and symlinks `<dest_dir>/yt-dlp` to
    /// `yt-dlp-bundle/yt-dlp_macos` for fast warm startup (~0.37s vs ~6s for onefile).
    pub fn install_yt_dlp(&self, dest_dir: &Path) -> Result<PathBuf, EngineError> {
        std::fs::create_dir_all(dest_dir).map_err(|err| EngineError::Io {
            context: format!("creating install directory '{}'", dest_dir.display()),
            detail: err.to_string(),
        })?;

        #[cfg(target_os = "macos")]
        {
            self.install_yt_dlp_macos_bundle(dest_dir)
        }

        #[cfg(not(target_os = "macos"))]
        {
            self.install_yt_dlp_single_binary(dest_dir)
        }
    }

    #[cfg(target_os = "macos")]
    #[expect(
        clippy::disallowed_methods,
        reason = "home(doctor-install): atomic onedir bundle swap on macOS"
    )]
    fn install_yt_dlp_macos_bundle(&self, dest_dir: &Path) -> Result<PathBuf, EngineError> {
        let url = "https://github.com/yt-dlp/yt-dlp-nightly-builds/releases/latest/download/yt-dlp_macos.zip";
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_zip = dest_dir.join(format!(".yt-dlp.tmp.{pid}.{seq}.zip"));
        let tmp_extract = dest_dir.join(format!(".yt-dlp-bundle.tmp.{pid}.{seq}"));
        let tmp_old = dest_dir.join(format!(".yt-dlp-bundle.old.{pid}.{seq}"));
        let tmp_link = dest_dir.join(format!(".yt-dlp.link.{pid}.{seq}"));
        let bundle_dir = dest_dir.join("yt-dlp-bundle");
        let final_path = dest_dir.join("yt-dlp");

        validate_install_path(&tmp_zip, "temp zip path")?;
        validate_install_path(&tmp_extract, "temp extract directory")?;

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
                tmp_zip.display().to_string(),
                "--".to_owned(),
                url.to_owned(),
            ],
            cwd: None,
            timeout: UPDATE_TIMEOUT,
            max_stdout_bytes: UPDATE_MAX_OUTPUT_BYTES,
            max_stderr_bytes: UPDATE_MAX_OUTPUT_BYTES,
        };

        let result = (|| -> Result<(), EngineError> {
            run_command(&download_spec, None)?;

            std::fs::create_dir_all(&tmp_extract).map_err(|err| EngineError::Io {
                context: format!("creating temp extract dir '{}'", tmp_extract.display()),
                detail: err.to_string(),
            })?;

            let unzip_spec = CommandSpec {
                program: PathBuf::from("/usr/bin/unzip"),
                args: vec![
                    "-q".to_owned(),
                    tmp_zip.display().to_string(),
                    "-d".to_owned(),
                    tmp_extract.display().to_string(),
                ],
                cwd: None,
                timeout: UPDATE_TIMEOUT,
                max_stdout_bytes: UPDATE_MAX_OUTPUT_BYTES,
                max_stderr_bytes: UPDATE_MAX_OUTPUT_BYTES,
            };
            run_command(&unzip_spec, None)?;

            let staged_bin = tmp_extract.join("yt-dlp_macos");
            if !staged_bin.is_file() {
                return Err(EngineError::Io {
                    context: format!("locating extracted binary '{}'", staged_bin.display()),
                    detail: "yt-dlp_macos not found inside downloaded archive".to_owned(),
                });
            }

            set_executable_mode(&staged_bin)?;

            let verify_spec = CommandSpec {
                program: staged_bin,
                args: vec!["--version".to_owned()],
                cwd: None,
                timeout: self.probe_timeout,
                max_stdout_bytes: PROBE_MAX_OUTPUT_BYTES,
                max_stderr_bytes: PROBE_MAX_OUTPUT_BYTES,
            };
            run_command(&verify_spec, None)?;

            let had_old = bundle_dir.exists();
            if had_old {
                std::fs::rename(&bundle_dir, &tmp_old).map_err(|err| EngineError::Io {
                    context: format!(
                        "moving previous bundle '{}' aside to '{}'",
                        bundle_dir.display(),
                        tmp_old.display()
                    ),
                    detail: err.to_string(),
                })?;
            }

            if let Err(err) = std::fs::rename(&tmp_extract, &bundle_dir) {
                if had_old {
                    drop(std::fs::rename(&tmp_old, &bundle_dir));
                }
                return Err(EngineError::Io {
                    context: format!(
                        "swapping bundle '{}' into '{}'",
                        tmp_extract.display(),
                        bundle_dir.display()
                    ),
                    detail: err.to_string(),
                });
            }

            if had_old {
                drop(std::fs::remove_dir_all(&tmp_old));
            }

            std::os::unix::fs::symlink("yt-dlp-bundle/yt-dlp_macos", &tmp_link).map_err(|err| {
                EngineError::Io {
                    context: format!("creating symlink '{}'", tmp_link.display()),
                    detail: err.to_string(),
                }
            })?;
            std::fs::rename(&tmp_link, &final_path).map_err(|err| EngineError::Io {
                context: format!(
                    "activating symlink '{}' at '{}'",
                    tmp_link.display(),
                    final_path.display()
                ),
                detail: err.to_string(),
            })?;

            Ok(())
        })();

        drop(std::fs::remove_file(&tmp_zip));
        if tmp_extract.exists() {
            drop(std::fs::remove_dir_all(&tmp_extract));
        }
        drop(std::fs::remove_file(&tmp_link));
        if tmp_old.exists() && bundle_dir.exists() {
            drop(std::fs::remove_dir_all(&tmp_old));
        }

        result?;
        Ok(final_path)
    }

    #[cfg(not(target_os = "macos"))]
    #[expect(
        clippy::disallowed_methods,
        reason = "home(doctor-install): atomic binary install"
    )]
    fn install_yt_dlp_single_binary(&self, dest_dir: &Path) -> Result<PathBuf, EngineError> {
        let asset = yt_dlp_release_asset()?;
        let url = format!(
            "https://github.com/yt-dlp/yt-dlp-nightly-builds/releases/latest/download/{asset}"
        );

        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = dest_dir.join(format!(".yt-dlp.tmp.{}.{}", std::process::id(), seq));
        let final_path = dest_dir.join("yt-dlp");
        validate_install_path(&tmp_path, "temp download path")?;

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
            set_executable_mode(&tmp_path)?;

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

#[cfg(unix)]
fn set_executable_mode(path: &Path) -> Result<(), EngineError> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)
        .map_err(|err| EngineError::Io {
            context: format!("reading permissions on '{}'", path.display()),
            detail: err.to_string(),
        })?
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).map_err(|err| EngineError::Io {
        context: format!("setting executable mode on '{}'", path.display()),
        detail: err.to_string(),
    })
}

fn is_externally_managed_update_error(err: &EngineError) -> bool {
    let EngineError::ProcessFailed {
        exit_code, stderr, ..
    } = err
    else {
        return false;
    };
    let lower = stderr.to_ascii_lowercase();
    *exit_code == 100
        && (lower.contains("installed yt-dlp with")
            || lower.contains("wheel from pypi")
            || lower.contains("package manager"))
}

fn validate_install_path(path: &Path, label: &str) -> Result<(), EngineError> {
    let raw = path.display().to_string();
    if raw.is_empty() || raw.starts_with('-') || raw.chars().any(char::is_control) {
        return Err(EngineError::InvalidArgument(format!(
            "{label} must be non-empty, must not start with '-', and must not contain control characters"
        )));
    }
    Ok(())
}

fn missing_probe_status(tool: ToolKind, error: &str) -> ToolStatus {
    ToolStatus {
        tool,
        available: false,
        version: None,
        path: None,
        error: Some(error.to_owned()),
    }
}

/// Returns the default per-user bin directory managed by Spool (`$HOME/.local/share/spool/bin`).
#[must_use]
pub fn default_spool_bin_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share/spool/bin"))
}

#[cfg(not(target_os = "macos"))]
fn yt_dlp_release_asset() -> Result<&'static str, EngineError> {
    if cfg!(target_os = "android") {
        // Pure-Python zipapp (`#!/usr/bin/env python3`) runs natively in Termux on ARM64 Bionic.
        Ok("yt-dlp")
    } else if cfg!(target_os = "linux") {
        if cfg!(target_arch = "aarch64") {
            Ok("yt-dlp_linux_aarch64")
        } else {
            Ok("yt-dlp_linux")
        }
    } else {
        Err(EngineError::ToolUnavailable {
            tool: ToolKind::YtDlp,
            detail: "automatic yt-dlp installation is only supported on macOS, Linux, and Android"
                .to_owned(),
        })
    }
}

const fn version_flag(tool: ToolKind) -> &'static str {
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
        let home = PathBuf::from(home);
        push_unique(&mut dirs, home.join(".bun/bin"));
        push_unique(&mut dirs, home.join(".local/share/mise/shims"));
        push_unique(&mut dirs, home.join(".local/bin"));
    }

    if let Some(prefix) = std::env::var_os("PREFIX") {
        push_unique(&mut dirs, PathBuf::from(prefix).join("bin"));
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if !dir.as_os_str().is_empty() {
                push_unique(&mut dirs, dir);
            }
        }
    }

    #[cfg(target_os = "android")]
    push_unique(
        &mut dirs,
        PathBuf::from("/data/data/com.termux/files/usr/bin"),
    );

    push_unique(&mut dirs, PathBuf::from("/opt/homebrew/bin"));
    push_unique(&mut dirs, PathBuf::from("/usr/local/bin"));
    dirs
}

fn push_unique(dirs: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !dirs.iter().any(|existing| existing == &candidate) {
        dirs.push(candidate);
    }
}

fn is_mise_shim(path: &Path, binary_name: &str) -> bool {
    if path.file_name().and_then(std::ffi::OsStr::to_str) != Some(binary_name) {
        return false;
    }
    let Some(shims_dir) = path.parent() else {
        return false;
    };
    if shims_dir.file_name().and_then(std::ffi::OsStr::to_str) != Some("shims") {
        return false;
    }
    shims_dir
        .parent()
        .and_then(Path::file_name)
        .and_then(std::ffi::OsStr::to_str)
        == Some("mise")
}

/// Resolves a `.../mise/shims/node` shim to the real underlying `node` executable without
/// spawning subprocesses. Returns `None` if `candidate` is not a mise shim, if no real binary
/// exists, or if multiple distinct installations make the choice ambiguous.
fn resolve_mise_node_shim(candidate: &Path) -> Option<PathBuf> {
    if !is_mise_shim(candidate, "node") {
        return None;
    }

    if let Ok(target) = std::fs::read_link(candidate) {
        let resolved = if target.is_absolute() {
            target
        } else if let Some(parent) = candidate.parent() {
            parent.join(target)
        } else {
            target
        };
        // Modern mise shims symlink directly to the `mise` binary (dispatching by argv[0]).
        // Only follow a symlink when it actually points to a `node` executable, never `mise`.
        if resolved.file_name().and_then(|name| name.to_str()) == Some("node")
            && is_executable(&resolved)
            && !is_mise_shim(&resolved, "node")
        {
            return Some(resolved);
        }
    }

    let mise_dir = candidate.parent()?.parent()?;
    let installs_dir = mise_dir.join("installs").join("node");
    let entries = std::fs::read_dir(installs_dir).ok()?;

    let mut unique_bins: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    for entry in entries.flatten() {
        let bin = entry.path().join("bin").join("node");
        if !is_executable(&bin) {
            continue;
        }
        let is_symlink = entry.file_type().is_ok_and(|ft| ft.is_symlink());
        let key = std::fs::canonicalize(&bin).unwrap_or_else(|_| bin.clone());
        if let Some((_, existing_bin, existing_symlink)) = unique_bins
            .iter_mut()
            .find(|(existing, _, _)| existing == &key)
        {
            // Prefer the concrete versioned directory over a symlink alias such as `latest`
            // so resolution does not depend on filesystem `read_dir` ordering.
            if *existing_symlink && !is_symlink {
                *existing_bin = bin;
                *existing_symlink = false;
            }
        } else {
            unique_bins.push((key, bin, is_symlink));
        }
    }

    if unique_bins.len() == 1 {
        return unique_bins.into_iter().next().map(|(_, bin, _)| bin);
    }

    None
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
            first_non_empty_line(stderr).unwrap_or_else(|| format!("exited with code {exit_code}"))
        }
        other @ (EngineError::InvalidUrl(_)
        | EngineError::InvalidArgument(_)
        | EngineError::ToolUnavailable { .. }
        | EngineError::SpawnFailed { .. }
        | EngineError::TimedOut { .. }
        | EngineError::Cancelled { .. }
        | EngineError::AuthRequired { .. }
        | EngineError::CookieAccessDenied { .. }
        | EngineError::Io { .. }
        | EngineError::ParseError { .. }) => other.to_string(),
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

    #[cfg(target_os = "macos")]
    #[test]
    fn resolve_binary_prefers_macos_bundle_over_flat_yt_dlp() {
        let dir = TempDir::new().unwrap();
        let bundle_dir = dir.path().join("yt-dlp-bundle");
        std::fs::create_dir_all(&bundle_dir).unwrap();
        write_tool(dir.path(), "yt-dlp", "echo 'old-onefile'");
        write_tool(&bundle_dir, "yt-dlp_macos", "echo 'fast-onedir'");

        let doctor =
            ToolDoctor::with_search_dirs(vec![ToolKind::YtDlp], vec![dir.path().to_path_buf()]);
        assert_eq!(
            doctor.resolve_binary(ToolKind::YtDlp),
            Some(bundle_dir.join("yt-dlp_macos"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn probe_all_runs_in_parallel_and_preserves_order() {
        let dir = TempDir::new().unwrap();
        write_tool(dir.path(), "yt-dlp", "sleep 0.25\necho '2026.12.22'");
        write_tool(dir.path(), "node", "sleep 0.25\necho 'v26.0.0'");
        write_tool(
            dir.path(),
            "ffmpeg",
            "sleep 0.25\necho 'ffmpeg version 8.0'",
        );
        write_tool(
            dir.path(),
            "ffprobe",
            "sleep 0.25\necho 'ffprobe version 8.0'",
        );

        let doctor = ToolDoctor {
            tools: vec![
                ToolKind::YtDlp,
                ToolKind::Bun,
                ToolKind::Ffmpeg,
                ToolKind::Ffprobe,
            ],
            search_dirs: vec![dir.path().to_path_buf()],
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            use_best_js_runtime: true,
        };
        let report = doctor.probe_all();
        assert_eq!(report.tools.len(), 4, "report: {report:?}");
        assert_eq!(report.tools[0].tool, ToolKind::YtDlp, "report: {report:?}");
        assert_eq!(report.tools[1].tool, ToolKind::Node, "report: {report:?}");
        assert_eq!(report.tools[2].tool, ToolKind::Ffmpeg, "report: {report:?}");
        assert_eq!(
            report.tools[3].tool,
            ToolKind::Ffprobe,
            "report: {report:?}"
        );
        assert!(report.all_available(), "report: {report:?}");
    }

    #[test]
    fn default_spool_bin_dir_ends_with_spool_bin() {
        if let Some(dir) = default_spool_bin_dir() {
            assert!(dir.ends_with(".local/share/spool/bin"));
        }
    }

    #[test]
    fn default_search_dirs_include_mise_shims_and_local_bin_when_home_set() {
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            let dirs = ToolDoctor::standard().search_dirs().to_vec();
            let bun_idx = dirs.iter().position(|d| d == &home.join(".bun/bin"));
            let mise_idx = dirs
                .iter()
                .position(|d| d == &home.join(".local/share/mise/shims"));
            let local_bin_idx = dirs.iter().position(|d| d == &home.join(".local/bin"));
            assert!(bun_idx.is_some());
            assert!(mise_idx.is_some());
            assert!(local_bin_idx.is_some());
            assert!(mise_idx > bun_idx);
            assert!(local_bin_idx > mise_idx);
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_binary_unwraps_mise_node_shim_when_unambiguous() {
        let dir = TempDir::new().unwrap();
        let shims = dir.path().join("mise/shims");
        let install_bin = dir.path().join("mise/installs/node/26.15.0/bin");
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::create_dir_all(&install_bin).unwrap();
        write_tool(&shims, "node", "echo 'shim'");
        write_tool(&install_bin, "node", "echo 'v26.15.0'");

        // Symlink alias like mise's `latest` must deduplicate cleanly.
        let latest_link = dir.path().join("mise/installs/node/latest");
        std::os::unix::fs::symlink(dir.path().join("mise/installs/node/26.15.0"), &latest_link)
            .unwrap();

        let doctor = ToolDoctor::with_search_dirs(vec![ToolKind::Node], vec![shims.clone()]);
        assert_eq!(
            doctor.resolve_binary(ToolKind::Node),
            Some(install_bin.join("node"))
        );

        // Multiple distinct installed versions fall back safely to the shim.
        let other_bin = dir.path().join("mise/installs/node/20.10.0/bin");
        std::fs::create_dir_all(&other_bin).unwrap();
        write_tool(&other_bin, "node", "echo 'v20.10.0'");
        assert_eq!(
            doctor.resolve_binary(ToolKind::Node),
            Some(shims.join("node"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_binary_does_not_unwrap_mise_symlink_to_mise_binary() {
        let dir = TempDir::new().unwrap();
        let fake_bin = dir.path().join("bin");
        let shims = dir.path().join("mise/shims");
        let install_bin = dir.path().join("mise/installs/node/26.15.0/bin");
        std::fs::create_dir_all(&fake_bin).unwrap();
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::create_dir_all(&install_bin).unwrap();
        write_tool(&fake_bin, "mise", "echo '2026.11.8'");
        write_tool(&install_bin, "node", "echo 'v26.15.0'");
        std::os::unix::fs::symlink(fake_bin.join("mise"), shims.join("node")).unwrap();

        let doctor = ToolDoctor::with_search_dirs(vec![ToolKind::Node], vec![shims.clone()]);
        assert_eq!(
            doctor.resolve_binary(ToolKind::Node),
            Some(install_bin.join("node"))
        );

        // If no unique node install exists, keep the shim symlink rather than returning `mise`.
        let other_bin = dir.path().join("mise/installs/node/20.10.0/bin");
        std::fs::create_dir_all(&other_bin).unwrap();
        write_tool(&other_bin, "node", "echo 'v20.10.0'");
        assert_eq!(
            doctor.resolve_binary(ToolKind::Node),
            Some(shims.join("node"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_binary_falls_back_to_mise_shim_when_no_install_exists() {
        let dir = TempDir::new().unwrap();
        let shims = dir.path().join("mise/shims");
        std::fs::create_dir_all(&shims).unwrap();
        write_tool(&shims, "node", "echo 'shim'");

        let doctor = ToolDoctor::with_search_dirs(vec![ToolKind::Node], vec![shims.clone()]);
        assert_eq!(
            doctor.resolve_binary(ToolKind::Node),
            Some(shims.join("node"))
        );
    }

    #[test]
    fn externally_managed_update_error_detects_pip_and_package_managers() {
        let pip_err = EngineError::ProcessFailed {
            program: PathBuf::from("/data/data/com.termux/files/usr/bin/yt-dlp"),
            exit_code: 100,
            stderr: "ERROR: You installed yt-dlp with pip or using the wheel from PyPi; Use that to update\n".to_owned(),
        };
        assert!(is_externally_managed_update_error(&pip_err));

        let brew_err = EngineError::ProcessFailed {
            program: PathBuf::from("/opt/homebrew/bin/yt-dlp"),
            exit_code: 100,
            stderr: "ERROR: You installed yt-dlp with a package manager (Homebrew)\n".to_owned(),
        };
        assert!(is_externally_managed_update_error(&brew_err));

        let other_err = EngineError::ProcessFailed {
            program: PathBuf::from("yt-dlp"),
            exit_code: 1,
            stderr: "network timeout\n".to_owned(),
        };
        assert!(!is_externally_managed_update_error(&other_err));
    }
}
