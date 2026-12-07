//! Local inference through transcribe.cpp, shared by in-process and daemon
//! transcription.

use std::path::Path;
use std::sync::Once;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use transcribe_cpp::{
    Backend, CancelToken, Error, Feature, Model, ModelOptions, RunExtension, RunOptions, Session,
    Stream, StreamOptions, WhisperRunOptions,
};

use crate::transcription::local_models::ModelError;
use crate::transcription::long_audio::{self, SegmentedText, StreamSegmenter};

/// Settings for one local transcription run, also sent to the daemon with each
/// request. `#[serde(default)]` lets a daemon from another version accept it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalTranscriptionConfig {
    /// Language hint: "auto" or ISO code (e.g. "sv", "en")
    pub language: String,
    /// Cohere Transcribe 2 can keep or omit disfluencies.
    pub transcript_style: transcribe_cpp::TranscriptStyle,
    /// Suppress text context from previous segments
    pub no_context: bool,
    /// Sampling temperature (0.0 = greedy/deterministic)
    pub temperature: f32,
    /// No-speech probability threshold (0.6 = default)
    pub no_speech_thold: f32,
    /// Custom terms, highest priority first (the saved `ostt keyword` terms)
    pub vocabulary: Vec<String>,
    /// Context text that steers transcription
    pub prompt: Option<String>,
}

impl Default for LocalTranscriptionConfig {
    fn default() -> Self {
        Self {
            language: "auto".to_string(),
            transcript_style: Default::default(),
            no_context: true,
            temperature: 0.0,
            no_speech_thold: 0.6,
            vocabulary: Vec::new(),
            prompt: None,
        }
    }
}

/// Loads a local model on the build's preferred backend (GPU when compiled in
/// and available, CPU otherwise).
pub(crate) fn load_model(path: &Path) -> Result<Model, ModelError> {
    init();
    Model::load(path).map_err(|err| ModelError::LoadFailed(err.to_string()))
}

fn init() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        // Route native and ggml diagnostics into the tracing log instead of stderr.
        transcribe_cpp::init_logging();
        // Logged before loading so a failed GPU load still shows what was available.
        let devices = transcribe_cpp::devices()
            .iter()
            .map(|device| format!("{} ({})", device.kind, device.description))
            .collect::<Vec<_>>()
            .join(", ");
        tracing::info!("local inference devices: {devices}");
    });
}

/// Metadata discovered by loading a local model file on CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalModelInspection {
    pub(crate) provider_id: &'static str,
    pub(crate) streaming: bool,
}

/// Identifies the local provider and streaming capability for a downloaded
/// model file from its architecture. Loading the model also verifies the file
/// is usable.
pub(crate) fn inspect_model_file(path: &Path) -> anyhow::Result<LocalModelInspection> {
    init();
    // CPU only: detection must not compete with a running daemon for GPU memory.
    let options = ModelOptions {
        backend: Backend::Cpu,
        ..Default::default()
    };
    let model =
        Model::load_with(path, &options).map_err(|err| ModelError::LoadFailed(err.to_string()))?;
    let provider_id = provider_for_arch(&model.arch())?;
    let streaming = supports_streaming(&model)?;
    Ok(LocalModelInspection {
        provider_id,
        streaming,
    })
}

/// Whether the loaded model can run `ostt transcribe - --stream`.
fn supports_streaming(model: &Model) -> anyhow::Result<bool> {
    let caps = model
        .capabilities()
        .map_err(|err| anyhow::anyhow!("Failed to read model capabilities: {err}"))?;
    Ok(caps.supports_streaming)
}

fn provider_for_arch(arch: &str) -> anyhow::Result<&'static str> {
    match arch {
        "whisper" => Ok("whisper"),
        "parakeet" => Ok("parakeet"),
        "moonshine" | "moonshine_streaming" => Ok("moonshine"),
        "voxtral" | "voxtral_realtime" => Ok("voxtral"),
        "cohere_v2" => Ok("cohere"),
        other => anyhow::bail!(
            "Unsupported local model type '{other}'. Supported types: Whisper, Parakeet, Moonshine, Voxtral, and Cohere Transcribe 2."
        ),
    }
}

/// Transcribes 16 kHz mono samples with a loaded model. Audio longer than the
/// model takes in one decode is transcribed in chunks split at pauses.
pub(crate) fn transcribe(
    model: &Model,
    samples: &[f32],
    config: &LocalTranscriptionConfig,
) -> anyhow::Result<String> {
    let mut session = model
        .session()
        .map_err(|err| anyhow::anyhow!("Failed to create transcription session: {err}"))?;
    let arch = model.arch();
    let options = run_options(&arch, |feature| model.supports(feature), config);
    let max_audio_ms = max_audio_ms(model)?;
    let text = match long_audio::hard_chunk_limit(&arch, max_audio_ms) {
        Some(limit) if samples.len() > limit => {
            transcribe_in_chunks(&mut session, samples, limit, &options)?
        }
        _ => match run_once(&mut session, samples, &options) {
            Ok(text) => text,
            // The model reported a limit that ostt does not split for up front.
            Err(err @ Error::InputTooLong(_)) => {
                let Some(limit) = long_audio::chunk_limit(max_audio_ms) else {
                    anyhow::bail!("Transcription failed: {err}");
                };
                tracing::warn!("{err}; transcribing in chunks instead");
                transcribe_in_chunks(&mut session, samples, limit, &options)?
            }
            Err(err) => anyhow::bail!("Transcription failed: {err}"),
        },
    };
    let text = text.trim();
    if arch == "whisper" {
        // Whisper invents text such as "[BLANK_AUDIO]" for silence.
        return Ok(
            crate::transcription::api::local::filter_obvious_hallucination(text)
                .unwrap_or_default(),
        );
    }
    Ok(text.to_string())
}

/// Transcribes `samples` as chunks of at most `limit` samples, split at pauses.
fn transcribe_in_chunks(
    session: &mut Session,
    samples: &[f32],
    limit: usize,
    options: &RunOptions,
) -> anyhow::Result<String> {
    let chunks = long_audio::split_at_pauses(samples, limit);
    tracing::info!(
        "transcribing {:.1} s of audio in {} chunks",
        samples.len() as f64 / 16_000.0,
        chunks.len()
    );
    let texts = chunks
        .into_iter()
        .map(|chunk| {
            run_once(session, chunk, options)
                .map_err(|err| anyhow::anyhow!("Transcription failed: {err}"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(long_audio::join_texts(texts.iter().map(String::as_str)))
}

/// Runs one decode and returns its text.
fn run_once(session: &mut Session, samples: &[f32], options: &RunOptions) -> Result<String, Error> {
    match session.run(samples, options) {
        Ok(transcript) => Ok(transcript.text),
        // The engine stopped early but kept what it decoded; losing a whole
        // recording would be worse than returning an incomplete transcript.
        Err(
            ref err @ (Error::OutputTruncated {
                partial: Some(ref partial),
                ..
            }
            | Error::OutputRepetition {
                partial: Some(ref partial),
                ..
            }),
        ) => {
            tracing::warn!("returning partial transcript: {err}");
            Ok(partial.text.clone())
        }
        Err(err) => Err(err),
    }
}

/// The longest audio the model takes in one decode, in ms; 0 for no limit.
fn max_audio_ms(model: &Model) -> anyhow::Result<i64> {
    let caps = model
        .capabilities()
        .map_err(|err| anyhow::anyhow!("Failed to read model capabilities: {err}"))?;
    Ok(caps.max_audio_ms)
}

/// Incremental text snapshot published while streaming audio. Each snapshot
/// carries the whole text so far, so a reader that skips some loses nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PartialTranscript {
    pub(crate) committed: String,
    pub(crate) tentative: String,
}

/// Messages fed into a streaming session.
pub(crate) enum StreamInput {
    /// A chunk of 16 kHz mono float32 PCM samples.
    Audio(Vec<f32>),
    /// End of input: flush buffered audio and produce the final transcript.
    End,
}

/// What a streaming session reports to its reader.
pub(crate) enum StreamEvent {
    Partial(PartialTranscript),
    /// The final transcript, or the error that ended the session.
    Done(anyhow::Result<String>),
}

/// The output side of a streaming session. The session publishes partials
/// without waiting for the reader: a reader that falls behind gets the latest
/// one, while the final result is always delivered.
pub(crate) struct StreamEvents {
    pub(crate) partial: watch::Receiver<PartialTranscript>,
    pub(crate) done: oneshot::Receiver<anyhow::Result<String>>,
}

impl StreamEvents {
    /// Waits for a newer partial or the final result. A pending partial is
    /// returned before the result. Must not be called again after `Done`.
    pub(crate) async fn next(&mut self) -> StreamEvent {
        tokio::select! {
            biased;
            Ok(()) = self.partial.changed() => {
                StreamEvent::Partial(self.partial.borrow_and_update().clone())
            }
            result = &mut self.done => StreamEvent::Done(result.unwrap_or_else(|_| {
                Err(anyhow::anyhow!("Streaming session ended without a result"))
            })),
        }
    }
}

/// A streaming session running on a blocking thread.
pub(crate) struct StreamWorker {
    pub(crate) audio: mpsc::Sender<StreamInput>,
    pub(crate) events: StreamEvents,
    /// Aborts an in-flight feed or finalize. The daemon cancels when its
    /// client is gone; in-process, the session ends with ostt.
    pub(crate) cancel: CancelToken,
    pub(crate) handle: tokio::task::JoinHandle<()>,
}

/// Starts a streaming session on the model `load` returns, on a blocking
/// thread. Returns once the native stream has begun, so a model that fails to
/// load or does not stream fails here, before any audio is read.
pub(crate) async fn start_stream(
    load: impl FnOnce() -> anyhow::Result<Model> + Send + 'static,
    model_display: String,
    config: LocalTranscriptionConfig,
) -> anyhow::Result<StreamWorker> {
    let (audio_tx, mut audio_rx) = mpsc::channel(32);
    let (partial_tx, partial_rx) = watch::channel(PartialTranscript::default());
    let (done_tx, done_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = oneshot::channel();
    let cancel = CancelToken::new();
    let worker_cancel = cancel.clone();

    let handle = tokio::task::spawn_blocking(move || {
        let result = load().and_then(|model| {
            run_stream(
                &model,
                &model_display,
                &config,
                &worker_cancel,
                &mut audio_rx,
                ready_tx,
                &partial_tx,
            )
        });
        let _ = done_tx.send(result);
    });

    let mut events = StreamEvents {
        partial: partial_rx,
        done: done_rx,
    };
    if ready_rx.await.is_err() {
        // The session ended before it began; its result holds the reason.
        let _ = handle.await;
        return Err(match events.next().await {
            StreamEvent::Done(Err(err)) => err,
            _ => anyhow::anyhow!("Failed to start streaming transcription"),
        });
    }
    Ok(StreamWorker {
        audio: audio_tx,
        events,
        cancel,
        handle,
    })
}

/// Runs a streaming session on `model` until [`StreamInput::End`] and returns
/// the final transcript. Sends `ready` once the native stream has begun, and
/// publishes each change of the text to `partial` without blocking.
///
/// A model with a hard input limit streams in segments: at a pause after
/// about 30 seconds, and before the limit at the latest, the native stream is
/// finalized and a new one begun on the same session.
fn run_stream(
    model: &Model,
    model_display: &str,
    config: &LocalTranscriptionConfig,
    cancel: &CancelToken,
    audio: &mut mpsc::Receiver<StreamInput>,
    ready: oneshot::Sender<()>,
    partial: &watch::Sender<PartialTranscript>,
) -> anyhow::Result<String> {
    if !supports_streaming(model)? {
        return Err(streaming_not_supported(model_display));
    }

    let mut session = model
        .session()
        .map_err(|err| anyhow::anyhow!("Failed to create transcription session: {err}"))?;
    session.set_cancel_token(cancel);
    let arch = model.arch();
    let run_opts = run_options(&arch, |feature| model.supports(feature), config);
    let mut segmenter =
        long_audio::hard_chunk_limit(&arch, max_audio_ms(model)?).map(StreamSegmenter::new);
    let mut text = SegmentedText::default();
    let mut stream = begin_stream(&mut session, &run_opts, model_display)?;
    let _ = ready.send(());

    loop {
        match audio.blocking_recv() {
            Some(StreamInput::Audio(samples)) => {
                let mut rest = samples.as_slice();
                while !rest.is_empty() {
                    let rollover = segmenter.as_mut().and_then(|s| s.take(rest));
                    let (segment_audio, next) = rest.split_at(rollover.unwrap_or(rest.len()));
                    rest = next;
                    let update = stream
                        .feed(segment_audio)
                        .map_err(|err| anyhow::anyhow!("Streaming transcription failed: {err}"))?;
                    if update.committed_changed || update.tentative_changed {
                        let current = stream.text();
                        partial.send_replace(text.partial(current.committed, current.tentative));
                    }
                    if rollover.is_some() {
                        text.finish_segment(&finalize(&mut stream)?);
                        drop(stream);
                        warn_if_truncated(&session);
                        tracing::debug!("streaming: rolled over to a new segment");
                        partial.send_replace(text.partial(String::new(), String::new()));
                        stream = begin_stream(&mut session, &run_opts, model_display)?;
                    }
                }
            }
            Some(StreamInput::End) => break,
            None => anyhow::bail!("Audio input closed before the end of the stream"),
        }
    }

    text.finish_segment(&finalize(&mut stream)?);
    drop(stream);
    warn_if_truncated(&session);
    Ok(text.into_text())
}

/// Begins a native stream on `session`.
fn begin_stream<'s>(
    session: &'s mut Session,
    run_opts: &RunOptions,
    model_display: &str,
) -> anyhow::Result<Stream<'s>> {
    session
        .stream(run_opts, &StreamOptions::default())
        .map_err(|err| match err {
            Error::NotImplemented(_) => streaming_not_supported(model_display),
            other => anyhow::anyhow!("Failed to start streaming transcription: {other}"),
        })
}

fn streaming_not_supported(model_display: &str) -> anyhow::Error {
    anyhow::Error::new(crate::error::StreamingNotSupported(format!(
        "Model '{model_display}' does not support streaming transcription."
    )))
}

/// Ends a native stream and returns its final text.
fn finalize(stream: &mut Stream<'_>) -> anyhow::Result<String> {
    stream
        .finalize()
        .map_err(|err| anyhow::anyhow!("Failed to finalize streaming transcription: {err}"))?;
    // `committed` is only ever appended to, so it can drift from the model's
    // authoritative full text (F0 saw "America," vs "Americans,"); `full` is
    // the transcript.
    Ok(stream.text().full)
}

/// Logs when the session's last stream stopped transcribing before the end
/// of its audio, so a shortened transcript is never silent.
fn warn_if_truncated(session: &Session) {
    if session.was_truncated() {
        tracing::warn!(
            "streaming: a segment's transcript is incomplete: the model reached its input \
             limit, its output budget, or began repeating itself"
        );
    }
}

/// Describes the backend and device a loaded model runs on, for logs and status.
pub(crate) fn backend_details(model: &Model) -> String {
    format!(
        "{} model on {} ({})",
        model.arch(),
        model.backend(),
        device_details(model)
    )
}

/// The device a loaded model runs on, with its memory when known.
pub(crate) fn device_details(model: &Model) -> String {
    match model.device() {
        Ok(device) if device.memory_total > 0 => format!(
            "{}, {} MB",
            device.description,
            device.memory_total / (1024 * 1024)
        ),
        Ok(device) => device.description,
        Err(_) => "unknown device".to_string(),
    }
}

fn run_options(
    arch: &str,
    supports: impl Fn(Feature) -> bool,
    config: &LocalTranscriptionConfig,
) -> RunOptions {
    RunOptions {
        language: (config.language != "auto").then(|| config.language.clone()),
        transcript_style: config.transcript_style,
        // Models without the feature would ignore these with a warning on every run.
        vocabulary: if supports(Feature::Vocabulary) {
            config.vocabulary.clone()
        } else {
            Vec::new()
        },
        prompt: config
            .prompt
            .clone()
            .filter(|_| supports(Feature::ContextPrompt)),
        // Other model families reject or ignore Whisper decode settings.
        family: (arch == "whisper").then(|| {
            RunExtension::Whisper(WhisperRunOptions {
                condition_on_prev_tokens: Some(!config.no_context),
                temperature: Some(config.temperature),
                no_speech_thold: Some(config.no_speech_thold),
                ..Default::default()
            })
        }),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn whisper_options(options: &RunOptions) -> &WhisperRunOptions {
        match options.family.as_ref() {
            Some(RunExtension::Whisper(whisper)) => whisper,
            other => panic!("expected whisper options, got {other:?}"),
        }
    }

    #[test]
    fn auto_language_lets_the_model_detect_the_language() {
        let options = run_options("whisper", |_| true, &LocalTranscriptionConfig::default());
        assert_eq!(options.language, None);
    }

    #[test]
    fn explicit_language_is_passed_as_a_hint() {
        let config = LocalTranscriptionConfig {
            language: "sv".to_string(),
            ..Default::default()
        };
        assert_eq!(
            run_options("whisper", |_| true, &config)
                .language
                .as_deref(),
            Some("sv")
        );
    }

    #[test]
    fn pianissimo_language_hint_is_sent_without_whisper_decode_settings() {
        for language in ["da", "sv"] {
            let config = LocalTranscriptionConfig {
                language: language.to_string(),
                ..Default::default()
            };
            let options = run_options("parakeet", |_| false, &config);
            assert_eq!(options.language.as_deref(), Some(language));
            assert!(options.family.is_none());
        }
    }

    #[test]
    fn user_decoding_params_keep_their_whisper_meaning() {
        let config = LocalTranscriptionConfig {
            no_context: true,
            temperature: 0.3,
            no_speech_thold: 0.5,
            ..Default::default()
        };
        let options = run_options("whisper", |_| true, &config);
        let whisper = whisper_options(&options);
        // no_context=true must stop conditioning on earlier segments, or a
        // hallucinated segment can propagate through the rest of a recording.
        assert_eq!(whisper.condition_on_prev_tokens, Some(false));
        assert_eq!(whisper.temperature, Some(0.3));
        assert_eq!(whisper.no_speech_thold, Some(0.5));
    }

    #[test]
    fn custom_models_are_filed_under_the_provider_matching_their_architecture() {
        assert_eq!(provider_for_arch("whisper").unwrap(), "whisper");
        assert_eq!(provider_for_arch("parakeet").unwrap(), "parakeet");
        assert_eq!(provider_for_arch("moonshine").unwrap(), "moonshine");
        assert_eq!(
            provider_for_arch("moonshine_streaming").unwrap(),
            "moonshine"
        );
        assert_eq!(provider_for_arch("voxtral").unwrap(), "voxtral");
        assert_eq!(provider_for_arch("voxtral_realtime").unwrap(), "voxtral");
        assert_eq!(provider_for_arch("cohere_v2").unwrap(), "cohere");
        // Other families load in the engine but have no provider, params or
        // UI support yet, so they must be refused rather than filed as Whisper.
        assert!(provider_for_arch("unknown-arch").is_err());
    }

    #[test]
    fn inspect_model_file_rejects_corrupt_files() {
        let dir = tempfile::tempdir().unwrap();
        let corrupt = dir.path().join("bad.gguf");
        std::fs::write(&corrupt, b"not a real gguf model").unwrap();
        assert!(inspect_model_file(&corrupt).is_err());
    }

    #[test]
    fn keywords_and_prompt_go_only_to_models_that_support_them() {
        let config = LocalTranscriptionConfig {
            vocabulary: vec!["OSTT".to_string()],
            prompt: Some("A Rust code review.".to_string()),
            ..Default::default()
        };
        // Whisper renders both into its prompt slot as "OSTT A Rust code review."
        let options = run_options("whisper", |_| true, &config);
        assert_eq!(options.vocabulary, ["OSTT"]);
        assert_eq!(options.prompt.as_deref(), Some("A Rust code review."));

        // Parakeet has neither feature; sending them would log a warning on every run.
        let options = run_options("parakeet", |_| false, &config);
        assert!(options.vocabulary.is_empty());
        assert_eq!(options.prompt, None);
    }

    #[test]
    fn whisper_settings_are_not_sent_to_other_model_families() {
        // Other families reject a Whisper extension, which would fail every run.
        let options = run_options("parakeet", |_| false, &LocalTranscriptionConfig::default());
        assert!(options.family.is_none());
    }
}
