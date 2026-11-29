use std::path::Path;

use super::TranscriptionConfig;
use crate::config::ModelOptionValue;
use crate::transcription::engine::LocalTranscriptionConfig;
use crate::transcription::{
    daemon_client::{probe_daemon, request_transcription, DaemonTranscriptionError},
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
}
