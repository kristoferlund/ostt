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
//! A failed response carries `"error"` and, from daemons that know one, an
//! `"error_kind"` (see [`error_kind`]).
//!
//! The daemon writes its PID to `daemon_pid_path()` on startup and removes
//! both the socket and PID files on exit.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::OwnedReadHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, Notify, Semaphore, SemaphorePermit};
use tokio::time::timeout;

use crate::transcription::api::local::{load_audio_for_whisper, validate_local_audio_format};
use crate::transcription::engine::{
    LocalTranscriptionConfig, StreamEvent, StreamEvents, StreamInput, StreamWorker,
};
use crate::transcription::local_models::{
    check_daemon_socket_path, daemon_pid_path, daemon_socket_path, resolve_installed_model_path,
};
use transcribe_cpp::Model;

/// Upper bound on an incoming daemon request or stream audio frame (1 MiB).
pub(crate) const MAX_REQUEST_FRAME_BYTES: usize = 1024 * 1024;
/// Per-read/write framing timeout so a stalled client cannot wedge the daemon.
const FRAME_IO_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a stream waits on its client, for the next audio frame or for it
/// to take an event, before giving up on it. A recorder sends audio all the
/// time, silence included, so a client this quiet is gone; meanwhile the
/// stream holds the model and other requests are refused as busy.
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// `error_kind` values of failed responses and stream `error` events.
pub(crate) mod error_kind {
    /// The model is in use by a stream, or a stream asked while it was in use.
    pub(crate) const BUSY: &str = "busy";
    /// The daemon holds another model than the request expected.
    pub(crate) const MODEL_MISMATCH: &str = "model_mismatch";
    pub(crate) const STREAMING_NOT_SUPPORTED: &str = "streaming_not_supported";
}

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

#[derive(Default, Serialize)]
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

impl Response {
    fn error(kind: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
            error_kind: kind.map(str::to_string),
            ..Self::default()
        }
    }

    /// The refusal of a request that expected another model, if it did.
    fn model_mismatch(model_id: &str, expected: Option<&str>) -> Option<Self> {
        let expected = expected.filter(|expected| *expected != model_id)?;
        // Clients from before `error_kind` recognize a mismatch by this prefix.
        Some(Self::error(
            Some(error_kind::MODEL_MISMATCH),
            format!("model mismatch: daemon has '{model_id}', requested '{expected}'"),
        ))
    }

    fn busy() -> Self {
        Self::error(
            Some(error_kind::BUSY),
            "The local model is busy with another transcription. Try again when it finishes.",
        )
    }
}

/// The daemon's single inference slot. A file transcription is bounded, so
/// another one queues behind it. A stream holds the slot for as long as its
/// client sends audio, so nothing waits behind a stream, and a stream does not
/// wait for the slot: either is refused as busy instead.
struct InferenceSlot {
    permit: Semaphore,
    streaming: AtomicBool,
    stream_started: Notify,
}

impl InferenceSlot {
    fn new() -> Self {
        Self {
            permit: Semaphore::new(1),
            streaming: AtomicBool::new(false),
            stream_started: Notify::new(),
        }
    }

    fn is_idle(&self) -> bool {
        self.permit.available_permits() > 0
    }

    /// Takes the slot for a stream, or `None` when it is in use.
    fn try_stream(&self) -> Option<StreamSlot<'_>> {
        let permit = self.permit.try_acquire().ok()?;
        self.streaming.store(true, Ordering::SeqCst);
        self.stream_started.notify_waiters();
        Some(StreamSlot {
            streaming: &self.streaming,
            _permit: permit,
        })
    }

    /// Waits for the slot for a file transcription, or returns `None` when a
    /// stream holds it or takes it first.
    async fn wait_for_transcription(&self) -> Option<SemaphorePermit<'_>> {
        let stream_started = self.stream_started.notified();
        tokio::pin!(stream_started);
        // Registered before the check, so a stream that starts after it wakes us.
        stream_started.as_mut().enable();
        if self.streaming.load(Ordering::SeqCst) {
            return None;
        }
        tokio::select! {
            permit = self.permit.acquire() => permit.ok(),
            () = stream_started => None,
        }
    }
}

/// The inference slot, held by a stream.
struct StreamSlot<'a> {
    streaming: &'a AtomicBool,
    _permit: SemaphorePermit<'a>,
}

impl Drop for StreamSlot<'_> {
    fn drop(&mut self) {
        // Runs before the permit is released.
        self.streaming.store(false, Ordering::SeqCst);
    }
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
    let inference_slot = Arc::new(InferenceSlot::new());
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
                if inference_slot.is_idle() {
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
                let inference_slot = Arc::clone(&inference_slot);
                let shutdown = Arc::clone(&shutdown);
                tokio::spawn(async move {
                    if let Err(e) =
                        handle_connection(stream, &model_id, model_clone, &inference_slot, shutdown)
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
    inference_slot: &InferenceSlot,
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
                ..Response::default()
            };
            respond(&mut stream, &resp).await
        }
        Request::Shutdown => {
            let resp = Response {
                ok: true,
                model_id: Some(model_id.to_string()),
                ..Response::default()
            };
            let _ = respond(&mut stream, &resp).await;
            shutdown.notify_one();
            Ok(())
        }
        Request::StreamBegin {
            expected_model_id,
            config,
        } => {
            if let Some(resp) = Response::model_mismatch(model_id, expected_model_id.as_deref()) {
                return respond(&mut stream, &resp).await;
            }
            let Some(_slot) = inference_slot.try_stream() else {
                tracing::info!("daemon: streaming request refused, the model is busy");
                return respond(&mut stream, &Response::busy()).await;
            };
            handle_stream(stream, model_id, model, config).await
        }
        Request::Transcribe {
            audio_path,
            expected_model_id,
            config,
        } => {
            if let Some(resp) = Response::model_mismatch(model_id, expected_model_id.as_deref()) {
                return respond(&mut stream, &resp).await;
            }

            let permit = tokio::select! {
                permit = inference_slot.wait_for_transcription() => permit,
                () = wait_for_client_disconnect(&stream) => {
                    tracing::info!("daemon: client left while its transcription waited for the model");
                    return Ok(());
                }
            };
            let Some(_permit) = permit else {
                tracing::info!("daemon: transcription request refused, a stream holds the model");
                return respond(&mut stream, &Response::busy()).await;
            };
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
                        text: Some(text),
                        ..Response::default()
                    }
                }
                Err(e) => {
                    tracing::warn!("daemon: transcription request failed (model: {model_id}): {e}");
                    Response::error(None, e.to_string())
                }
            };
            respond(&mut stream, &resp).await
        }
    }
}

/// Runs a stream on the daemon's model; the caller holds the inference slot.
async fn handle_stream(
    mut stream: UnixStream,
    model_id: &str,
    model: Model,
    config: LocalTranscriptionConfig,
) -> anyhow::Result<()> {
    let backend = model.backend();
    let worker = match crate::transcription::engine::start_stream(
        move || Ok(model),
        model_id.to_string(),
        config,
    )
    .await
    {
        Ok(worker) => worker,
        Err(err) => {
            let resp = Response::error(stream_error_kind(&err), err.to_string());
            return respond(&mut stream, &resp).await;
        }
    };
    tracing::info!("daemon: streaming session started (model: {model_id}, backend: {backend})");
    let result = drive_stream_io(stream, worker).await;
    tracing::info!("daemon: streaming session ended (model: {model_id})");
    result
}

fn stream_error_kind(err: &anyhow::Error) -> Option<&'static str> {
    matches!(
        crate::error::classify(err),
        crate::error::ErrorKind::StreamingNotSupported
    )
    .then_some(error_kind::STREAMING_NOT_SUPPORTED)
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
                // Unexpected data after the request; yield rather than spin.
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

/// Acknowledges the stream, then passes the client's audio frames to `worker`
/// and its events back until the final result, an error, or the client is
/// gone. Returns only after the worker has finished, so the model's compute
/// lease is released before the caller frees the inference slot.
async fn drive_stream_io(mut stream: UnixStream, worker: StreamWorker) -> anyhow::Result<()> {
    let StreamWorker {
        audio,
        mut events,
        cancel,
        handle,
    } = worker;

    let acknowledged = respond(
        &mut stream,
        &Response {
            ok: true,
            ..Response::default()
        },
    )
    .await;
    if acknowledged.is_ok() {
        pump_stream(stream, audio.clone(), &mut events).await;
    }

    // A stream that is still running has no one left to report to.
    cancel.cancel();
    drop(audio);
    let _ = handle.await;
    acknowledged
}

async fn pump_stream(
    stream: UnixStream,
    audio: mpsc::Sender<StreamInput>,
    events: &mut StreamEvents,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = tokio::spawn(read_stream_audio(read_half, audio));
    let mut reading = true;
    loop {
        let event = tokio::select! {
            biased;
            input = &mut reader, if reading => {
                reading = false;
                match input {
                    Ok(Ok(())) => continue,
                    Ok(Err(reason)) => {
                        tracing::warn!("daemon: stream input stopped: {reason}");
                        DaemonStreamEvent::Error { error_kind: None, error: reason }
                    }
                    Err(err) => DaemonStreamEvent::Error {
                        error_kind: None,
                        error: format!("stream input task failed: {err}"),
                    },
                }
            }
            event = events.next() => match event {
                StreamEvent::Partial(partial) => DaemonStreamEvent::Partial {
                    committed: partial.committed,
                    tentative: partial.tentative,
                },
                StreamEvent::Done(Ok(text)) => DaemonStreamEvent::Final { text },
                StreamEvent::Done(Err(err)) => DaemonStreamEvent::Error {
                    error_kind: stream_error_kind(&err).map(str::to_string),
                    error: err.to_string(),
                },
            },
        };
        let terminal = !matches!(event, DaemonStreamEvent::Partial { .. });
        // The session never waits on this write: while it is blocked, newer
        // partials replace older ones.
        let written = timeout(
            STREAM_IDLE_TIMEOUT,
            write_stream_event(&mut write_half, &event),
        )
        .await
        .context("timed out writing stream event")
        .and_then(|written| written);
        if let Err(err) = written {
            // A client may leave mid-stream, e.g. when it is interrupted.
            tracing::info!("daemon: stream client gone: {err:#}");
            break;
        }
        if terminal {
            break;
        }
    }
    reader.abort();
}

/// Reads the client's audio frames into `audio` up to the end-of-audio frame.
/// Returns why it gave up if the client stops short of that.
async fn read_stream_audio(
    mut reader: OwnedReadHalf,
    audio: mpsc::Sender<StreamInput>,
) -> Result<(), String> {
    const DISCONNECTED: &str = "client disconnected before the end of audio";
    let mut len_buf = [0u8; 4];
    loop {
        match timeout(STREAM_IDLE_TIMEOUT, reader.read_exact(&mut len_buf)).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => return Err(DISCONNECTED.to_string()),
            Err(_) => {
                return Err(format!(
                    "no audio from the client for {} s",
                    STREAM_IDLE_TIMEOUT.as_secs()
                ))
            }
        }
        let len = u32::from_le_bytes(len_buf) as usize;
        if len == 0 {
            let _ = audio.send(StreamInput::End).await;
            return Ok(());
        }
        if len > MAX_REQUEST_FRAME_BYTES || !len.is_multiple_of(2) {
            return Err(format!("invalid audio frame length {len}"));
        }
        let mut pcm = vec![0u8; len];
        match timeout(FRAME_IO_TIMEOUT, reader.read_exact(&mut pcm)).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => return Err(DISCONNECTED.to_string()),
            Err(_) => return Err("timed out reading an audio frame".to_string()),
        }
        if audio
            .send(StreamInput::Audio(pcm_s16le_bytes_to_f32(&pcm)))
            .await
            .is_err()
        {
            // The session has ended; its result says why.
            return Ok(());
        }
    }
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

async fn respond(stream: &mut UnixStream, resp: &Response) -> anyhow::Result<()> {
    timeout(FRAME_IO_TIMEOUT, write_framed(stream, resp))
        .await
        .context("timed out writing daemon response")?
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
    use crate::transcription::engine::PartialTranscript;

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

    type FakeModel = Box<
        dyn FnOnce(
                mpsc::Receiver<StreamInput>,
                tokio::sync::watch::Sender<PartialTranscript>,
                tokio::sync::oneshot::Sender<anyhow::Result<String>>,
            ) + Send,
    >;

    /// A stream worker whose model is played by `model` on a blocking thread.
    fn fake_worker(model: FakeModel) -> StreamWorker {
        let (audio, audio_rx) = mpsc::channel(4);
        let (partial_tx, partial) = tokio::sync::watch::channel(PartialTranscript::default());
        let (done_tx, done) = tokio::sync::oneshot::channel();
        StreamWorker {
            audio,
            events: StreamEvents { partial, done },
            cancel: transcribe_cpp::CancelToken::new(),
            handle: tokio::task::spawn_blocking(move || model(audio_rx, partial_tx, done_tx)),
        }
    }

    async fn read_event(client: &mut UnixStream) -> DaemonStreamEvent {
        serde_json::from_slice(&read_framed(client).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn drive_stream_io_waits_for_the_worker_when_the_client_left_before_the_handshake() {
        let (client, server) = UnixStream::pair().unwrap();
        drop(client);
        let finished = Arc::new(AtomicBool::new(false));
        let worker_finished = Arc::clone(&finished);
        let worker = fake_worker(Box::new(move |mut audio, _, _| {
            while audio.blocking_recv().is_some() {}
            std::thread::sleep(Duration::from_millis(20));
            worker_finished.store(true, Ordering::SeqCst);
        }));
        assert!(drive_stream_io(server, worker).await.is_err());
        assert!(
            finished.load(Ordering::SeqCst),
            "the worker must release the model before the inference slot is freed"
        );
    }

    #[tokio::test]
    async fn drive_stream_io_reports_why_it_stopped_reading_audio() {
        for bad_len in [3u32, (MAX_REQUEST_FRAME_BYTES as u32) + 2] {
            let (mut client, server) = UnixStream::pair().unwrap();
            let saw_end = Arc::new(AtomicBool::new(false));
            let worker_saw_end = Arc::clone(&saw_end);
            let worker = fake_worker(Box::new(move |mut audio, _, _| {
                while let Some(input) = audio.blocking_recv() {
                    if matches!(input, StreamInput::End) {
                        worker_saw_end.store(true, Ordering::SeqCst);
                    }
                }
            }));
            let io = tokio::spawn(drive_stream_io(server, worker));
            read_framed(&mut client).await.unwrap();
            client.write_all(&bad_len.to_le_bytes()).await.unwrap();
            match read_event(&mut client).await {
                DaemonStreamEvent::Error { error, .. } => {
                    assert_eq!(error, format!("invalid audio frame length {bad_len}"));
                }
                other => panic!("expected an error event, got {other:?}"),
            }
            io.await.unwrap().unwrap();
            assert!(!saw_end.load(Ordering::SeqCst));
        }
    }

    /// The session publishes partials while the client reads nothing: it
    /// must not wait for the client, and the client still gets the final.
    #[tokio::test]
    async fn drive_stream_io_never_makes_the_session_wait_for_a_stalled_client() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let published = Arc::new(AtomicBool::new(false));
        let worker_published = Arc::clone(&published);
        let worker = fake_worker(Box::new(move |mut audio, partial, done| {
            while !matches!(audio.blocking_recv(), Some(StreamInput::End) | None) {}
            // Far more than the socket buffer holds.
            for i in 0..2_000 {
                partial.send_replace(PartialTranscript {
                    committed: format!("{i} {}", "word ".repeat(1_000)),
                    tentative: String::new(),
                });
            }
            let _ = done.send(Ok("final text".into()));
            worker_published.store(true, Ordering::SeqCst);
        }));
        let io = tokio::spawn(drive_stream_io(server, worker));
        read_framed(&mut client).await.unwrap();
        client.write_all(&0u32.to_le_bytes()).await.unwrap();

        // The session publishes everything while the client reads nothing.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !published.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the session waited for a stalled client"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let mut partials = 0;
        loop {
            match read_event(&mut client).await {
                DaemonStreamEvent::Partial { .. } => partials += 1,
                DaemonStreamEvent::Final { text } => {
                    assert_eq!(text, "final text");
                    break;
                }
                other => panic!("unexpected event {other:?}"),
            }
        }
        assert!(partials < 2_000, "partials were not coalesced");
        io.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn drive_stream_io_ends_and_waits_for_the_worker_when_the_client_disconnects() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let finished = Arc::new(AtomicBool::new(false));
        let worker_finished = Arc::clone(&finished);
        let worker = fake_worker(Box::new(move |mut audio, partial, _| {
            let _ = audio.blocking_recv();
            partial.send_replace(PartialTranscript {
                committed: "hi".into(),
                tentative: String::new(),
            });
            while audio.blocking_recv().is_some() {}
            worker_finished.store(true, Ordering::SeqCst);
        }));
        let io = tokio::spawn(drive_stream_io(server, worker));
        read_framed(&mut client).await.unwrap();
        client.write_all(&2u32.to_le_bytes()).await.unwrap();
        client.write_all(&[0x00, 0x01]).await.unwrap();
        drop(client);
        let _ = io.await.unwrap();
        assert!(finished.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn inference_slot_queues_transcriptions_and_refuses_anything_behind_a_stream() {
        let slot = InferenceSlot::new();

        // A stream is refused while a transcription runs; a second
        // transcription queues behind the first.
        let first = slot.wait_for_transcription().await.expect("slot is free");
        assert!(slot.try_stream().is_none());
        let second = slot.wait_for_transcription();
        tokio::pin!(second);
        assert!(timeout(Duration::from_millis(20), &mut second)
            .await
            .is_err());
        drop(first);
        drop(second.await.expect("queued behind the first transcription"));

        // A transcription is refused at once while a stream runs, and the
        // slot is free again when the stream ends.
        let stream = slot.try_stream().expect("slot is free");
        assert!(slot.wait_for_transcription().await.is_none());
        assert!(slot.try_stream().is_none());
        drop(stream);
        assert!(slot.is_idle());
        assert!(slot.wait_for_transcription().await.is_some());
    }

    #[test]
    fn refusals_carry_an_error_kind_and_mismatch_keeps_its_message_prefix() {
        assert!(Response::model_mismatch("m", None).is_none());
        assert!(Response::model_mismatch("m", Some("m")).is_none());
        let mismatch =
            serde_json::to_value(Response::model_mismatch("a", Some("b")).unwrap()).unwrap();
        assert_eq!(mismatch["ok"], false);
        assert_eq!(mismatch["error_kind"], "model_mismatch");
        assert!(mismatch["error"]
            .as_str()
            .unwrap()
            .starts_with("model mismatch:"));
        assert_eq!(
            serde_json::to_value(Response::busy()).unwrap()["error_kind"],
            "busy"
        );
    }

    /// The race `wait_for_transcription` guards against: it checks that no
    /// stream holds the slot, then a stream takes the slot as its holder
    /// releases it. Without the `stream_started` wakeup the transcription would
    /// wait behind the stream.
    #[tokio::test]
    async fn a_waiting_transcription_is_refused_when_a_stream_takes_the_slot() {
        let slot = InferenceSlot::new();
        // A file transcription holds the slot, so the new one starts waiting.
        let held = slot.permit.try_acquire().unwrap();
        let waiting = slot.wait_for_transcription();
        tokio::pin!(waiting);
        assert!(timeout(Duration::from_millis(20), &mut waiting)
            .await
            .is_err());

        // What `try_stream` does when it wins the slot.
        slot.streaming.store(true, Ordering::SeqCst);
        slot.stream_started.notify_waiters();
        let permit = timeout(Duration::from_secs(1), &mut waiting)
            .await
            .expect("the stream's start wakes the waiting transcription");
        assert!(permit.is_none());
        drop(held);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_for_client_disconnect_yields_while_a_transcription_waits_and_wakes_on_eof() {
        async fn send_raw_frame(stream: &mut UnixStream, payload: &[u8]) {
            let len = payload.len() as u32;
            stream.write_all(&len.to_le_bytes()).await.unwrap();
            stream.write_all(payload).await.unwrap();
        }
        /// Waits for the slot as `handle_connection` does for a transcription:
        /// `Some(true)` if it got the slot, `None` if the client left.
        async fn wait_for_slot(slot: &InferenceSlot, server: &UnixStream) -> Option<bool> {
            tokio::select! {
                permit = slot.wait_for_transcription() => Some(permit.is_some()),
                () = wait_for_client_disconnect(server) => None,
            }
        }
        let frame = br#"{"type":"transcribe","audio_path":"/a.wav"}"#;

        // 1. After the request is read with `read_framed`, Tokio's cached
        // READABLE bit remains set. `wait_for_client_disconnect` must clear it
        // via `try_io`, so the select yields and gets the slot once it frees.
        let (mut client, mut server) = UnixStream::pair().unwrap();
        send_raw_frame(&mut client, frame).await;
        let _ = read_framed(&mut server).await.unwrap();

        let slot = Arc::new(InferenceSlot::new());
        let releaser_slot = Arc::clone(&slot);
        let releaser = tokio::spawn(async move {
            let held = releaser_slot.permit.try_acquire().unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
            drop(held);
        });
        tokio::task::yield_now().await;
        let waited = timeout(Duration::from_secs(1), wait_for_slot(&slot, &server))
            .await
            .expect("select must not spin or starve the slot");
        releaser.await.unwrap();
        assert_eq!(
            waited,
            Some(true),
            "a connected client gets the slot once it frees"
        );

        // 2. If the client disconnects while the slot stays held,
        // `wait_for_client_disconnect` wakes promptly.
        let _held = slot.permit.try_acquire().unwrap();
        let dropper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            drop(client);
        });
        let waited = timeout(Duration::from_secs(1), wait_for_slot(&slot, &server))
            .await
            .expect("select must wake promptly when the client disconnects");
        dropper.await.unwrap();
        assert_eq!(
            waited, None,
            "client EOF ends the wait while the slot is held"
        );

        // 3. A misbehaving client that sends bytes after its request does not
        // make the wait starve the slot either.
        let (mut client, mut server) = UnixStream::pair().unwrap();
        send_raw_frame(&mut client, frame).await;
        let _ = read_framed(&mut server).await.unwrap();
        client.write_all(&[0x01, 0x02]).await.unwrap();

        let slot = Arc::new(InferenceSlot::new());
        let releaser_slot = Arc::clone(&slot);
        let releaser = tokio::spawn(async move {
            let held = releaser_slot.permit.try_acquire().unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
            drop(held);
        });
        tokio::task::yield_now().await;
        let waited = timeout(Duration::from_secs(1), wait_for_slot(&slot, &server))
            .await
            .expect("select must not starve the slot when extra bytes are buffered");
        releaser.await.unwrap();
        assert_eq!(waited, Some(true));
    }
}
