//! Transcribe a pre-recorded audio file or audio streamed on stdin without recording.
//!
//! Accepts an audio file path (or `-` to read from stdin) and transcribes it using
//! the configured provider/model, reusing the same transcription pipeline as the
//! `record` command.

use super::output;
use crate::process;
use crate::{config, history, transcription};
use serde::Serialize;
use std::io::{BufReader, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;

/// Default sample rate in Hz for raw PCM (`--input-format s16le`) input.
pub const DEFAULT_PCM_SAMPLE_RATE: u32 = 16_000;

/// Upper bound for `--sample-rate` so WAV header byte-rate arithmetic never overflows `u32`.
pub const MAX_PCM_SAMPLE_RATE: u32 = 384_000;

/// Maximum 16-bit PCM byte payload that fits in a standard 32-bit RIFF WAV header
/// (`ChunkSize = data_bytes + 36 <= u32::MAX`, rounded down to an even sample count).
const MAX_WAV_PCM_BYTES: u64 = (u32::MAX as u64 - 36) & !1;

static ACTIVE_TEMP_AUDIO: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Best-effort removal of all active temporary stdin/PCM audio files when a
/// signal handler terminates the process without unwinding.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn cleanup_active_temp_audio() {
    if let Ok(mut guard) = ACTIVE_TEMP_AUDIO.lock() {
        for path in guard.drain(..) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// A `tempfile::TempPath` registered in `ACTIVE_TEMP_AUDIO` from creation until
/// drop so both normal unwinding and signal termination remove the file.
#[derive(Debug)]
struct TrackedTempPath(tempfile::TempPath);

impl TrackedTempPath {
    fn new(path: tempfile::TempPath) -> Self {
        if let Ok(mut guard) = ACTIVE_TEMP_AUDIO.lock() {
            guard.push(path.to_path_buf());
        }
        Self(path)
    }

    fn path(&self) -> &Path {
        self.0.as_ref()
    }
}

impl Drop for TrackedTempPath {
    fn drop(&mut self) {
        if let Ok(mut guard) = ACTIVE_TEMP_AUDIO.lock() {
            if let Some(pos) = guard.iter().position(|p| p.as_path() == self.path()) {
                guard.swap_remove(pos);
            }
        }
    }
}

/// Raw audio input formats supported by `ostt transcribe --input-format`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum AudioInputFormat {
    /// Raw signed 16-bit little-endian mono PCM
    #[value(name = "s16le")]
    S16le,
}

/// Output format for `ostt transcribe`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum TranscribeFormat {
    Text,
    Json,
    Jsonl,
}

impl TranscribeFormat {
    pub(crate) fn is_json(self) -> bool {
        matches!(self, Self::Json)
    }

    pub(crate) fn is_jsonl(self) -> bool {
        matches!(self, Self::Jsonl)
    }

    pub(crate) fn uses_json_errors(self) -> bool {
        matches!(self, Self::Json | Self::Jsonl)
    }
}

/// JSONL event emitted on stdout by `ostt transcribe - --stream --format jsonl`.
#[derive(Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum StreamOutputEvent {
    Partial {
        committed: String,
        tentative: String,
    },
    Final {
        #[serde(flatten)]
        result: output::TranscriptionResult,
    },
}

/// Writes deduplicated `partial` events and the terminal `final` event as
/// flushed single-line JSON objects.
struct JsonlStreamEmitter<W: Write> {
    writer: W,
    last_partial: Option<(String, String)>,
}

impl<W: Write> JsonlStreamEmitter<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            last_partial: None,
        }
    }

    fn emit_partial(&mut self, committed: String, tentative: String) -> anyhow::Result<()> {
        if self.last_partial.is_none() && committed.is_empty() && tentative.is_empty() {
            return Ok(());
        }
        if self
            .last_partial
            .as_ref()
            .is_some_and(|(c, t)| *c == committed && *t == tentative)
        {
            return Ok(());
        }
        let line = serde_json::to_string(&StreamOutputEvent::Partial {
            committed: committed.clone(),
            tentative: tentative.clone(),
        })?;
        writeln!(self.writer, "{line}")?;
        self.writer.flush()?;
        self.last_partial = Some((committed, tentative));
        Ok(())
    }

    fn emit_final(&mut self, result: output::TranscriptionResult) -> anyhow::Result<()> {
        let line = serde_json::to_string(&StreamOutputEvent::Final { result })?;
        writeln!(self.writer, "{line}")?;
        self.writer.flush()?;
        Ok(())
    }
}

/// Chunk size (100 ms of 16 kHz mono s16le PCM) for streaming stdin reads.
/// Smaller pipe writes (e.g. 20 ms = 640 bytes) are delivered immediately by `read()`.
const STREAM_STDIN_CHUNK_BYTES: usize = 3200;

fn read_s16le_stream<R: Read>(
    mut reader: R,
    tx: tokio::sync::mpsc::Sender<crate::transcription::api::local::PcmStreamItem>,
) {
    use crate::transcription::api::local::PcmStreamItem;

    let mut buf = [0u8; STREAM_STDIN_CHUNK_BYTES];
    let mut pending_byte: Option<u8> = None;
    let mut total_bytes: u64 = 0;

    loop {
        let n = match read_chunk(&mut reader, &mut buf, "stdin") {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) => {
                let _ = tx.blocking_send(PcmStreamItem::Error(err));
                return;
            }
        };
        total_bytes = total_bytes.saturating_add(n as u64);

        let mut out = Vec::with_capacity(n + usize::from(pending_byte.is_some()));
        if let Some(prev) = pending_byte.take() {
            out.push(prev);
        }
        out.extend_from_slice(&buf[..n]);
        if !out.len().is_multiple_of(2) {
            pending_byte = out.pop();
        }
        if !out.is_empty() && tx.blocking_send(PcmStreamItem::Bytes(out)).is_err() {
            return;
        }
    }

    if total_bytes == 0 {
        let _ = tx.blocking_send(PcmStreamItem::Error(anyhow::anyhow!(
            "No audio data received from stdin."
        )));
        return;
    }
    if pending_byte.is_some() {
        let _ = tx.blocking_send(PcmStreamItem::Error(anyhow::anyhow!(
            "Raw s16le PCM input from stdin has an odd byte count ({total_bytes}); expected 2 bytes per 16-bit sample."
        )));
        return;
    }

    let _ = tx.blocking_send(PcmStreamItem::Eof);
}

/// Handles transcription of a pre-recorded audio file or audio read from stdin.
///
/// Transcribes the given audio file (or stdin when `file` is `-`) using the
/// currently configured provider and model. Supports the same output options as
/// `record` and `retry`.
pub async fn handle_transcribe(
    config_data: &config::OsttConfig,
    options: TranscribeOptions<'_>,
) -> Result<(), anyhow::Error> {
    tracing::info!("=== ostt Transcribe Command ===");

    let TranscribeOptions {
        file,
        input_format,
        sample_rate,
        stream,
        clipboard,
        paste,
        output_file,
        process,
        attachment,
        model_override,
        param_overrides,
        format,
    } = options;

    if format.is_jsonl() && process.as_deref() == Some("") {
        return Err(crate::error::InvalidArguments::usage(
            "Cannot combine --format jsonl with the interactive action picker (-p without an action). Pass an action ID, e.g. '-p clean'.",
        )
        .into());
    }
    output::reject_picker_for_json(format.is_json(), process.as_deref())?;
    let from_stdin = file == Path::new("-");
    if from_stdin && process.as_deref() == Some("") {
        return Err(crate::error::InvalidArguments::usage(
            "Cannot combine stdin audio ('-') with the interactive action picker (-p without an action). Pass an action ID, e.g. '-p clean'.",
        )
        .into());
    }
    if sample_rate.is_some() && input_format.is_none() && !stream {
        return Err(crate::error::InvalidArguments::usage(
            "--sample-rate requires --input-format or --stream.",
        )
        .into());
    }
    if sample_rate.is_some_and(|rate| rate == 0 || rate > MAX_PCM_SAMPLE_RATE) {
        return Err(crate::error::InvalidArguments::usage(format!(
            "Sample rate must be between 1 and {MAX_PCM_SAMPLE_RATE} Hz."
        ))
        .into());
    }
    if stream {
        if !from_stdin {
            return Err(crate::error::InvalidArguments::usage(
                "--stream requires stdin ('-') as input.",
            )
            .into());
        }
        if format.is_json() {
            return Err(crate::error::InvalidArguments::usage(
                "Cannot combine --stream with --format json; use --format jsonl or --format text.",
            )
            .into());
        }
        if let Some(rate) = sample_rate {
            if rate != DEFAULT_PCM_SAMPLE_RATE {
                return Err(crate::error::InvalidArguments::usage(format!(
                    "Streaming requires {DEFAULT_PCM_SAMPLE_RATE} Hz mono s16le PCM (got {rate} Hz)."
                ))
                .into());
            }
        }
    } else if format.is_jsonl() {
        return Err(
            crate::error::InvalidArguments::usage("--format jsonl requires --stream.").into(),
        );
    }

    process::check_requested_action(&config_data.process, process.as_deref())?;

    // Validate the input file exists before loading model context (matches existing behavior).
    if !from_stdin && !file.exists() {
        return Err(crate::error::AudioFileNotFound(file).into());
    }

    let context = match transcription::build_context(config_data, model_override, param_overrides) {
        Ok(context) => context,
        Err(err)
            if stream
                && matches!(
                    crate::error::classify(&err),
                    crate::error::ErrorKind::MissingApiKey
                ) =>
        {
            return Err(crate::error::StreamingNotSupported(
                "Cloud models do not support streaming transcription. Streaming requires a local model with streaming support."
                    .to_string(),
            )
            .into());
        }
        Err(err) => return Err(err),
    };

    // Local models need a 16 kHz mono 16-bit PCM WAV. Stdin, raw PCM, and audio
    // files in any other format go through a temporary file (converted with ffmpeg
    // when needed), so `ostt transcribe clip.mp3` and `ostt transcribe - < clip.mp3`
    // behave the same.
    let is_local = context.config.provider.is_local();

    // Fail fast if a local model is not downloaded, before blocking on stdin or
    // invoking ffmpeg. Checked for every local input so the error is the same
    // whichever way the audio arrives.
    if is_local {
        crate::transcription::local_models::resolve_installed_model_path(
            &context.selected_model.model_id,
        )?;
    }

    if stream {
        return handle_streaming_transcribe(
            config_data,
            context,
            clipboard,
            paste,
            output_file,
            process,
            attachment,
            format,
        )
        .await;
    }

    let convert_file_for_local =
        !from_stdin && input_format.is_none() && is_local && !is_ready_local_wav(&file);
    let use_temp_audio = from_stdin || input_format.is_some() || convert_file_for_local;

    let (text, transcription_ms) = if use_temp_audio {
        prepare_and_transcribe_temp_audio(
            &context.config,
            file,
            from_stdin,
            input_format,
            sample_rate,
        )
        .await?
    } else {
        tracing::info!("Transcribing file: {}", file.display());
        tracing::debug!("Starting transcription...");
        let transcription_started = std::time::Instant::now();
        let text = transcription::transcribe(&context.config, &file)
            .await
            .map_err(|e| {
                tracing::error!("Transcription failed: {e}");
                anyhow::Error::new(crate::error::ProviderError(e))
            })?;
        (text, output::elapsed_ms(transcription_started))
    };

    let raw_text = crate::text::apply_replace(text.trim(), &config_data.text.replace)?;
    tracing::debug!("Transcription completed: {}", raw_text);

    let history_id = history::save_transcription(&raw_text)?;
    let outcome = process::run_requested_action(
        &config_data.process,
        &raw_text,
        &context.keywords,
        process.as_deref(),
        attachment,
    )
    .await;
    let result = output::TranscriptionResult::new(
        &context.selected_model,
        raw_text,
        history_id,
        transcription_ms,
        &outcome,
    );
    let has_explicit_target = output_file.is_some() || clipboard || paste;
    output::deliver_transcription_result(
        result,
        outcome,
        format.is_json(),
        has_explicit_target,
        |text| {
            output::write_text(
                text,
                output_file,
                clipboard,
                paste,
                &config_data.output.paste,
                "Output text",
            )
        },
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_streaming_transcribe(
    config_data: &config::OsttConfig,
    context: transcription::context::TranscriptionContext,
    clipboard: bool,
    paste: bool,
    output_file: Option<String>,
    process: Option<String>,
    attachment: Option<&Path>,
    format: TranscribeFormat,
) -> Result<(), anyhow::Error> {
    if !context.config.provider.is_local() {
        return Err(crate::error::StreamingNotSupported(format!(
            "Model '{}/{}' does not support streaming transcription. Streaming requires a local model with streaming support.",
            context.selected_model.provider_id, context.selected_model.model_id
        ))
        .into());
    }

    tracing::info!("Streaming raw s16le PCM audio from stdin ({DEFAULT_PCM_SAMPLE_RATE} Hz, mono)");
    let transcription_started = std::time::Instant::now();
    let session = crate::transcription::api::local::open_stream(&context.config).await?;

    // Use a detached OS thread rather than `tokio::task::spawn_blocking` so
    // `#[tokio::main]` runtime shutdown does not hang indefinitely if stdout
    // hits BrokenPipe or the daemon errors while the stdin pipe is still open.
    let (pcm_tx, pcm_rx) = tokio::sync::mpsc::channel(32);
    std::thread::Builder::new()
        .name("ostt-stdin-pcm".to_string())
        .spawn(move || {
            read_s16le_stream(std::io::stdin().lock(), pcm_tx);
        })
        .map_err(|err| anyhow::anyhow!("Failed to spawn stdin audio reader thread: {err}"))?;

    let mut emitter = format
        .is_jsonl()
        .then(|| JsonlStreamEmitter::new(std::io::stdout()));

    let text = session
        .run(pcm_rx, |partial| {
            if let Some(ref mut emitter) = emitter {
                emitter.emit_partial(partial.committed, partial.tentative)?;
            }
            Ok(())
        })
        .await
        .map_err(|err| match err {
            crate::transcription::api::local::StreamRunError::Input(e)
            | crate::transcription::api::local::StreamRunError::Output(e) => e,
            crate::transcription::api::local::StreamRunError::StreamingNotSupported(msg) => {
                crate::error::StreamingNotSupported(msg).into()
            }
            crate::transcription::api::local::StreamRunError::Provider(e) => {
                tracing::error!("Transcription failed: {e}");
                anyhow::Error::new(crate::error::ProviderError(e))
            }
        })?;
    let transcription_ms = output::elapsed_ms(transcription_started);

    let raw_text = crate::text::apply_replace(text.trim(), &config_data.text.replace)?;
    tracing::debug!("Streaming transcription completed: {}", raw_text);

    let history_id = history::save_transcription(&raw_text)?;
    let outcome = process::run_requested_action(
        &config_data.process,
        &raw_text,
        &context.keywords,
        process.as_deref(),
        attachment,
    )
    .await;
    let result = output::TranscriptionResult::new(
        &context.selected_model,
        raw_text,
        history_id,
        transcription_ms,
        &outcome,
    );
    let has_explicit_target = output_file.is_some() || clipboard || paste;

    if let Some(ref mut emitter) = emitter {
        if has_explicit_target {
            output::write_text(
                &result.text,
                output_file,
                clipboard,
                paste,
                &config_data.output.paste,
                "Output text",
            )?;
        }
        emitter.emit_final(result)?;
        return outcome.into_result();
    }

    output::write_text(
        &result.text,
        output_file,
        clipboard,
        paste,
        &config_data.output.paste,
        "Output text",
    )?;
    outcome.into_result()
}

async fn prepare_and_transcribe_temp_audio(
    config: &transcription::TranscriptionConfig,
    file: PathBuf,
    from_stdin: bool,
    input_format: Option<AudioInputFormat>,
    sample_rate: Option<u32>,
) -> Result<(String, u64), anyhow::Error> {
    #[cfg(unix)]
    let ending = crate::process::group::EndSignals::register()?;

    let work = async {
        let prepared_audio = prepare_temp_audio_input(
            file,
            from_stdin,
            input_format,
            sample_rate,
            config.provider.is_local(),
        )
        .await?;

        tracing::debug!("Starting transcription...");
        let transcription_started = std::time::Instant::now();
        let text = transcription::transcribe(config, prepared_audio.path())
            .await
            .map_err(|e| {
                tracing::error!("Transcription failed: {e}");
                anyhow::Error::new(crate::error::ProviderError(e))
            })?;
        let transcription_ms = output::elapsed_ms(transcription_started);

        // Delete the temporary stdin/PCM file immediately once transcription finishes.
        drop(prepared_audio);
        Ok::<_, anyhow::Error>((text, transcription_ms))
    };

    #[cfg(unix)]
    {
        let outcome = tokio::select! {
            result = work => Ok(result),
            signal = ending.recv() => Err(signal),
        };
        match outcome {
            Ok(result) => result,
            Err(signal) => {
                // `work` has already been dropped here, stopping any child process
                // group and dropping any live `TrackedTempPath`s; also run cleanup
                // explicitly to cover any in-flight `spawn_blocking` reader.
                drop(ending);
                crate::process::group::terminate_by_signal(signal, cleanup_active_temp_audio)
            }
        }
    }

    #[cfg(not(unix))]
    work.await
}

async fn prepare_temp_audio_input(
    file: PathBuf,
    from_stdin: bool,
    input_format: Option<AudioInputFormat>,
    sample_rate: Option<u32>,
    is_local_provider: bool,
) -> Result<TrackedTempPath, anyhow::Error> {
    let temp_path = match (from_stdin, input_format) {
        (true, None) => {
            tracing::info!("Transcribing audio from stdin");
            let temp_path = tokio::task::spawn_blocking(move || {
                let runtime_dir = crate::app_dirs::runtime_dir();
                crate::app_dirs::private_dir(&runtime_dir)?;
                write_encoded_stream_to_temp(std::io::stdin().lock(), &runtime_dir)
            })
            .await
            .map_err(|e| anyhow::anyhow!("Failed to read audio from stdin: {e}"))??;
            tracing::debug!("Wrote stdin audio to {}", temp_path.path().display());
            temp_path
        }
        (from_stdin, Some(AudioInputFormat::S16le)) => {
            let rate = sample_rate.unwrap_or(DEFAULT_PCM_SAMPLE_RATE);
            if from_stdin {
                tracing::info!("Transcribing raw s16le PCM audio from stdin ({rate} Hz, mono)");
            } else {
                tracing::info!(
                    "Transcribing raw s16le PCM file ({rate} Hz, mono): {}",
                    file.display()
                );
            }
            let temp_path = tokio::task::spawn_blocking(move || {
                let runtime_dir = crate::app_dirs::runtime_dir();
                crate::app_dirs::private_dir(&runtime_dir)?;
                if from_stdin {
                    write_s16le_stream_to_temp_wav(
                        std::io::stdin().lock(),
                        &runtime_dir,
                        rate,
                        "stdin",
                    )
                } else {
                    let source = std::fs::File::open(&file).map_err(|e| {
                        anyhow::anyhow!("Failed to open audio file {}: {e}", file.display())
                    })?;
                    write_s16le_stream_to_temp_wav(
                        BufReader::new(source),
                        &runtime_dir,
                        rate,
                        "file",
                    )
                }
            })
            .await
            .map_err(|e| anyhow::anyhow!("Failed to read raw s16le audio: {e}"))??;
            tracing::debug!("Wrote temporary WAV to {}", temp_path.path().display());
            temp_path
        }
        (false, None) => {
            // An existing file in a format local models cannot read directly:
            // convert it straight into a temporary 16 kHz mono WAV.
            tracing::info!(
                "Converting {} to 16 kHz mono WAV for local transcription",
                file.display()
            );
            let runtime_dir = crate::app_dirs::runtime_dir();
            crate::app_dirs::private_dir(&runtime_dir)?;
            return convert_to_local_wav(&file, &runtime_dir).await;
        }
    };

    // Local models require a complete 16 kHz mono 16-bit PCM WAV. If the stdin/PCM
    // input is already in that format (e.g. default 16 kHz s16le or a complete
    // 16 kHz mono WAV), use it directly without invoking ffmpeg; otherwise
    // transcode/resample via ffmpeg.
    if is_local_provider && !is_ready_local_wav(temp_path.path()) {
        let runtime_dir = crate::app_dirs::runtime_dir();
        crate::app_dirs::private_dir(&runtime_dir)?;
        let converted = convert_to_local_wav(temp_path.path(), &runtime_dir).await?;
        drop(temp_path);
        return Ok(converted);
    }

    Ok(temp_path)
}

/// Checks that `path` is a valid, non-empty, complete 16 kHz mono 16-bit PCM WAV
/// file whose declared `data` chunk length is actually present on disk.
///
/// Streaming/non-seekable WAV writers often emit placeholder `data` sizes (e.g.
/// `0x7FFFF000` or `0`), which pass header-only checks but fail or produce empty
/// reads in `hound`; returning `false` routes those through `ffmpeg`.
fn is_ready_local_wav(path: &Path) -> bool {
    if crate::transcription::api::local::validate_local_audio_format(path).is_err() {
        return false;
    }
    let Ok(reader) = hound::WavReader::open(path) else {
        return false;
    };
    let data_bytes = u64::from(reader.len()) * 2;
    if data_bytes == 0 {
        return false;
    }
    let Ok(file_len) = std::fs::metadata(path).map(|meta| meta.len()) else {
        return false;
    };
    let mut inner = reader.into_inner();
    let Ok(data_offset) = inner.stream_position() else {
        return false;
    };
    file_len.saturating_sub(data_offset) >= data_bytes
}

async fn convert_to_local_wav(
    input_path: &Path,
    runtime_dir: &Path,
) -> Result<TrackedTempPath, anyhow::Error> {
    let ffmpeg_path = crate::recording::find_ffmpeg().map_err(|err| {
        anyhow::anyhow!(
            "ffmpeg is required to convert this audio to 16 kHz mono WAV for local transcription: {err}"
        )
    })?;

    let output_temp = TrackedTempPath::new(
        tempfile::Builder::new()
            .prefix("ostt-stdin-local-")
            .suffix(".wav")
            .tempfile_in(runtime_dir)
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to create temporary WAV file in {}: {e}",
                    runtime_dir.display()
                )
            })?
            .into_temp_path(),
    );
    let output_path = output_temp.path();

    #[cfg(unix)]
    let ending = crate::process::group::EndSignals::register()?;

    let mut command = tokio::process::Command::new(&ffmpeg_path);
    command
        .args(["-nostdin", "-v", "error", "-y", "-i"])
        .arg(input_path)
        .args(["-vn", "-acodec", "pcm_s16le", "-ac", "1", "-ar", "16000"])
        .arg(output_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let child = command
        .spawn()
        .map_err(|e| anyhow::anyhow!("Failed to run ffmpeg: {e}"))?;
    #[cfg(unix)]
    let mut group = crate::process::group::ChildGroup::of(&child);

    #[cfg(unix)]
    let output = tokio::select! {
        result = child.wait_with_output() => result.map_err(|e| anyhow::anyhow!("Failed to wait for ffmpeg: {e}"))?,
        signal = ending.recv() => crate::process::group::end_by(signal, &mut group, || {
            // Never remove `input_path` here: it may be the user's own audio file.
            // Temporary inputs are tracked and removed by `cleanup_active_temp_audio`.
            let _ = std::fs::remove_file(output_path);
            cleanup_active_temp_audio();
        }),
    };
    #[cfg(not(unix))]
    let output = child
        .wait_with_output()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to wait for ffmpeg: {e}"))?;
    #[cfg(unix)]
    group.exited();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.is_empty() {
            anyhow::bail!("ffmpeg failed to convert audio for local transcription.");
        }
        anyhow::bail!("ffmpeg failed to convert audio for local transcription: {stderr}");
    }

    Ok(output_temp)
}

fn read_chunk<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
    source_label: &str,
) -> Result<usize, anyhow::Error> {
    loop {
        match reader.read(buf) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "Failed to read audio from {source_label}: {e}"
                ))
            }
        }
    }
}

/// Sniffs common audio container magic bytes so the temporary file gets a matching
/// extension for providers that infer MIME type or format from the filename.
fn sniff_audio_extension(header: &[u8]) -> &'static str {
    if header.len() >= 12 && &header[0..4] == b"RIFF" && &header[8..12] == b"WAVE" {
        ".wav"
    } else if header.starts_with(b"OggS") {
        ".ogg"
    } else if header.starts_with(b"fLaC") {
        ".flac"
    } else if header.starts_with(b"ID3") {
        ".mp3"
    } else if header.len() >= 12 && &header[4..8] == b"ftyp" {
        match &header[8..12] {
            b"M4A " | b"M4B " | b"M4P " => ".m4a",
            b"isom" | b"iso2" | b"iso3" | b"iso4" | b"iso5" | b"iso6" | b"mp41" | b"mp42"
            | b"avc1" | b"dash" | b"M4V " | b"qt  " => ".mp4",
            _ => ".audio",
        }
    } else if header.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        if header.windows(4).any(|window| window == b"webm") {
            ".webm"
        } else {
            ".audio"
        }
    } else if header.len() >= 4
        && header[0] == 0xFF
        && (header[1] & 0xF6) == 0xF0
        && ((header[2] >> 2) & 0x0F) != 0x0F
    {
        // ADTS AAC frame header: 12-bit 0xFFF syncword, layer 00, valid sample rate index.
        ".aac"
    } else if header.len() >= 4
        && header[0] == 0xFF
        && (header[1] & 0xE0) == 0xE0
        && (header[1] & 0x18) != 0x08
        && (header[1] & 0x06) != 0x00
        && (header[2] & 0xF0) != 0xF0
        && (header[2] & 0x0C) != 0x0C
    {
        // Raw MPEG audio frame header (Layer I/II/III, non-reserved version/bitrate/rate).
        ".mp3"
    } else {
        ".audio"
    }
}

fn write_encoded_stream_to_temp<R: Read>(
    mut reader: R,
    runtime_dir: &Path,
) -> Result<TrackedTempPath, anyhow::Error> {
    let mut header = [0u8; 64];
    let mut header_len = 0usize;
    let mut saw_eof = false;
    while header_len < header.len() {
        let n = read_chunk(&mut reader, &mut header[header_len..], "stdin")?;
        if n == 0 {
            saw_eof = true;
            break;
        }
        header_len += n;
    }

    if header_len == 0 {
        anyhow::bail!("No audio data received from stdin.");
    }

    let suffix = sniff_audio_extension(&header[..header_len]);
    let temp_file = tempfile::Builder::new()
        .prefix("ostt-stdin-")
        .suffix(suffix)
        .tempfile_in(runtime_dir)
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to create temporary audio file in {}: {e}",
                runtime_dir.display()
            )
        })?;
    let (mut file, temp_path) = temp_file.into_parts();
    let tracked = TrackedTempPath::new(temp_path);

    file.write_all(&header[..header_len])
        .map_err(|e| anyhow::anyhow!("Failed to write temporary audio file: {e}"))?;
    if !saw_eof {
        std::io::copy(&mut reader, &mut file).map_err(|e| {
            anyhow::anyhow!("Failed to write audio from stdin to temporary file: {e}")
        })?;
    }
    file.flush()
        .map_err(|e| anyhow::anyhow!("Failed to flush temporary audio file: {e}"))?;

    Ok(tracked)
}

fn write_s16le_stream_to_temp_wav<R: Read>(
    reader: R,
    runtime_dir: &Path,
    sample_rate: u32,
    source_label: &str,
) -> Result<TrackedTempPath, anyhow::Error> {
    write_s16le_stream_to_temp_wav_with_limit(
        reader,
        runtime_dir,
        sample_rate,
        source_label,
        MAX_WAV_PCM_BYTES,
    )
}

fn write_s16le_stream_to_temp_wav_with_limit<R: Read>(
    mut reader: R,
    runtime_dir: &Path,
    sample_rate: u32,
    source_label: &str,
    max_bytes: u64,
) -> Result<TrackedTempPath, anyhow::Error> {
    let mut buf = [0u8; 16 * 1024];
    let first_read = read_chunk(&mut reader, &mut buf, source_label)?;
    if first_read == 0 {
        anyhow::bail!("No audio data received from {source_label}.");
    }

    let temp_file = tempfile::Builder::new()
        .prefix("ostt-stdin-")
        .suffix(".wav")
        .tempfile_in(runtime_dir)
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to create temporary WAV file in {}: {e}",
                runtime_dir.display()
            )
        })?;
    let (file, temp_path) = temp_file.into_parts();
    let tracked = TrackedTempPath::new(temp_path);

    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::new(BufWriter::new(file), spec)
        .map_err(|e| anyhow::anyhow!("Failed to initialize temporary WAV writer: {e}"))?;

    let mut pending_byte: Option<u8> = None;
    let mut total_bytes: u64 = 0;
    let mut n = first_read;

    loop {
        total_bytes = total_bytes.saturating_add(n as u64);
        if total_bytes > max_bytes {
            anyhow::bail!(
                "Raw s16le PCM input from {source_label} exceeds the maximum WAV size ({max_bytes} bytes)."
            );
        }

        let mut slice = &buf[..n];

        if let Some(prev) = pending_byte.take() {
            let sample = i16::from_le_bytes([prev, slice[0]]);
            writer
                .write_sample(sample)
                .map_err(|e| anyhow::anyhow!("Failed to write PCM sample to temporary WAV: {e}"))?;
            slice = &slice[1..];
        }

        let (pairs, remainder) = slice.as_chunks::<2>();
        for pair in pairs {
            let sample = i16::from_le_bytes(*pair);
            writer
                .write_sample(sample)
                .map_err(|e| anyhow::anyhow!("Failed to write PCM sample to temporary WAV: {e}"))?;
        }
        if let [last] = remainder {
            pending_byte = Some(*last);
        }

        n = read_chunk(&mut reader, &mut buf, source_label)?;
        if n == 0 {
            break;
        }
    }

    if pending_byte.is_some() {
        anyhow::bail!(
            "Raw s16le PCM input from {source_label} has an odd byte count ({total_bytes}); expected 2 bytes per 16-bit sample."
        );
    }

    writer
        .finalize()
        .map_err(|e| anyhow::anyhow!("Failed to finalize temporary WAV file: {e}"))?;

    Ok(tracked)
}

pub struct TranscribeOptions<'a> {
    pub file: PathBuf,
    pub input_format: Option<AudioInputFormat>,
    pub sample_rate: Option<u32>,
    pub stream: bool,
    pub clipboard: bool,
    pub paste: bool,
    pub output_file: Option<String>,
    pub process: Option<String>,
    pub attachment: Option<&'a Path>,
    pub model_override: Option<config::SelectedModel>,
    pub param_overrides: &'a [String],
    pub format: TranscribeFormat,
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ChunkedReader<'a> {
        data: &'a [u8],
        pos: usize,
        chunk_size: usize,
        reads_after_eof: usize,
    }

    impl<'a> ChunkedReader<'a> {
        fn new(data: &'a [u8], chunk_size: usize) -> Self {
            Self {
                data,
                pos: 0,
                chunk_size,
                reads_after_eof: 0,
            }
        }
    }

    impl Read for ChunkedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.data.len() {
                self.reads_after_eof += 1;
                return Ok(0);
            }
            let remaining = self.data.len() - self.pos;
            let to_copy = remaining.min(self.chunk_size).min(buf.len());
            buf[..to_copy].copy_from_slice(&self.data[self.pos..self.pos + to_copy]);
            self.pos += to_copy;
            Ok(to_copy)
        }
    }

    struct FailingReader<'a> {
        prefix: &'a [u8],
        sent_prefix: bool,
    }

    impl Read for FailingReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if !self.sent_prefix {
                self.sent_prefix = true;
                let n = self.prefix.len().min(buf.len());
                buf[..n].copy_from_slice(&self.prefix[..n]);
                return Ok(n);
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "simulated mid-stream read error",
            ))
        }
    }

    #[test]
    fn sniff_audio_extension_recognizes_common_containers_and_rejects_false_positives() {
        assert_eq!(
            sniff_audio_extension(b"RIFF\x24\x00\x00\x00WAVEfmt "),
            ".wav"
        );
        assert_eq!(sniff_audio_extension(b"RIFF\x24\x00\x00\x00WEBP"), ".audio");
        assert_eq!(sniff_audio_extension(b"OggS\x00\x02"), ".ogg");
        assert_eq!(sniff_audio_extension(b"fLaC\x00\x00"), ".flac");
        assert_eq!(sniff_audio_extension(b"ID3\x04\x00"), ".mp3");
        assert_eq!(sniff_audio_extension(&[0xFF, 0xFB, 0x90, 0x64]), ".mp3");
        assert_eq!(sniff_audio_extension(&[0xFF, 0xF1, 0x50, 0x80]), ".aac");
        assert_eq!(sniff_audio_extension(b"\x00\x00\x00\x18ftypM4A "), ".m4a");
        assert_eq!(sniff_audio_extension(b"\x00\x00\x00\x18ftypisom"), ".mp4");
        assert_eq!(sniff_audio_extension(b"\x00\x00\x00\x1cftypiso5"), ".mp4");
        assert_eq!(sniff_audio_extension(b"\x00\x00\x00\x1cftypiso6"), ".mp4");
        assert_eq!(sniff_audio_extension(b"\x00\x00\x00\x18ftypheic"), ".audio");
        let webm_header = b"\x1A\x45\xDF\xA3\x9F\x42\x86\x81\x01\x42\x82\x84webm";
        assert_eq!(sniff_audio_extension(webm_header), ".webm");
        let mkv_header = b"\x1A\x45\xDF\xA3\x9F\x42\x86\x81\x01\x42\x82\x88matroska";
        assert_eq!(sniff_audio_extension(mkv_header), ".audio");
        // MPEG-2.5 reserved layer 00 and 2-byte/invalid sync bytes must not misclassify.
        assert_eq!(sniff_audio_extension(&[0xFF, 0xE0, 0x50, 0x80]), ".audio");
        assert_eq!(sniff_audio_extension(&[0xFF, 0xFF]), ".audio");
        assert_eq!(sniff_audio_extension(&[0xFF, 0xFF, 0xFF, 0xFF]), ".audio");
        assert_eq!(sniff_audio_extension(b"FORM\x00\x00\x00\x00AIFF"), ".audio");
        assert_eq!(sniff_audio_extension(b"x"), ".audio");
    }

    #[test]
    fn is_ready_local_wav_rejects_streaming_placeholder_and_empty_wavs() {
        let dir = tempfile::tempdir().unwrap();

        // Valid 16 kHz mono 16-bit WAV with actual samples -> ready.
        let valid = write_s16le_stream_to_temp_wav(
            &[0x01, 0x00, 0x02, 0x00][..],
            dir.path(),
            DEFAULT_PCM_SAMPLE_RATE,
            "stdin",
        )
        .unwrap();
        assert!(is_ready_local_wav(valid.path()));

        // Streaming WAV with even placeholder data_len (0x7FFFF000) larger than file -> not ready.
        let mut streaming_bytes = std::fs::read(valid.path()).unwrap();
        streaming_bytes[40..44].copy_from_slice(&0x7FFF_F000u32.to_le_bytes());
        let streaming_path = dir.path().join("streaming.wav");
        std::fs::write(&streaming_path, &streaming_bytes).unwrap();
        assert!(!is_ready_local_wav(&streaming_path));

        // Header-only WAV with data_len == 0 -> not ready.
        let mut empty_data_bytes = std::fs::read(valid.path()).unwrap();
        empty_data_bytes.truncate(44);
        empty_data_bytes[4..8].copy_from_slice(&36u32.to_le_bytes());
        empty_data_bytes[40..44].copy_from_slice(&0u32.to_le_bytes());
        let empty_data_path = dir.path().join("empty-data.wav");
        std::fs::write(&empty_data_path, &empty_data_bytes).unwrap();
        assert!(!is_ready_local_wav(&empty_data_path));
    }

    #[test]
    fn write_encoded_stream_to_temp_handles_short_reads_eof_and_midstream_errors() {
        let dir = tempfile::tempdir().unwrap();
        let payload = b"RIFF\x24\x00\x00\x00WAVEfmt payload-bytes";

        let saved_path = {
            let temp =
                write_encoded_stream_to_temp(ChunkedReader::new(payload, 3), dir.path()).unwrap();
            let path = temp.path().to_path_buf();
            assert_eq!(path.extension().and_then(|e| e.to_str()), Some("wav"));
            assert_eq!(std::fs::read(&path).unwrap(), payload);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }
            path
        };
        assert!(
            !saved_path.exists(),
            "temp audio file must be deleted when TempPath drops"
        );

        // Short (< 64 byte) stream must not issue an extra read after observing EOF.
        let mut short_reader = ChunkedReader::new(b"OggS\x00\x02tiny", 10);
        let temp = write_encoded_stream_to_temp(&mut short_reader, dir.path()).unwrap();
        assert_eq!(
            temp.path().extension().and_then(|e| e.to_str()),
            Some("ogg")
        );
        assert_eq!(std::fs::read(temp.path()).unwrap(), b"OggS\x00\x02tiny");
        assert_eq!(short_reader.reads_after_eof, 1);
        drop(temp);

        // Mid-stream read failure must clean up any created temp file.
        let big_prefix = [b'x'; 64];
        let err = write_encoded_stream_to_temp(
            FailingReader {
                prefix: &big_prefix,
                sent_prefix: false,
            },
            dir.path(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("simulated mid-stream"), "{err}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn write_encoded_stream_to_temp_rejects_empty_stream_without_creating_files() {
        let dir = tempfile::tempdir().unwrap();
        let err = write_encoded_stream_to_temp(&[][..], dir.path()).unwrap_err();
        assert!(err.to_string().contains("No audio data"), "{err}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn write_s16le_stream_to_temp_wav_wraps_pcm_and_satisfies_local_audio_validator() {
        let dir = tempfile::tempdir().unwrap();
        let expected_samples: Vec<i16> = vec![0, 1234, -5678, i16::MAX, i16::MIN, 42, -1];
        let mut raw_pcm = Vec::with_capacity(expected_samples.len() * 2);
        for sample in &expected_samples {
            raw_pcm.extend_from_slice(&sample.to_le_bytes());
        }

        // Default 16 kHz mono WAV works across 1-byte reads and passes local model validation.
        let temp_16k = write_s16le_stream_to_temp_wav(
            ChunkedReader::new(&raw_pcm, 1),
            dir.path(),
            DEFAULT_PCM_SAMPLE_RATE,
            "stdin",
        )
        .unwrap();
        assert!(is_ready_local_wav(temp_16k.path()));
        let loaded = crate::transcription::api::local::load_audio_for_whisper(temp_16k.path())
            .expect("local loader must decode temp WAV");
        assert_eq!(loaded.len(), expected_samples.len());
        drop(temp_16k);

        // Custom sample rate (48 kHz) across odd chunk boundaries preserves exact samples.
        let saved_path = {
            let temp = write_s16le_stream_to_temp_wav(
                ChunkedReader::new(&raw_pcm, 3),
                dir.path(),
                48_000,
                "stdin",
            )
            .unwrap();
            let path = temp.path().to_path_buf();
            assert_eq!(path.extension().and_then(|e| e.to_str()), Some("wav"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }

            let mut reader = hound::WavReader::open(&path).unwrap();
            let spec = reader.spec();
            assert_eq!(spec.channels, 1);
            assert_eq!(spec.sample_rate, 48_000);
            assert_eq!(spec.bits_per_sample, 16);
            assert_eq!(spec.sample_format, hound::SampleFormat::Int);
            let actual: Vec<i16> = reader.samples::<i16>().map(Result::unwrap).collect();
            assert_eq!(actual, expected_samples);
            path
        };

        assert!(
            !saved_path.exists(),
            "temp WAV file must be deleted when TempPath drops"
        );
    }

    #[test]
    fn write_s16le_stream_to_temp_wav_rejects_empty_odd_oversized_and_failing_streams() {
        let dir = tempfile::tempdir().unwrap();

        let empty_err =
            write_s16le_stream_to_temp_wav(&[][..], dir.path(), 16_000, "stdin").unwrap_err();
        assert!(
            empty_err.to_string().contains("No audio data"),
            "{empty_err}"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        for odd_bytes in [&[0x01u8][..], &[0x01, 0x02, 0x03, 0x04, 0x05][..]] {
            let odd_err = write_s16le_stream_to_temp_wav(
                ChunkedReader::new(odd_bytes, 2),
                dir.path(),
                16_000,
                "stdin",
            )
            .unwrap_err();
            assert!(odd_err.to_string().contains("odd byte count"), "{odd_err}");
            assert_eq!(
                std::fs::read_dir(dir.path()).unwrap().count(),
                0,
                "failed s16le write must clean up temp file"
            );
        }

        // Oversized stream beyond WAV limit fails cleanly and removes temp file.
        let oversized_err = write_s16le_stream_to_temp_wav_with_limit(
            ChunkedReader::new(&[0u8; 16], 4),
            dir.path(),
            16_000,
            "stdin",
            8,
        )
        .unwrap_err();
        assert!(
            oversized_err.to_string().contains("maximum WAV size"),
            "{oversized_err}"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        // Mid-stream I/O error fails cleanly and removes temp file.
        let io_err = write_s16le_stream_to_temp_wav(
            FailingReader {
                prefix: &[0x01, 0x02, 0x03, 0x04],
                sent_prefix: false,
            },
            dir.path(),
            16_000,
            "stdin",
        )
        .unwrap_err();
        assert!(
            io_err.to_string().contains("simulated mid-stream"),
            "{io_err}"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn convert_to_local_wav_resamples_48khz_wav_for_local_models_when_ffmpeg_exists() {
        if crate::recording::find_ffmpeg().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let samples = vec![0i16; 4800]; // 100 ms of 48 kHz mono audio
        let mut raw_pcm = Vec::with_capacity(samples.len() * 2);
        for s in samples {
            raw_pcm.extend_from_slice(&s.to_le_bytes());
        }
        let input_wav =
            write_s16le_stream_to_temp_wav(&raw_pcm[..], dir.path(), 48_000, "stdin").unwrap();
        assert!(!is_ready_local_wav(input_wav.path()));

        let converted_path = {
            let converted = convert_to_local_wav(input_wav.path(), dir.path())
                .await
                .expect("ffmpeg converts 48 kHz WAV to 16 kHz mono WAV");
            assert!(is_ready_local_wav(converted.path()));
            converted.path().to_path_buf()
        };
        assert!(
            !converted_path.exists(),
            "converted temp WAV must be deleted on drop"
        );
    }

    #[tokio::test]
    async fn local_model_file_in_another_format_is_converted_and_source_is_kept() {
        if crate::recording::find_ffmpeg().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip-48k.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&source, spec).unwrap();
        for _ in 0..4800 {
            writer.write_sample(0i16).unwrap();
        }
        writer.finalize().unwrap();
        assert!(!is_ready_local_wav(&source));

        let converted_path = {
            let converted = prepare_temp_audio_input(source.clone(), false, None, None, true)
                .await
                .expect("ffmpeg converts the file to 16 kHz mono WAV");
            assert!(is_ready_local_wav(converted.path()));
            assert_ne!(converted.path(), source.as_path());
            converted.path().to_path_buf()
        };
        assert!(
            !converted_path.exists(),
            "converted temp WAV must be deleted on drop"
        );
        assert!(
            source.exists(),
            "the user's source file must never be removed"
        );
    }

    #[test]
    fn jsonl_stream_emitter_deduplicates_partials_and_emits_workstream_a_final_shape() {
        let mut buf = Vec::new();
        let mut emitter = JsonlStreamEmitter::new(&mut buf);

        // Empty initial snapshot is suppressed.
        emitter.emit_partial(String::new(), String::new()).unwrap();
        emitter.emit_partial("Hej".into(), " då".into()).unwrap();
        // Identical snapshot is suppressed.
        emitter.emit_partial("Hej".into(), " då".into()).unwrap();
        // Mid-stream retraction back to empty is emitted (and updates dedup state).
        emitter.emit_partial(String::new(), String::new()).unwrap();
        emitter
            .emit_partial("Hej då".into(), String::new())
            .unwrap();

        let model = config::SelectedModel {
            provider_id: "parakeet".to_string(),
            model_id: "nemotron-3.5-asr-streaming-0.6b".to_string(),
        };
        let outcome = crate::process::ProcessOutcome::NotRun;
        let final_result =
            output::TranscriptionResult::new(&model, "Hej då.".into(), Some(413), 850, &outcome);
        emitter.emit_final(final_result).unwrap();

        let lines: Vec<serde_json::Value> = String::from_utf8(buf)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[0],
            serde_json::json!({"event": "partial", "committed": "Hej", "tentative": " då"})
        );
        assert_eq!(
            lines[1],
            serde_json::json!({"event": "partial", "committed": "", "tentative": ""})
        );
        assert_eq!(
            lines[2],
            serde_json::json!({"event": "partial", "committed": "Hej då", "tentative": ""})
        );
        assert_eq!(lines[3]["event"], "final");
        assert_eq!(lines[3]["text"], "Hej då.");
        assert_eq!(lines[3]["raw_text"], "Hej då.");
        assert_eq!(
            lines[3]["model"],
            "parakeet/nemotron-3.5-asr-streaming-0.6b"
        );
        assert_eq!(lines[3]["provider"], "parakeet");
        assert_eq!(lines[3]["model_id"], "nemotron-3.5-asr-streaming-0.6b");
        assert_eq!(lines[3]["history_id"], 413);
        assert!(lines[3]["process"].is_null());
        assert_eq!(lines[3]["timing"]["transcription_ms"], 850);
        assert!(lines[3]["timing"]["process_ms"].is_null());
    }

    #[test]
    fn read_s16le_stream_splits_across_odd_chunk_boundaries_and_rejects_empty_or_odd_eof() {
        use crate::transcription::api::local::PcmStreamItem;

        // 3-byte chunks over 6 bytes -> reassembles into even-length frames + Eof.
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        read_s16le_stream(ChunkedReader::new(&[1, 2, 3, 4, 5, 6], 3), tx);
        let mut collected = Vec::new();
        let mut saw_eof = false;
        while let Ok(item) = rx.try_recv() {
            match item {
                PcmStreamItem::Bytes(bytes) => {
                    assert_eq!(bytes.len() % 2, 0);
                    collected.extend_from_slice(&bytes);
                }
                PcmStreamItem::Eof => saw_eof = true,
                PcmStreamItem::Error(err) => panic!("unexpected error: {err}"),
            }
        }
        assert!(saw_eof);
        assert_eq!(collected, [1, 2, 3, 4, 5, 6]);

        // Empty stream emits an Error.
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        read_s16le_stream(&[][..], tx);
        match rx.try_recv().unwrap() {
            PcmStreamItem::Error(err) => assert!(err.to_string().contains("No audio data")),
            _ => panic!("expected empty stream error"),
        }

        // Odd byte count emits an Error at EOF.
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        read_s16le_stream(ChunkedReader::new(&[1, 2, 3], 2), tx);
        let mut got_odd_error = false;
        while let Ok(item) = rx.try_recv() {
            if let PcmStreamItem::Error(err) = item {
                assert!(err.to_string().contains("odd byte count"), "{err}");
                got_odd_error = true;
            }
        }
        assert!(got_odd_error);
    }
}
