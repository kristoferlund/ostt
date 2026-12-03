use std::path::Path;

use super::TranscriptionConfig;
use crate::config::ModelOptionValue;
use crate::transcription::engine::{LocalTranscriptionConfig, PartialTranscript, StreamInput};
use crate::transcription::{
    daemon::{pcm_s16le_bytes_to_f32, DaemonStreamEvent},
    daemon_client::{
        probe_daemon, request_transcription, start_daemon_stream, DaemonStreamReader,
        DaemonStreamStartError, DaemonStreamWriter, DaemonTranscriptionError,
    },
    local_models::resolve_installed_model_path,
    model::{ModelOptionKind, ModelOptionSchema, ModelOptionSpec},
};
use indexmap::IndexMap;

/// Params older versions accepted that no longer have any effect. Configs that
/// still set them keep loading; they are ignored rather than rejected.
pub(super) const RETIRED_OPTIONS: &[&str] = &["entropy_thold", "no_timestamps"];

const OPTIONS: &[ModelOptionSpec] = &[
    ModelOptionSpec {
        name: "language",
        kind: ModelOptionKind::String,
    },
    ModelOptionSpec {
        name: "no_context",
        kind: ModelOptionKind::Bool,
    },
    ModelOptionSpec {
        name: "no_speech_thold",
        kind: ModelOptionKind::Number,
    },
    ModelOptionSpec {
        name: "temperature",
        kind: ModelOptionKind::Number,
    },
    ModelOptionSpec {
        name: "prompt",
        kind: ModelOptionKind::String,
    },
];

const PARAKEET_OPTIONS: &[ModelOptionSpec] = &[ModelOptionSpec {
    name: "language",
    kind: ModelOptionKind::String,
}];

pub(super) fn option_schema(model_id: &str) -> Option<ModelOptionSchema> {
    (!model_id.is_empty()).then(|| ModelOptionSchema::new(OPTIONS))
}

pub(super) fn parakeet_option_schema(model_id: &str) -> Option<ModelOptionSchema> {
    (!model_id.is_empty()).then(|| ModelOptionSchema::new(PARAKEET_OPTIONS))
}

pub(super) fn validate_options(
    full_model_id: &str,
    options: &IndexMap<String, ModelOptionValue>,
) -> anyhow::Result<()> {
    super::validate_number_range(full_model_id, options, "no_speech_thold", 0.0..=1.0)?;
    super::validate_number_range(full_model_id, options, "temperature", 0.0..=1.0)?;

    Ok(())
}

pub(super) async fn transcribe(
    config: &TranscriptionConfig,
    audio_path: &Path,
) -> anyhow::Result<String> {
    let mut local_config = LocalTranscriptionConfig::default();
    apply_params(config, &mut local_config);

    if let Some(text) =
        try_daemon_transcription(&config.model_id, audio_path, &local_config).await?
    {
        return Ok(text);
    }

    tracing::info!(
        "local transcription mode: in-process (daemon unavailable or not usable for model '{}')",
        config.model_id
    );
    let model_path = resolve_installed_model_path(&config.model_id)?;
    let audio_path = audio_path.to_path_buf();

    let text = tokio::task::spawn_blocking(move || {
        validate_local_audio_format(&audio_path)?;
        let audio_samples = load_audio_for_whisper(&audio_path)?;
        let model = crate::transcription::engine::load_model(&model_path)?;
        tracing::info!(
            "local transcription: backend active: {}",
            crate::transcription::engine::backend_details(&model)
        );
        crate::transcription::engine::transcribe(&model, &audio_samples, &local_config)
    })
    .await
    .map_err(|err| anyhow::anyhow!("Local transcription runtime task failed: {err}"))??;

    Ok(text)
}

/// Items produced by the blocking stdin PCM reader and fed into [`LocalStreamSession::run`].
pub(crate) enum PcmStreamItem {
    /// Even-length slice of 16 kHz mono signed 16-bit little-endian PCM bytes.
    Bytes(Vec<u8>),
    /// Clean EOF after at least one complete sample.
    Eof,
    /// Input stream error (empty stdin, odd byte count, or I/O error).
    Error(anyhow::Error),
}

/// Categorizes errors returned by [`LocalStreamSession::run`] so the CLI can
/// distinguish input/stdout errors from provider/engine failures.
#[derive(Debug)]
pub(crate) enum StreamRunError {
    Input(anyhow::Error),
    Output(anyhow::Error),
    StreamingNotSupported(String),
    Provider(anyhow::Error),
}

pub(crate) enum InProcessStreamEvent {
    Partial(PartialTranscript),
    Final(String),
    Error(anyhow::Error),
}

/// An initialized streaming session backed either by the running local daemon
/// (< 1 ms startup) or an in-process `transcribe-cpp` model fallback.
pub(crate) enum LocalStreamSession {
    Daemon {
        reader: DaemonStreamReader,
        writer: DaemonStreamWriter,
    },
    InProcess {
        chunk_tx: tokio::sync::mpsc::Sender<StreamInput>,
        event_rx: tokio::sync::mpsc::Receiver<InProcessStreamEvent>,
        worker: tokio::task::JoinHandle<()>,
    },
}

/// Opens a streaming session for `config` (daemon-first, falling back to
/// in-process if the daemon is unavailable, older, or holds a different model).
///
/// Validates streaming support before returning so non-streaming models fail
/// fast with [`crate::error::StreamingNotSupported`] before reading stdin.
pub(crate) async fn open_stream(
    config: &TranscriptionConfig,
) -> anyhow::Result<LocalStreamSession> {
    let mut local_config = LocalTranscriptionConfig::default();
    apply_params(config, &mut local_config);
    let full_model_id = format!("{}/{}", config.provider.id(), config.model_id);

    if let Some(info) = probe_daemon().await {
        if info.model_id == config.model_id {
            tracing::info!("local streaming mode: daemon (model '{}')", config.model_id);
            match start_daemon_stream(&config.model_id, &local_config).await {
                Ok(client) => {
                    let (reader, writer) = client.into_split();
                    return Ok(LocalStreamSession::Daemon { reader, writer });
                }
                Err(DaemonStreamStartError::StreamingNotSupported(msg)) => {
                    return Err(crate::error::StreamingNotSupported(msg).into());
                }
                Err(DaemonStreamStartError::Failed(err)) => {
                    return Err(anyhow::Error::new(crate::error::ProviderError(err)));
                }
                Err(DaemonStreamStartError::Unavailable(err)) => {
                    tracing::warn!(
                        "local daemon unavailable for streaming model '{}', falling back in-process: {err}",
                        config.model_id
                    );
                }
                Err(DaemonStreamStartError::ModelMismatch(msg)) => {
                    tracing::info!(
                        "local daemon switched models concurrently ({msg}), falling back in-process"
                    );
                }
            }
        } else {
            tracing::info!(
                "local streaming mode: in-process (daemon loaded model '{}', selected model '{}')",
                info.model_id,
                config.model_id
            );
        }
    } else {
        tracing::info!(
            "local streaming mode: in-process (daemon not running, selected model '{}')",
            config.model_id
        );
    }

    let model_path = resolve_installed_model_path(&config.model_id)?;
    let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel::<StreamInput>(32);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<InProcessStreamEvent>(64);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

    let worker = tokio::task::spawn_blocking(move || {
        let model = match crate::transcription::engine::load_model(&model_path) {
            Ok(model) => model,
            Err(err) => {
                let _ = event_tx.blocking_send(InProcessStreamEvent::Error(err.into()));
                return;
            }
        };
        tracing::info!(
            "local streaming: backend active: {}",
            crate::transcription::engine::backend_details(&model)
        );
        let mut ready_tx = Some(ready_tx);
        let result = crate::transcription::engine::run_stream(
            &model,
            &full_model_id,
            &local_config,
            &mut chunk_rx,
            || {
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(());
                }
            },
            |partial| {
                event_tx
                    .blocking_send(InProcessStreamEvent::Partial(partial))
                    .map_err(|_| anyhow::anyhow!("streaming consumer stopped"))
            },
        );
        match result {
            Ok(text) => {
                let _ = event_tx.blocking_send(InProcessStreamEvent::Final(text));
            }
            Err(err) => {
                let _ = event_tx.blocking_send(InProcessStreamEvent::Error(err));
            }
        }
    });

    if ready_rx.await.is_err() {
        let err = match event_rx.recv().await {
            Some(InProcessStreamEvent::Error(err)) => err,
            _ => anyhow::anyhow!("Failed to initialize local streaming session"),
        };
        let _ = worker.await;
        if matches!(
            crate::error::classify(&err),
            crate::error::ErrorKind::StreamingNotSupported
                | crate::error::ErrorKind::ModelNotDownloaded
                | crate::error::ErrorKind::ModelNotFound
        ) {
            return Err(err);
        }
        return Err(anyhow::Error::new(crate::error::ProviderError(err)));
    }

    Ok(LocalStreamSession::InProcess {
        chunk_tx,
        event_rx,
        worker,
    })
}

impl LocalStreamSession {
    /// Streams PCM items from `pcm_rx`, invokes `on_partial` for each
    /// incremental update, and returns the final full transcript.
    pub(crate) async fn run(
        self,
        mut pcm_rx: tokio::sync::mpsc::Receiver<PcmStreamItem>,
        mut on_partial: impl FnMut(PartialTranscript) -> anyhow::Result<()>,
    ) -> Result<String, StreamRunError> {
        match self {
            Self::Daemon {
                mut reader,
                mut writer,
            } => {
                let writer_task = tokio::spawn(async move {
                    while let Some(item) = pcm_rx.recv().await {
                        match item {
                            PcmStreamItem::Bytes(bytes) => {
                                if let Err(err) = writer.send_pcm_chunk(&bytes).await {
                                    return Err(StreamRunError::Provider(anyhow::anyhow!(
                                        "Failed to send audio chunk to daemon: {err}"
                                    )));
                                }
                            }
                            PcmStreamItem::Eof => {
                                writer.finish_audio().await.map_err(|err| {
                                    StreamRunError::Provider(anyhow::anyhow!(
                                        "Failed to finish audio stream to daemon: {err}"
                                    ))
                                })?;
                                return Ok(());
                            }
                            PcmStreamItem::Error(err) => {
                                return Err(StreamRunError::Input(err));
                            }
                        }
                    }
                    Err(StreamRunError::Input(anyhow::anyhow!(
                        "Audio input stream closed unexpectedly."
                    )))
                });

                let read_result: Result<String, StreamRunError> = loop {
                    match reader.next_event().await {
                        Ok(Some(DaemonStreamEvent::Partial {
                            committed,
                            tentative,
                        })) => {
                            if let Err(err) = on_partial(PartialTranscript {
                                committed,
                                tentative,
                            }) {
                                writer_task.abort();
                                let _ = writer_task.await;
                                return Err(StreamRunError::Output(err));
                            }
                        }
                        Ok(Some(DaemonStreamEvent::Final { text })) => break Ok(text),
                        Ok(Some(DaemonStreamEvent::Error { error_kind, error })) => {
                            if error_kind.as_deref() == Some("streaming_not_supported") {
                                break Err(StreamRunError::StreamingNotSupported(error));
                            }
                            break Err(StreamRunError::Provider(anyhow::anyhow!(error)));
                        }
                        Ok(None) => {
                            break Err(StreamRunError::Provider(anyhow::anyhow!(
                                "daemon closed streaming connection before sending final result"
                            )));
                        }
                        Err(err) => {
                            break Err(StreamRunError::Provider(anyhow::anyhow!(
                                "failed reading streaming event from daemon: {err}"
                            )));
                        }
                    }
                };

                // Give `writer_task` a brief window to finish and report any
                // input error (empty stdin / odd byte count), then abort so an
                // open stdin pipe can never hang teardown.
                let mut writer_task = writer_task;
                let writer_res = match tokio::time::timeout(
                    std::time::Duration::from_millis(200),
                    &mut writer_task,
                )
                .await
                {
                    Ok(res) => Some(res),
                    Err(_) => {
                        writer_task.abort();
                        let _ = writer_task.await;
                        None
                    }
                };

                match writer_res {
                    Some(Ok(Err(err @ StreamRunError::Input(_)))) => Err(err),
                    Some(Ok(Ok(()))) | None => read_result,
                    Some(Ok(Err(writer_err))) => match read_result {
                        Err(read_err) => Err(read_err),
                        Ok(_) => Err(writer_err),
                    },
                    Some(Err(join_err)) => Err(StreamRunError::Provider(anyhow::anyhow!(
                        "Audio writer task failed: {join_err}"
                    ))),
                }
            }
            Self::InProcess {
                chunk_tx,
                mut event_rx,
                worker,
            } => {
                let writer_task = tokio::spawn(async move {
                    while let Some(item) = pcm_rx.recv().await {
                        match item {
                            PcmStreamItem::Bytes(bytes) => {
                                let samples = pcm_s16le_bytes_to_f32(&bytes);
                                if chunk_tx.send(StreamInput::Audio(samples)).await.is_err() {
                                    return Ok(());
                                }
                            }
                            PcmStreamItem::Eof => {
                                let _ = chunk_tx.send(StreamInput::End).await;
                                return Ok(());
                            }
                            PcmStreamItem::Error(err) => {
                                drop(chunk_tx);
                                return Err(StreamRunError::Input(err));
                            }
                        }
                    }
                    drop(chunk_tx);
                    Err(StreamRunError::Input(anyhow::anyhow!(
                        "Audio input stream closed unexpectedly."
                    )))
                });

                let mut read_result: Option<Result<String, StreamRunError>> = None;
                while let Some(event) = event_rx.recv().await {
                    match event {
                        InProcessStreamEvent::Partial(partial) => {
                            if let Err(err) = on_partial(partial) {
                                writer_task.abort();
                                let _ = writer_task.await;
                                drop(event_rx);
                                let _ = worker.await;
                                return Err(StreamRunError::Output(err));
                            }
                        }
                        InProcessStreamEvent::Final(text) => {
                            read_result = Some(Ok(text));
                            break;
                        }
                        InProcessStreamEvent::Error(err) => {
                            if matches!(
                                crate::error::classify(&err),
                                crate::error::ErrorKind::StreamingNotSupported
                            ) {
                                read_result = Some(Err(StreamRunError::StreamingNotSupported(
                                    err.to_string(),
                                )));
                            } else {
                                read_result = Some(Err(StreamRunError::Provider(err)));
                            }
                            break;
                        }
                    }
                }

                drop(event_rx);
                let mut writer_task = writer_task;
                let writer_res = match tokio::time::timeout(
                    std::time::Duration::from_millis(200),
                    &mut writer_task,
                )
                .await
                {
                    Ok(res) => Some(res),
                    Err(_) => {
                        writer_task.abort();
                        let _ = writer_task.await;
                        None
                    }
                };
                let _ = worker.await;

                match writer_res {
                    Some(Ok(Err(err @ StreamRunError::Input(_)))) => Err(err),
                    Some(Ok(Ok(()))) | None => read_result.unwrap_or_else(|| {
                        Err(StreamRunError::Provider(anyhow::anyhow!(
                            "Local streaming session ended without a final result"
                        )))
                    }),
                    Some(Ok(Err(writer_err))) => match read_result {
                        Some(Err(read_err)) => Err(read_err),
                        _ => Err(writer_err),
                    },
                    Some(Err(join_err)) => Err(StreamRunError::Provider(anyhow::anyhow!(
                        "Audio writer task failed: {join_err}"
                    ))),
                }
            }
        }
    }
}

fn apply_params(config: &TranscriptionConfig, local_config: &mut LocalTranscriptionConfig) {
    if let Some(language) = config.option_string("language") {
        local_config.language = language.to_string();
    }
    if let Some(no_context) = config.option_bool("no_context") {
        local_config.no_context = no_context;
    }
    if let Some(temperature) = config.option_number("temperature") {
        local_config.temperature = temperature as f32;
    }
    if let Some(no_speech_thold) = config.option_number("no_speech_thold") {
        local_config.no_speech_thold = no_speech_thold as f32;
    }
    local_config.vocabulary = config.keywords.clone();
    if let Some(prompt) = config.option_string("prompt") {
        local_config.prompt = Some(prompt.to_string());
    }
}

async fn try_daemon_transcription(
    model_id: &str,
    audio_path: &Path,
    local_config: &LocalTranscriptionConfig,
) -> anyhow::Result<Option<String>> {
    let Some(info) = probe_daemon().await else {
        tracing::info!(
            "local transcription mode: in-process (daemon not running, selected model '{}')",
            model_id
        );
        return Ok(None);
    };
    if info.model_id != model_id {
        tracing::info!(
            "local transcription mode: in-process (daemon loaded model '{}', selected model '{}')",
            info.model_id,
            model_id
        );
        return Ok(None);
    }

    tracing::info!("local transcription mode: daemon (model '{model_id}')");
    match request_transcription(model_id, audio_path, local_config).await {
        Ok(text) => {
            tracing::info!("local daemon transcription completed for model '{model_id}'");
            Ok(Some(text))
        }
        Err(DaemonTranscriptionError::Unavailable(err)) => {
            tracing::warn!(
                "local daemon unreachable for model '{model_id}', falling back in-process: {err}"
            );
            Ok(None)
        }
        Err(DaemonTranscriptionError::ModelMismatch(msg)) => {
            tracing::info!(
                "local daemon switched models concurrently ({msg}), falling back in-process"
            );
            Ok(None)
        }
        Err(DaemonTranscriptionError::Failed(err)) => Err(err),
    }
}

pub(crate) fn filter_obvious_hallucination(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }

    let lower = trimmed.to_lowercase();
    let blocked = ["[blank_audio]", "[silence]", "♪", "♫"];
    if blocked.iter().any(|token| lower.contains(token)) {
        return None;
    }

    let alphanumeric = trimmed.chars().filter(|c| c.is_alphanumeric()).count();
    let total = trimmed
        .chars()
        .filter(|c| !c.is_whitespace())
        .count()
        .max(1);
    if (alphanumeric as f32 / total as f32) < 0.30 {
        return None;
    }

    Some(trimmed.to_string())
}

pub(crate) fn load_audio_for_whisper(audio_path: &Path) -> anyhow::Result<Vec<f32>> {
    let mut reader = hound::WavReader::open(audio_path)?;
    let mut samples = Vec::new();

    for sample in reader.samples::<i16>() {
        samples.push(sample? as f32 / i16::MAX as f32);
    }

    Ok(samples)
}

pub(crate) fn validate_local_audio_format(audio_path: &Path) -> anyhow::Result<()> {
    let reader = hound::WavReader::open(audio_path).map_err(|err| {
        anyhow::anyhow!(
            "Local transcription requires WAV audio: {err}. Set output_format = \"pcm_s16le -ar 16000\" in the [whisper] or [parakeet] section."
        )
    })?;
    let spec = reader.spec();

    if spec.sample_format != hound::SampleFormat::Int
        || spec.bits_per_sample != 16
        || spec.sample_rate != 16_000
        || spec.channels != 1
    {
        anyhow::bail!(
            "Local transcription requires WAV signed 16-bit PCM, 16 kHz, mono audio. Set output_format = \"pcm_s16le -ar 16000\" in the [whisper] or [parakeet] section. Current file has format {:?}, {} bits, {} Hz, {} channel(s).",
            spec.sample_format,
            spec.bits_per_sample,
            spec.sample_rate,
            spec.channels
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn option_schema_is_shared_by_local_whisper_models() {
        let schema = option_schema("turbo").unwrap();

        assert!(schema.option("language").is_some());
        assert!(schema.option("temperature").is_some());
        assert!(schema.option("no_speech_thold").is_some());
        assert!(schema.option("no_context").is_some());
        // no_timestamps only changed whisper.cpp's console printing; the engine
        // has no entropy check for entropy_thold to control.
        assert!(schema.option("no_timestamps").is_none());
        assert!(schema.option("entropy_thold").is_none());
    }

    #[test]
    fn pianissimo_language_hint_reaches_the_local_engine() {
        for language in ["da", "sv"] {
            let config = TranscriptionConfig::new_local(
                crate::transcription::TranscriptionProvider::Parakeet,
                format!("pianissimo-{language}"),
                Vec::new(),
                IndexMap::from([(
                    "language".to_string(),
                    ModelOptionValue::String(language.to_string()),
                )]),
            );
            let mut local_config = LocalTranscriptionConfig::default();
            apply_params(&config, &mut local_config);
            assert_eq!(local_config.language, language);
        }
    }

    /// Saved `ostt keyword` terms used to be dropped for local models; they
    /// must reach the engine, next to an explicit context prompt.
    #[test]
    fn saved_keywords_and_prompt_param_reach_the_local_engine() {
        let mut params = IndexMap::new();
        params.insert(
            "prompt".to_string(),
            ModelOptionValue::String("A Rust code review.".to_string()),
        );
        let config = TranscriptionConfig::new_local(
            crate::transcription::TranscriptionProvider::Whisper,
            "turbo".to_string(),
            vec!["OSTT".to_string(), "Kubernetes".to_string()],
            params,
        );
        let mut local_config = LocalTranscriptionConfig::default();
        apply_params(&config, &mut local_config);

        assert_eq!(local_config.vocabulary, ["OSTT", "Kubernetes"]);
        assert_eq!(local_config.prompt.as_deref(), Some("A Rust code review."));
        assert!(option_schema("turbo").unwrap().option("prompt").is_some());
    }

    #[tokio::test]
    async fn in_process_stream_session_handles_broken_pipe_and_midstream_errors_with_open_input() {
        // 1. on_partial error (BrokenPipe) stops cleanly even while pcm_tx stays open.
        let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel(4);
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(4);
        let worker = tokio::spawn(async move {
            let _ = event_tx
                .send(InProcessStreamEvent::Partial(PartialTranscript {
                    committed: "hi".into(),
                    tentative: String::new(),
                }))
                .await;
            while chunk_rx.recv().await.is_some() {}
        });
        let (_pcm_tx_kept_open, pcm_rx) = tokio::sync::mpsc::channel(4);
        let session = LocalStreamSession::InProcess {
            chunk_tx,
            event_rx,
            worker,
        };
        let err = session
            .run(pcm_rx, |_| Err(anyhow::anyhow!("broken pipe")))
            .await
            .expect_err("expected output error");
        assert!(matches!(err, StreamRunError::Output(_)));

        // 2. Mid-stream provider error returns promptly even while pcm_tx stays open.
        let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel(4);
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(4);
        let worker = tokio::spawn(async move {
            let _ = event_tx
                .send(InProcessStreamEvent::Error(anyhow::anyhow!("engine boom")))
                .await;
            while chunk_rx.recv().await.is_some() {}
        });
        let (_pcm_tx_kept_open, pcm_rx) = tokio::sync::mpsc::channel(4);
        let session = LocalStreamSession::InProcess {
            chunk_tx,
            event_rx,
            worker,
        };
        let err = session
            .run(pcm_rx, |_| Ok(()))
            .await
            .expect_err("expected provider error");
        assert!(matches!(err, StreamRunError::Provider(_)));

        // 3. Final arriving while pcm_tx stays open still finishes cleanly without hanging.
        let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel(4);
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(4);
        let worker = tokio::spawn(async move {
            let _ = event_tx
                .send(InProcessStreamEvent::Final("done early".into()))
                .await;
            while chunk_rx.recv().await.is_some() {}
        });
        let (_pcm_tx_kept_open, pcm_rx) = tokio::sync::mpsc::channel(4);
        let session = LocalStreamSession::InProcess {
            chunk_tx,
            event_rx,
            worker,
        };
        let text = session
            .run(pcm_rx, |_| Ok(()))
            .await
            .expect("expected final text");
        assert_eq!(text, "done early");
    }
}
