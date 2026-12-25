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
    Doctor,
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
            Self::Doctor => "doctor",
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

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    let name = cli.command.label();
    let output = if cli.json {
        serde_json::json!({
            "status": "stub",
            "command": name,
            "message": "Phase 0 scaffold: command not yet implemented",
        })
        .to_string()
    } else {
        format!("spool {name}: Phase 0 stub (not yet implemented)")
    };

    if let Err(err) = write_line(&output) {
        eprintln!("spool: failed to write stdout: {err}");
        return std::process::ExitCode::FAILURE;
    }

    std::process::ExitCode::SUCCESS
}
