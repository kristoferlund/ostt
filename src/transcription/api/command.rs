use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use super::TranscriptionConfig;
#[cfg(unix)]
use crate::process::group::{end_by, ChildGroup, EndSignals};

pub(super) async fn transcribe(
    config: &TranscriptionConfig,
    audio_path: &Path,
) -> anyhow::Result<String> {
    let command = config.endpoint.trim();
    if command.is_empty() {
        anyhow::bail!(
            "external command profile '{}' has no command",
            config.model_id
        );
    }

    let expanded = expand_audio_path_placeholder(command);
    tracing::debug!("External command transcription: {expanded}");

    // Its own process group, so a timeout, a cancellation or a signal that
    // ends ostt stops the command and anything it started.
    #[cfg(unix)]
    let ending = EndSignals::register()?;
    let mut process = shell_command(&expanded);
    process
        .env("OSTT_AUDIO_PATH", audio_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    process.process_group(0);

    let child = process
        .spawn()
        .map_err(|err| anyhow::anyhow!("failed to start external command: {err}"))?;
    #[cfg(unix)]
    let mut group = ChildGroup::of(&child);

    let run = async {
        if let Some(timeout_secs) = config.timeout_secs {
            tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output())
                .await
                .map_err(|_| anyhow::anyhow!("external command timed out after {timeout_secs}s"))?
                .map_err(anyhow::Error::from)
        } else {
            Ok(child.wait_with_output().await?)
        }
    };
    #[cfg(unix)]
    let output = tokio::select! {
        output = run => output?,
        signal = ending.recv() => end_by(signal, &mut group, || {
            crate::commands::transcribe::cleanup_active_temp_audio();
        }),
    };
    #[cfg(not(unix))]
    let output = run.await?;
    #[cfg(unix)]
    group.exited();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let summary = if stderr.is_empty() {
            "no stderr".to_string()
        } else {
            stderr
        };
        anyhow::bail!(
            "external command failed with status {}: {}",
            output.status,
            summary
        );
    }

    let transcript = String::from_utf8(output.stdout)
        .map_err(|err| anyhow::anyhow!("external command produced invalid UTF-8: {err}"))?
        .trim()
        .to_string();
    if transcript.is_empty() {
        anyhow::bail!("external backend produced no transcript");
    }

    Ok(transcript)
}

/// Replaces `{audio_path}` with shell syntax that yields exactly the audio
/// path, read from `OSTT_AUDIO_PATH` so the path is never parsed as shell
/// code. What it inserts depends on the quotes around the placeholder:
/// `"$OSTT_AUDIO_PATH"` outside quotes, `${OSTT_AUDIO_PATH}` inside double
/// quotes, and inside single quotes it closes and reopens them around the
/// variable, so `'file=@{audio_path}'` still becomes `file=@<path>`.
/// A script that re-parses its argument, such as `sh -c '... {audio_path}'`,
/// should use `"$OSTT_AUDIO_PATH"` itself.
#[cfg(unix)]
fn expand_audio_path_placeholder(command: &str) -> String {
    const PLACEHOLDER: &str = "{audio_path}";
    #[derive(Clone, Copy)]
    enum Quote {
        None,
        Single,
        Double,
    }

    let mut expanded = String::with_capacity(command.len());
    let mut quote = Quote::None;
    let mut rest = command;
    while let Some(c) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix(PLACEHOLDER) {
            expanded.push_str(match quote {
                Quote::None => "\"$OSTT_AUDIO_PATH\"",
                Quote::Double => "${OSTT_AUDIO_PATH}",
                Quote::Single => "'\"$OSTT_AUDIO_PATH\"'",
            });
            rest = after;
            continue;
        }
        let mut len = c.len_utf8();
        match (quote, c) {
            (Quote::None, '\'') => quote = Quote::Single,
            (Quote::Single, '\'') | (Quote::Double, '"') => quote = Quote::None,
            (Quote::None, '"') => quote = Quote::Double,
            // A backslash outside single quotes escapes the next character.
            (Quote::None | Quote::Double, '\\') => {
                len += rest[len..].chars().next().map_or(0, char::len_utf8);
            }
            _ => {}
        }
        expanded.push_str(&rest[..len]);
        rest = &rest[len..];
    }
    expanded
}

#[cfg(windows)]
fn expand_audio_path_placeholder(command: &str) -> String {
    command
        .replace("\"{audio_path}\"", "\"%OSTT_AUDIO_PATH%\"")
        .replace("'{audio_path}'", "\"%OSTT_AUDIO_PATH%\"")
        .replace("{audio_path}", "\"%OSTT_AUDIO_PATH%\"")
}

#[cfg(unix)]
fn shell_command(command: &str) -> Command {
    let mut process = Command::new("sh");
    process.arg("-c").arg(command);
    process
}

#[cfg(windows)]
fn shell_command(command: &str) -> Command {
    let mut process = Command::new("cmd");
    process.arg("/C").arg(command);
    process
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcription::TranscriptionProvider;
    use indexmap::IndexMap;

    #[cfg(unix)]
    #[test]
    fn expand_placeholder_handles_bare_and_quoted_templates() {
        assert_eq!(
            expand_audio_path_placeholder("asr {audio_path}"),
            "asr \"$OSTT_AUDIO_PATH\""
        );
        assert_eq!(
            expand_audio_path_placeholder("asr \"{audio_path}\""),
            "asr \"${OSTT_AUDIO_PATH}\""
        );
        assert_eq!(
            expand_audio_path_placeholder("asr '{audio_path}'"),
            "asr ''\"$OSTT_AUDIO_PATH\"''"
        );
        assert_eq!(
            expand_audio_path_placeholder(
                "asr \"in {audio_path}\" 'f=@{audio_path}' \\'{audio_path}"
            ),
            "asr \"in ${OSTT_AUDIO_PATH}\" 'f=@'\"$OSTT_AUDIO_PATH\"'' \\'\"$OSTT_AUDIO_PATH\""
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn audio_path_with_shell_metacharacters_is_never_executed() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("pwned");
        let nasty = dir
            .path()
            .join(format!("clip' $(touch {}) ; echo.wav", marker.display()));
        for template in [
            "printf '%s' {audio_path}",
            "printf '%s' \"{audio_path}\"",
            "printf '%s' '{audio_path}'",
            "printf '%s' 'file=@{audio_path}'",
            "printf '%s' \"file=@{audio_path}\"",
        ] {
            let config = TranscriptionConfig::new_external(
                TranscriptionProvider::Command,
                "test".to_string(),
                template.to_string(),
                None,
                Some(5),
                Vec::new(),
                IndexMap::new(),
            );
            let out = transcribe(&config, &nasty).await.unwrap();
            let prefix = if template.contains("file=@") {
                "file=@"
            } else {
                ""
            };
            assert_eq!(out, format!("{prefix}{}", nasty.display()), "{template}");
            assert!(!marker.exists(), "metacharacters must not execute");
        }
    }
}
