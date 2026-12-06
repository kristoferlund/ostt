//! Client for the local model daemon.
//!
//! Provides functions to probe a running daemon, ensure one is running for a
//! given model (starting it if needed), and send transcription requests.
//!
//! All functions are non-fatal: if the daemon is unreachable the caller should
//! fall back to direct (in-process) transcription.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::time::{sleep, timeout};

use crate::transcription::engine::LocalTranscriptionConfig;

use super::local_models::{check_daemon_socket_path, daemon_pid_path, daemon_socket_path};

/// Upper bound on a daemon response frame (16 MiB).
const MAX_RESPONSE_FRAME_BYTES: usize = 16 * 1024 * 1024;

// ── Protocol types ────────────────────────────────────────────────────────────

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Request<'a> {
    Ping,
    Transcribe {
        audio_path: &'a str,
        expected_model_id: &'a str,
        config: &'a LocalTranscriptionConfig,
    },
    Shutdown,
}

/// Distinguishes transport/model-mismatch errors (safe to fall back in-process)
/// from actual daemon inference failures or timeouts (should surface directly).
pub enum DaemonTranscriptionError {
    Unavailable(anyhow::Error),
    ModelMismatch(String),
    Failed(anyhow::Error),
}

#[derive(Deserialize)]
struct Response {
    ok: bool,
    #[serde(default)]
    model_id: Option<String>,
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    device: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

// ── Public types ──────────────────────────────────────────────────────────────

/// Information returned by a successful daemon ping.
pub struct DaemonInfo {
    pub model_id: String,
    /// Backend the model runs on, e.g. "CUDA0" or "CPU". `None` from a daemon
    /// started by an older OSTT.
    pub backend: Option<String>,
    pub device: Option<String>,
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Probe the daemon. Returns `Some(DaemonInfo)` when it is reachable.
pub async fn probe_daemon() -> Option<DaemonInfo> {
    let mut stream = UnixStream::connect(daemon_socket_path()).await.ok()?;
    let resp = timeout(Duration::from_secs(2), send(&mut stream, &Request::Ping))
        .await
        .ok()??;
    resp.ok.then_some(DaemonInfo {
        model_id: resp.model_id.unwrap_or_default(),
        backend: resp.backend,
        device: resp.device,
    })
}

/// Reload a running daemon with `model_id` so it follows the selected model.
/// Does nothing when no daemon is running or it already has the model.
pub async fn reload_if_running(model_id: &str) -> anyhow::Result<()> {
    let Some(info) = probe_daemon().await else {
        tracing::debug!(
            "No local daemon running; selected model '{model_id}' will load in-process"
        );
        return Ok(());
    };
    if info.model_id == model_id {
        return Ok(());
    }
    tracing::info!(
        "Reloading local daemon after model selection: '{}' -> '{model_id}'",
        info.model_id
    );
    ensure_daemon(model_id, None).await
}

/// Ensure the daemon is running and loaded with `model_id`.
///
/// If a daemon is already running for the same model, returns immediately.
/// If a daemon is running for a *different* model, it is shut down first.
/// Waits up to 20 seconds for the daemon to become ready.
///
/// `idle_timeout_secs` is `Some(n)` to apply an inactivity timeout, or `None`
/// to run the daemon until explicitly stopped (used by `daemon start` and services).
pub async fn ensure_daemon(model_id: &str, idle_timeout_secs: Option<u64>) -> anyhow::Result<()> {
    if let Some(info) = probe_daemon().await {
        if info.model_id == model_id {
            tracing::debug!("daemon already loaded for model '{model_id}'");
            return Ok(());
        }
        tracing::debug!(
            "daemon loaded for '{}', shutting down to load '{model_id}'",
            info.model_id
        );
        let _ = shutdown_daemon().await;
    }

    check_daemon_socket_path(&daemon_socket_path())?;
    spawn_daemon_process(model_id, idle_timeout_secs)?;
    wait_for_daemon(model_id, Duration::from_secs(20)).await
}

/// Send a transcription request to a running daemon.
///
/// Passes `expected_model_id` so a concurrent model switch cannot silently
/// transcribe with the wrong model.
pub async fn request_transcription(
    model_id: &str,
    audio_path: &Path,
    config: &LocalTranscriptionConfig,
) -> Result<String, DaemonTranscriptionError> {
    let resolved_path =
        resolve_daemon_audio_path(audio_path).map_err(DaemonTranscriptionError::Failed)?;
    let audio_path_str = resolved_path.to_str().ok_or_else(|| {
        DaemonTranscriptionError::Failed(anyhow!("audio path is not valid UTF-8"))
    })?;
    let mut stream = UnixStream::connect(daemon_socket_path())
        .await
        .context("could not connect to daemon socket")
        .map_err(DaemonTranscriptionError::Unavailable)?;
    let limit = transcription_timeout(&resolved_path);
    let resp = timeout(
        limit,
        send(
            &mut stream,
            &Request::Transcribe {
                audio_path: audio_path_str,
                expected_model_id: model_id,
                config,
            },
        ),
    )
    .await
    .map_err(|_| {
        DaemonTranscriptionError::Failed(anyhow!(
            "daemon transcription timed out after {}s",
            limit.as_secs()
        ))
    })?
    .ok_or_else(|| {
        DaemonTranscriptionError::Unavailable(anyhow!("daemon closed connection unexpectedly"))
    })?;
    if resp.ok {
        Ok(resp.text.unwrap_or_default())
    } else {
        let message = resp.error.unwrap_or_else(|| "daemon error".into());
        if message.starts_with("model mismatch:") {
            Err(DaemonTranscriptionError::ModelMismatch(message))
        } else {
            Err(DaemonTranscriptionError::Failed(anyhow!(message)))
        }
    }
}

/// Resolves `audio_path` to an absolute path so a daemon running in a different
/// working directory (e.g. under systemd/launchd) opens the exact same file.
fn resolve_daemon_audio_path(audio_path: &Path) -> anyhow::Result<PathBuf> {
    if let Ok(canonical) = std::fs::canonicalize(audio_path) {
        return Ok(canonical);
    }
    if audio_path.is_absolute() {
        Ok(audio_path.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .context("could not determine current working directory")?
            .join(audio_path))
    }
}

/// How long to wait for the daemon to transcribe `audio_path`: two minutes
/// plus ten times the audio's length, since a large model on a CPU can run
/// slower than real time. A daemon that dies closes the connection sooner.
fn transcription_timeout(audio_path: &Path) -> Duration {
    const BASE: Duration = Duration::from_secs(120);
    let audio = hound::WavReader::open(audio_path)
        .map(|reader| {
            let rate = reader.spec().sample_rate.max(1);
            Duration::from_secs_f64(f64::from(reader.duration()) / f64::from(rate))
        })
        .unwrap_or_default();
    BASE + audio * 10
}

/// Ask the daemon to shut down gracefully and wait for its process to exit.
/// Ignores errors if the daemon is not running.
pub async fn shutdown_daemon() -> anyhow::Result<()> {
    let pid = std::fs::read_to_string(daemon_pid_path())
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());
    let Ok(mut stream) = UnixStream::connect(daemon_socket_path()).await else {
        return Ok(());
    };
    let _ = timeout(
        Duration::from_secs(3),
        send(&mut stream, &Request::Shutdown),
    )
    .await;
    drop(stream);

    if let Some(pid) = pid {
        wait_for_pid_exit(pid, Duration::from_secs(5)).await;
    } else {
        sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}

async fn wait_for_pid_exit(pid: u32, max_wait: Duration) {
    let start = tokio::time::Instant::now();
    while start.elapsed() < max_wait {
        if !pid_is_alive(pid) {
            return;
        }
        sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    libc::pid_t::try_from(pid).is_ok_and(|p| unsafe { libc::kill(p, 0) == 0 })
}

#[cfg(not(unix))]
fn pid_is_alive(_pid: u32) -> bool {
    false
}

// ── Internal helpers ──────────────────────────────────────────────────────────

pub(crate) fn spawn_daemon_process(
    model_id: &str,
    idle_timeout_secs: Option<u64>,
) -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("could not determine ostt executable path")?;
    tracing::info!("daemon: spawning for model '{model_id}'");
    let mut args = vec!["daemon", "run", "--model-id", model_id];
    let timeout_str;
    if let Some(secs) = idle_timeout_secs {
        timeout_str = secs.to_string();
        args.push("--idle-timeout-secs");
        args.push(&timeout_str);
    }
    std::process::Command::new(&exe)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("failed to spawn daemon process")?;
    Ok(())
}

async fn wait_for_daemon(model_id: &str, deadline: Duration) -> anyhow::Result<()> {
    let start = tokio::time::Instant::now();
    let mut delay = Duration::from_millis(100);
    loop {
        if let Some(info) = probe_daemon().await {
            if info.model_id == model_id {
                tracing::debug!("daemon ready for model '{model_id}'");
                return Ok(());
            }
        }
        if start.elapsed() >= deadline {
            anyhow::bail!("timed out waiting for daemon (model '{model_id}')");
        }
        sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(2));
    }
}

async fn send<'a>(stream: &mut UnixStream, req: &Request<'a>) -> Option<Response> {
    let payload = serde_json::to_vec(req).ok()?;
    let len = payload.len() as u32;
    stream.write_all(&len.to_le_bytes()).await.ok()?;
    stream.write_all(&payload).await.ok()?;

    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await.ok()?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_RESPONSE_FRAME_BYTES {
        tracing::warn!("daemon response frame too large: {len} bytes");
        return None;
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await.ok()?;
    serde_json::from_slice(&buf).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A long recording must not time out while the daemon is still busy
    /// transcribing it: a timeout fails instead of falling back in-process.
    #[test]
    fn transcription_timeout_grows_with_the_audio() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&path, spec).unwrap();
        for _ in 0..16_000 * 30 {
            writer.write_sample(0i16).unwrap();
        }
        writer.finalize().unwrap();

        assert_eq!(transcription_timeout(&path), Duration::from_secs(420));
        assert_eq!(
            transcription_timeout(&dir.path().join("missing.wav")),
            Duration::from_secs(120)
        );
    }

    /// The daemon often runs in a different working directory (e.g. systemd or
    /// launchd), so relative paths from `ostt transcribe clip.wav` must be
    /// resolved to absolute paths before sending over the socket.
    #[test]
    fn resolve_daemon_audio_path_makes_relative_paths_absolute() {
        let rel = Path::new("Cargo.toml");
        let resolved = resolve_daemon_audio_path(rel).unwrap();
        assert!(resolved.is_absolute(), "got {}", resolved.display());
        assert!(resolved.ends_with("Cargo.toml"));

        let missing_rel = Path::new("nonexistent-ostt-clip.wav");
        let resolved_missing = resolve_daemon_audio_path(missing_rel).unwrap();
        assert!(
            resolved_missing.is_absolute(),
            "got {}",
            resolved_missing.display()
        );
        assert!(resolved_missing.ends_with("nonexistent-ostt-clip.wav"));
    }
}
