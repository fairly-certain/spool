//! Opt-in external transcriber command resolver and runner (zero shell invocation).

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::EngineError;
use crate::process::{
    CommandSpec, DEFAULT_MAX_STDERR_BYTES, DEFAULT_MAX_STDOUT_BYTES, run_command,
};

const FORBIDDEN_SHELL_CHARS: &[char] = &[';', '|', '&', '`', '>', '<'];

/// Resolves an external transcriber command specification into `(program, args)` without
/// invoking a shell.
///
/// Built-in shorthand adapters (strictly opt-in):
/// - `"hex"` -> `hex transcribe --json [--language <lang>] <audio>`
/// - `"whisperkit"` -> `whisperkit-cli transcribe --audio-path <audio> [--language <lang>]`
///
/// Custom specs are split on whitespace respecting single and double quotes, with `{audio}` and
/// `{lang}` placeholders expanded. If `{audio}` is not present, `audio_path` is appended last.
pub fn resolve_transcriber_spec(
    spec: &str,
    audio_path: &Path,
    language: Option<&str>,
) -> Result<(PathBuf, Vec<String>), EngineError> {
    let trimmed = spec.trim();
    validate_spec_text(trimmed)?;
    let audio_str = validate_audio_path(audio_path)?;
    let lang = validate_optional_language(language)?;

    if trimmed == "hex" {
        let program = resolve_binary_in_path_or_homebrew("hex").ok_or_else(|| {
            EngineError::InvalidArgument(
                "external transcriber 'hex' not found in PATH or /opt/homebrew/bin/hex".to_owned(),
            )
        })?;
        let mut args = vec!["transcribe".to_owned(), "--json".to_owned()];
        if let Some(code) = lang {
            args.push("--language".to_owned());
            args.push(code.to_owned());
        }
        args.push(audio_str);
        return Ok((program, args));
    }

    if trimmed == "whisperkit" {
        let program = resolve_binary_in_path_or_homebrew("whisperkit-cli").ok_or_else(|| {
            EngineError::InvalidArgument(
                "external transcriber 'whisperkit-cli' not found in PATH or /opt/homebrew/bin/whisperkit-cli"
                    .to_owned(),
            )
        })?;
        let mut args = vec![
            "transcribe".to_owned(),
            "--audio-path".to_owned(),
            audio_str,
        ];
        if let Some(code) = lang {
            args.push("--language".to_owned());
            args.push(code.to_owned());
        }
        return Ok((program, args));
    }

    let tokens = split_argv_tokens(trimmed)?;
    let Some((raw_program, raw_args)) = tokens.split_first() else {
        return Err(EngineError::InvalidArgument(
            "transcriber spec must not be empty".to_owned(),
        ));
    };

    if raw_program.is_empty()
        || raw_program.starts_with('-')
        || raw_program.contains("{audio}")
        || raw_program.contains("{lang}")
    {
        return Err(EngineError::InvalidArgument(
            "transcriber program must be non-empty, must not start with '-', and must not contain placeholders"
                .to_owned(),
        ));
    }

    let mut args: Vec<String> = Vec::with_capacity(raw_args.len() + 1);
    let mut saw_audio = false;

    for token in raw_args {
        if token.contains("{lang}") && lang.is_none() {
            if token == "{lang}"
                && args
                    .last()
                    .is_some_and(|prev| matches!(prev.as_str(), "--language" | "--lang" | "-l"))
            {
                let _: Option<String> = args.pop();
                continue;
            }
            if token.starts_with("--language=") || token.starts_with("--lang=") {
                continue;
            }
            return Err(EngineError::InvalidArgument(
                "transcriber spec contains '{lang}' placeholder, but no language was provided"
                    .to_owned(),
            ));
        }

        let mut expanded = token.clone();
        if expanded.contains("{audio}") {
            saw_audio = true;
            expanded = expanded.replace("{audio}", &audio_str);
        }
        if let Some(code) = lang {
            expanded = expanded.replace("{lang}", code);
        }
        args.push(expanded);
    }

    if !saw_audio {
        args.push(audio_str);
    }

    Ok((PathBuf::from(raw_program), args))
}

/// Runs an opt-in external transcriber command on `audio_path` via [`run_command`] and returns
/// trimmed stdout.
pub fn run_external_transcriber(
    spec: &str,
    audio_path: &Path,
    language: Option<&str>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<String, EngineError> {
    let meta = std::fs::metadata(audio_path).map_err(|err| EngineError::Io {
        context: format!("inspecting audio file '{}'", audio_path.display()),
        detail: err.to_string(),
    })?;
    if !meta.is_file() {
        return Err(EngineError::InvalidArgument(format!(
            "audio path '{}' is not a regular file",
            audio_path.display()
        )));
    }

    let (program, args) = resolve_transcriber_spec(spec, audio_path, language)?;
    let cmd = CommandSpec {
        program,
        args,
        cwd: None,
        timeout,
        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
    };

    let output = run_command(&cmd, cancel)?;
    if output.stdout_truncated {
        return Err(EngineError::ParseError {
            context: "external transcriber output".to_owned(),
            detail: "stdout was truncated".to_owned(),
        });
    }

    let trimmed = output.stdout.trim();
    if trimmed.is_empty() {
        return Err(EngineError::ParseError {
            context: "external transcriber output".to_owned(),
            detail: "transcriber produced empty output".to_owned(),
        });
    }

    Ok(trimmed.to_owned())
}

fn validate_spec_text(spec: &str) -> Result<(), EngineError> {
    if spec.is_empty() {
        return Err(EngineError::InvalidArgument(
            "transcriber spec must not be empty".to_owned(),
        ));
    }
    if spec.chars().any(char::is_control) {
        return Err(EngineError::InvalidArgument(
            "transcriber spec must not contain control characters".to_owned(),
        ));
    }
    if spec.contains(FORBIDDEN_SHELL_CHARS) || spec.contains("$(") {
        return Err(EngineError::InvalidArgument(
            "transcriber spec must not contain shell metacharacters".to_owned(),
        ));
    }
    Ok(())
}

fn validate_audio_path(path: &Path) -> Result<String, EngineError> {
    let raw = path.display().to_string();
    if raw.is_empty() || raw.starts_with('-') || raw.chars().any(char::is_control) {
        return Err(EngineError::InvalidArgument(
            "audio path must be non-empty, must not start with '-', and must not contain control characters"
                .to_owned(),
        ));
    }
    Ok(raw)
}

fn validate_optional_language(language: Option<&str>) -> Result<Option<&str>, EngineError> {
    let Some(raw) = language else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let valid = spool_core::validate_sub_langs(trimmed)?;
    Ok(Some(valid))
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
                            "transcriber spec ends with a dangling backslash".to_owned(),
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
            "transcriber spec contains an unterminated quote".to_owned(),
        ));
    }

    if in_token {
        tokens.push(current);
    }

    Ok(tokens)
}

fn resolve_binary_in_path_or_homebrew(name: &str) -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(name);
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }

    let homebrew = PathBuf::from("/opt/homebrew/bin").join(name);
    if is_executable(&homebrew) {
        return Some(homebrew);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_transcriber_spec_expands_custom_argv_and_appends_audio_when_absent() {
        let audio = Path::new("/tmp/sample audio.wav");

        let (prog, args) =
            resolve_transcriber_spec("mlx_whisper {audio} --language {lang}", audio, Some("en"))
                .expect("custom spec resolves");
        assert_eq!(prog, PathBuf::from("mlx_whisper"));
        assert_eq!(args, vec!["/tmp/sample audio.wav", "--language", "en"]);

        let (prog, args) = resolve_transcriber_spec(
            "\"/opt/my tools/stt\" --model 'large v3'",
            audio,
            Some("fr"),
        )
        .expect("quoted custom spec resolves");
        assert_eq!(prog, PathBuf::from("/opt/my tools/stt"));
        assert_eq!(args, vec!["--model", "large v3", "/tmp/sample audio.wav"]);

        let (_, args_no_lang) =
            resolve_transcriber_spec("mlx_whisper {audio} --language {lang}", audio, None)
                .expect("drops --language {lang} when language is None");
        assert_eq!(args_no_lang, vec!["/tmp/sample audio.wav"]);

        let (_, args_eq_no_lang) =
            resolve_transcriber_spec("my-stt --language={lang} --input={audio}", audio, None)
                .expect("drops --language={lang} when language is None");
        assert_eq!(args_eq_no_lang, vec!["--input=/tmp/sample audio.wav"]);
    }

    #[test]
    fn resolve_transcriber_spec_rejects_shell_metacharacters_and_invalid_inputs() {
        let audio = Path::new("/tmp/a.wav");
        for bad in [
            "",
            "   ",
            "stt; id",
            "stt | cat",
            "stt && echo hi",
            "stt `id`",
            "stt $(id)",
            "stt > out.txt",
            "stt < in.txt",
            "stt\necho hi",
            "-flag {audio}",
            "{audio} --flag",
            "stt 'unterminated",
            "stt trailing\\",
        ] {
            assert!(
                resolve_transcriber_spec(bad, audio, None).is_err(),
                "expected spec {bad:?} to be rejected"
            );
        }

        assert!(resolve_transcriber_spec("my-stt", Path::new("-bad.wav"), None).is_err());
        assert!(resolve_transcriber_spec("my-stt", Path::new("bad\n.wav"), None).is_err());
        assert!(resolve_transcriber_spec("my-stt", audio, Some("-en")).is_err());
    }

    #[test]
    fn shorthand_adapters_match_contract_when_present_or_report_missing() {
        let audio = Path::new("/tmp/voice.wav");

        match resolve_transcriber_spec("hex", audio, Some("en")) {
            Ok((prog, args)) => {
                assert_eq!(
                    prog.file_name().and_then(std::ffi::OsStr::to_str),
                    Some("hex")
                );
                assert_eq!(
                    args,
                    vec!["transcribe", "--json", "--language", "en", "/tmp/voice.wav"]
                );
            }
            Err(EngineError::InvalidArgument(msg)) => {
                assert!(msg.contains("hex"), "unexpected error: {msg}");
            }
            Err(other) => panic!("unexpected error variant: {other:?}"),
        }

        match resolve_transcriber_spec("whisperkit", audio, Some("en-US")) {
            Ok((prog, args)) => {
                assert_eq!(
                    prog.file_name().and_then(std::ffi::OsStr::to_str),
                    Some("whisperkit-cli")
                );
                assert_eq!(
                    args,
                    vec![
                        "transcribe",
                        "--audio-path",
                        "/tmp/voice.wav",
                        "--language",
                        "en-US",
                    ]
                );
            }
            Err(EngineError::InvalidArgument(msg)) => {
                assert!(msg.contains("whisperkit-cli"), "unexpected error: {msg}");
            }
            Err(other) => panic!("unexpected error variant: {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates a fake transcriber script inside a TempDir"
    )]
    fn run_external_transcriber_executes_mock_script_and_rejects_empty_output() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let audio = dir.path().join("sample.wav");
        std::fs::write(&audio, b"RIFFfake").unwrap();

        let script = dir.path().join("mock-stt.sh");
        std::fs::write(&script, "#!/bin/sh\nprintf '  transcript: %s\\n' \"$*\"\n").unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let spec = format!("'{}' --lang {{lang}} --in {{audio}}", script.display());
        let text =
            run_external_transcriber(&spec, &audio, Some("en"), Duration::from_secs(10), None)
                .expect("mock transcriber should succeed");
        assert!(text.starts_with("transcript: --lang en --in "));
        assert!(text.ends_with("sample.wav"));

        let empty_script = dir.path().join("empty-stt.sh");
        std::fs::write(&empty_script, "#!/bin/sh\nprintf '   \\n'\n").unwrap();
        let mut perms = std::fs::metadata(&empty_script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&empty_script, perms).unwrap();

        let empty_spec = format!("'{}'", empty_script.display());
        let err =
            run_external_transcriber(&empty_spec, &audio, None, Duration::from_secs(10), None)
                .expect_err("empty stdout must fail");
        assert!(matches!(err, EngineError::ParseError { .. }));

        let missing = dir.path().join("missing.wav");
        assert!(
            run_external_transcriber(&spec, &missing, Some("en"), Duration::from_secs(10), None)
                .is_err()
        );
    }
}
