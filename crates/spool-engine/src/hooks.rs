//! Shell-free, injection-safe reactive hook command validator and runner.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::EngineError;
use crate::process::{CommandSpec, run_command};

const FORBIDDEN_SHELL_CHARS: &[char] = &[';', '|', '&', '`', '>', '<'];
/// Default execution timeout for a reactive hook command.
pub const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum stdout/stderr bytes captured per hook execution (64 KiB).
pub const MAX_HOOK_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_HOOK_SUMMARY_BYTES: usize = 512;

/// Structured event fields substituted into hook argument placeholders in a single pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookContext {
    pub seq: i64,
    pub kind: String,
    pub job_id: String,
    pub media_id: String,
    pub file_path: String,
    pub url: String,
    pub source: String,
    pub detail: String,
    pub event_json: String,
}

/// Validates a hook command string without invoking a shell and splits it into
/// `(program, arg_templates)`.
///
/// Rejects empty commands, control characters (`\0`, `\r`, `\n`, etc.), unclosed quotes,
/// dangling backslashes, shell metacharacters (`;`, `|`, `&`, `` ` ``, `$(`, `>`, `<`),
/// leading `-` on the program token, and `{...}` placeholders inside the program token.
pub fn validate_hook_command(command: &str) -> Result<(String, Vec<String>), EngineError> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(EngineError::InvalidArgument(
            "hook command must not be empty".to_owned(),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(EngineError::InvalidArgument(
            "hook command must not contain control characters".to_owned(),
        ));
    }
    if trimmed.contains(FORBIDDEN_SHELL_CHARS) || trimmed.contains("$(") {
        return Err(EngineError::InvalidArgument(
            "hook command must not contain shell metacharacters".to_owned(),
        ));
    }

    let tokens = split_argv_tokens(trimmed)?;
    let Some((raw_program, raw_args)) = tokens.split_first() else {
        return Err(EngineError::InvalidArgument(
            "hook command must not be empty".to_owned(),
        ));
    };

    if raw_program.is_empty() || raw_program.starts_with('-') {
        return Err(EngineError::InvalidArgument(
            "hook program must be non-empty and must not start with '-'".to_owned(),
        ));
    }
    if contains_braced_placeholder(raw_program) {
        return Err(EngineError::InvalidArgument(
            "hook program must not contain '{...}' placeholders".to_owned(),
        ));
    }

    Ok((raw_program.clone(), raw_args.to_vec()))
}

/// Validates `command`, resolves relative program names across `PATH` and common user/Homebrew
/// bin directories, and expands `{seq}`, `{kind}`, `{job_id}`, `{media_id}`, `{file_path}`,
/// `{url}`, `{source}`, `{detail}`, and `{event_json}` placeholders inside each argument token
/// in a single pass (substituted values are never re-expanded).
pub fn expand_hook_argv(
    command: &str,
    ctx: &HookContext,
) -> Result<(PathBuf, Vec<String>), EngineError> {
    let (raw_program, arg_templates) = validate_hook_command(command)?;
    let program = resolve_hook_program(&raw_program);
    let seq_str = ctx.seq.to_string();
    let args = arg_templates
        .iter()
        .map(|template| expand_placeholders_single_pass(template, &seq_str, ctx))
        .collect();
    Ok((program, args))
}

/// Executes a validated hook command directly via [`run_command`] (never through a shell)
/// with bounded timeout and 64 KiB stdout/stderr capture.
///
/// Returns the trimmed stdout summary (UTF-8-safely truncated to 512 bytes if longer).
pub fn run_hook_command(
    command: &str,
    ctx: &HookContext,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<String, EngineError> {
    let (program, args) = expand_hook_argv(command, ctx)?;
    let bounded_timeout = if timeout.is_zero() {
        DEFAULT_HOOK_TIMEOUT
    } else {
        timeout.min(DEFAULT_HOOK_TIMEOUT)
    };
    let spec = CommandSpec {
        program,
        args,
        cwd: None,
        timeout: bounded_timeout,
        max_stdout_bytes: MAX_HOOK_OUTPUT_BYTES,
        max_stderr_bytes: MAX_HOOK_OUTPUT_BYTES,
    };

    let output = run_command(&spec, cancel)?;
    Ok(truncate_summary(output.stdout.trim()))
}

fn contains_braced_placeholder(token: &str) -> bool {
    if let Some(open) = token.find('{')
        && let Some(rest) = token.get(open + 1..)
    {
        return rest.contains('}');
    }
    false
}

fn expand_placeholders_single_pass(template: &str, seq_str: &str, ctx: &HookContext) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;

    while let Some(open) = rest.find('{') {
        let (prefix, tail) = rest.split_at(open);
        out.push_str(prefix);

        let replacements = [
            ("{seq}", seq_str),
            ("{kind}", ctx.kind.as_str()),
            ("{job_id}", ctx.job_id.as_str()),
            ("{media_id}", ctx.media_id.as_str()),
            ("{file_path}", ctx.file_path.as_str()),
            ("{url}", ctx.url.as_str()),
            ("{source}", ctx.source.as_str()),
            ("{detail}", ctx.detail.as_str()),
            ("{event_json}", ctx.event_json.as_str()),
        ];

        let mut matched = false;
        for (needle, value) in replacements {
            if let Some(after) = tail.strip_prefix(needle) {
                out.push_str(value);
                rest = after;
                matched = true;
                break;
            }
        }

        if !matched {
            out.push('{');
            rest = tail.get(1..).unwrap_or("");
        }
    }

    out.push_str(rest);
    out
}

fn resolve_hook_program(raw_program: &str) -> PathBuf {
    if raw_program.contains('/') {
        return PathBuf::from(raw_program);
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(raw_program);
            if is_executable(&candidate) {
                return candidate;
            }
        }
    }

    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        for rel in [".local/bin", ".bun/bin", ".local/share/mise/shims"] {
            let candidate = home.join(rel).join(raw_program);
            if is_executable(&candidate) {
                return candidate;
            }
        }
    }

    for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
        let candidate = Path::new(dir).join(raw_program);
        if is_executable(&candidate) {
            return candidate;
        }
    }

    PathBuf::from(raw_program)
}

fn truncate_summary(trimmed: &str) -> String {
    if trimmed.len() <= MAX_HOOK_SUMMARY_BYTES {
        return trimmed.to_owned();
    }
    let end = trimmed.floor_char_boundary(MAX_HOOK_SUMMARY_BYTES);
    trimmed.get(..end).unwrap_or("").to_owned()
}

#[derive(Clone, Copy)]
enum QuoteState {
    Single,
    Double,
}

fn split_argv_tokens(input: &str) -> Result<Vec<String>, EngineError> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<QuoteState> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some(QuoteState::Single) => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some(QuoteState::Double) => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\'
                    && let Some(&next) = chars.peek()
                    && matches!(next, '"' | '\\')
                {
                    let _: Option<char> = chars.next();
                    current.push(next);
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch.is_whitespace() {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                } else if ch == '\'' {
                    in_token = true;
                    quote = Some(QuoteState::Single);
                } else if ch == '"' {
                    in_token = true;
                    quote = Some(QuoteState::Double);
                } else if ch == '\\' {
                    let Some(escaped) = chars.next() else {
                        return Err(EngineError::InvalidArgument(
                            "hook command ends with a dangling backslash".to_owned(),
                        ));
                    };
                    in_token = true;
                    current.push(escaped);
                } else {
                    in_token = true;
                    current.push(ch);
                }
            }
        }
    }

    if quote.is_some() {
        return Err(EngineError::InvalidArgument(
            "hook command contains an unterminated quote".to_owned(),
        ));
    }

    if in_token {
        tokens.push(current);
    }

    Ok(tokens)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_hook_command_accepts_quoted_argv_and_rejects_unsafe_inputs() {
        let (prog, args) =
            validate_hook_command("'/opt/my tools/notify' --title \"new item\" {media_id}")
                .expect("quoted command should validate");
        assert_eq!(prog, "/opt/my tools/notify");
        assert_eq!(args, vec!["--title", "new item", "{media_id}"]);

        for bad in [
            "",
            "   ",
            "cmd; id",
            "cmd | cat",
            "cmd && echo hi",
            "cmd `id`",
            "cmd $(id)",
            "cmd > out.txt",
            "cmd < in.txt",
            "cmd\necho hi",
            "cmd\r\necho hi",
            "cmd\0arg",
            "-flag arg",
            "{media_id} arg",
            "prefix-{url} arg",
            "cmd 'unterminated",
            "cmd \"unterminated",
            "cmd trailing\\",
        ] {
            assert!(
                validate_hook_command(bad).is_err(),
                "expected hook command {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn expand_hook_argv_replaces_placeholders_in_single_pass() {
        let ctx = HookContext {
            seq: 42,
            kind: "media_added".to_owned(),
            job_id: "job-1".to_owned(),
            media_id: "media-99".to_owned(),
            file_path: "/tmp/my video.mp4".to_owned(),
            url: "https://example.com/watch?v=1".to_owned(),
            source: "cli".to_owned(),
            detail: "contains {url} literally".to_owned(),
            event_json: r#"{"seq":42,"kind":"media_added"}"#.to_owned(),
        };

        let (prog, args) = expand_hook_argv(
            "/usr/bin/custom-hook --seq={seq} --kind {kind} --job {job_id} {media_id} {file_path} {url} {source} {detail} {event_json} {unknown}",
            &ctx,
        )
        .expect("expansion should succeed");

        assert_eq!(prog, PathBuf::from("/usr/bin/custom-hook"));
        assert_eq!(
            args,
            vec![
                "--seq=42",
                "--kind",
                "media_added",
                "--job",
                "job-1",
                "media-99",
                "/tmp/my video.mp4",
                "https://example.com/watch?v=1",
                "cli",
                "contains {url} literally",
                r#"{"seq":42,"kind":"media_added"}"#,
                "{unknown}",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates executable mock hook scripts inside a TempDir"
    )]
    fn run_hook_command_executes_mock_script_and_surfaces_nonzero_exit() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let ok_script = dir.path().join("hook-ok.sh");
        std::fs::write(&ok_script, "#!/bin/sh\nprintf '  ok: %s\\n' \"$*\"\n").unwrap();
        let mut perms = std::fs::metadata(&ok_script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&ok_script, perms).unwrap();

        let fail_script = dir.path().join("hook-fail.sh");
        std::fs::write(&fail_script, "#!/bin/sh\necho 'hook boom' >&2\nexit 7\n").unwrap();
        let mut perms = std::fs::metadata(&fail_script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fail_script, perms).unwrap();

        let ctx = HookContext {
            seq: 3,
            kind: "media_added".to_owned(),
            media_id: "m-1".to_owned(),
            detail: "hello {url}".to_owned(),
            url: "https://example.com/x".to_owned(),
            ..HookContext::default()
        };

        let ok_cmd = format!("'{}' {{media_id}} {{detail}}", ok_script.display());
        let summary = run_hook_command(&ok_cmd, &ctx, Duration::from_secs(10), None)
            .expect("hook should succeed");
        assert_eq!(summary, "ok: m-1 hello {url}");

        let fail_cmd = format!("'{}' {{media_id}}", fail_script.display());
        let err = run_hook_command(&fail_cmd, &ctx, Duration::from_secs(10), None)
            .expect_err("non-zero exit should fail");
        assert!(matches!(
            err,
            EngineError::ProcessFailed { exit_code: 7, stderr, .. }
            if stderr.contains("hook boom")
        ));
    }
}
