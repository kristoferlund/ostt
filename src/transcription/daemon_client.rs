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
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::time::{sleep, timeout};

use crate::transcription::daemon::{error_kind, DaemonStreamEvent, MAX_REQUEST_FRAME_BYTES};
use crate::transcription::engine::{LocalTranscriptionConfig, PartialTranscript, StreamEvents};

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
    StreamBegin {
        expected_model_id: &'a str,
        config: &'a LocalTranscriptionConfig,
    },
    Shutdown,
}

/// Why the daemon did not serve a request. `Unavailable` and `ModelMismatch`
/// are safe to retry in-process; the others must surface, since running the
/// request in-process as well would load a second copy of the model.
pub enum DaemonError {
    Unavailable(anyhow::Error),
    ModelMismatch(String),
    /// The model is in use by a stream, or a stream asked while it was in use.
    Busy(String),
    StreamingNotSupported(String),
    Failed(anyhow::Error),
}

impl DaemonError {
    fn refused(resp: Response) -> Self {
        let message = resp.error.unwrap_or_else(|| "daemon error".into());
        match resp.error_kind.as_deref() {
            Some(error_kind::BUSY) => Self::Busy(message),
            Some(error_kind::MODEL_MISMATCH) => Self::ModelMismatch(message),
            Some(error_kind::STREAMING_NOT_SUPPORTED) => Self::StreamingNotSupported(message),
            // Daemons from before `error_kind` mark a mismatch only in the message.
            None if message.starts_with("model mismatch:") => Self::ModelMismatch(message),
            _ => Self::Failed(anyhow!(message)),
        }
    }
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
    #[serde(default)]
    error_kind: Option<String>,
}

/// The audio side of a streaming session on the daemon.
pub(crate) struct DaemonStreamWriter {
    writer: OwnedWriteHalf,
}

impl DaemonStreamWriter {
    pub(crate) async fn send_pcm_chunk(&mut self, raw_s16le: &[u8]) -> anyhow::Result<()> {
        if raw_s16le.is_empty() {
            return Ok(());
        }
        if !raw_s16le.len().is_multiple_of(2) || raw_s16le.len() > MAX_REQUEST_FRAME_BYTES {
            anyhow::bail!(
                "PCM chunk of {} bytes is not an even number of bytes up to {MAX_REQUEST_FRAME_BYTES}",
                raw_s16le.len()
            );
        }
        let len = u32::try_from(raw_s16le.len()).context("PCM chunk exceeds u32 length")?;
        self.writer.write_all(&len.to_le_bytes()).await?;
        self.writer.write_all(raw_s16le).await?;
        Ok(())
    }

    pub(crate) async fn finish_audio(&mut self) -> anyhow::Result<()> {
        self.writer.write_all(&0u32.to_le_bytes()).await?;
        self.writer.flush().await?;
        Ok(())
    }
}

/// Reads the daemon's stream events into [`StreamEvents`] as they arrive, so
/// the daemon never waits on a slow reader of the events.
fn spawn_event_reader(mut reader: OwnedReadHalf) -> StreamEvents {
    let (partial_tx, partial) = tokio::sync::watch::channel(PartialTranscript::default());
    let (done_tx, done) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let result = loop {
            match next_stream_event(&mut reader).await {
                Ok(Some(DaemonStreamEvent::Partial {
                    committed,
                    tentative,
                })) => {
                    partial_tx.send_replace(PartialTranscript {
                        committed,
                        tentative,
                    });
                }
                Ok(Some(DaemonStreamEvent::Final { text })) => break Ok(text),
                Ok(Some(DaemonStreamEvent::Error {
                    error_kind: kind,
                    error,
                })) => {
                    break Err(
                        if kind.as_deref() == Some(error_kind::STREAMING_NOT_SUPPORTED) {
                            crate::error::StreamingNotSupported(error).into()
                        } else {
                            anyhow!(error)
                        },
                    );
                }
                Ok(None) => break Err(anyhow!("daemon closed the stream before the final result")),
                Err(err) => break Err(err.context("failed reading a stream event from the daemon")),
            }
        };
        let _ = done_tx.send(result);
    });
    StreamEvents { partial, done }
}

async fn next_stream_event(
    reader: &mut OwnedReadHalf,
) -> anyhow::Result<Option<DaemonStreamEvent>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_RESPONSE_FRAME_BYTES {
        anyhow::bail!("daemon stream event frame too large: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(Some(serde_json::from_slice(&buf)?))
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

/// Opens a streaming session on the running daemon.
///
/// The daemon answers at once, so the caller learns before reading any audio
/// that the model does not stream or is busy. An older daemon without
/// `stream_begin` closes the connection, which reads as `Unavailable`.
pub(crate) async fn start_daemon_stream(
    model_id: &str,
    config: &LocalTranscriptionConfig,
) -> Result<(DaemonStreamWriter, StreamEvents), DaemonError> {
    let stream = UnixStream::connect(daemon_socket_path())
        .await
        .context("could not connect to daemon socket")
        .map_err(DaemonError::Unavailable)?;
    start_daemon_stream_on(stream, model_id, config).await
}

async fn start_daemon_stream_on(
    mut stream: UnixStream,
    model_id: &str,
    config: &LocalTranscriptionConfig,
) -> Result<(DaemonStreamWriter, StreamEvents), DaemonError> {
    const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
    let resp = timeout(
        HANDSHAKE_TIMEOUT,
        send(
            &mut stream,
            &Request::StreamBegin {
                expected_model_id: model_id,
                config,
            },
        ),
    )
    .await
    .map_err(|_| {
        DaemonError::Failed(anyhow!(
            "daemon did not answer the stream request within {}s",
            HANDSHAKE_TIMEOUT.as_secs()
        ))
    })?
    .ok_or_else(|| {
        DaemonError::Unavailable(anyhow!(
            "daemon closed connection on stream_begin (older daemon or unreachable)"
        ))
    })?;
    if !resp.ok {
        return Err(DaemonError::refused(resp));
    }
    let (reader, writer) = stream.into_split();
    Ok((DaemonStreamWriter { writer }, spawn_event_reader(reader)))
}

/// Send a transcription request to a running daemon.
///
/// Passes `expected_model_id` so a concurrent model switch cannot silently
/// transcribe with the wrong model.
pub async fn request_transcription(
    model_id: &str,
    audio_path: &Path,
    config: &LocalTranscriptionConfig,
) -> Result<String, DaemonError> {
    let resolved_path = resolve_daemon_audio_path(audio_path).map_err(DaemonError::Failed)?;
    let audio_path_str = resolved_path
        .to_str()
        .ok_or_else(|| DaemonError::Failed(anyhow!("audio path is not valid UTF-8")))?;
    let mut stream = UnixStream::connect(daemon_socket_path())
        .await
        .context("could not connect to daemon socket")
        .map_err(DaemonError::Unavailable)?;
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
        DaemonError::Failed(anyhow!(
            "daemon transcription timed out after {}s",
            limit.as_secs()
        ))
    })?
    .ok_or_else(|| DaemonError::Unavailable(anyhow!("daemon closed connection unexpectedly")))?;
    if resp.ok {
        Ok(resp.text.unwrap_or_default())
    } else {
        Err(DaemonError::refused(resp))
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
    let len = u32::try_from(payload.len()).ok()?;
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

    /// Answers one request on `server` with `resp`.
    async fn answer(mut server: UnixStream, resp: serde_json::Value) {
        let mut len_buf = [0u8; 4];
        server.read_exact(&mut len_buf).await.unwrap();
        let mut req = vec![0u8; u32::from_le_bytes(len_buf) as usize];
        server.read_exact(&mut req).await.unwrap();
        let payload = serde_json::to_vec(&resp).unwrap();
        server
            .write_all(&(payload.len() as u32).to_le_bytes())
            .await
            .unwrap();
        server.write_all(&payload).await.unwrap();
    }

    #[tokio::test]
    async fn start_daemon_stream_falls_back_only_for_older_daemons_and_mismatches() {
        let config = LocalTranscriptionConfig::default();

        // An older daemon closes the connection on the unknown `stream_begin`.
        let (client, server) = UnixStream::pair().unwrap();
        drop(server);
        let err = start_daemon_stream_on(client, "m", &config).await.err();
        assert!(matches!(err, Some(DaemonError::Unavailable(_))));

        let cases = [
            (
                serde_json::json!({"ok": false, "error_kind": "streaming_not_supported", "error": "no"}),
                "streaming_not_supported",
            ),
            // A busy daemon must not lead to a second, in-process copy of the model.
            (
                serde_json::json!({"ok": false, "error_kind": "busy", "error": "busy"}),
                "busy",
            ),
            (
                serde_json::json!({"ok": false, "error_kind": "model_mismatch", "error": "x"}),
                "model_mismatch",
            ),
            // Daemons from before `error_kind` mark a mismatch in the message only.
            (
                serde_json::json!({"ok": false, "error": "model mismatch: daemon has 'a', requested 'b'"}),
                "model_mismatch",
            ),
            (serde_json::json!({"ok": false, "error": "boom"}), "failed"),
        ];
        for (resp, expected) in cases {
            let (client, server) = UnixStream::pair().unwrap();
            let responder = tokio::spawn(answer(server, resp));
            let err = start_daemon_stream_on(client, "m", &config).await.err();
            responder.await.unwrap();
            let kind = match err {
                Some(DaemonError::StreamingNotSupported(_)) => "streaming_not_supported",
                Some(DaemonError::Busy(_)) => "busy",
                Some(DaemonError::ModelMismatch(_)) => "model_mismatch",
                Some(DaemonError::Failed(_)) => "failed",
                Some(DaemonError::Unavailable(_)) => "unavailable",
                None => "ok",
            };
            assert_eq!(kind, expected);
        }
    }

    /// Partials that arrive faster than the reader takes them are replaced by
    /// newer ones, so the daemon never waits on the reader; the final result
    /// still arrives.
    #[tokio::test]
    async fn stream_events_coalesce_partials_and_always_deliver_the_final() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let (reader, _writer) = client.into_split();
        let mut events = spawn_event_reader(reader);
        for i in 1..=500 {
            let event = DaemonStreamEvent::Partial {
                committed: format!("word {i}"),
                tentative: String::new(),
            };
            let payload = serde_json::to_vec(&event).unwrap();
            server
                .write_all(&(payload.len() as u32).to_le_bytes())
                .await
                .unwrap();
            server.write_all(&payload).await.unwrap();
        }
        let payload = serde_json::to_vec(&DaemonStreamEvent::Final {
            text: "done".into(),
        })
        .unwrap();
        server
            .write_all(&(payload.len() as u32).to_le_bytes())
            .await
            .unwrap();
        server.write_all(&payload).await.unwrap();

        // Give the reader time to take every event before looking at any.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut partials = Vec::new();
        loop {
            match events.next().await {
                crate::transcription::engine::StreamEvent::Partial(p) => partials.push(p.committed),
                crate::transcription::engine::StreamEvent::Done(result) => {
                    assert_eq!(result.unwrap(), "done");
                    break;
                }
            }
        }
        assert_eq!(partials, ["word 500"]);
    }
}
