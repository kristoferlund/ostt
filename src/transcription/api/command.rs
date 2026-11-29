use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use super::TranscriptionConfig;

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
    let mut group = ProcessGroupGuard::of(&child);

    let output = if let Some(timeout_secs) = config.timeout_secs {
        tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output())
            .await
            .map_err(|_| anyhow::anyhow!("external command timed out after {timeout_secs}s"))??
    } else {
        child.wait_with_output().await?
    };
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

#[cfg(unix)]
fn expand_audio_path_placeholder(command: &str) -> String {
    // Pass the audio path through OSTT_AUDIO_PATH instead of interpolating it
    // into shell syntax, neutralizing metacharacters even if the user wrapped
    // {audio_path} in quotes in ostt.toml.
    command
        .replace("\"{audio_path}\"", "\"$OSTT_AUDIO_PATH\"")
        .replace("'{audio_path}'", "\"$OSTT_AUDIO_PATH\"")
        .replace("{audio_path}", "\"$OSTT_AUDIO_PATH\"")
}

#[cfg(windows)]
fn expand_audio_path_placeholder(command: &str) -> String {
    command
        .replace("\"{audio_path}\"", "\"%OSTT_AUDIO_PATH%\"")
        .replace("'{audio_path}'", "\"%OSTT_AUDIO_PATH%\"")
        .replace("{audio_path}", "\"%OSTT_AUDIO_PATH%\"")
}

#[cfg(unix)]
struct ProcessGroupGuard(Option<libc::pid_t>);

#[cfg(unix)]
impl ProcessGroupGuard {
    fn of(child: &tokio::process::Child) -> Self {
        Self(child.id().and_then(|id| libc::pid_t::try_from(id).ok()))
    }

    fn exited(&mut self) {
        self.0 = None;
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.0.take() {
            // SAFETY: killpg only sends a signal to our child's process group.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
    }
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
            "asr \"$OSTT_AUDIO_PATH\""
        );
        assert_eq!(
            expand_audio_path_placeholder("asr '{audio_path}'"),
            "asr \"$OSTT_AUDIO_PATH\""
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
            assert_eq!(out, nasty.to_string_lossy());
            assert!(!marker.exists(), "metacharacters must not execute");
        }
    }
}
