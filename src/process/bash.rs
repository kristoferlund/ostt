//! Bash action executor for bash processing actions.
//!
//! Executes a shell command with text piped to stdin and captures stdout as the result.
//! An attachment path is passed to the command in the `OSTT_ATTACHMENT` environment variable.

/// Executes a bash command with the given input piped to stdin.
///
/// Returns the command's stdout as a trimmed string.
///
/// # Arguments
/// * `command` - The shell command to execute (passed to `sh -c`)
/// * `input` - Text to pipe into the command's stdin
/// * `attachment` - Optional file path exposed to the command as `OSTT_ATTACHMENT`
///
/// # Errors
/// - If the command cannot be spawned
/// - If stdin cannot be written
/// - If the command exits with non-zero status
/// - If stdout cannot be read
pub async fn execute_bash_action(
    command: &str,
    input: &str,
    attachment: Option<&std::path::Path>,
) -> anyhow::Result<String> {
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;
    use tokio::time::timeout;

    const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

    tracing::debug!("Executing bash command: {}", command);

    // Spawn `sh -c <command>` with stdin piped and stdout/stderr captured.
    // Put the shell in its own process group so timeouts/cancellations kill
    // both the shell and any child processes it spawned.
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(command).kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    if let Some(path) = attachment {
        cmd.env("OSTT_ATTACHMENT", path);
    }
    let mut child = cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| {
            tracing::error!("Bash command failed to start: {e}");
            anyhow::anyhow!("Command failed to start: {e}. Make sure the command is installed.")
        })?;
    #[cfg(unix)]
    let mut group = BashGroup::of(&child);

    // Write stdin concurrently with reading stdout/stderr under the timeout so
    // inputs larger than the OS pipe buffer (~64 KiB) cannot deadlock.
    let stdin = child.stdin.take().expect("stdin was piped");
    let input_bytes = input.as_bytes();
    let write = async move {
        let mut stdin = stdin;
        match stdin.write_all(input_bytes).await {
            Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e),
            _ => Ok(()),
        }
        // Dropping stdin closes it and signals EOF.
    };
    let run = async {
        let (written, output) = tokio::join!(write, child.wait_with_output());
        written.map_err(|e| anyhow::anyhow!("Failed to write stdin to command: {e}"))?;
        output.map_err(|e| anyhow::anyhow!("Failed to wait for command: {e}"))
    };
    let output = timeout(COMMAND_TIMEOUT, run).await.map_err(|_| {
        tracing::error!("Bash command timed out after 30 seconds: {}", command);
        anyhow::anyhow!("Command timed out after 30 seconds")
    })??;
    #[cfg(unix)]
    group.exited();

    // Check exit status
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let code = output.status.code().unwrap_or(-1);
        if code == 127 {
            tracing::error!("Bash command not found: {}", command);
            anyhow::bail!(
                "Command not found. Make sure the command is installed.\nShell output: {}",
                stderr.trim()
            );
        }
        tracing::error!(
            "Bash command exited with status {}: {}",
            code,
            stderr.trim()
        );
        anyhow::bail!("Command exited with status {code}:\n{}", stderr.trim());
    }

    // Return trimmed stdout on success
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    tracing::debug!(
        "Bash command completed successfully ({} bytes)",
        stdout.len()
    );
    Ok(stdout)
}

#[cfg(unix)]
struct BashGroup(Option<libc::pid_t>);

#[cfg(unix)]
impl BashGroup {
    fn of(child: &tokio::process::Child) -> Self {
        Self(child.id().and_then(|id| libc::pid_t::try_from(id).ok()))
    }

    fn exited(&mut self) {
        self.0 = None;
    }
}

#[cfg(unix)]
impl Drop for BashGroup {
    fn drop(&mut self) {
        if let Some(pgid) = self.0.take() {
            // SAFETY: killpg only sends a signal to our child's process group.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ═══════════════════════════════════════════════════════════════════
    // 3.1 — Bash action executor tests
    // ═══════════════════════════════════════════════════════════════════

    #[tokio::test]
    async fn tr_uppercase_transforms_input() {
        let result = execute_bash_action("tr '[:lower:]' '[:upper:]'", "hello", None).await;
        assert_eq!(result.unwrap(), "HELLO");
    }

    #[tokio::test]
    async fn cat_passes_input_through() {
        let result = execute_bash_action("cat", "pass through", None).await;
        assert_eq!(result.unwrap(), "pass through");
    }

    #[tokio::test]
    async fn non_zero_exit_returns_error_with_stderr() {
        let result = execute_bash_action("echo err >&2; exit 1", "", None).await;
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("Command exited with status"),
            "error should mention exit status, got: {err}"
        );
        assert!(
            err.contains("err"),
            "error should contain stderr content, got: {err}"
        );
    }

    #[tokio::test]
    async fn nonexistent_command_returns_clear_error() {
        let result = execute_bash_action("nonexistent_command_xyz", "", None).await;
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("Command not found"),
            "error should mention 'Command not found', got: {err}"
        );
    }

    /// Bash actions receive an attached image as its path in OSTT_ATTACHMENT.
    #[tokio::test]
    async fn attachment_path_is_exposed_as_env_var() {
        let path = std::path::Path::new("/tmp/context.png");
        let result = execute_bash_action("echo \"$OSTT_ATTACHMENT\"", "", Some(path)).await;
        assert_eq!(result.unwrap(), "/tmp/context.png");
    }

    /// Inputs larger than the OS pipe buffer (~64 KiB) must not deadlock when
    /// the command echoes stdout while reading stdin.
    #[tokio::test]
    async fn large_input_does_not_deadlock() {
        let large = "a".repeat(256 * 1024);
        let result = execute_bash_action("cat", &large, None).await.unwrap();
        assert_eq!(result.len(), large.len());
    }

    /// A command that exits without reading all of stdin must not fail with a
    /// broken pipe error.
    #[tokio::test]
    async fn early_exit_ignores_broken_pipe() {
        let large = "b".repeat(256 * 1024);
        let result = execute_bash_action("echo ok", &large, None).await.unwrap();
        assert_eq!(result, "ok");
    }
}
