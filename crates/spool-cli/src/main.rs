//! Spool CLI and stdio MCP server entry point.

use std::io::{self, Write};

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "spool",
    about = "Local-first media grabber, transcript store, and clip engine"
)]
struct Cli {
    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Fetch metadata for a URL without downloading media.
    Probe { url: String },
    /// Queue or run a media download.
    Grab { url: String },
    /// Fetch or display a cleaned transcript.
    Transcript { target: String },
    /// Cut a timestamp range into a standalone clip.
    Clip { target: String },
    /// Extract bounded JPEG keyframes for vision agents.
    Frames { target: String },
    /// Inspect and manage the download queue.
    Queue,
    /// Search and manage the local media and transcript library.
    Library,
    /// Verify yt-dlp, deno/node, ffmpeg, and ffprobe health.
    Doctor {
        /// Update yt-dlp to the latest nightly build.
        #[arg(long)]
        update: bool,
    },
    /// Model Context Protocol (MCP) server commands.
    Mcp {
        #[command(subcommand)]
        command: McpCommand,
    },
}

#[derive(Debug, Subcommand)]
enum McpCommand {
    /// Run the stdio MCP server.
    Serve,
}

impl Command {
    fn label(&self) -> &'static str {
        match self {
            Self::Probe { .. } => "probe",
            Self::Grab { .. } => "grab",
            Self::Transcript { .. } => "transcript",
            Self::Clip { .. } => "clip",
            Self::Frames { .. } => "frames",
            Self::Queue => "queue",
            Self::Library => "library",
            Self::Doctor { .. } => "doctor",
            Self::Mcp {
                command: McpCommand::Serve,
            } => "mcp serve",
        }
    }
}

fn write_line(line: &str) -> io::Result<()> {
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    handle.write_all(line.as_bytes())?;
    handle.write_all(b"\n")?;
    handle.flush()
}

fn run_doctor(json: bool, update: bool) -> std::process::ExitCode {
    let doctor = spool_engine::ToolDoctor::standard();
    let update_result = if update {
        match doctor.update_yt_dlp() {
            Ok(msg) => Some(Ok(msg)),
            Err(err) => Some(Err(err.to_string())),
        }
    } else {
        None
    };

    let report = doctor.probe_all();
    let update_failed = matches!(update_result, Some(Err(_)));

    let output = if json {
        serde_json::json!({
            "ok": report.all_available() && !update_failed,
            "tools": report.tools,
            "update": match &update_result {
                None => serde_json::Value::Null,
                Some(Ok(msg)) => serde_json::json!({ "ok": true, "output": msg }),
                Some(Err(err)) => serde_json::json!({ "ok": false, "error": err }),
            },
        })
        .to_string()
    } else {
        let mut lines = Vec::new();
        for status in &report.tools {
            let state = if status.available {
                "ok"
            } else {
                "MISSING/BROKEN"
            };
            let detail = status
                .version
                .as_deref()
                .or(status.error.as_deref())
                .unwrap_or("unknown");
            let path = status.path.as_deref().unwrap_or("-");
            lines.push(format!(
                "{:<8} {:<14} {} ({})",
                status.tool.binary_name(),
                state,
                detail,
                path
            ));
        }
        if let Some(res) = &update_result {
            match res {
                Ok(msg) => lines.push(format!("update: ok ({})", msg.trim())),
                Err(err) => lines.push(format!("update: failed ({err})")),
            }
        }
        lines.join("\n")
    };

    if let Err(err) = write_line(&output) {
        eprintln!("spool: failed to write stdout: {err}");
        return std::process::ExitCode::FAILURE;
    }

    if update_failed {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    if let Command::Doctor { update } = cli.command {
        return run_doctor(cli.json, update);
    }

    let name = cli.command.label();
    let output = if cli.json {
        serde_json::json!({
            "status": "stub",
            "command": name,
            "message": "Phase 1: command will be wired in Phase 2",
        })
        .to_string()
    } else {
        format!("spool {name}: not yet wired (Phase 2)")
    };

    if let Err(err) = write_line(&output) {
        eprintln!("spool: failed to write stdout: {err}");
        return std::process::ExitCode::FAILURE;
    }

    std::process::ExitCode::SUCCESS
}
