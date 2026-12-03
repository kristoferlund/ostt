//! Local model daemon server.
//!
//! Loads a local model once and serves transcription requests over a Unix
//! domain socket until the idle timeout expires. Each message is framed with a
//! 4-byte little-endian length prefix followed by UTF-8 JSON.
//!
//! Request variants (JSON `"type"` field):
//!   `"ping"`         — returns `model_id`, `backend` and `device`; used by clients to verify the daemon
//!   `"transcribe"`   — expects `"audio_path"`; returns `"text"`
//!   `"stream_begin"` — starts a streaming session; client sends `[u32 len][s16le PCM]` frames (`len == 0` = EOF) and receives `[u32 len][JSON event]` frames
//!   `"shutdown"`     — triggers a graceful shutdown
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
    daemon_pid_path, daemon_socket_path, resolve_installed_model_path,
};
use transcribe_cpp::Model;

/// Upper bound on an incoming daemon request or stream audio frame (1 MiB).
const MAX_REQUEST_FRAME_BYTES: usize = 1024 * 1024;
/// Per-read/write framing timeout so a stalled client cannot wedge the daemon.
const FRAME_IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Idle timeout waiting for the next audio chunk during an active stream.
const STREAM_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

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
    StreamBegin {
        #[serde(default)]
        expected_model_id: Option<String>,
        #[serde(default)]
        config: LocalTranscriptionConfig,
    },
    Shutdown,
}

#[derive(Clone, Serialize)]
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
    #[serde(skip_serializing_if = "Option::is_none")]
    error_kind: Option<String>,
}

/// Framed JSON events sent from the daemon to the client after `StreamBegin` succeeds.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum DaemonStreamEvent {
    Partial {
        committed: String,
        tentative: String,
    },
    Final {
        text: String,
    },
    Error {
        #[serde(skip_serializing_if = "Option::is_none")]
        error_kind: Option<String>,
        error: String,
    },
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
                error_kind: None,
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
                error_kind: None,
            };
            let _ = timeout(FRAME_IO_TIMEOUT, write_framed(&mut stream, &resp)).await;
            shutdown.notify_one();
            Ok(())
        }
        Request::StreamBegin {
            expected_model_id,
            config,
        } => {
            handle_stream(
                stream,
                model_id,
                model,
                inference_lock,
                expected_model_id,
                config,
            )
            .await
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
                        error_kind: None,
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
                        error_kind: None,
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
                        error_kind: None,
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

async fn handle_stream(
    mut stream: UnixStream,
    model_id: &str,
    model: Model,
    inference_lock: Arc<Semaphore>,
    expected_model_id: Option<String>,
    config: LocalTranscriptionConfig,
) -> anyhow::Result<()> {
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
                error_kind: None,
            };
            timeout(FRAME_IO_TIMEOUT, write_framed(&mut stream, &resp))
                .await
                .context("timed out writing model mismatch response")??;
            return Ok(());
        }
    }

    match crate::transcription::engine::supports_streaming(&model) {
        Ok(true) => {}
        Ok(false) => {
            let resp = Response {
                ok: false,
                model_id: Some(model_id.to_string()),
                backend: None,
                device: None,
                text: None,
                error: Some(format!(
                    "Model '{model_id}' does not support streaming transcription."
                )),
                error_kind: Some("streaming_not_supported".to_string()),
            };
            timeout(FRAME_IO_TIMEOUT, write_framed(&mut stream, &resp))
                .await
                .context("timed out writing streaming_not_supported response")??;
            return Ok(());
        }
        Err(err) => {
            let resp = Response {
                ok: false,
                model_id: Some(model_id.to_string()),
                backend: None,
                device: None,
                text: None,
                error: Some(err.to_string()),
                error_kind: None,
            };
            timeout(FRAME_IO_TIMEOUT, write_framed(&mut stream, &resp))
                .await
                .context("timed out writing stream error response")??;
            return Ok(());
        }
    }

    let _permit = tokio::select! {
        permit = inference_lock.acquire() => {
            permit.map_err(|_| anyhow::anyhow!("daemon inference semaphore closed"))?
        }
        _ = wait_for_client_disconnect(&stream) => {
            tracing::info!("daemon: streaming client disconnected while waiting for inference lock");
            return Ok(());
        }
    };
    tracing::info!(
        "daemon: streaming session started (model: {model_id}, backend: {})",
        model.backend()
    );

    let (chunk_tx, mut chunk_rx) =
        tokio::sync::mpsc::channel::<crate::transcription::engine::StreamInput>(32);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<DaemonStreamEvent>(64);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

    let backend = model.backend();
    let device = crate::transcription::engine::device_details(&model);
    let model_id_owned = model_id.to_string();
    let worker_handle = tokio::task::spawn_blocking(move || {
        let mut ready_tx = Some(ready_tx);
        let result = crate::transcription::engine::run_stream(
            &model,
            &model_id_owned,
            &config,
            &mut chunk_rx,
            || {
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(());
                }
            },
            |partial| {
                event_tx
                    .blocking_send(DaemonStreamEvent::Partial {
                        committed: partial.committed,
                        tentative: partial.tentative,
                    })
                    .map_err(|_| anyhow::anyhow!("streaming client disconnected"))
            },
        );
        match result {
            Ok(text) => {
                let _ = event_tx.blocking_send(DaemonStreamEvent::Final { text });
            }
            Err(err) => {
                let error_kind = if matches!(
                    crate::error::classify(&err),
                    crate::error::ErrorKind::StreamingNotSupported
                ) {
                    Some("streaming_not_supported".to_string())
                } else {
                    None
                };
                let _ = event_tx.blocking_send(DaemonStreamEvent::Error {
                    error_kind,
                    error: err.to_string(),
                });
            }
        }
    });

    if ready_rx.await.is_err() {
        let (error_kind, error) = match event_rx.recv().await {
            Some(DaemonStreamEvent::Error { error_kind, error }) => (error_kind, error),
            _ => (None, "Failed to initialize streaming session".to_string()),
        };
        let _ = worker_handle.await;
        let resp = Response {
            ok: false,
            model_id: Some(model_id.to_string()),
            backend: None,
            device: None,
            text: None,
            error: Some(error),
            error_kind,
        };
        timeout(FRAME_IO_TIMEOUT, write_framed(&mut stream, &resp))
            .await
            .context("timed out writing stream init error response")??;
        return Ok(());
    }

    let ok_resp = Response {
        ok: true,
        model_id: Some(model_id.to_string()),
        backend: Some(backend),
        device: Some(device),
        text: None,
        error: None,
        error_kind: None,
    };
    let result = drive_stream_io(stream, &ok_resp, chunk_tx, event_rx, worker_handle).await;
    tracing::info!("daemon: streaming session ended (model: {model_id})");
    result
}

/// Waits until the peer closes or resets `stream` without consuming any bytes.
async fn wait_for_client_disconnect(stream: &UnixStream) {
    #[cfg(unix)]
    use std::os::unix::io::AsRawFd;

    loop {
        if stream.readable().await.is_err() {
            return;
        }
        let mut byte = 0u8;
        let res = stream.try_io(tokio::io::Interest::READABLE, || {
            // SAFETY: MSG_PEEK | MSG_DONTWAIT on a valid socket fd owned by `stream`.
            let rc = unsafe {
                libc::recv(
                    stream.as_raw_fd(),
                    (&mut byte as *mut u8).cast::<libc::c_void>(),
                    1,
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            if rc < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(rc as usize)
            }
        });
        match res {
            Ok(0) => return,
            Ok(_) => {
                // Unexpected unread data before handshake finished; yield rather than spin.
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::Interrupted =>
            {
                continue;
            }
            Err(_) => return,
        }
    }
}

/// Sends the stream-ready handshake and pumps PCM frames and stream events
/// full-duplex. Guarantees `worker_handle` finishes (releasing the model
/// compute lease) on every exit path before returning to the caller holding
/// `inference_lock`.
async fn drive_stream_io(
    mut stream: UnixStream,
    ok_resp: &Response,
    chunk_tx: tokio::sync::mpsc::Sender<crate::transcription::engine::StreamInput>,
    mut event_rx: tokio::sync::mpsc::Receiver<DaemonStreamEvent>,
    worker_handle: tokio::task::JoinHandle<()>,
) -> anyhow::Result<()> {
    let write_ok = timeout(FRAME_IO_TIMEOUT, write_framed(&mut stream, ok_resp))
        .await
        .context("timed out writing stream ready response")
        .and_then(|res| res);
    if let Err(err) = write_ok {
        drop(chunk_tx);
        drop(event_rx);
        let _ = worker_handle.await;
        return Err(err);
    }

    let (mut read_half, mut write_half) = tokio::io::split(stream);

    let reader_task = tokio::spawn(async move {
        let mut len_buf = [0u8; 4];
        loop {
            match timeout(
                STREAM_CHUNK_IDLE_TIMEOUT,
                read_half.read_exact(&mut len_buf),
            )
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => break,
            }
            let len = u32::from_le_bytes(len_buf) as usize;
            if len == 0 {
                let _ = chunk_tx
                    .send(crate::transcription::engine::StreamInput::End)
                    .await;
                break;
            }
            if len > MAX_REQUEST_FRAME_BYTES || !len.is_multiple_of(2) {
                tracing::warn!("daemon: invalid stream PCM frame length {len}");
                break;
            }
            let mut raw = vec![0u8; len];
            match timeout(FRAME_IO_TIMEOUT, read_half.read_exact(&mut raw)).await {
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => break,
            }
            let samples = pcm_s16le_bytes_to_f32(&raw);
            if chunk_tx
                .send(crate::transcription::engine::StreamInput::Audio(samples))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    while let Some(event) = event_rx.recv().await {
        let terminal = matches!(
            event,
            DaemonStreamEvent::Final { .. } | DaemonStreamEvent::Error { .. }
        );
        if !matches!(
            timeout(
                FRAME_IO_TIMEOUT,
                write_stream_event(&mut write_half, &event),
            )
            .await,
            Ok(Ok(()))
        ) {
            break;
        }
        if terminal {
            break;
        }
    }

    // Stop reading and release `event_rx` so the worker finishes and drops its
    // `Stream` (releasing the model compute lease) *before* `_permit` drops.
    reader_task.abort();
    let _ = reader_task.await;
    drop(event_rx);
    let _ = worker_handle.await;
    Ok(())
}

pub(crate) fn pcm_s16le_bytes_to_f32(raw: &[u8]) -> Vec<f32> {
    let (pairs, _) = raw.as_chunks::<2>();
    pairs
        .iter()
        .map(|pair| f32::from(i16::from_le_bytes(*pair)) / 32768.0)
        .collect()
}

async fn write_stream_event<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    event: &DaemonStreamEvent,
) -> anyhow::Result<()> {
    let payload = serde_json::to_vec(event)?;
    let len = u32::try_from(payload.len()).context("daemon stream event exceeds u32 length")?;
    writer.write_all(&len.to_le_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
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
            error_kind: None,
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

    #[test]
    fn pcm_s16le_bytes_to_f32_decodes_extremes_and_zero() {
        let mut raw = Vec::new();
        for sample in [0i16, i16::MAX, i16::MIN, 16384, -16384] {
            raw.extend_from_slice(&sample.to_le_bytes());
        }
        let samples = pcm_s16le_bytes_to_f32(&raw);
        assert_eq!(samples.len(), 5);
        assert_eq!(samples[0], 0.0);
        assert!((samples[1] - (32767.0 / 32768.0)).abs() < 1e-6);
        assert_eq!(samples[2], -1.0);
        assert_eq!(samples[3], 0.5);
        assert_eq!(samples[4], -0.5);
    }

    #[tokio::test]
    async fn daemon_stream_event_round_trips_over_unix_socket() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let events = [
            DaemonStreamEvent::Partial {
                committed: "Hej".into(),
                tentative: " då".into(),
            },
            DaemonStreamEvent::Final {
                text: "Hej då.".into(),
            },
            DaemonStreamEvent::Error {
                error_kind: Some("streaming_not_supported".into()),
                error: "not supported".into(),
            },
        ];
        for event in &events {
            write_stream_event(&mut server, event).await.unwrap();
            let raw = read_framed(&mut client).await.unwrap();
            let decoded: DaemonStreamEvent = serde_json::from_slice(&raw).unwrap();
            assert_eq!(&decoded, event);
        }
    }

    #[tokio::test]
    async fn drive_stream_io_awaits_worker_on_handshake_write_failure_and_bad_frames() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let ok_resp = Response {
            ok: true,
            model_id: Some("mock".into()),
            backend: Some("CPU".into()),
            device: Some("Mock".into()),
            text: None,
            error: None,
            error_kind: None,
        };

        // 1. Handshake write fails (peer closed early): worker MUST finish before drive_stream_io returns.
        let (client, server) = UnixStream::pair().unwrap();
        drop(client);
        let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel(4);
        let (_event_tx, event_rx) = tokio::sync::mpsc::channel(4);
        let worker_done = Arc::new(AtomicBool::new(false));
        let worker_done_clone = Arc::clone(&worker_done);
        let worker = tokio::task::spawn_blocking(move || {
            while chunk_rx.blocking_recv().is_some() {}
            std::thread::sleep(Duration::from_millis(20));
            worker_done_clone.store(true, Ordering::SeqCst);
        });
        assert!(
            drive_stream_io(server, &ok_resp, chunk_tx, event_rx, worker)
                .await
                .is_err()
        );
        assert!(
            worker_done.load(Ordering::SeqCst),
            "worker must finish releasing compute lease before drive_stream_io returns"
        );

        // 2. Odd-length or oversized PCM frames terminate the stream cleanly without sending End.
        for bad_len in [3u32, (MAX_REQUEST_FRAME_BYTES as u32) + 2] {
            let (mut client, server) = UnixStream::pair().unwrap();
            let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel(4);
            let (event_tx, event_rx) = tokio::sync::mpsc::channel(4);
            let saw_end = Arc::new(AtomicBool::new(false));
            let saw_end_clone = Arc::clone(&saw_end);
            let worker = tokio::task::spawn_blocking(move || {
                while let Some(msg) = chunk_rx.blocking_recv() {
                    if matches!(msg, crate::transcription::engine::StreamInput::End) {
                        saw_end_clone.store(true, Ordering::SeqCst);
                    }
                }
                let _ = event_tx.blocking_send(DaemonStreamEvent::Error {
                    error_kind: None,
                    error: "aborted".into(),
                });
            });
            let ok_resp_clone = ok_resp.clone();
            let io = tokio::spawn(async move {
                drive_stream_io(server, &ok_resp_clone, chunk_tx, event_rx, worker).await
            });
            // Read handshake ok_resp, then send invalid frame length.
            let _ = read_framed(&mut client).await.unwrap();
            client.write_all(&bad_len.to_le_bytes()).await.unwrap();
            let _ = io.await.unwrap();
            assert!(!saw_end.load(Ordering::SeqCst));
        }

        // 3. BrokenPipe on write_stream_event breaks immediately (does not ignore Ok(Err)).
        let (mut client, server) = UnixStream::pair().unwrap();
        let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel(4);
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(4);
        let worker_done = Arc::new(AtomicBool::new(false));
        let worker_done_clone = Arc::clone(&worker_done);
        let worker = tokio::task::spawn_blocking(move || {
            let _ = chunk_rx.blocking_recv();
            let _ = event_tx.blocking_send(DaemonStreamEvent::Partial {
                committed: "hi".into(),
                tentative: String::new(),
            });
            while chunk_rx.blocking_recv().is_some() {}
            worker_done_clone.store(true, Ordering::SeqCst);
        });
        let ok_resp_clone = ok_resp.clone();
        let io = tokio::spawn(async move {
            drive_stream_io(server, &ok_resp_clone, chunk_tx, event_rx, worker).await
        });
        let _ = read_framed(&mut client).await.unwrap();
        // Send one valid 2-byte PCM frame, then drop client before reading Partial.
        client.write_all(&2u32.to_le_bytes()).await.unwrap();
        client.write_all(&[0x00, 0x01]).await.unwrap();
        drop(client);
        let _ = io.await.unwrap();
        assert!(worker_done.load(Ordering::SeqCst));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_for_client_disconnect_yields_under_contended_lock_and_wakes_on_eof() {
        async fn send_raw_frame(stream: &mut UnixStream, payload: &[u8]) {
            let len = payload.len() as u32;
            stream.write_all(&len.to_le_bytes()).await.unwrap();
            stream.write_all(payload).await.unwrap();
        }

        // 1. After reading StreamBegin with `read_framed`, Tokio's cached READABLE bit
        // remains set. `wait_for_client_disconnect` must clear readiness via `try_io` so
        // `tokio::select!` yields and acquires `inference_lock` as soon as it frees.
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let frame = br#"{"type":"stream_begin","config":{}}"#;
        send_raw_frame(&mut client, frame).await;
        let _ = read_framed(&mut server).await.unwrap();

        let lock = Arc::new(Semaphore::new(1));
        let held = lock.clone().acquire_owned().await.unwrap();
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            drop(held);
        });

        let acquired = timeout(Duration::from_secs(1), async {
            tokio::select! {
                permit = lock.acquire() => {
                    let _ = permit.unwrap();
                    true
                }
                _ = wait_for_client_disconnect(&server) => false,
            }
        })
        .await
        .expect("select must not spin or starve inference_lock");
        releaser.await.unwrap();
        assert!(
            acquired,
            "connected client must acquire inference_lock once released"
        );

        // 2. If the client disconnects while inference_lock remains held,
        // `wait_for_client_disconnect` wakes promptly without waiting for the lock.
        let _held = lock.acquire().await.unwrap();
        let dropper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            drop(client);
        });

        let disconnected = timeout(Duration::from_secs(1), async {
            tokio::select! {
                _ = lock.acquire() => false,
                _ = wait_for_client_disconnect(&server) => true,
            }
        })
        .await
        .expect("select must wake promptly when client disconnects");
        dropper.await.unwrap();
        assert!(
            disconnected,
            "client EOF must wake wait_for_client_disconnect while lock is held"
        );

        // 3. Even if a misbehaving client sends bytes before handshake completes,
        // `wait_for_client_disconnect` yields rather than starving `inference_lock`.
        let (mut client, mut server) = UnixStream::pair().unwrap();
        send_raw_frame(&mut client, frame).await;
        let _ = read_framed(&mut server).await.unwrap();
        client.write_all(&[0x01, 0x02]).await.unwrap();

        let lock = Arc::new(Semaphore::new(1));
        let held = lock.clone().acquire_owned().await.unwrap();
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            drop(held);
        });

        let acquired = timeout(Duration::from_secs(1), async {
            tokio::select! {
                permit = lock.acquire() => {
                    let _ = permit.unwrap();
                    true
                }
                _ = wait_for_client_disconnect(&server) => false,
            }
        })
        .await
        .expect("select must not starve inference_lock when extra bytes are buffered");
        releaser.await.unwrap();
        assert!(acquired);
    }
}
