//! Local model daemon server.
//!
//! Loads a local model once and serves transcription requests over a Unix
//! domain socket until the idle timeout expires. Each message is framed with a
//! 4-byte little-endian length prefix followed by UTF-8 JSON.
//!
//! Request variants (JSON `"type"` field):
//!   `"ping"`       — returns `model_id`, `backend` and `device`; used by clients to verify the daemon
//!   `"transcribe"` — expects `"audio_path"`; returns `"text"`
//!   `"shutdown"`   — triggers a graceful shutdown
//!
//! The daemon writes its PID to `daemon_pid_path()` on startup and removes
//! both the socket and PID files on exit.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, Semaphore};
use tokio::time::timeout;

use crate::transcription::api::local::{load_audio_for_whisper, validate_local_audio_format};
use crate::transcription::engine::LocalTranscriptionConfig;
use crate::transcription::local_models::{
    check_daemon_socket_path, daemon_pid_path, daemon_socket_path, resolve_installed_model_path,
};
use transcribe_cpp::Model;

/// Upper bound on an incoming daemon request frame (1 MiB).
const MAX_REQUEST_FRAME_BYTES: usize = 1024 * 1024;
/// Per-read/write framing timeout so a stalled client cannot wedge the daemon.
const FRAME_IO_TIMEOUT: Duration = Duration::from_secs(5);

// ── Protocol types ────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Request {
    Ping,
    Transcribe {
        audio_path: String,
        #[serde(default)]
        expected_model_id: Option<String>,
        #[serde(default)]
        config: LocalTranscriptionConfig,
    },
    Shutdown,
}

#[derive(Serialize)]
struct Response {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_id: Option<String>,
    /// Backend the model runs on, e.g. "CUDA0" or "CPU".
    #[serde(skip_serializing_if = "Option::is_none")]
    backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

// ── Single-instance lock & cleanup guard ──────────────────────────────────────

struct DaemonLock {
    _file: std::fs::File,
}

impl DaemonLock {
    fn acquire(lock_path: &Path) -> anyhow::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)
            .with_context(|| format!("Failed to open daemon lock {}", lock_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: flock on an open file descriptor we own.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    anyhow::bail!("another ostt daemon instance is already running");
                }
                return Err(err).context("Failed to acquire daemon lock");
            }
        }
        Ok(Self { _file: file })
    }
}

struct CleanupFiles {
    socket_path: PathBuf,
    pid_path: PathBuf,
    pid: u32,
}

impl Drop for CleanupFiles {
    fn drop(&mut self) {
        // Only remove socket and PID if the PID file still belongs to this
        // daemon instance so a slow-exiting daemon cannot unlink a replacement.
        let owns_files = std::fs::read_to_string(&self.pid_path)
            .ok()
            .and_then(|raw| raw.trim().parse::<u32>().ok())
            .is_none_or(|stored| stored == self.pid);
        if owns_files {
            let _ = std::fs::remove_file(&self.socket_path);
            let _ = std::fs::remove_file(&self.pid_path);
        }
    }
}

// ── Public entry point ────────────────────────────────────────────────────────

/// Run the daemon for `model_id`.
///
/// `idle_timeout_secs` is `Some(n)` to exit after `n` seconds of inactivity,
/// or `None` to run indefinitely until a shutdown request or signal arrives.
pub async fn run(model_id: &str, idle_timeout_secs: Option<u64>) -> anyhow::Result<()> {
    let socket_path = daemon_socket_path();
    let pid_path = daemon_pid_path();
    // Before loading a multi-GB model only to fail binding the socket.
    check_daemon_socket_path(&socket_path)?;

    // The socket is in the private data directory, so only this user can
    // connect and have the daemon transcribe.
    if let Some(parent) = socket_path.parent() {
        crate::app_dirs::private_dir(parent)?;
    }

    // Hold an exclusive single-instance lock *before* unlinking the socket or
    // loading a multi-GB model into VRAM/RAM.
    let lock_path = socket_path.with_extension("lock");
    let _lock = DaemonLock::acquire(&lock_path)?;

    // Remove any stale socket from a previous unclean exit.
    let _ = std::fs::remove_file(&socket_path);

    // Load the model (expensive — this is the whole point of the daemon).
    tracing::info!("daemon: loading model '{}'", model_id);
    let model_path = resolve_installed_model_path(model_id)?;
    let model =
        tokio::task::spawn_blocking(move || crate::transcription::engine::load_model(&model_path))
            .await??;

    tracing::info!(
        "daemon: backend active: {}",
        crate::transcription::engine::backend_details(&model)
    );

    // Bind socket and write PID atomically.
    let listener = UnixListener::bind(&socket_path).context("Failed to bind daemon socket")?;
    let pid = std::process::id();
    crate::app_dirs::write_private(&pid_path, pid.to_string().as_bytes())?;

    // Cleanup socket + PID on drop (covers clean exit, signals, and panics).
    let _cleanup = CleanupFiles {
        socket_path: socket_path.clone(),
        pid_path: pid_path.clone(),
        pid,
    };

    match idle_timeout_secs {
        Some(secs) => {
            tracing::info!("daemon: model '{model_id}' loaded, ready (idle timeout {secs}s)")
        }
        None => tracing::info!("daemon: model '{model_id}' loaded, ready (no idle timeout)"),
    }

    let shutdown = Arc::new(Notify::new());
    let inference_lock = Arc::new(Semaphore::new(1));
    let model_id_shared = Arc::new(model_id.to_string());

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("Failed to register SIGTERM handler")?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .context("Failed to register SIGINT handler")?;

    loop {
        let accept_result = tokio::select! {
            _ = sigterm.recv() => {
                tracing::info!("daemon: received SIGTERM, shutting down");
                break;
            }
            _ = sigint.recv() => {
                tracing::info!("daemon: received SIGINT, shutting down");
                break;
            }
            _ = shutdown.notified() => {
                tracing::info!("daemon: shutdown requested");
                break;
            }
            res = async {
                if let Some(secs) = idle_timeout_secs {
                    timeout(Duration::from_secs(secs), listener.accept()).await
                } else {
                    Ok(listener.accept().await)
                }
            } => res,
        };

        match accept_result {
            Err(_elapsed) => {
                // Only exit on idle timeout when no transcription is in flight.
                if inference_lock.available_permits() > 0 {
                    tracing::info!("daemon: idle timeout reached, shutting down");
                    break;
                }
            }
            Ok(Err(e)) => {
                tracing::error!("daemon: accept error: {e}");
                break;
            }
            Ok(Ok((stream, _addr))) => {
                let model_id = Arc::clone(&model_id_shared);
                let model_clone = model.clone();
                let inference_lock = Arc::clone(&inference_lock);
                let shutdown = Arc::clone(&shutdown);
                tokio::spawn(async move {
                    if let Err(e) =
                        handle_connection(stream, &model_id, model_clone, inference_lock, shutdown)
                            .await
                    {
                        tracing::error!("daemon: connection error: {e}");
                    }
                });
            }
        }
    }

    Ok(())
}

// ── Connection handler ────────────────────────────────────────────────────────

async fn handle_connection(
    mut stream: UnixStream,
    model_id: &str,
    model: Model,
    inference_lock: Arc<Semaphore>,
    shutdown: Arc<Notify>,
) -> anyhow::Result<()> {
    let raw = timeout(FRAME_IO_TIMEOUT, read_framed(&mut stream))
        .await
        .context("timed out reading daemon request")??;
    let request: Request = serde_json::from_slice(&raw)?;

    match request {
        Request::Ping => {
            let resp = Response {
                ok: true,
                model_id: Some(model_id.to_string()),
                backend: Some(model.backend()),
                device: Some(crate::transcription::engine::device_details(&model)),
                text: None,
                error: None,
            };
            timeout(FRAME_IO_TIMEOUT, write_framed(&mut stream, &resp))
                .await
                .context("timed out writing ping response")??;
            Ok(())
        }
        Request::Shutdown => {
            let resp = Response {
                ok: true,
                model_id: Some(model_id.to_string()),
                backend: None,
                device: None,
                text: None,
                error: None,
            };
            let _ = timeout(FRAME_IO_TIMEOUT, write_framed(&mut stream, &resp)).await;
            shutdown.notify_one();
            Ok(())
        }
        Request::Transcribe {
            audio_path,
            expected_model_id,
            config,
        } => {
            if let Some(expected) = expected_model_id.as_deref() {
                if expected != model_id {
                    let resp = Response {
                        ok: false,
                        model_id: Some(model_id.to_string()),
                        backend: None,
                        device: None,
                        text: None,
                        error: Some(format!(
                            "model mismatch: daemon has '{model_id}', requested '{expected}'"
                        )),
                    };
                    timeout(FRAME_IO_TIMEOUT, write_framed(&mut stream, &resp))
                        .await
                        .context("timed out writing model mismatch response")??;
                    return Ok(());
                }
            }

            let _permit = inference_lock
                .acquire()
                .await
                .map_err(|_| anyhow::anyhow!("daemon inference semaphore closed"))?;
            tracing::info!(
                "daemon: transcription request received (model: {model_id}, backend: {}, audio: {audio_path})",
                model.backend()
            );
            let path = PathBuf::from(&audio_path);
            let resp = match run_inference(path, model, config).await {
                Ok(text) => {
                    tracing::info!("daemon: transcription request completed (model: {model_id})");
                    Response {
                        ok: true,
                        model_id: Some(model_id.to_string()),
                        backend: None,
                        device: None,
                        text: Some(text),
                        error: None,
                    }
                }
                Err(e) => {
                    tracing::warn!("daemon: transcription request failed (model: {model_id}): {e}");
                    Response {
                        ok: false,
                        model_id: None,
                        backend: None,
                        device: None,
                        text: None,
                        error: Some(e.to_string()),
                    }
                }
            };
            timeout(FRAME_IO_TIMEOUT, write_framed(&mut stream, &resp))
                .await
                .context("timed out writing transcription response")??;
            Ok(())
        }
    }
}

// ── Inference ─────────────────────────────────────────────────────────────────

async fn run_inference(
    audio_path: PathBuf,
    model: Model,
    local_config: LocalTranscriptionConfig,
) -> anyhow::Result<String> {
    let raw = tokio::task::spawn_blocking(move || {
        validate_local_audio_format(&audio_path)?;
        let audio_samples = load_audio_for_whisper(&audio_path)?;
        crate::transcription::engine::transcribe(&model, &audio_samples, &local_config)
    })
    .await
    .map_err(|e| anyhow::anyhow!("Blocking task panicked: {e}"))??;

    Ok(raw)
}

// ── Framing helpers ───────────────────────────────────────────────────────────

async fn read_framed(stream: &mut UnixStream) -> anyhow::Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_REQUEST_FRAME_BYTES {
        anyhow::bail!(
            "daemon request frame too large: {len} bytes (max {MAX_REQUEST_FRAME_BYTES})"
        );
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

async fn write_framed(stream: &mut UnixStream, resp: &Response) -> anyhow::Result<()> {
    let payload = serde_json::to_vec(resp)?;
    let len = u32::try_from(payload.len()).context("daemon response exceeds u32 length")?;
    stream.write_all(&len.to_le_bytes()).await?;
    stream.write_all(&payload).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn read_framed_rejects_oversized_length_prefix() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let huge_len = (MAX_REQUEST_FRAME_BYTES as u32) + 1;
        client.write_all(&huge_len.to_le_bytes()).await.unwrap();
        drop(client);

        let err = read_framed(&mut server)
            .await
            .expect_err("oversized frame must be rejected");
        assert!(err.to_string().contains("too large"));
    }

    #[tokio::test]
    async fn write_and_read_framed_round_trips_json() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let resp = Response {
            ok: true,
            model_id: Some("turbo".to_string()),
            backend: Some("CPU".to_string()),
            device: None,
            text: None,
            error: None,
        };
        write_framed(&mut server, &resp).await.unwrap();
        let bytes = read_framed(&mut client).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["model_id"], "turbo");
    }

    #[test]
    fn daemon_lock_prevents_second_instance() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("ostt-daemon.lock");
        let _first = DaemonLock::acquire(&lock_path).expect("first lock should succeed");
        let err = match DaemonLock::acquire(&lock_path) {
            Ok(_) => panic!("second lock must fail while first is held"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("already running"));
    }

    #[test]
    fn cleanup_files_skips_unlink_when_pid_belongs_to_replacement_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("ostt-daemon.sock");
        let pid = dir.path().join("ostt-daemon.pid");
        std::fs::write(&sock, b"").unwrap();
        std::fs::write(&pid, b"999999").unwrap();
        {
            let _cleanup = CleanupFiles {
                socket_path: sock.clone(),
                pid_path: pid.clone(),
                pid: 12345,
            };
        }
        assert!(
            sock.exists(),
            "replacement daemon socket must not be deleted"
        );
        assert!(pid.exists(), "replacement daemon pid must not be deleted");
    }
}
