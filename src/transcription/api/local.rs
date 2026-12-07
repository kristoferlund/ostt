use std::future::Future;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use super::TranscriptionConfig;
use crate::config::ModelOptionValue;
use crate::transcription::engine::{
    LocalTranscriptionConfig, PartialTranscript, StreamEvent, StreamEvents, StreamInput,
};
use crate::transcription::{
    daemon::pcm_s16le_bytes_to_f32,
    daemon_client::{
        probe_daemon, request_transcription, start_daemon_stream, DaemonError, DaemonStreamWriter,
    },
    local_models::resolve_installed_model_path,
    model::{ModelOptionKind, ModelOptionSchema, ModelOptionSpec},
};
use indexmap::IndexMap;
use tokio::sync::mpsc;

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

pub(super) fn cohere_option_schema(model_id: &str) -> Option<ModelOptionSchema> {
    const COHERE_OPTIONS: &[ModelOptionSpec] = &[
        ModelOptionSpec {
            name: "language",
            kind: ModelOptionKind::String,
        },
        ModelOptionSpec {
            name: "transcript_style",
            kind: ModelOptionKind::String,
        },
    ];
    (!model_id.is_empty()).then(|| ModelOptionSchema::new(COHERE_OPTIONS))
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

    if let Some(text) = with_daemon(&config.model_id, "transcription", || {
        request_transcription(&config.model_id, audio_path, &local_config)
    })
    .await?
    {
        tracing::info!(
            "local daemon transcription completed for model '{}'",
            config.model_id
        );
        return Ok(text);
    }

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
    /// End of audio.
    Eof,
    /// Input stream error (empty stdin or an I/O error).
    Error(anyhow::Error),
}

/// Where a streaming session's audio goes.
enum AudioSink {
    Daemon(DaemonStreamWriter),
    InProcess(mpsc::Sender<StreamInput>),
}

impl AudioSink {
    async fn send(&mut self, pcm: Vec<u8>) -> anyhow::Result<()> {
        match self {
            Self::Daemon(writer) => writer.send_pcm_chunk(&pcm).await,
            Self::InProcess(audio) => audio
                .send(StreamInput::Audio(pcm_s16le_bytes_to_f32(&pcm)))
                .await
                .map_err(|_| anyhow::anyhow!("the streaming session has ended")),
        }
    }

    async fn finish(&mut self) -> anyhow::Result<()> {
        match self {
            Self::Daemon(writer) => writer.finish_audio().await,
            Self::InProcess(audio) => audio
                .send(StreamInput::End)
                .await
                .map_err(|_| anyhow::anyhow!("the streaming session has ended")),
        }
    }
}

/// A streaming session on the running local daemon or, failing that, on a
/// model loaded in-process.
pub(crate) struct LocalStreamSession {
    audio: AudioSink,
    events: StreamEvents,
}

/// The result of a streaming session.
pub(crate) struct StreamedTranscript {
    pub(crate) text: String,
    /// When the end of audio was sent to the model.
    pub(crate) audio_ended: Instant,
}

/// Opens a streaming session for `config`: on the daemon when it holds the
/// model, in-process otherwise.
///
/// Fails before any audio is read when the model does not stream
/// ([`crate::error::StreamingNotSupported`]) or the daemon is busy
/// ([`crate::error::DaemonBusy`]).
pub(crate) async fn open_stream(
    config: &TranscriptionConfig,
) -> anyhow::Result<LocalStreamSession> {
    let mut local_config = LocalTranscriptionConfig::default();
    apply_params(config, &mut local_config);

    if let Some((writer, events)) = with_daemon(&config.model_id, "streaming", || {
        start_daemon_stream(&config.model_id, &local_config)
    })
    .await?
    {
        return Ok(LocalStreamSession {
            audio: AudioSink::Daemon(writer),
            events,
        });
    }

    let model_path = resolve_installed_model_path(&config.model_id)?;
    let worker = crate::transcription::engine::start_stream(
        move || {
            let model = crate::transcription::engine::load_model(&model_path)?;
            tracing::info!(
                "local streaming: backend active: {}",
                crate::transcription::engine::backend_details(&model)
            );
            Ok(model)
        },
        format!("{}/{}", config.provider.id(), config.model_id),
        local_config,
    )
    .await?;
    Ok(LocalStreamSession {
        audio: AudioSink::InProcess(worker.audio),
        events: worker.events,
    })
}

impl LocalStreamSession {
    /// Streams the audio from `pcm` until its end, passes each new partial to
    /// `on_partial`, and returns the final transcript.
    ///
    /// Partials that `on_partial` is too slow for are skipped; the session
    /// itself never waits for it. Errors of the model or daemon are returned as
    /// [`crate::error::ProviderError`]; input errors and errors of
    /// `on_partial` are returned as they are.
    pub(crate) async fn run(
        self,
        pcm: mpsc::Receiver<PcmStreamItem>,
        mut on_partial: impl AsyncFnMut(&PartialTranscript) -> anyhow::Result<()>,
    ) -> anyhow::Result<StreamedTranscript> {
        let Self { audio, mut events } = self;
        let audio_ended = Arc::new(OnceLock::new());
        let mut forwarder = tokio::spawn(forward_audio(pcm, audio, Arc::clone(&audio_ended)));

        let result = async {
            // Set once the forwarder is done; kept open until the session ends.
            let mut finished_sink = None;
            let mut last = PartialTranscript::default();
            loop {
                tokio::select! {
                    biased;
                    forwarded = &mut forwarder, if finished_sink.is_none() => {
                        let (sink, result) = forwarded
                            .map_err(|err| anyhow::anyhow!("Audio input task failed: {err}"))?;
                        finished_sink = Some(sink);
                        result?;
                    }
                    event = events.next() => match event {
                        StreamEvent::Partial(partial) => {
                            if partial != last {
                                on_partial(&partial).await?;
                                last = partial;
                            }
                        }
                        StreamEvent::Done(result) => {
                            let text = result
                                .map_err(|err| anyhow::Error::new(crate::error::ProviderError(err)))?;
                            return Ok(StreamedTranscript {
                                text,
                                audio_ended: audio_ended.get().copied().unwrap_or_else(Instant::now),
                            });
                        }
                    },
                }
            }
        }
        .await;

        // Stdin may still be open; stop taking audio from it.
        forwarder.abort();
        result
    }
}

/// Passes the audio from `pcm` to `sink` up to its end and records when that
/// was. Fails only on an input error: if the session stops taking audio, the
/// session's result says why.
///
/// Hands the sink back rather than closing it: to the daemon a closed sink
/// means the client has gone, and the stream error that follows could reach
/// the session before this task's input error.
async fn forward_audio(
    pcm: mpsc::Receiver<PcmStreamItem>,
    mut sink: AudioSink,
    audio_ended: Arc<OnceLock<Instant>>,
) -> (AudioSink, anyhow::Result<()>) {
    let result = forward_until_end(pcm, &mut sink, &audio_ended).await;
    (sink, result)
}

async fn forward_until_end(
    mut pcm: mpsc::Receiver<PcmStreamItem>,
    sink: &mut AudioSink,
    audio_ended: &OnceLock<Instant>,
) -> anyhow::Result<()> {
    loop {
        let sent = match pcm.recv().await {
            Some(PcmStreamItem::Bytes(bytes)) => sink.send(bytes).await,
            Some(PcmStreamItem::Eof) => {
                let _ = audio_ended.set(Instant::now());
                if let Err(err) = sink.finish().await {
                    tracing::warn!("streaming session did not take the end of audio: {err:#}");
                }
                return Ok(());
            }
            Some(PcmStreamItem::Error(err)) => return Err(err),
            None => anyhow::bail!("Audio input stream closed unexpectedly."),
        };
        if let Err(err) = sent {
            tracing::warn!("streaming session stopped taking audio: {err:#}");
            return Ok(());
        }
    }
}

fn apply_params(config: &TranscriptionConfig, local_config: &mut LocalTranscriptionConfig) {
    local_config.transcript_style = match config.option_string("transcript_style") {
        Some("clean") => transcribe_cpp::TranscriptStyle::Clean,
        Some("verbatim") => transcribe_cpp::TranscriptStyle::Verbatim,
        _ => transcribe_cpp::TranscriptStyle::Default,
    };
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

/// Runs `request` on the local daemon when it holds `model_id`. Returns
/// `None` when the work should run in-process instead: no daemon, one with
/// another model, or one that cannot take the request (e.g. too old).
async fn with_daemon<T, F>(
    model_id: &str,
    mode: &str,
    request: impl FnOnce() -> F,
) -> anyhow::Result<Option<T>>
where
    F: Future<Output = Result<T, DaemonError>>,
{
    let Some(info) = probe_daemon().await else {
        tracing::info!(
            "local {mode} mode: in-process (daemon not running, selected model '{model_id}')"
        );
        return Ok(None);
    };
    if info.model_id != model_id {
        tracing::info!(
            "local {mode} mode: in-process (daemon loaded model '{}', selected model '{model_id}')",
            info.model_id
        );
        return Ok(None);
    }

    tracing::info!("local {mode} mode: daemon (model '{model_id}')");
    match request().await {
        Ok(value) => Ok(Some(value)),
        Err(DaemonError::Unavailable(err)) => {
            tracing::warn!(
                "local daemon unreachable for model '{model_id}', falling back in-process: {err}"
            );
            Ok(None)
        }
        Err(DaemonError::ModelMismatch(msg)) => {
            tracing::info!(
                "local daemon switched models concurrently ({msg}), falling back in-process"
            );
            Ok(None)
        }
        Err(DaemonError::Busy(msg)) => Err(crate::error::DaemonBusy(msg).into()),
        Err(DaemonError::StreamingNotSupported(msg)) => {
            Err(crate::error::StreamingNotSupported(msg).into())
        }
        Err(DaemonError::Failed(err)) => Err(err),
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
            "Local transcription requires WAV audio: {err}. Set output_format = \"pcm_s16le -ar 16000\" in the local provider section (e.g. [whisper], [parakeet], [moonshine], or [voxtral])."
        )
    })?;
    let spec = reader.spec();

    if spec.sample_format != hound::SampleFormat::Int
        || spec.bits_per_sample != 16
        || spec.sample_rate != 16_000
        || spec.channels != 1
    {
        anyhow::bail!(
            "Local transcription requires WAV signed 16-bit PCM, 16 kHz, mono audio. Set output_format = \"pcm_s16le -ar 16000\" in the local provider section (e.g. [whisper], [parakeet], [moonshine], or [voxtral]). Current file has format {:?}, {} bits, {} Hz, {} channel(s).",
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
    fn cohere_clean_style_reaches_daemon_requests_and_typos_are_rejected() {
        let id = "transcribe-2.0-nano";
        let params = IndexMap::from([(
            "transcript_style".into(),
            ModelOptionValue::String("clean".into()),
        )]);
        crate::config::file::validate_params_for_model("cohere", id, &params).unwrap();
        let config = TranscriptionConfig::new_local(
            crate::transcription::TranscriptionProvider::Cohere,
            id.into(),
            Vec::new(),
            params,
        );
        let mut local = LocalTranscriptionConfig::default();
        apply_params(&config, &mut local);
        let request = serde_json::to_vec(&local).unwrap();
        let received: LocalTranscriptionConfig = serde_json::from_slice(&request).unwrap();
        assert_eq!(
            received.transcript_style,
            transcribe_cpp::TranscriptStyle::Clean
        );
        let typo = IndexMap::from([(
            "transcript_style".into(),
            ModelOptionValue::String("cleen".into()),
        )]);
        assert!(crate::config::file::validate_params_for_model("cohere", id, &typo).is_err());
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

    /// A session whose model is played by the test: `partials` are published
    /// as they would be, then `done` ends the session.
    fn scripted_session(
        partials: &[(&str, &str)],
        done: Option<anyhow::Result<String>>,
    ) -> (LocalStreamSession, mpsc::Receiver<StreamInput>) {
        let (audio_tx, audio_rx) = mpsc::channel(4);
        let (partial_tx, partial) = tokio::sync::watch::channel(PartialTranscript::default());
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let partials: Vec<PartialTranscript> = partials
            .iter()
            .map(|(committed, tentative)| PartialTranscript {
                committed: (*committed).into(),
                tentative: (*tentative).into(),
            })
            .collect();
        tokio::spawn(async move {
            for partial in partials {
                partial_tx.send_replace(partial);
                // Let the session take each one.
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let mut done_tx = Some(done_tx);
            if let Some(done) = done {
                let _ = done_tx.take().unwrap().send(done);
            }
            // Stay open like a session that is still running.
            std::future::pending::<()>().await;
            drop((partial_tx, done_tx));
        });
        let session = LocalStreamSession {
            audio: AudioSink::InProcess(audio_tx),
            events: StreamEvents {
                partial,
                done: done_rx,
            },
        };
        (session, audio_rx)
    }

    async fn run_collecting(
        session: LocalStreamSession,
        pcm: mpsc::Receiver<PcmStreamItem>,
    ) -> (anyhow::Result<StreamedTranscript>, Vec<(String, String)>) {
        let mut seen = Vec::new();
        let result = session
            .run(pcm, async |partial: &PartialTranscript| {
                seen.push((partial.committed.clone(), partial.tentative.clone()));
                Ok(())
            })
            .await;
        (result, seen)
    }

    #[tokio::test]
    async fn stream_session_passes_on_only_changed_partials() {
        let (session, _audio) = scripted_session(
            &[
                // An empty first snapshot says nothing.
                ("", ""),
                ("Hej", " då"),
                ("Hej", " då"),
                // A retraction to empty is a change.
                ("", ""),
                ("Hej då", ""),
            ],
            Some(Ok("Hej då.".into())),
        );
        let (_pcm_tx, pcm) = mpsc::channel(4);
        let (result, seen) = run_collecting(session, pcm).await;
        assert_eq!(result.unwrap().text, "Hej då.");
        assert_eq!(
            seen,
            [
                ("Hej".to_string(), " då".to_string()),
                (String::new(), String::new()),
                ("Hej då".to_string(), String::new()),
            ]
        );
    }

    /// Stdin stays open in each case: the session must still end promptly.
    #[tokio::test]
    async fn stream_session_ends_on_output_error_model_error_or_early_final_while_stdin_is_open() {
        let (session, _audio) = scripted_session(&[("hi", "")], None);
        let (_pcm_tx, pcm) = mpsc::channel(4);
        let err = session
            .run(pcm, async |_: &PartialTranscript| {
                Err(anyhow::anyhow!("broken pipe"))
            })
            .await
            .err()
            .expect("an output error ends the session");
        assert_eq!(err.to_string(), "broken pipe");

        let (session, _audio) = scripted_session(&[], Some(Err(anyhow::anyhow!("engine boom"))));
        let (_pcm_tx, pcm) = mpsc::channel(4);
        let err = run_collecting(session, pcm).await.0.err().unwrap();
        assert!(err.is::<crate::error::ProviderError>());

        let (session, _audio) = scripted_session(&[], Some(Ok("done early".into())));
        let (_pcm_tx, pcm) = mpsc::channel(4);
        assert_eq!(
            run_collecting(session, pcm).await.0.unwrap().text,
            "done early"
        );
    }

    #[tokio::test]
    async fn stream_session_forwards_audio_and_end_and_returns_input_errors_as_they_are() {
        let (session, mut audio) = scripted_session(&[], None);
        let (pcm_tx, pcm) = mpsc::channel(4);
        pcm_tx
            .send(PcmStreamItem::Bytes(vec![0, 0x40, 0, 0xc0]))
            .await
            .unwrap();
        pcm_tx.send(PcmStreamItem::Eof).await.unwrap();
        let run = run_collecting(session, pcm);
        let model = async {
            assert!(
                matches!(audio.recv().await, Some(StreamInput::Audio(samples)) if samples == [0.5, -0.5])
            );
            assert!(matches!(audio.recv().await, Some(StreamInput::End)));
        };
        tokio::select! {
            _ = run => panic!("the session ended without a result"),
            () = model => {}
        }

        let (session, _audio) = scripted_session(&[], None);
        let (pcm_tx, pcm) = mpsc::channel(4);
        pcm_tx
            .send(PcmStreamItem::Error(anyhow::anyhow!("No audio data")))
            .await
            .unwrap();
        let err = run_collecting(session, pcm).await.0.err().unwrap();
        assert!(!err.is::<crate::error::ProviderError>());
        assert_eq!(err.to_string(), "No audio data");
    }
}
