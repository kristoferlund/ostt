//! Local inference through transcribe.cpp, shared by in-process and daemon
//! transcription.

use std::path::Path;
use std::sync::Once;

use serde::{Deserialize, Serialize};
use transcribe_cpp::{
    Backend, Error, Feature, Model, ModelOptions, RunExtension, RunOptions, StreamOptions,
    WhisperRunOptions,
};

use crate::transcription::local_models::ModelError;

/// Settings for one local transcription run, also sent to the daemon with each
/// request. `#[serde(default)]` lets a daemon from another version accept it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalTranscriptionConfig {
    /// Language hint: "auto" or ISO code (e.g. "sv", "en")
    pub language: String,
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

/// Identifies the local provider for a downloaded model file from its
/// architecture. Loading the model also verifies the file is usable.
pub(crate) fn provider_for_model_file(path: &Path) -> anyhow::Result<&'static str> {
    init();
    // CPU only: detection must not compete with a running daemon for GPU memory.
    let options = ModelOptions {
        backend: Backend::Cpu,
        ..Default::default()
    };
    let model =
        Model::load_with(path, &options).map_err(|err| ModelError::LoadFailed(err.to_string()))?;
    provider_for_arch(&model.arch())
}

fn provider_for_arch(arch: &str) -> anyhow::Result<&'static str> {
    match arch {
        "whisper" => Ok("whisper"),
        "parakeet" => Ok("parakeet"),
        other => anyhow::bail!(
            "Unsupported local model type '{other}'. Supported types: Whisper and Parakeet."
        ),
    }
}

/// Transcribes 16 kHz mono samples with a loaded model.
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
    let transcript = match session.run(samples, &options) {
        Ok(transcript) => transcript,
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
            (**partial).clone()
        }
        Err(err) => anyhow::bail!("Transcription failed: {err}"),
    };
    let text = transcript.text.trim();
    if arch == "whisper" {
        // Whisper invents text such as "[BLANK_AUDIO]" for silence.
        return Ok(
            crate::transcription::api::local::filter_obvious_hallucination(text)
                .unwrap_or_default(),
        );
    }
    Ok(text.to_string())
}

/// Incremental text snapshot emitted while streaming audio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PartialTranscript {
    pub(crate) committed: String,
    pub(crate) tentative: String,
}

/// Messages fed into [`run_stream`].
pub(crate) enum StreamInput {
    /// A chunk of 16 kHz mono float32 PCM samples.
    Audio(Vec<f32>),
    /// End of input: flush buffered audio and produce the final transcript.
    End,
}

/// Returns whether a loaded `Model` advertises streaming capability.
pub(crate) fn supports_streaming(model: &Model) -> anyhow::Result<bool> {
    let caps = model
        .capabilities()
        .map_err(|err| anyhow::anyhow!("Failed to read model capabilities: {err}"))?;
    Ok(caps.supports_streaming)
}

/// Runs a blocking streaming transcription session on `model`.
///
/// Validates streaming support and starts the native `Stream` before signaling
/// `on_ready()`, so callers can fail fast (e.g. with [`StreamingNotSupported`])
/// before blocking on stdin. Invokes `on_partial` whenever `(committed,
/// tentative)` changes, and returns the final full transcript after
/// [`StreamInput::End`]. If `rx` closes without `End`, the stream is abandoned
/// cleanly without finalizing.
pub(crate) fn run_stream(
    model: &Model,
    model_display: &str,
    config: &LocalTranscriptionConfig,
    rx: &mut tokio::sync::mpsc::Receiver<StreamInput>,
    on_ready: impl FnOnce(),
    mut on_partial: impl FnMut(PartialTranscript) -> anyhow::Result<()>,
) -> anyhow::Result<String> {
    if !supports_streaming(model)? {
        return Err(crate::error::StreamingNotSupported(format!(
            "Model '{model_display}' does not support streaming transcription."
        ))
        .into());
    }

    let mut session = model
        .session()
        .map_err(|err| anyhow::anyhow!("Failed to create transcription session: {err}"))?;
    let arch = model.arch();
    let run_opts = run_options(&arch, |feature| model.supports(feature), config);
    let stream_opts = StreamOptions::default();
    let mut stream = session
        .stream(&run_opts, &stream_opts)
        .map_err(|err| match err {
            Error::NotImplemented(_) => anyhow::Error::new(crate::error::StreamingNotSupported(
                format!("Model '{model_display}' does not support streaming transcription."),
            )),
            other => anyhow::anyhow!("Failed to start streaming transcription: {other}"),
        })?;

    on_ready();

    let mut last_committed = String::new();
    let mut last_tentative = String::new();
    let mut saw_end = false;

    while let Some(msg) = rx.blocking_recv() {
        match msg {
            StreamInput::Audio(samples) => {
                if samples.is_empty() {
                    continue;
                }
                let update = stream
                    .feed(&samples)
                    .map_err(|err| anyhow::anyhow!("Streaming transcription failed: {err}"))?;
                if update.committed_changed || update.tentative_changed {
                    let snapshot = stream.text();
                    if snapshot.committed != last_committed || snapshot.tentative != last_tentative
                    {
                        last_committed = snapshot.committed.clone();
                        last_tentative = snapshot.tentative.clone();
                        on_partial(PartialTranscript {
                            committed: snapshot.committed,
                            tentative: snapshot.tentative,
                        })?;
                    }
                }
            }
            StreamInput::End => {
                saw_end = true;
                break;
            }
        }
    }

    if !saw_end {
        anyhow::bail!("Streaming transcription cancelled before end of audio");
    }

    stream
        .finalize()
        .map_err(|err| anyhow::anyhow!("Failed to finalize streaming transcription: {err}"))?;

    // Always read `full` rather than `committed` so the final transcript includes
    // any trailing tentative words and matches the authoritative model output.
    let final_snapshot = stream.text();
    let text = final_snapshot.full.trim();
    if arch == "whisper" {
        return Ok(
            crate::transcription::api::local::filter_obvious_hallucination(text)
                .unwrap_or_default(),
        );
    }
    Ok(text.to_string())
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
        // Other families load in the engine but have no provider, params or
        // UI support yet, so they must be refused rather than filed as Whisper.
        assert!(provider_for_arch("moonshine").is_err());
    }

    #[test]
    fn keywords_and_prompt_go_only_to_models_that_support_them() {
        let config = LocalTranscriptionConfig {
            vocabulary: vec!["OSTT".to_string()],
            prompt: Some("A Rust code review.".to_string()),
            ..Default::default()
        };
        // Whisper renders both into its prompt slot as "Glossary: OSTT A Rust code review."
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
