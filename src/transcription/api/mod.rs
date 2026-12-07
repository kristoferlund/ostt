//! Transcription API client with provider-specific implementations.
//!
//! Each provider module exposes its model catalog, option schema, validation,
//! and `transcribe` function; this module dispatches by [`TranscriptionProvider`].

mod assemblyai;
mod berget;
mod berget_realtime;
mod client;
mod command;
mod deepgram;
mod deepinfra;
mod elevenlabs;
mod groq;
mod http;
pub(crate) mod local;
mod mistral;
mod openai;

use serde::Deserialize;
use std::path::Path;

use super::model::{ModelOptionSchema, ModelSpec};
use super::provider::TranscriptionProvider;
use crate::config::file::ModelOptionValue;
use indexmap::IndexMap;
use std::ops::RangeInclusive;

/// Configuration for transcription requests
#[derive(Clone)]
pub struct TranscriptionConfig {
    /// The provider to use
    pub provider: TranscriptionProvider,
    /// The selected model ID, including data-driven local model IDs
    pub model_id: String,
    /// Base API endpoint for the selected model
    pub endpoint: String,
    /// The API key for authentication
    pub api_key: String,
    /// Whether auth should be sent when the key is empty
    pub api_key_configured: bool,
    /// Provider request timeout in seconds
    pub timeout_secs: Option<u64>,
    /// Keywords to improve transcription accuracy
    pub keywords: Vec<String>,
    /// Validated request params for the selected model
    pub params: IndexMap<String, ModelOptionValue>,
}

impl std::fmt::Debug for TranscriptionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TranscriptionConfig")
            .field("provider", &self.provider)
            .field("model_id", &self.model_id)
            .field("endpoint", &self.endpoint)
            .field(
                "api_key",
                if self.api_key.is_empty() {
                    &""
                } else {
                    &"[REDACTED]"
                },
            )
            .field("api_key_configured", &self.api_key_configured)
            .field("timeout_secs", &self.timeout_secs)
            .field("keywords", &self.keywords)
            .field("params", &self.params)
            .finish()
    }
}

impl TranscriptionConfig {
    /// Creates a new transcription configuration
    pub fn new_cloud(
        provider: TranscriptionProvider,
        model_id: String,
        endpoint: impl Into<String>,
        api_key: String,
        keywords: Vec<String>,
        params: IndexMap<String, ModelOptionValue>,
    ) -> Self {
        Self {
            provider,
            model_id,
            endpoint: endpoint.into(),
            api_key,
            api_key_configured: true,
            timeout_secs: None,
            keywords,
            params,
        }
    }

    pub fn new_external(
        provider: TranscriptionProvider,
        model_id: String,
        endpoint: String,
        api_key: Option<String>,
        timeout_secs: Option<u64>,
        keywords: Vec<String>,
        params: IndexMap<String, ModelOptionValue>,
    ) -> Self {
        Self {
            provider,
            model_id,
            endpoint,
            api_key_configured: api_key.is_some(),
            api_key: api_key.unwrap_or_default(),
            timeout_secs,
            keywords,
            params,
        }
    }

    /// Creates a local transcription configuration with a registry-backed model ID.
    pub fn new_local(
        provider: TranscriptionProvider,
        model_id: String,
        keywords: Vec<String>,
        params: IndexMap<String, ModelOptionValue>,
    ) -> Self {
        Self {
            provider,
            model_id,
            endpoint: String::new(),
            api_key: String::new(),
            api_key_configured: false,
            timeout_secs: None,
            keywords,
            params,
        }
    }

    pub fn option_bool(&self, name: &str) -> Option<bool> {
        match self.params.get(name) {
            Some(ModelOptionValue::Bool(value)) => Some(*value),
            _ => None,
        }
    }

    pub fn option_string(&self, name: &str) -> Option<&str> {
        match self.params.get(name) {
            Some(ModelOptionValue::String(value)) => Some(value),
            _ => None,
        }
    }

    pub fn option_number(&self, name: &str) -> Option<f64> {
        match self.params.get(name) {
            Some(ModelOptionValue::Number(value)) => Some(*value),
            Some(ModelOptionValue::Integer(value)) => Some(*value as f64),
            _ => None,
        }
    }

    pub fn option_integer(&self, name: &str) -> Option<i64> {
        match self.params.get(name) {
            Some(ModelOptionValue::Integer(value)) => Some(*value),
            _ => None,
        }
    }

    pub fn option_string_list(&self, name: &str) -> Option<&[String]> {
        match self.params.get(name) {
            Some(ModelOptionValue::StringList(value)) => Some(value),
            _ => None,
        }
    }
}

/// Response from transcription APIs (unified across providers).
#[derive(Debug, Clone, Deserialize)]
pub struct TranscriptionResponse {
    /// The transcribed text from the audio file
    pub text: String,
}

/// Transcribes an audio file using the configured transcription model.
///
/// This function routes the request to the appropriate provider-specific implementation
/// based on the configured model. The caller doesn't need to know which provider is being used.
///
/// # Errors
/// - If the audio file cannot be read from disk
/// - If the API request fails due to network issues (connection, timeout)
/// - If the API returns an HTTP error (401 for invalid key, 429 for rate limit, etc.)
/// - If the API response cannot be parsed
pub async fn transcribe(config: &TranscriptionConfig, audio_path: &Path) -> anyhow::Result<String> {
    tracing::info!(
        "Transcribing with {} ({})",
        config.provider.name(),
        config.model_id
    );

    let result = match config.provider {
        TranscriptionProvider::OpenAI => openai::transcribe(config, audio_path).await,
        TranscriptionProvider::Deepgram => deepgram::transcribe(config, audio_path).await,
        TranscriptionProvider::DeepInfra => deepinfra::transcribe(config, audio_path).await,
        TranscriptionProvider::Groq => groq::transcribe(config, audio_path).await,
        TranscriptionProvider::AssemblyAI => assemblyai::transcribe(config, audio_path).await,
        TranscriptionProvider::Berget => berget::transcribe(config, audio_path).await,
        TranscriptionProvider::ElevenLabs => elevenlabs::transcribe(config, audio_path).await,
        TranscriptionProvider::Whisper
        | TranscriptionProvider::Parakeet
        | TranscriptionProvider::Moonshine
        | TranscriptionProvider::Cohere
        | TranscriptionProvider::Voxtral => local::transcribe(config, audio_path).await,
        TranscriptionProvider::Mistral => mistral::transcribe(config, audio_path).await,
        TranscriptionProvider::Command => command::transcribe(config, audio_path).await,
        TranscriptionProvider::Http => http::transcribe(config, audio_path).await,
    }?;

    Ok(result)
}

/// Whether a param was accepted by an earlier version but is now ignored.
pub(crate) fn is_retired_param(provider_id: &str, option_name: &str) -> bool {
    provider_id == "whisper" && local::RETIRED_OPTIONS.contains(&option_name)
}

pub(crate) fn option_schema(provider_id: &str, model_id: &str) -> Option<ModelOptionSchema> {
    match TranscriptionProvider::from_id(provider_id)? {
        TranscriptionProvider::OpenAI => openai::option_schema(model_id),
        TranscriptionProvider::Deepgram => deepgram::option_schema(model_id),
        TranscriptionProvider::DeepInfra => deepinfra::option_schema(model_id),
        TranscriptionProvider::Groq => groq::option_schema(model_id),
        TranscriptionProvider::AssemblyAI => assemblyai::option_schema(model_id),
        TranscriptionProvider::Berget => berget::option_schema(model_id),
        TranscriptionProvider::ElevenLabs => elevenlabs::option_schema(model_id),
        TranscriptionProvider::Mistral => mistral::option_schema(model_id),
        TranscriptionProvider::Whisper => local::option_schema(model_id),
        TranscriptionProvider::Parakeet => local::parakeet_option_schema(model_id),
        TranscriptionProvider::Cohere => local::cohere_option_schema(model_id),
        TranscriptionProvider::Moonshine | TranscriptionProvider::Voxtral => None,
        TranscriptionProvider::Http => http::option_schema(model_id),
        TranscriptionProvider::Command => None,
    }
}

pub(crate) fn validate_params(
    provider_id: &str,
    full_model_id: &str,
    options: &IndexMap<String, ModelOptionValue>,
) -> anyhow::Result<()> {
    let Some(provider) = TranscriptionProvider::from_id(provider_id) else {
        return Ok(());
    };
    match provider {
        TranscriptionProvider::OpenAI => openai::validate_options(full_model_id, options),
        TranscriptionProvider::Groq => groq::validate_options(full_model_id, options),
        TranscriptionProvider::DeepInfra => deepinfra::validate_options(full_model_id, options),
        TranscriptionProvider::AssemblyAI => assemblyai::validate_options(full_model_id, options),
        TranscriptionProvider::Berget => berget::validate_options(full_model_id, options),
        TranscriptionProvider::ElevenLabs => elevenlabs::validate_options(full_model_id, options),
        TranscriptionProvider::Mistral => mistral::validate_options(full_model_id, options),
        TranscriptionProvider::Whisper => local::validate_options(full_model_id, options),
        TranscriptionProvider::Cohere => {
            if let Some(style) = options.get("transcript_style") {
                validate_string_value(
                    full_model_id,
                    "transcript_style",
                    style,
                    &["verbatim", "clean"],
                )?;
            }
            Ok(())
        }
        TranscriptionProvider::Http => http::validate_options(full_model_id, options),
        TranscriptionProvider::Deepgram
        | TranscriptionProvider::Parakeet
        | TranscriptionProvider::Moonshine
        | TranscriptionProvider::Voxtral
        | TranscriptionProvider::Command => Ok(()),
    }
}

/// Checks that span params, run on the combined provider, model and `--param`
/// options rather than on one config section.
pub(crate) fn validate_merged_params(
    provider_id: &str,
    full_model_id: &str,
    options: &IndexMap<String, ModelOptionValue>,
) -> anyhow::Result<()> {
    match provider_id {
        "elevenlabs" => elevenlabs::validate_merged_options(full_model_id, options),
        _ => Ok(()),
    }
}

pub(super) fn validate_string_value(
    full_model_id: &str,
    option_name: &str,
    value: &ModelOptionValue,
    allowed: &[&str],
) -> anyhow::Result<()> {
    let ModelOptionValue::String(value) = value else {
        return Ok(());
    };

    if !allowed.contains(&value.as_str()) {
        anyhow::bail!(
            "Invalid value for param '{}' in '{}'. Expected one of: {}.",
            option_name,
            full_model_id,
            allowed.join(", ")
        );
    }

    Ok(())
}

pub(super) fn validate_string_list_values(
    full_model_id: &str,
    option_name: &str,
    value: &ModelOptionValue,
    allowed: &[&str],
) -> anyhow::Result<()> {
    let ModelOptionValue::StringList(values) = value else {
        return Ok(());
    };

    for value in values {
        if !allowed.contains(&value.as_str()) {
            anyhow::bail!(
                "Invalid value for param '{}' in '{}'. Expected one of: {}.",
                option_name,
                full_model_id,
                allowed.join(", ")
            );
        }
    }

    Ok(())
}

pub(super) fn validate_integer_range(
    full_model_id: &str,
    options: &IndexMap<String, ModelOptionValue>,
    option_name: &str,
    range: RangeInclusive<i64>,
) -> anyhow::Result<()> {
    if let Some(ModelOptionValue::Integer(value)) = options.get(option_name) {
        if !range.contains(value) {
            anyhow::bail!(
                "Invalid value for param '{}' in '{}'. Expected {}-{}.",
                option_name,
                full_model_id,
                range.start(),
                range.end()
            );
        }
    }

    Ok(())
}

pub(super) fn validate_number_range(
    full_model_id: &str,
    options: &IndexMap<String, ModelOptionValue>,
    option_name: &str,
    range: RangeInclusive<f64>,
) -> anyhow::Result<()> {
    let value = match options.get(option_name) {
        Some(ModelOptionValue::Number(value)) => *value,
        Some(ModelOptionValue::Integer(value)) => *value as f64,
        _ => return Ok(()),
    };

    if !range.contains(&value) {
        anyhow::bail!(
            "Invalid value for param '{}' in '{}'. Expected {}-{}.",
            option_name,
            full_model_id,
            range.start(),
            range.end()
        );
    }

    Ok(())
}

pub(crate) fn all_models() -> Vec<&'static ModelSpec> {
    [
        openai::MODELS,
        deepgram::MODELS,
        groq::MODELS,
        deepinfra::MODELS,
        assemblyai::MODELS,
        berget::MODELS,
        elevenlabs::MODELS,
        mistral::MODELS,
    ]
    .into_iter()
    .flatten()
    .collect()
}

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcription_config_debug_redacts_api_key() {
        let cfg = TranscriptionConfig::new_cloud(
            TranscriptionProvider::OpenAI,
            "whisper-1".to_string(),
            "https://api.openai.com/v1/audio/transcriptions",
            "sk-super-secret".to_string(),
            Vec::new(),
            IndexMap::new(),
        );
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("sk-super-secret"));
        assert!(debug.contains("[REDACTED]"));
    }
}
